//! ReactAgent capability configuration API
//!
//! - Tool registration (`add_tool` / `add_tools` / `add_need_appeal_tool`)
//! - Skill installation (`add_skill` / `add_skills` / `discover_skills` / `load_skills_from_dir`)
//! - MCP connections (`connect_mcp` / `load_mcp_from_file`)
//! - Subagent, compressor, callbacks, etc.

use super::ReactAgent;
#[cfg(feature = "subagent")]
use crate::agent::Agent;
use crate::agent::AgentHandle;
#[cfg(feature = "subagent")]
use crate::agent::subagent::{AgentFactory, SubagentDefinition};
use crate::compression::{
    CompressionCheckpoint, ContextCompressor, ContextManager, ForceCompressStats,
};
use crate::error::Result;
use crate::llm::{LlmClient, LlmConfig, ThinkingConfig};
#[cfg(feature = "mcp")]
use crate::mcp::McpServerEntry;
#[cfg(feature = "mcp")]
use crate::mcp::{McpClient, McpConfigFile, McpServerConfig, McpServerId, McpTargetChange};
use crate::skills::external::SkillDescriptor;
use crate::skills::external::activate_tool::ActivateSkillTool;
use crate::skills::external::loader::{DiscoveryScope, SkillFileSource, SkillLoader};
use crate::skills::external::resource_tool::ReadSkillResourceTool;
use crate::skills::external::run_script_tool::RunSkillScriptTool;
use crate::skills::{Skill, SkillInfo};
use crate::tools::Tool;
use echo_core::agent::Critic;
use echo_core::budget::TokenBudget;
use std::sync::Arc;
use tokio::sync::{OwnedMutexGuard, RwLock};
use tracing::{info, warn};

const SKILL_CATALOG_PROJECTION: &str = "echo-agent:skill-catalog";

enum SkillRegistration {
    Filesystem(SkillDescriptor, SkillFileSource),
    Prepared(crate::skills::external::SkillDocument, SkillFileSource),
}

impl SkillRegistration {
    fn descriptor(&self) -> &SkillDescriptor {
        match self {
            Self::Filesystem(descriptor, _) => descriptor,
            Self::Prepared(document, _) => document.descriptor(),
        }
    }

    fn set_registration_source(&mut self, source: &str) {
        match self {
            Self::Filesystem(descriptor, _) => descriptor.source = Some(source.to_string()),
            Self::Prepared(document, _) => document.set_registration_source(source),
        }
    }
}

pub(crate) async fn project_skill_activation(
    context: &Arc<tokio::sync::Mutex<ContextManager>>,
    skill_name: &str,
    prompt_block: &str,
) {
    context.lock().await.replace_projection(
        format!("echo-agent:skill:{skill_name}"),
        Some(crate::llm::types::Message::system(prompt_block.to_string())),
    );
}

/// A validated token-limit update with exclusive ownership of the live context.
///
/// Holding this value prevents an agent turn from entering the context between
/// preparation and commit. Dropping it cancels the update without changing the
/// agent or its context.
pub struct PreparedTokenLimit {
    agent: tokio::sync::OwnedRwLockWriteGuard<ReactAgent>,
    values: PreparedTokenLimitValues,
}

struct PreparedTokenLimitValues {
    token_limit: usize,
    budget: Option<TokenBudget>,
    context: OwnedMutexGuard<ContextManager>,
}

/// Explicit critic publication policy for a prepared model generation.
pub enum PreparedCriticUpdate {
    /// Leave the currently installed critic and its ownership unchanged.
    Preserve,
    /// Replace the critic only when it is still owned by `owner`.
    ///
    /// A later [`ReactAgent::set_critic`] call clears named ownership, so a
    /// consumer cannot overwrite a user-installed custom critic accidentally.
    ReplaceOwned {
        owner: String,
        critic: Arc<dyn Critic>,
    },
}

/// A complete, prevalidated runtime model generation for a [`ReactAgent`].
///
/// The LLM client is constructed by the consumer before preparation, so commit
/// performs no I/O, configuration parsing, or provider lookup.
pub struct PreparedAgentModelGeneration {
    agent: tokio::sync::OwnedRwLockWriteGuard<ReactAgent>,
    llm_config: LlmConfig,
    llm_client: Arc<dyn LlmClient>,
    model_name: String,
    model_profile: echo_core::llm::capabilities::ModelProfileResolution,
    temperature: Option<f32>,
    max_tokens: Option<u32>,
    thinking: Option<ThinkingConfig>,
    critic: PreparedCriticUpdate,
    token_limit: PreparedTokenLimitValues,
}

/// A target-bound receipt that clears one agent's active model generation.
pub struct PreparedAgentModelDeactivation {
    agent: tokio::sync::OwnedRwLockWriteGuard<ReactAgent>,
    critic_owner: Option<String>,
}

impl PreparedTokenLimit {
    /// Publish the token limit to the exact agent locked during preparation.
    /// Subsequent runs retain this explicit limit over model-profile defaults.
    pub fn commit(self) {
        let Self { mut agent, values } = self;
        agent.commit_prepared_token_limit(values);
    }
}

impl PreparedAgentModelGeneration {
    /// Publish this generation to the exact agent locked during preparation.
    /// No target parameter exists, so a receipt prepared on one agent cannot be
    /// committed to another agent.
    pub fn commit(self) {
        let Self {
            mut agent,
            llm_config,
            llm_client,
            model_name,
            model_profile,
            temperature,
            max_tokens,
            thinking,
            critic,
            token_limit,
        } = self;
        agent.commit_prepared_token_limit(token_limit);
        agent.install_llm_config(model_name, model_profile, llm_client, Some(llm_config));
        agent.config.temperature = temperature;
        agent.config.max_tokens = max_tokens;
        agent.thinking = thinking;
        match critic {
            PreparedCriticUpdate::ReplaceOwned { owner, critic }
                if agent.critic_owner.as_deref() == Some(owner.as_str()) =>
            {
                agent.critic = Some(critic);
            }
            PreparedCriticUpdate::Preserve | PreparedCriticUpdate::ReplaceOwned { .. } => {}
        }
    }
}

impl PreparedAgentModelDeactivation {
    /// Clear the model generation from the exact agent locked during preparation.
    pub fn commit(self) {
        let Self {
            mut agent,
            critic_owner,
        } = self;
        agent.config.model_name.clear();
        agent.config.temperature = None;
        agent.config.max_tokens = None;
        agent.llm_config = None;
        agent.llm_client = None;
        agent.thinking = None;
        if let Some(owner) = critic_owner
            && agent.critic_owner.as_deref() == Some(owner.as_str())
        {
            agent.critic = None;
            agent.critic_owner = None;
        }
    }
}

impl AgentHandle {
    /// Prepare a target-bound token-limit publication.
    pub async fn prepare_token_limit(
        &self,
        token_limit: usize,
    ) -> crate::error::Result<PreparedTokenLimit> {
        let agent = Arc::clone(self.inner()).write_owned().await;
        let values = agent.prepare_token_limit_values(token_limit).await?;
        Ok(PreparedTokenLimit { agent, values })
    }

    /// Prepare a target-bound complete model generation.
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare_model_generation(
        &self,
        llm_config: LlmConfig,
        llm_client: Arc<dyn LlmClient>,
        temperature: Option<f32>,
        max_tokens: Option<u32>,
        thinking: Option<ThinkingConfig>,
        token_limit: usize,
        critic: PreparedCriticUpdate,
    ) -> crate::error::Result<PreparedAgentModelGeneration> {
        if llm_client.model_name() != llm_config.model {
            return Err(crate::error::ReactError::Other(format!(
                "prepared LLM client model '{}' does not match config model '{}'",
                llm_client.model_name(),
                llm_config.model
            )));
        }
        let agent = Arc::clone(self.inner()).write_owned().await;
        let model_name = llm_config.model.clone();
        let model_profile = agent.prepare_llm_profile(llm_client.as_ref());
        let token_limit = agent.prepare_token_limit_values(token_limit).await?;
        Ok(PreparedAgentModelGeneration {
            agent,
            llm_config,
            llm_client,
            model_name,
            model_profile,
            temperature,
            max_tokens,
            thinking,
            critic,
            token_limit,
        })
    }

    /// Lock this agent for an atomic active-model deactivation.
    pub async fn prepare_model_deactivation(
        &self,
        critic_owner: Option<String>,
    ) -> PreparedAgentModelDeactivation {
        let agent = Arc::clone(self.inner()).write_owned().await;
        PreparedAgentModelDeactivation {
            agent,
            critic_owner,
        }
    }
}

impl ReactAgent {
    // ── Tool registration ────────────────────────────────────────────────────

    /// Register a single tool. Mutating tools are skipped in read-only Agents.
    /// Accepted tools automatically enable tool capability.
    pub fn add_tool(&mut self, tool: Box<dyn Tool>) {
        if self.config.readonly_tools && !tool.capabilities().is_read_only() {
            return;
        }
        self.config.enable_tool = true;
        self.tools.tool_manager.register(tool);
    }

    /// Register multiple tools, skipping mutating tools in read-only Agents.
    pub fn add_tools(&mut self, tools: Vec<Box<dyn Tool>>) {
        if tools.is_empty() {
            return;
        }
        self.config.enable_tool = true;
        let allowed = &self.config.allowed_tools;
        for tool in tools {
            if (allowed.is_empty() || allowed.contains(&tool.name().to_string()))
                && (!self.config.readonly_tools || tool.capabilities().is_read_only())
            {
                self.tools.tool_manager.register(tool);
            }
        }
    }

    /// Remove a tool by name. Returns the removed tool if it existed.
    ///
    /// Supports dynamic tool management in the ReAct loop — for example,
    /// switching from search tools to execution tools mid-task.
    pub fn remove_tool(&mut self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.tool_manager.unregister(name)
    }

    /// Replace an existing tool with a new one of the same name.
    ///
    /// If a tool with the same name exists, it is removed and the new tool is registered.
    /// Returns the old tool if it was replaced. A mutating replacement is
    /// ignored in a read-only Agent, leaving the old tool registered.
    pub fn replace_tool(&mut self, tool: Box<dyn Tool>) -> Option<Arc<dyn Tool>> {
        if self.config.readonly_tools && !tool.capabilities().is_read_only() {
            return None;
        }
        self.tools.tool_manager.replace(tool)
    }

    /// Register a tool that requires human approval before execution.
    ///
    /// This API is intentionally synchronous so it can be used during agent setup.
    /// When a `PermissionService` is present, the approval rule is first buffered in
    /// `pending_permission_rules` and transferred into the next invocation snapshot.
    /// This avoids calling `block_on()` inside a running Tokio runtime.
    ///
    /// Registers a permission rule requiring approval for the tool.
    pub fn add_need_appeal_tool(&mut self, tool: Box<dyn Tool>) {
        #[cfg(feature = "human-loop")]
        if self.config.enable_human_in_loop {
            let tool_name = tool.name().to_string();
            self.add_tool(tool);

            use echo_core::tools::permission::{PermissionRule, RuleMatcher, RuleSource};
            let rule = PermissionRule {
                matcher: RuleMatcher::Pattern {
                    pattern: tool_name.clone(),
                },
                behavior: echo_core::tools::permission::RuleBehavior::Ask {
                    suggestions: vec!["Allow".to_string(), "Deny".to_string()],
                },
                source: RuleSource::Session,
                description: Some(format!("Tool {} requires human approval", tool_name)),
            };

            // add_need_appeal_tool is a synchronous API and cannot call block_on()
            // inside a running Tokio runtime. Register the rule here first, then
            // safely flush it to PermissionService during a later async execution phase.
            if let Ok(mut pending) = self.approval.pending_permission_rules.lock() {
                pending.push(rule);
            } else {
                warn!(
                    agent = %self.config.agent_name,
                    tool = %tool_name,
                    "pending_permission_rules lock poisoned"
                );
            }

            return;
        }
        #[cfg(not(feature = "human-loop"))]
        let _ = &self.config.enable_human_in_loop;
        warn!(
            agent = %self.config.agent_name,
            tool = %tool.name(),
            "human_in_loop disabled, tool registered without approval requirement"
        );
        self.add_tool(tool);
    }

    // ── Context compression ──────────────────────────────────────────────────

    /// Set context compressor
    ///
    /// # Parameters
    /// * `compressor` - Compressor instance implementing the `ContextCompressor` trait
    ///
    /// # Description
    /// The context compressor automatically compresses conversation history when the token count exceeds the limit,
    /// removing less important messages to reduce token consumption.
    pub async fn set_compressor(&self, compressor: impl ContextCompressor + 'static) {
        self.memory.context.lock().await.set_compressor(compressor);
    }

    /// Get context statistics
    ///
    /// # Returns
    /// Returns tuple `(message count, estimated token count)`
    pub async fn context_stats(&self) -> (usize, usize) {
        let ctx = self.memory.context.lock().await;
        (ctx.messages().len(), ctx.token_estimate())
    }

    /// Force compress context using the specified compressor
    ///
    /// # Parameters
    /// * `compressor` - Compressor instance to use for compression
    ///
    /// # Returns
    /// Returns compression statistics, including token counts before and after
    ///
    /// # Description
    /// This method bypasses the automatic compression threshold and immediately compresses the context
    /// using the specified compressor. Typically used for manual compression control or testing compression effects.
    pub async fn force_compress_with(
        &self,
        compressor: &dyn ContextCompressor,
    ) -> Result<(ForceCompressStats, Option<CompressionCheckpoint>)> {
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(self);
        let mut prepared = snapshot.prepare_manual_context_compaction().await?;
        let result = prepared
            .context_mut()?
            .force_compress_with(compressor)
            .await?;
        prepared.commit(Some(compressor)).await?;
        Ok(result)
    }

    /// Force compress with PreCompact/PostCompact hooks fired around the operation.
    ///
    /// The `matcher` parameter determines the hook matcher context:
    /// - `"manual"` for user-initiated compression (e.g. `/compact` command)
    /// - `"auto"` for automatic threshold-triggered compression
    pub async fn force_compress_with_hooks(
        &self,
        compressor: &dyn ContextCompressor,
        matcher: &str,
    ) -> Result<(ForceCompressStats, Option<CompressionCheckpoint>)> {
        self.fire_lifecycle_hook(crate::skills::hooks::HookEvent::PreCompact, Some(matcher))
            .await;
        let (stats, checkpoint) = self.force_compress_with(compressor).await?;
        self.fire_post_compact_hook(matcher, &stats).await;
        Ok((stats, checkpoint))
    }

    /// Force-compress the context with focus instructions and PreCompact/PostCompact hooks.
    pub async fn force_compress_with_focus_and_hooks(
        &self,
        focus_instructions: &str,
        window: usize,
        matcher: &str,
    ) -> Result<(ForceCompressStats, Option<CompressionCheckpoint>)> {
        self.fire_lifecycle_hook(crate::skills::hooks::HookEvent::PreCompact, Some(matcher))
            .await;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(self);
        let mut prepared = snapshot.prepare_manual_context_compaction().await?;
        let (stats, checkpoint) = prepared
            .context_mut()?
            .force_compress_with_focus(focus_instructions, window)
            .await?;
        prepared.commit(None).await?;
        self.fire_post_compact_hook(matcher, &stats).await;
        Ok((stats, checkpoint))
    }

    async fn fire_post_compact_hook(&self, matcher: &str, stats: &ForceCompressStats) {
        let hook_stats = crate::skills::hooks::CompressHookStats {
            before_count: stats.before_count,
            after_count: stats.after_count,
            before_tokens: stats.before_tokens,
            after_tokens: stats.after_tokens,
        };
        let hook_ctx = crate::skills::hooks::HookContext::for_post_compact(
            &hook_stats,
            matcher,
            self.config.session_id.as_deref().unwrap_or(""),
            &self.config.agent_name,
        );
        let registry = self.tools.hook_registry.read().await.clone();
        let post_result = registry.run_lifecycle_hooks(&hook_ctx).await;
        if let Some(ctx) = &post_result.injected_context {
            super::run::context::push_runtime_context_note(
                &self.memory.context,
                "Hook:PostCompact",
                ctx,
            )
            .await;
        }
        for msg in &post_result.messages {
            super::run::context::push_runtime_context_note(
                &self.memory.context,
                "Hook:PostCompact",
                msg,
            )
            .await;
        }
    }

    /// Force-compress the context using the installed compressor (or fallback
    /// SlidingWindowCompressor with window=40 if no compressor is installed).
    ///
    /// Designed for manual compression triggers (desktop UI button, `/compact` CLI command).
    /// Fires PreCompact/PostCompact hooks with matcher `"manual"`.
    pub async fn force_compress_context(
        &self,
    ) -> Result<(ForceCompressStats, Option<CompressionCheckpoint>)> {
        self.force_compress_context_with_options(None, None).await
    }

    /// Surface-neutral manual compression: focus and provider cancellation
    /// follow the installed compressor, with one trace and hook lifecycle.
    pub async fn force_compress_context_with_options(
        &self,
        focus: Option<&str>,
        cancel: Option<crate::agent::CancellationToken>,
    ) -> Result<(ForceCompressStats, Option<CompressionCheckpoint>)> {
        let invocation = echo_core::agent::AgentInvocationContext {
            cancel,
            ..Default::default()
        };
        self.force_compress_context_with_invocation(focus, &invocation)
            .await
    }

    /// Compress the window already hydrated for an explicit persistence
    /// identity. Identity overrides serialize with streaming and recovery;
    /// a different or unhydrated window must be restored in a separate call.
    /// The default invocation preserves the existing standalone behavior.
    pub async fn force_compress_context_with_invocation(
        &self,
        focus: Option<&str>,
        invocation: &echo_core::agent::AgentInvocationContext,
    ) -> Result<(ForceCompressStats, Option<CompressionCheckpoint>)> {
        let explicit = invocation.runtime_state_id.is_some()
            || invocation.transcript_generation_id.is_some()
            || invocation
                .runtime
                .as_ref()
                .is_some_and(|runtime| runtime.conversation_id.is_some());
        let _execution = if explicit {
            Some(self.execution_mutex.clone().lock_owned().await)
        } else {
            None
        };
        let mut snapshot =
            crate::agent::snapshot::AgentRunSnapshot::from_agent_with_invocation(self, invocation);
        if explicit {
            self.validate_persistence_configuration()?;
            if snapshot.config.conversation_id != self.config.conversation_id {
                return Err(crate::error::ReactError::Other(
                    "manual compression cannot replace the original product conversation".into(),
                ));
            }
            snapshot.validate_manual_compaction_identity().await?;
        }
        let cancel = invocation
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.cancel.as_ref().map(|token| token.as_ref().clone()))
            .or_else(|| invocation.cancel.clone());
        // Snapshot and compressor must observe the same original cancellation.
        snapshot.cancel_token = cancel.clone();
        snapshot.external_cancel = cancel.clone().map(Arc::new);
        self.fire_lifecycle_hook(crate::skills::hooks::HookEvent::PreCompact, Some("manual"))
            .await;
        // 手动压缩独立拥有当前trace值；不追加到另一次调用的共享trace缓存。
        snapshot.trace_run_id = self
            .start_scoped_trace_run(
                "[manual context compression]",
                None,
                snapshot.config.conversation_id.as_deref(),
                None,
                None,
            )
            .await;
        let result = async {
            let mut prepared = snapshot.prepare_manual_context_compaction().await?;
            let (stats, checkpoint) = prepared
                .context_mut()?
                .force_compress_with_options(focus, 40, cancel)
                .await?;
            prepared.commit(None).await?;
            let (protected_message_count, protected_context_tokens) = {
                let context = self.memory.context.lock().await;
                (
                    context.protected_message_count(),
                    context.protected_token_estimate(),
                )
            };
            snapshot
                .record_event(crate::trace::RunEvent::ContextCompression {
                    source: "manual".to_string(),
                    before_messages: stats.before_count,
                    after_messages: stats.after_count,
                    before_tokens: stats.before_tokens,
                    after_tokens: stats.after_tokens,
                    protected_context_tokens,
                    protected_message_count,
                })
                .await;
            self.fire_post_compact_hook("manual", &stats).await;
            Ok((stats, checkpoint))
        }
        .await;
        // typed unknown不是物理结算；观察trace不能替原操作写终态。
        if !matches!(
            &result,
            Err(crate::error::ReactError::ExecutionNotSettled { .. })
        ) {
            snapshot
                .finalize_run(
                    if result.is_ok() {
                        crate::trace::RunStatus::Completed
                    } else {
                        crate::trace::RunStatus::Failed
                    },
                    None,
                    result.as_ref().err().map(ToString::to_string).as_deref(),
                )
                .await;
        }
        result
    }

    /// List all registered tool names
    ///
    /// # Returns
    /// List of registered tool names
    pub fn list_tools(&self) -> Vec<String> {
        self.tools.tool_manager.list_tools()
    }

    // ── Subagent ─────────────────────────────────────────────────────────────

    /// Register a subagent with the subagent registry.
    ///
    /// The agent is automatically wrapped in a default Sync-mode `SubagentDefinition`.
    /// For more control, use `register_subagent_with_definition()`.
    #[cfg(feature = "subagent")]
    pub fn register_agent(&mut self, agent: Box<dyn Agent>) {
        let name = agent.name().to_string();
        let def = SubagentDefinition::simple_sync(&name);
        self.register_subagent_with_definition(def, agent);
    }

    /// Register a subagent with an explicit definition.
    ///
    /// The definition is exposed to the orchestrator through `agent_tool`, so
    /// descriptions should be concise and task-oriented.
    #[cfg(feature = "subagent")]
    pub fn register_subagent_with_definition(
        &mut self,
        def: SubagentDefinition,
        agent: Box<dyn Agent>,
    ) {
        // Note: subagent registration is decoupled from `enable_subagent` flag.
        // `enable_subagent` historically controlled two things: (1) subagent
        // registration here, and (2) `AgentDispatchTool` LLM tool registration
        // in `ReactAgent::new`. They are now split: subagent registration is
        // unconditional (framework dispatch via `delegate_to_agent*` depends on
        // it), and LLM tool registration is gated by `register_agent_dispatch_tool`.
        let name = def.name.clone();
        if self
            .tools
            .subagent_registry
            .register_sync(def.clone(), agent)
        {
            info!(agent = %self.config.agent_name, subagent = %name, "Subagent registered");
        }
    }

    /// Register a subagent **definition only** — no instance and no factory.
    ///
    /// This is a low-level late-binding entry point. The pending definition is
    /// visible through the registry's `get` and `contains`, but is excluded
    /// from `list_available`, `agent_names`, and the model-facing dispatch
    /// catalog until an instance or factory is supplied. The application layer
    /// (which owns the prompt-compiler / tool-filter / sandbox wiring needed
    /// to build a real `ReactAgent` instance) later supplies the instance via
    /// [`register_subagent_with_definition`](Self::register_subagent_with_definition)
    /// or [`register_subagent_factory`](Self::register_subagent_factory)
    /// under the same name, overwriting the definition.
    ///
    /// Explicit programmatic dispatch before hydration fails (no agent to run).
    #[cfg(feature = "subagent")]
    pub fn register_subagent_definition(&mut self, def: SubagentDefinition) {
        let name = def.name.clone();
        let inserted = self
            .tools
            .subagent_registry
            .register_definition_sync(def.clone());
        if inserted {
            info!(
                agent = %self.config.agent_name,
                subagent = %name,
                "Subagent definition registered (late-binding, no instance)"
            );
        }
    }

    /// Register a factory used to create an independent agent for each isolated dispatch.
    #[cfg(feature = "subagent")]
    pub fn register_subagent_factory(
        &mut self,
        def: SubagentDefinition,
        factory: Arc<dyn AgentFactory>,
    ) {
        let name = def.name.clone();
        if self
            .tools
            .subagent_registry
            .register_factory_sync(def.clone(), factory)
        {
            info!(agent = %self.config.agent_name, subagent = %name, "Subagent factory registered");
        }
    }

    /// Unregister a Subagent and remove it from the model-facing dispatch
    /// catalog. Returns whether a definition existed before removal.
    #[cfg(feature = "subagent")]
    pub async fn unregister_subagent(&mut self, name: &str) -> bool {
        let existed = self.tools.subagent_registry.contains(name).await;
        self.tools.subagent_registry.remove(name).await;
        existed
    }

    /// Refresh the cached tool schema for legacy callers. The dispatch catalog
    /// itself is read from the shared registry and ignores the supplied copy.
    #[cfg(feature = "subagent")]
    pub fn sync_subagent_dispatch_catalog(&self, _definitions: &[SubagentDefinition]) {
        self.tools.tool_manager.invalidate_definition_cache();
    }

    /// Batch register subagents
    ///
    /// # Parameters
    /// * `agents` - List of subagent instances
    ///
    /// # Description
    /// Each subagent is automatically wrapped in a default Sync-mode `SubagentDefinition`.
    /// For more fine-grained control, use the `register_subagent_with_definition()` method.
    #[cfg(feature = "subagent")]
    pub fn register_agents(&mut self, agents: Vec<Box<dyn Agent>>) {
        for agent in agents {
            self.register_agent(agent)
        }
    }

    // ── Basic config ─────────────────────────────────────────────────────────

    /// Switch the configured LLM model for subsequent invocations.
    ///
    /// # Parameters
    /// * `model_name` - New LLM model name
    ///
    /// # Description
    /// A configured client is rebuilt before publishing its model and facts.
    /// Opaque custom clients require an explicit replacement configuration;
    /// failed changes leave the installed generation unchanged.
    pub fn set_model(&mut self, model_name: &str) -> Result<()> {
        if model_name.trim().is_empty() {
            return Err(crate::error::ConfigError::MissingConfig(
                model_name.to_string(),
                "model name must not be empty".to_string(),
            )
            .into());
        }
        let consistent_client = match self.llm_client.as_ref() {
            Some(client) => {
                client.model_name() == model_name
                    && self
                        .llm_config
                        .as_ref()
                        .is_none_or(|config| config.model == model_name)
            }
            None => self.llm_config.is_none(),
        };
        if self.config.model_name == model_name && consistent_client {
            return Ok(());
        }
        if let Some(mut config) = self.llm_config.clone() {
            config.model = model_name.to_string();
            config.thinking_protocol = config
                .resolve_model_profile_at(std::time::SystemTime::now())
                .profile
                .thinking_protocol;
            let client: Arc<dyn LlmClient> = Arc::from(config.build_client()?);
            let profile = self.prepare_llm_profile(client.as_ref());
            self.install_llm_config(model_name.to_string(), profile, client, Some(config));
            return Ok(());
        }
        if self.llm_client.is_some() {
            return Err(crate::error::ConfigError::MissingConfig(
                model_name.to_string(),
                "runtime model switching requires the original LlmConfig; explicitly install a replacement client or configuration".to_string(),
            ).into());
        }
        // A configuration-only Agent has no executing client to replace.
        // Facts for the previous identity cannot describe the new model.
        self.config.model_name = model_name.to_string();
        self.config.model_profile = None;
        Ok(())
    }

    /// Set the temperature for LLM generation.
    ///
    /// # Parameters
    /// * `temperature` - Temperature value (typically 0.0 - 2.0)
    pub fn set_temperature(&mut self, temperature: Option<f32>) {
        self.config.temperature = temperature;
    }

    /// Set the maximum number of tokens for LLM generation.
    ///
    /// # Parameters
    /// * `max_tokens` - Maximum tokens to generate
    pub fn set_max_tokens(&mut self, max_tokens: Option<u32>) {
        self.config.max_tokens = max_tokens;
    }

    /// Prepare a token-limit change without mutating the agent.
    ///
    /// This waits for exclusive access to the live context and retains that
    /// access in the returned receipt. Dropping the receipt rolls the operation
    /// back; target-bound publication commit is infallible.
    async fn prepare_token_limit_values(
        &self,
        token_limit: usize,
    ) -> crate::error::Result<PreparedTokenLimitValues> {
        let budget = if self.config.token_budget_config.enabled {
            Some(self.config.token_budget_config.build(token_limit)?)
        } else {
            None
        };
        let context = Arc::clone(&self.memory.context).lock_owned().await;
        Ok(PreparedTokenLimitValues {
            token_limit,
            budget,
            context,
        })
    }

    fn commit_prepared_token_limit(&mut self, prepared: PreparedTokenLimitValues) {
        let PreparedTokenLimitValues {
            token_limit,
            budget,
            mut context,
        } = prepared;
        context.set_token_limit(token_limit, budget);
        self.config.token_limit = token_limit;
        self.config.token_limit_explicit = true;
    }

    /// Set the token limit (context window budget) at runtime.
    ///
    /// This compatibility method remains non-blocking. Consumers that need a
    /// transactional multi-agent update should use the prepare/commit API.
    /// A successful change remains explicit on subsequent runs, overriding
    /// model-profile context-window defaults just like the config builder.
    pub fn set_token_limit(&mut self, token_limit: usize) -> crate::error::Result<()> {
        let mut context = self.memory.context.try_lock().map_err(|_| {
            crate::error::AgentError::ContextLimitExceeded(
                "cannot change the context window while an agent turn is active".to_string(),
            )
        })?;
        let budget = if self.config.token_budget_config.enabled {
            Some(self.config.token_budget_config.build(token_limit)?)
        } else {
            None
        };
        context.set_token_limit(token_limit, budget);
        self.config.token_limit = token_limit;
        self.config.token_limit_explicit = true;
        Ok(())
    }

    /// Set agent-level default tools hidden from the LLM on subsequent runs.
    ///
    /// Tools whose names appear in `names` are filtered out of the tool list
    /// sent to the model, so the model cannot call them. The tools remain
    /// registered (unlike `remove_tool`, which mutates the shared registry).
    /// Pass `None` or an empty set to clear.
    ///
    /// The value is captured when an `AgentRunSnapshot` is created. Existing
    /// runs are unaffected. Per-invocation exclusions should be supplied via
    /// `AgentInvocationContext::disabled_tools`.
    pub fn set_disabled_tools(&self, names: Option<std::collections::HashSet<String>>) {
        self.tools.set_disabled_tools(names);
    }

    /// Snapshot the agent-wide tools currently hidden from future model calls.
    pub fn disabled_tool_names(&self) -> std::collections::HashSet<String> {
        self.tools.disabled_tool_names()
    }

    /// Return the shareable tool-visibility authority used by future runs.
    pub fn tool_visibility_policy(&self) -> echo_core::agent::ToolVisibilityPolicy {
        self.tools.tool_visibility.clone()
    }

    /// Bind this Agent to an existing tool-visibility authority.
    pub fn use_tool_visibility_policy(&mut self, policy: echo_core::agent::ToolVisibilityPolicy) {
        self.tools.tool_visibility = policy;
    }

    /// Add Agent callback
    ///
    /// # Parameters
    /// * `callback` - Callback instance implementing the `AgentCallback` trait
    ///
    /// # Description
    /// Callbacks are invoked when different events are triggered during Agent execution, for monitoring, logging, etc.
    /// Unlike the config builder's `with_callback`, this method can add callbacks dynamically at runtime.
    pub fn add_callback(&mut self, callback: Arc<dyn crate::agent::AgentCallback>) {
        self.config.callbacks.push(callback);
    }

    /// Remove all callbacks whose type name matches the given string.
    ///
    /// Useful for cleaning up temporary callbacks (e.g., progress bridges)
    /// after a task completes.
    pub fn remove_callbacks_by_type_name(&mut self, type_name: &str) {
        self.config.callbacks.retain(|cb| {
            let name = std::any::type_name_of_val(cb.as_ref()).to_string();
            let kind_matches = cb
                .callback_kind()
                .map(|kind| kind.contains(type_name))
                .unwrap_or_else(|| name.contains(type_name));
            !kind_matches
        });
    }

    /// Remove callbacks of a given type whose stable callback ID matches.
    ///
    /// Useful for task-scoped temporary callbacks such as `ProgressBridge`,
    /// where removing by type alone can delete another active task's callback.
    pub fn remove_callbacks_by_type_name_and_id(&mut self, type_name: &str, callback_id: &str) {
        self.config.callbacks.retain(|cb| {
            let name = std::any::type_name_of_val(cb.as_ref()).to_string();
            let kind_matches = cb
                .callback_kind()
                .map(|kind| kind.contains(type_name))
                .unwrap_or_else(|| name.contains(type_name));
            !(kind_matches && cb.callback_id() == Some(callback_id))
        });
    }

    /// Access the execution serializer.
    ///
    /// Use this when you need to hold the execution lock across multiple
    /// agent operations (e.g., registering a temporary callback then
    /// executing, where both steps must be atomic with respect to other
    /// concurrent executions).
    ///
    /// For normal `execute()` / `chat()` / `chat_stream()` calls, the
    /// lock is acquired automatically inside `run_react_loop` / `run_loop`.
    pub fn execution_mutex(&self) -> &Arc<tokio::sync::Mutex<()>> {
        &self.execution_mutex
    }

    // ── Skills (code-based) ──────────────────────────────────────────────────

    /// Install a code-based skill (eager: tools + prompt injected immediately).
    pub fn add_skill(&mut self, skill: Box<dyn Skill>) {
        let name = skill.name().to_string();

        if self.tools.skill_registry.is_installed(&name) {
            warn!(
                agent = %self.config.agent_name,
                skill = %name,
                "Skill already installed, skipping"
            );
            return;
        }

        let sandbox = self
            .tools
            .sandbox_manager
            .as_ref()
            .map(|manager| manager.clone() as Arc<dyn crate::sandbox::SandboxExecutor>);
        let tools = skill.tools_with_sandbox(sandbox);
        let tool_names: Vec<String> = tools.iter().map(|t| t.name().to_string()).collect();

        for tool in tools {
            self.tools.tool_manager.register(tool);
        }

        let has_injection = skill.system_prompt_injection().is_some();
        if let Some(injection) = skill.system_prompt_injection() {
            self.config.system_prompt.push_str(&injection);
            let rendered = self.current_rendered_system_prompt();
            self.memory
                .context
                .try_lock()
                .map(|mut ctx| ctx.update_system(rendered))
                .unwrap_or_else(|e| {
                    tracing::warn!("Failed to acquire context lock for skill injection: {}", e);
                });
        }

        self.tools.skill_registry.record_code_skill(SkillInfo {
            name: name.clone(),
            description: skill.description().to_string(),
            tool_names,
            has_prompt_injection: has_injection,
        });

        info!(
            agent = %self.config.agent_name,
            skill = %name,
            description = %skill.description(),
            "Skill installed"
        );
    }

    /// Install multiple code-based skills.
    pub fn add_skills(&mut self, skills: Vec<Box<dyn Skill>>) {
        for skill in skills {
            self.add_skill(skill);
        }
    }

    // ── Skills (file-based, progressive disclosure) ──────────────────────────

    /// Discover file-based skills from the given scopes.
    ///
    /// Implements the agentskills.io progressive disclosure model:
    /// 1. Parse `SKILL.md` frontmatter (name + description) from each scope
    /// 2. Build a compact **catalog** and inject it into the system prompt
    /// 3. Register `activate_skill` and `read_skill_resource` tools
    ///
    /// The LLM can then decide which skills to activate on demand.
    pub async fn discover_skills(&mut self, scopes: &[DiscoveryScope]) -> Result<Vec<String>> {
        self.discover_skills_inner(scopes, None, None, None).await
    }

    /// Discover project/explicit directories in a bound target namespace.
    /// User scope retains local I/O; its commands never inherit this executor.
    /// Ordinary `load_skills_from_dir` remains a local directory API.
    pub async fn discover_skills_with_source(
        &mut self,
        scopes: &[DiscoveryScope],
        file_system: Arc<dyn echo_core::tools::filesystem::FileSystem>,
        executor: Option<Arc<dyn crate::sandbox::SandboxExecutor>>,
    ) -> Result<Vec<String>> {
        self.discover_skills_inner(
            scopes,
            None,
            Some(SkillFileSource::new(file_system, executor)),
            None,
        )
        .await
    }

    /// Discover bound project/Custom Skills while retaining the caller's
    /// existing local executor for User scopes. Each descriptor captures its
    /// admitted source in the original registry; this creates no new executor.
    pub async fn discover_skills_with_sources(
        &mut self,
        scopes: &[DiscoveryScope],
        file_system: Arc<dyn echo_core::tools::filesystem::FileSystem>,
        executor: Option<Arc<dyn crate::sandbox::SandboxExecutor>>,
        local_executor: Option<Arc<dyn crate::sandbox::SandboxExecutor>>,
    ) -> Result<Vec<String>> {
        self.discover_skills_inner(
            scopes,
            None,
            Some(SkillFileSource::new(file_system, executor)),
            Some(SkillFileSource::local(local_executor)),
        )
        .await
    }

    /// Set the definition-time origin used by ordinary Skill registration.
    /// Project discovery can still supply its own explicit target source.
    /// This reuses the caller's resources; later host executor replacement
    /// cannot move already-registered Skills to another environment.
    pub fn set_default_skill_source(&mut self, source: SkillFileSource) {
        self.tools.default_skill_source = Some(source);
    }

    /// Clone the effective definition source, without consulting a GUI current
    /// project or creating an executor.
    pub fn default_skill_source(&self) -> SkillFileSource {
        self.local_skill_source()
    }

    fn local_skill_source(&self) -> SkillFileSource {
        if let Some(source) = &self.tools.default_skill_source {
            return source.clone();
        }
        #[cfg(feature = "files")]
        if self
            .config
            .file_system
            .as_ref()
            .is_some_and(|files| !files.paths_are_native())
        {
            // A host's target executor must not receive a user/global file.
            return SkillFileSource::local(None);
        }
        SkillFileSource::local(self.tools.sandbox_manager.clone())
    }

    async fn discover_skills_inner(
        &mut self,
        scopes: &[DiscoveryScope],
        plugin: Option<(&str, &crate::plugin::PluginVariables)>,
        explicit_source: Option<SkillFileSource>,
        explicit_local_source: Option<SkillFileSource>,
    ) -> Result<Vec<String>> {
        let mut loader = match &self.skill_load_policy {
            Some(policy) => SkillLoader::new().with_policy(policy.clone()),
            None => SkillLoader::new(),
        };
        let local_source = explicit_local_source.unwrap_or_else(|| self.local_skill_source());
        loader = loader.with_local_sandbox(local_source.sandbox());
        #[cfg(feature = "files")]
        if let Some(file_system) = &self.config.file_system {
            loader = loader.with_project_source(SkillFileSource::new(
                file_system.clone(),
                self.tools.sandbox_manager.clone(),
            ));
        }
        if let Some(source) = explicit_source {
            loader = loader
                .with_project_source(source.clone())
                .with_custom_source(source);
        }
        if let Some((_, variables)) = plugin {
            loader = loader.with_plugin_variables(variables.clone());
        }
        let descriptors = match plugin {
            Some(_) => {
                let directory = scopes.iter().find_map(|scope| match scope {
                    DiscoveryScope::Custom(path) => Some(path.clone()),
                    DiscoveryScope::Project(_) | DiscoveryScope::User => None,
                });
                match directory {
                    Some(directory) => loader.discover_agent_plugin_skills(directory).await?,
                    None => Vec::new(),
                }
            }
            None => loader.discover(scopes).await?,
        };

        let registrations = descriptors
            .into_iter()
            .map(|descriptor| {
                let source = loader
                    .get_file_source(&descriptor.name)
                    .cloned()
                    .unwrap_or_default();
                SkillRegistration::Filesystem(descriptor, source)
            })
            .collect();
        self.register_skill_descriptors(registrations, plugin, true)
            .await
    }

    async fn register_skill_descriptors(
        &mut self,
        registrations: Vec<SkillRegistration>,
        plugin: Option<(&str, &crate::plugin::PluginVariables)>,
        apply_load_policy: bool,
    ) -> Result<Vec<String>> {
        if registrations.is_empty() {
            info!(
                agent = %self.config.agent_name,
                "No skills found during discovery"
            );
            return Ok(Vec::new());
        }

        let mut names = Vec::new();

        // Build a concurrent definition view for progressive disclosure tools.
        // Descriptors/documents remain local to this adapter, while activation
        // and activation-derived sandbox policy use the primary registry's
        // shared runtime authority.
        let shared = if let Some(existing) = &self.tools.progressive_skill_registry {
            existing.clone()
        } else {
            let reg = Arc::new(RwLock::new(self.tools.skill_registry.activation_view()));
            if let Some(ref manager) = self.tools.sandbox_manager {
                if let Ok(mut guard) = reg.try_write() {
                    guard.set_sandbox_manager(manager.clone());
                }
                self.tools
                    .skill_registry
                    .set_sandbox_manager(manager.clone());
            }
            self.tools.progressive_skill_registry = Some(reg.clone());
            reg
        };

        {
            let mut reg = shared.write().await;
            if let Some(ref manager) = self.tools.sandbox_manager {
                reg.set_sandbox_manager(manager.clone());
                self.tools
                    .skill_registry
                    .set_sandbox_manager(manager.clone());
            }
            for mut registration in registrations {
                if apply_load_policy
                    && let Some(policy) = &self.skill_load_policy
                    && !policy.allows(registration.descriptor()).await
                {
                    info!(
                        agent = %self.config.agent_name,
                        skill = %registration.descriptor().name,
                        "Skill excluded by load policy"
                    );
                    continue;
                }
                if self
                    .tools
                    .skill_registry
                    .is_installed(&registration.descriptor().name)
                {
                    warn!(
                        agent = %self.config.agent_name,
                        skill = %registration.descriptor().name,
                        "Skill already installed, skipping duplicate"
                    );
                    continue;
                }

                if let Some((source, _)) = plugin {
                    registration.set_registration_source(source);
                }

                // Register hooks from a programmatic descriptor if present.
                if let Some(hooks_def) = &registration.descriptor().hooks {
                    let skill_dir = registration
                        .descriptor()
                        .location
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    let mut hook_reg = self.tools.hook_registry.write().await;
                    hook_reg.register(
                        &registration.descriptor().name,
                        &skill_dir,
                        hooks_def.clone(),
                    );
                    let file_source = match &registration {
                        SkillRegistration::Filesystem(_, source) => source,
                        SkillRegistration::Prepared(_, source) => source,
                    };
                    hook_reg.bind_source_executor(
                        &crate::skills::hooks::HookSource::Skill(
                            registration.descriptor().name.clone(),
                        ),
                        &skill_dir,
                        file_source.sandbox(),
                        !file_source.is_local(),
                    );
                }

                let name = registration.descriptor().name.clone();
                names.push(name.clone());
                match registration {
                    SkillRegistration::Prepared(document, source) => {
                        self.tools
                            .skill_registry
                            .register_prepared_with_source(document.clone(), source.clone());
                        reg.register_prepared_with_source(document, source);
                    }
                    SkillRegistration::Filesystem(descriptor, source) => {
                        self.tools
                            .skill_registry
                            .register_descriptor_with_source(descriptor.clone(), source.clone());
                        reg.register_descriptor_with_source(descriptor, source);
                    }
                }
                if let Some((source, variables)) = plugin {
                    self.tools.skill_registry.tag_source_with_variables(
                        std::slice::from_ref(&name),
                        source,
                        Some(variables),
                    );
                    reg.tag_source_with_variables(
                        std::slice::from_ref(&name),
                        source,
                        Some(variables),
                    );
                }
            }
        }

        if names.is_empty() {
            return Ok(names);
        }

        // Keep the catalog independently replaceable. Mutating the root system
        // prompt on every discovery pass duplicates content and invalidates the
        // provider's longest cacheable prefix.
        if let Some(catalog) = self.tools.skill_registry.catalog_prompt() {
            self.memory.context.lock().await.replace_projection(
                SKILL_CATALOG_PROJECTION,
                Some(crate::llm::types::Message::system(catalog)),
            );
        }

        // Fire InstructionsLoaded hook
        {
            let hook_ctx = crate::skills::hooks::HookContext::for_instructions_loaded(
                "startup",
                &names,
                self.config.session_id.as_deref().unwrap_or(""),
                &self.config.agent_name,
            );
            let registry = self.tools.hook_registry.read().await.clone();
            let result = registry.run_lifecycle_hooks(&hook_ctx).await;
            if result.block {
                warn!(agent = %self.config.agent_name, reason = ?result.block_reason, "InstructionsLoaded hook blocked");
            }
            if let Some(ctx) = &result.injected_context {
                super::run::context::push_runtime_context_note(
                    &self.memory.context,
                    "Hook:InstructionsLoaded",
                    ctx,
                )
                .await;
            }
            for msg in &result.messages {
                super::run::context::push_runtime_context_note(
                    &self.memory.context,
                    "Hook:InstructionsLoaded",
                    msg,
                )
                .await;
            }
        }

        // Register progressive disclosure tools with shared registry.
        // We refresh these tool instances on every discovery pass so their internal
        // registry and available skill name list stay in sync with newly discovered
        // skills across repeated `discover_skills()` calls.
        let available_names = self.tools.skill_registry.available_names();

        self.replace_tool(Box::new(ActivateSkillTool::new(
            shared.clone(),
            available_names,
        )));
        self.replace_tool(Box::new(ReadSkillResourceTool::new(shared.clone())));

        let mut script_tool = RunSkillScriptTool::new(shared);
        if let Some(ref manager) = self.tools.sandbox_manager {
            script_tool = script_tool.with_sandbox_manager(manager.clone());
        }
        self.replace_tool(Box::new(script_tool));

        info!(
            agent = %self.config.agent_name,
            count = names.len(),
            skills = ?names,
            "Skills discovered and catalog injected"
        );

        Ok(names)
    }

    async fn replace_skill_registration(&mut self, registration: SkillRegistration) -> Result<()> {
        let name = registration.descriptor().name.clone();
        if self.tools.skill_registry.has_code_skill(&name) {
            return Err(crate::error::ReactError::Other(format!(
                "skill '{name}' conflicts with an installed code skill"
            )));
        }
        if let Some(policy) = &self.skill_load_policy
            && !policy.allows(registration.descriptor()).await
        {
            return Err(crate::error::ReactError::Other(format!(
                "skill '{name}' was rejected by the active load policy"
            )));
        }
        self.unregister_skill_names(std::slice::from_ref(&name))
            .await;
        let registered = self
            .register_skill_descriptors(vec![registration], None, false)
            .await?;
        if registered.iter().any(|registered| registered == &name) {
            Ok(())
        } else {
            Err(crate::error::ReactError::Other(format!(
                "skill '{name}' was rejected by the active load policy or conflicts with a code skill"
            )))
        }
    }

    /// Register or replace one file-backed descriptor across the catalog and
    /// progressive tool definition views.
    pub async fn register_skill_descriptor(&mut self, descriptor: SkillDescriptor) -> Result<()> {
        self.register_skill_descriptor_with_source(descriptor, self.local_skill_source())
            .await
    }

    /// Admit an existing descriptor with the caller's original file/execution
    /// source, preserving the same catalog, policy and activation authority.
    pub async fn register_skill_descriptor_with_source(
        &mut self,
        descriptor: SkillDescriptor,
        source: SkillFileSource,
    ) -> Result<()> {
        self.replace_skill_registration(SkillRegistration::Filesystem(descriptor, source))
            .await
    }

    /// Register or replace one immutable prepared Skill document across every
    /// runtime definition view.
    pub async fn register_prepared_skill(
        &mut self,
        document: crate::skills::external::SkillDocument,
    ) -> Result<()> {
        self.register_prepared_skill_with_source(document, self.local_skill_source())
            .await
    }

    /// Admit a prepared document without discarding its resource/script origin.
    pub async fn register_prepared_skill_with_source(
        &mut self,
        document: crate::skills::external::SkillDocument,
        source: SkillFileSource,
    ) -> Result<()> {
        self.replace_skill_registration(SkillRegistration::Prepared(document, source))
            .await
    }

    /// Record code-skill metadata through the Agent authority.
    pub fn record_code_skill_info(&mut self, info: SkillInfo) {
        self.tools.skill_registry.record_code_skill(info);
    }

    /// Register plugin Skills captured by an immutable prepared generation.
    ///
    /// This path performs no discovery or document reads. A target-specific
    /// load policy is still evaluated before the frozen descriptor is applied.
    pub async fn register_prepared_plugin_skills(
        &mut self,
        source: &str,
        variables: &crate::plugin::PluginVariables,
        skills: &[crate::plugin::PreparedPluginSkill],
    ) -> Result<Vec<String>> {
        let registrations = skills
            .iter()
            .map(|skill| {
                SkillRegistration::Prepared(skill.document().clone(), self.local_skill_source())
            })
            .collect();
        self.register_skill_descriptors(registrations, Some((source, variables)), true)
            .await
    }

    /// Remove already-discovered skills that are no longer allowed by the
    /// current product policy, then refresh catalog and progressive tools.
    pub async fn reconcile_skill_load_policy(&mut self) -> Vec<String> {
        let Some(policy) = &self.skill_load_policy else {
            return Vec::new();
        };
        let descriptors = self.tools.skill_registry.list_descriptors();
        let mut removed = Vec::new();
        for descriptor in descriptors {
            if !policy.allows(descriptor).await {
                removed.push(descriptor.name.clone());
            }
        }
        if removed.is_empty() {
            return removed;
        }

        self.unregister_skill_names(&removed).await;

        info!(
            agent = %self.config.agent_name,
            skills = ?removed,
            "Skills removed by load policy reconciliation"
        );
        removed
    }

    /// Remove named file-based Skills from every runtime projection.
    ///
    /// This is the replacement primitive used by reload and policy
    /// reconciliation. It clears descriptor, Hook, progressive-resource, and
    /// prompt projections together so a subsequent discovery can replace a
    /// changed `SKILL.md` without leaving stale metadata behind.
    pub async fn unregister_skill_names(&mut self, names: &[String]) -> Vec<String> {
        let mut removed = Vec::new();
        for name in names {
            if !self.tools.skill_registry.remove_descriptor(name) {
                continue;
            }
            self.tools
                .hook_registry
                .write()
                .await
                .unregister(&crate::skills::hooks::HookSource::Skill(name.clone()));
            self.memory
                .context
                .lock()
                .await
                .replace_projection(format!("echo-agent:skill:{name}"), None);
            removed.push(name.clone());
        }

        if let Some(shared) = &self.tools.progressive_skill_registry {
            let mut registry = shared.write().await;
            for name in &removed {
                registry.remove_descriptor(name);
            }
        }

        let catalog = self
            .tools
            .skill_registry
            .catalog_prompt()
            .map(crate::llm::types::Message::system);
        self.memory
            .context
            .lock()
            .await
            .replace_projection(SKILL_CATALOG_PROJECTION, catalog);

        if let Some(shared) = self.tools.progressive_skill_registry.clone() {
            let available_names = self.tools.skill_registry.available_names();
            self.replace_tool(Box::new(ActivateSkillTool::new(
                shared.clone(),
                available_names,
            )));
            self.replace_tool(Box::new(ReadSkillResourceTool::new(shared.clone())));
            let mut script_tool = RunSkillScriptTool::new(shared);
            if let Some(manager) = &self.tools.sandbox_manager {
                script_tool = script_tool.with_sandbox_manager(manager.clone());
            }
            self.replace_tool(Box::new(script_tool));
        }
        removed
    }

    /// Replace every Skill currently sourced from `skills_dir`.
    ///
    /// Discovery normally preserves an existing same-name descriptor. This
    /// explicit reload API removes the directory's old registrations first,
    /// allowing changed descriptions, triggers, resources, and Hooks to take
    /// effect atomically on the next registration pass.
    pub async fn reload_skills_from_dir(
        &mut self,
        skills_dir: impl Into<std::path::PathBuf>,
    ) -> Result<Vec<String>> {
        let skills_dir = skills_dir.into();
        // Discovery canonicalizes every SKILL.md location (resolving symlinked
        // path components), so the reload filter must compare canonical forms
        // or a non-canonical argument silently matches nothing and the reload
        // degrades to a no-op against the already-installed descriptors.
        let skills_dir = tokio::fs::canonicalize(&skills_dir)
            .await
            .unwrap_or(skills_dir);
        let names = self
            .skill_descriptors()
            .into_iter()
            .filter(|descriptor| {
                self.tools
                    .skill_registry
                    .file_source(&descriptor.name)
                    .is_local()
                    && descriptor.location.starts_with(&skills_dir)
            })
            .map(|descriptor| descriptor.name)
            .collect::<Vec<_>>();
        self.unregister_skill_names(&names).await;
        self.load_skills_from_dir(skills_dir).await
    }

    /// Discover skills from one explicit directory.
    pub async fn load_skills_from_dir(
        &mut self,
        skills_dir: impl Into<std::path::PathBuf>,
    ) -> Result<Vec<String>> {
        self.discover_skills(&[DiscoveryScope::Custom(skills_dir.into())])
            .await
    }

    /// Discover plugin-owned skills with variable substitution applied before
    /// standard frontmatter and body parsing. Plugin Hooks are registered by
    /// the plugin Hook component, not by the Skill file.
    pub async fn load_plugin_skills_from_dir(
        &mut self,
        skills_dir: impl Into<std::path::PathBuf>,
        source: &str,
        variables: &crate::plugin::PluginVariables,
    ) -> Result<Vec<String>> {
        self.discover_skills_inner(
            &[DiscoveryScope::Custom(skills_dir.into())],
            Some((source, variables)),
            None,
            None,
        )
        .await
    }

    /// Mark newly discovered skills with one component source in both live
    /// registries. The progressive registry powers activation/resource tools;
    /// tagging only the catalog registry would leave disabled plugin skills
    /// executable through those tools.
    pub async fn tag_skills_source(&mut self, names: &[String], source: &str) {
        self.tools.skill_registry.tag_source(names, source);
        if let Some(shared) = &self.tools.progressive_skill_registry {
            shared.write().await.tag_source(names, source);
        }
    }

    /// Tag Skill definitions with source and plugin variables in every live
    /// registry view.
    pub async fn tag_skills_source_with_variables(
        &mut self,
        names: &[String],
        source: &str,
        variables: Option<&crate::plugin::PluginVariables>,
    ) {
        self.tools
            .skill_registry
            .tag_source_with_variables(names, source, variables);
        if let Some(shared) = &self.tools.progressive_skill_registry {
            shared
                .write()
                .await
                .tag_source_with_variables(names, source, variables);
        }
    }

    /// Remove every skill owned by `source` and refresh all projections/tools.
    pub async fn unregister_skills_by_source(&mut self, source: &str) -> Vec<String> {
        let removed = self.tools.skill_registry.unregister_names_by_source(source);
        if removed.is_empty() {
            return removed;
        }

        if let Some(shared) = &self.tools.progressive_skill_registry {
            shared.write().await.unregister_by_source(source);
        }
        {
            let mut hooks = self.tools.hook_registry.write().await;
            for name in &removed {
                hooks.unregister(&crate::skills::hooks::HookSource::Skill(name.clone()));
            }
        }
        {
            let mut context = self.memory.context.lock().await;
            for name in &removed {
                context.replace_projection(format!("echo-agent:skill:{name}"), None);
            }
            let catalog = self
                .tools
                .skill_registry
                .catalog_prompt()
                .map(crate::llm::types::Message::system);
            context.replace_projection(SKILL_CATALOG_PROJECTION, catalog);
        }

        if let Some(shared) = self.tools.progressive_skill_registry.clone() {
            let available_names = self.tools.skill_registry.available_names();
            self.replace_tool(Box::new(ActivateSkillTool::new(
                shared.clone(),
                available_names,
            )));
            self.replace_tool(Box::new(ReadSkillResourceTool::new(shared.clone())));
            let mut script_tool = RunSkillScriptTool::new(shared);
            if let Some(manager) = &self.tools.sandbox_manager {
                script_tool = script_tool.with_sandbox_manager(manager.clone());
            }
            self.replace_tool(Box::new(script_tool));
        }

        removed
    }

    /// Activate one installed skill and inject its instructions into context.
    ///
    /// All activation paths should use this method so registry state and model
    /// context cannot diverge.
    pub async fn activate_skill(&self, skill_name: &str) -> Result<()> {
        if !self.tools.skill_registry.is_installed(skill_name) {
            // 报错而非静默返回:用户命令路径(TUI /skill、GUI 激活按钮)需要
            // 区分"激活成功"与"skill 根本不在注册表里(未发现或被禁用)"。
            // 容忍失败的调用方(如 workspace 路由)自行忽略该错误即可。
            return Err(crate::error::ReactError::Other(format!(
                "skill '{skill_name}' is not installed (not discovered, disabled, or removed)"
            )));
        }

        let projection_marker = format!("echo-agent:skill:{skill_name}");
        if self.tools.skill_registry.is_activated(skill_name)
            && self
                .memory
                .context
                .lock()
                .await
                .has_projection(projection_marker.as_str())
        {
            return Ok(());
        }

        let content = self.tools.skill_registry.activate(skill_name).await?;
        let block = content.to_prompt_block();
        project_skill_activation(&self.memory.context, skill_name, &block).await;

        tracing::info!(
            agent = %self.config.agent_name,
            skill = %skill_name,
            "Skill activated and injected as a replaceable context projection"
        );
        Ok(())
    }

    /// Replace or remove a named system-context projection.
    ///
    /// Product runtimes use this for user-selectable instruction artifacts
    /// such as output styles. The marker is the stable ownership boundary, so
    /// replacing or unloading one projection never mutates the base prompt or
    /// unrelated runtime context.
    pub async fn replace_system_context_projection(
        &self,
        marker: impl Into<String>,
        content: Option<String>,
    ) {
        let message = content.map(crate::llm::types::Message::system);
        self.memory
            .context
            .lock()
            .await
            .replace_projection(marker.into(), message);
    }

    /// List all installed code-based skills.
    pub fn list_skills(&self) -> Vec<SkillInfo> {
        self.tools
            .skill_registry
            .list()
            .into_iter()
            .cloned()
            .collect()
    }

    /// Check if a skill (code or file-based) is installed.
    pub fn has_skill(&self, name: &str) -> bool {
        self.tools.skill_registry.is_installed(name)
    }

    /// Total number of installed skills (code + file-based).
    pub fn skill_count(&self) -> usize {
        self.tools.skill_registry.count()
    }

    /// Get the canonical Skill registry for read and activation operations.
    ///
    /// Agent-owned definition mutations use the reconciliation methods above
    /// so progressive tools cannot retain a stale descriptor view.
    pub fn skill_registry(&self) -> &crate::skills::SkillRegistry {
        &self.tools.skill_registry
    }

    /// Get the shared hook registry handle.
    pub fn hook_registry(&self) -> &Arc<tokio::sync::RwLock<crate::skills::hooks::HookRegistry>> {
        &self.tools.hook_registry
    }

    /// Get the shared tool manager handle.
    pub fn tool_manager(&self) -> &Arc<echo_execution::tools::ToolManager> {
        &self.tools.tool_manager
    }

    /// Get the sandbox manager, if configured.
    pub fn sandbox_manager(&self) -> Option<&Arc<dyn crate::sandbox::SandboxExecutor>> {
        self.tools.sandbox_manager.as_ref()
    }

    /// Get the tool execution pipeline, if configured.
    pub fn tool_execution_pipeline(
        &self,
    ) -> &Option<Arc<crate::agent::react::run::pipeline::ToolExecutionPipeline>> {
        &self.tool_execution_pipeline
    }

    /// Get the runtime state store, if configured.
    pub fn state_store(&self) -> &Option<Arc<dyn crate::state::RuntimeStateStore>> {
        &self.memory.state_store
    }

    /// Get the conversation store, if configured.
    pub fn conversation_store(&self) -> &Option<Arc<dyn crate::memory::ConversationStore>> {
        &self.memory.conversation_store
    }

    #[cfg(feature = "human-loop")]
    /// Get the permission service, if configured.
    pub fn permission_service(
        &self,
    ) -> Option<&Arc<crate::human_loop::service::PermissionService>> {
        self.approval.permission_service.as_ref()
    }

    /// Create a `TaskHookBridge` that lets an application-owned task runtime
    /// translate its durable lifecycle events into the central registry.
    ///
    /// Task runtime adapters invoke lifecycle hooks at `TaskRevisionService`
    /// commit and `RuntimeDagController` execution boundaries.
    ///
    /// The bridge fires task lifecycle events
    /// (`TaskCreated`, `TaskStarted`, and terminal `TaskCompleted`) into the
    /// central `HookRegistry`. Terminal reason is carried by status.
    pub fn create_task_hook_bridge(&self) -> crate::hooks_bridge::TaskHookBridge {
        crate::hooks_bridge::TaskHookBridge::new(
            self.tools.hook_registry.clone(),
            self.config
                .session_id
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            self.config.agent_name.clone(),
        )
    }

    /// Create a `SubagentHookBridge` that fires subagent lifecycle events
    /// (SubagentStart, SubagentStop) into the central `HookRegistry`.
    /// SubagentStop carries a terminal status (completed/failed/cancelled/
    /// timed_out); there is no separate SubagentCancelled event.
    pub fn create_subagent_hook_bridge(&self) -> crate::hooks_bridge::SubagentHookBridge {
        crate::hooks_bridge::SubagentHookBridge::new(
            self.tools.hook_registry.clone(),
            self.config
                .session_id
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            self.config.agent_name.clone(),
        )
    }

    // ── MCP ──────────────────────────────────────────────────────────────────

    /// Register MCP (Model Context Protocol) tools
    ///
    /// # Parameters
    /// * `tools` - List of MCP tool instances
    ///
    /// # Description
    /// Registers MCP tools into the Agent's tool manager, making them available for tool calls.
    pub fn register_mcp_tools(&mut self, tools: Vec<Box<dyn Tool>>) {
        self.add_tools(tools);
    }

    #[cfg(feature = "mcp")]
    fn sync_mcp_resource_tools(&mut self) {
        for name in crate::mcp::MCP_RESOURCE_TOOL_NAMES {
            self.remove_tool(name);
        }
        let tools = self.tools.mcp_manager.resource_tools();
        self.add_tools(tools);
    }

    #[cfg(feature = "mcp")]
    /// Connect to an MCP server based on MCP server configuration
    ///
    /// # Parameters
    /// * `config` - MCP server configuration
    ///
    /// # Returns
    /// Returns the `McpClient` instance created after successful connection
    ///
    /// # Description
    /// This method connects to the MCP server based on the configuration, retrieves the tools provided by the server,
    /// and registers them into the Agent's tool manager.
    pub async fn connect_mcp_from_config(
        &mut self,
        config: McpServerConfig,
    ) -> crate::error::Result<Arc<McpClient>> {
        let name = config.name.clone();
        self.reconcile_mcp_target(&name, Some(config)).await?;
        let client = self.tools.mcp_manager.get_client(&name).ok_or_else(|| {
            crate::error::ReactError::Agent(Box::new(
                crate::error::AgentError::InitializationFailed(format!(
                    "MCP client '{}' not found after connection",
                    name
                )),
            ))
        })?;
        Ok(client)
    }

    /// Connect a plugin-owned MCP server without collapsing its authority into
    /// the direct server namespace.
    #[cfg(feature = "mcp")]
    pub async fn connect_mcp_owned(
        &mut self,
        id: McpServerId,
        config: McpServerConfig,
    ) -> crate::error::Result<Arc<McpClient>> {
        let previous_client = self.tools.mcp_manager.get_client_by_id(&id);
        let previous_tool_names = previous_client
            .as_ref()
            .map(|client| {
                client
                    .tools()
                    .iter()
                    .map(|tool| {
                        crate::mcp::McpToolAdapter::exposed_name_for_identity(&id, &tool.name)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let result = self
            .tools
            .mcp_manager
            .reconcile_server(&id, Some(config))
            .await;
        let withdrawn = result.is_err()
            && previous_client.is_some()
            && !self
                .tools
                .mcp_manager
                .get_client_by_id(&id)
                .is_some_and(|current| {
                    previous_client
                        .as_ref()
                        .is_some_and(|previous| Arc::ptr_eq(&current, previous))
                });
        match (result, withdrawn) {
            (Ok(mut receipt), _) => {
                for tool_name in previous_tool_names {
                    self.remove_tool(&tool_name);
                }
                self.add_tools(std::mem::take(&mut receipt.tools));
                self.sync_mcp_resource_tools();
                self.setup_hook_mcp_executor().await;
                self.tools.mcp_manager.get_client_by_id(&id).ok_or_else(|| {
                    crate::error::ReactError::Agent(Box::new(
                        crate::error::AgentError::InitializationFailed(format!(
                            "MCP client '{}' not found after connection",
                            id
                        )),
                    ))
                })
            }
            (Err(error), true) => {
                for tool_name in previous_tool_names {
                    self.remove_tool(&tool_name);
                }
                self.sync_mcp_resource_tools();
                self.setup_hook_mcp_executor().await;
                Err(error)
            }
            (Err(error), false) => Err(error),
        }
    }

    #[cfg(feature = "mcp")]
    /// Reconcile one named MCP entry without tearing down a working target
    /// before the replacement has been prepared.
    ///
    /// `Some(entry)` connects, replaces, or keeps the named server according
    /// to the framework `McpManager` contract. `None` removes it. The Agent
    /// owns only the exposed tool registration around that manager operation.
    pub async fn reconcile_mcp_entry(
        &mut self,
        name: &str,
        entry: Option<McpServerEntry>,
    ) -> crate::error::Result<McpTargetChange> {
        let desired = match entry {
            Some(entry) if !entry.disabled => Some(entry.to_server_config(name)?),
            Some(_) | None => None,
        };
        self.reconcile_mcp_target(name, desired).await
    }

    #[cfg(feature = "mcp")]
    async fn reconcile_mcp_target(
        &mut self,
        name: &str,
        desired: Option<McpServerConfig>,
    ) -> crate::error::Result<McpTargetChange> {
        // McpManager prepares replacements before swapping the client. Remove
        // old exposed tools only after that operation succeeds, otherwise a
        // failed replacement leaves the last-known-good target untouched.
        let previous_client = self.tools.mcp_manager.get_client(name);
        let previous_tool_names = previous_client
            .as_ref()
            .map(|client| {
                client
                    .tools()
                    .iter()
                    .map(|tool| crate::mcp::McpToolAdapter::exposed_name_for(name, &tool.name))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let result = self.tools.mcp_manager.reconcile_target(name, desired).await;
        // The manager withdraws the named client on cleanup failure (it is
        // moved into cleanup debt) but keeps the last-known-good client when
        // target preparation fails. Only the withdrawn case leaves stale
        // projections that must be revoked to match the resulting topology.
        let withdrawn = result.is_err()
            && previous_client.is_some()
            && !self
                .tools
                .mcp_manager
                .get_client(name)
                .is_some_and(|current| {
                    previous_client
                        .as_ref()
                        .is_some_and(|previous| Arc::ptr_eq(&current, previous))
                });
        match (result, withdrawn) {
            (Ok(mut receipt), _) => {
                let change = receipt.change;
                let tool_count = receipt.tools.len();
                for tool_name in previous_tool_names {
                    self.remove_tool(&tool_name);
                }
                self.add_tools(std::mem::take(&mut receipt.tools));
                self.sync_mcp_resource_tools();
                self.setup_hook_mcp_executor().await;
                tracing::info!(
                    agent = %self.config.agent_name,
                    server = %name,
                    ?change,
                    tools = tool_count,
                    "MCP server target reconciled"
                );
                Ok(change)
            }
            (Err(error), true) => {
                for tool_name in previous_tool_names {
                    self.remove_tool(&tool_name);
                }
                self.sync_mcp_resource_tools();
                self.setup_hook_mcp_executor().await;
                tracing::warn!(
                    agent = %self.config.agent_name,
                    server = %name,
                    error = %error,
                    "MCP target was withdrawn after cleanup failure; stale projections revoked"
                );
                Err(error)
            }
            (Err(error), false) => Err(error),
        }
    }

    #[cfg(feature = "mcp")]
    /// Connect to an MCP server from a JSON string configuration
    ///
    /// # Parameters
    /// * `name` - MCP server name
    /// * `json_config_str` - JSON-formatted MCP server configuration string
    ///
    /// # Returns
    /// Returns the `McpClient` instance created after successful connection
    ///
    /// # Description
    /// This method parses the JSON-formatted configuration string, converts it to MCP server configuration,
    /// then calls `connect_mcp_from_config` to connect.
    pub async fn connect_mcp_from_json(
        &mut self,
        name: &str,
        json_config_str: &str,
    ) -> crate::error::Result<Arc<McpClient>> {
        let entry = serde_json::from_str::<McpServerEntry>(json_config_str)?;
        let config = entry.to_server_config(name)?;
        self.connect_mcp_from_config(config).await
    }

    #[cfg(feature = "mcp")]
    /// Load and connect to multiple MCP servers from a configuration file
    ///
    /// # Parameters
    /// * `path` - MCP configuration file path (supports `.json` or `.yaml` format)
    ///
    /// # Returns
    /// Returns a list of successfully connected `McpClient` instances
    ///
    /// # Description
    /// 1. Parse the MCP configuration file (supports JSON or YAML format)
    /// 2. Call `connect_mcp_from_config` for each server configuration
    /// 3. Collect all successfully connected clients
    /// 4. Failed server connections are skipped with a warning log
    ///
    /// # Example
    /// ```rust
    /// use echo_agent::prelude::*;
    ///
    /// # #[tokio::main]
    /// # async fn main() -> echo_agent::error::Result<()> {
    /// let path = std::env::temp_dir().join(format!(
    ///     "echo-agent-doctest-mcp-{}.json",
    ///     std::process::id()
    /// ));
    /// std::fs::write(&path, r#"{"mcpServers":{}}"#)?;
    ///
    /// let config = AgentConfig::new("qwen3-max", "mcp_agent", "You are a helpful assistant");
    /// let mut agent = ReactAgent::new(config);
    /// let clients = agent.load_mcp_from_file(&path).await?;
    /// assert!(clients.is_empty());
    /// let _ = std::fs::remove_file(&path);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn load_mcp_from_file(
        &mut self,
        path: impl AsRef<std::path::Path>,
    ) -> crate::error::Result<Vec<Arc<McpClient>>> {
        let config = McpConfigFile::from_file(path)?;
        self.load_mcp_config(config).await
    }

    /// Connect every enabled server from an already parsed MCP config.
    #[cfg(feature = "mcp")]
    pub async fn load_mcp_config(
        &mut self,
        config: McpConfigFile,
    ) -> crate::error::Result<Vec<Arc<McpClient>>> {
        let server_configs = config.to_server_configs()?;
        let mut clients = Vec::new();
        for server_config in server_configs {
            let name = server_config.name.clone();
            match self.connect_mcp_from_config(server_config).await {
                Ok(client) => clients.push(client),
                Err(e) => {
                    tracing::warn!(
                        agent = %self.config.agent_name,
                        server = %name,
                        error = %e,
                        "MCP server connection failed, skipping"
                    );
                }
            }
        }
        Ok(clients)
    }

    #[cfg(feature = "mcp")]
    /// Get a connected MCP client
    ///
    /// # Parameters
    /// * `name` - MCP server name
    ///
    /// # Returns
    /// Returns the shared MCP client with the given name, or `None` if not found
    ///
    /// # Description
    /// This method retrieves a connected MCP client for direct method invocation.
    /// Clients are connected via `connect_mcp_from_config` or `load_mcp_from_file`.
    pub fn mcp_client(&self, name: &str) -> Option<Arc<McpClient>> {
        self.tools.mcp_manager.get_client(name)
    }

    /// 读取以完整owner身份为键的当前MCP连接快照；不增加连接或注册状态。
    ///
    /// 保留Direct与插件的同名连接。返回值证明连接归属，不证明同名工具注册
    /// 在自定义replace_tool之后仍是原adapter；调用方不得据此提升执行许可。
    #[cfg(feature = "mcp")]
    pub fn mcp_clients_by_id(&self) -> std::collections::HashMap<McpServerId, Arc<McpClient>> {
        self.tools.mcp_manager.get_clients_by_id()
    }

    #[cfg(feature = "mcp")]
    /// List all connected MCP server names
    ///
    /// # Returns
    /// List of connected MCP server names
    ///
    /// # Description
    /// This method returns the names of all currently successfully connected MCP servers,
    /// useful for displaying connection status or letting users select a specific server.
    pub fn list_mcp_servers(&self) -> Vec<String> {
        self.tools.mcp_manager.server_names()
    }

    #[cfg(feature = "mcp")]
    /// Disconnect from a specified MCP server
    ///
    /// # Parameters
    /// * `name` - Name of the MCP server to disconnect
    ///
    /// # Returns
    /// `Ok(true)` if disconnected, `Ok(false)` if the server name was not found,
    /// or a cleanup error if the transport did not settle.
    ///
    /// # Description
    /// This method disconnects from the specified MCP server and removes related tool registrations.
    /// After disconnection, tools provided by that server will no longer be available.
    pub async fn disconnect_mcp(&mut self, name: &str) -> Result<bool> {
        let previous_client = self.tools.mcp_manager.get_client(name);
        let tool_names = previous_client
            .as_ref()
            .map(|client| {
                client
                    .tools()
                    .iter()
                    .map(|tool| crate::mcp::McpToolAdapter::exposed_name_for(name, &tool.name))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let result = self.tools.mcp_manager.disconnect(name).await;
        // A cleanup failure still withdraws the client from the manager, so
        // the old projections would reference a client that is no longer part
        // of the topology; revoke them best-effort even when returning Err.
        let withdrawn = result.is_err()
            && !self
                .tools
                .mcp_manager
                .get_client(name)
                .is_some_and(|current| {
                    previous_client
                        .as_ref()
                        .is_some_and(|previous| Arc::ptr_eq(&current, previous))
                });
        match (result, withdrawn) {
            (Ok(disconnected), _) => {
                for tool_name in &tool_names {
                    self.remove_tool(tool_name);
                }
                self.sync_mcp_resource_tools();
                self.setup_hook_mcp_executor().await;
                Ok(disconnected)
            }
            (Err(error), true) => {
                for tool_name in &tool_names {
                    self.remove_tool(tool_name);
                }
                self.sync_mcp_resource_tools();
                self.setup_hook_mcp_executor().await;
                tracing::warn!(
                    agent = %self.config.agent_name,
                    server = %name,
                    error = %error,
                    "MCP target was withdrawn after cleanup failure; stale projections revoked"
                );
                Err(error)
            }
            (Err(error), false) => Err(error),
        }
    }

    /// Disconnect one owner-qualified MCP server and revoke only its exposed
    /// tool projections.
    #[cfg(feature = "mcp")]
    pub async fn disconnect_mcp_owned(&mut self, id: &McpServerId) -> Result<bool> {
        let previous_client = self.tools.mcp_manager.get_client_by_id(id);
        let tool_names = previous_client
            .as_ref()
            .map(|client| {
                client
                    .tools()
                    .iter()
                    .map(|tool| {
                        crate::mcp::McpToolAdapter::exposed_name_for_identity(id, &tool.name)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let result = self.tools.mcp_manager.disconnect_server(id).await;
        let withdrawn = result.is_err()
            && previous_client.is_some()
            && !self
                .tools
                .mcp_manager
                .get_client_by_id(id)
                .is_some_and(|current| {
                    previous_client
                        .as_ref()
                        .is_some_and(|previous| Arc::ptr_eq(&current, previous))
                });
        match (result, withdrawn) {
            (Ok(disconnected), _) => {
                for tool_name in &tool_names {
                    self.remove_tool(tool_name);
                }
                self.sync_mcp_resource_tools();
                self.setup_hook_mcp_executor().await;
                Ok(disconnected)
            }
            (Err(error), true) => {
                for tool_name in &tool_names {
                    self.remove_tool(tool_name);
                }
                self.sync_mcp_resource_tools();
                self.setup_hook_mcp_executor().await;
                Err(error)
            }
            (Err(error), false) => Err(error),
        }
    }

    /// Retry withdrawn MCP cleanup without touching a newer active client.
    #[cfg(feature = "mcp")]
    pub async fn retry_mcp_cleanup_debt(&self, name: &str) -> Result<()> {
        self.tools.mcp_manager.retry_cleanup_debt(name).await
    }

    #[cfg(feature = "mcp")]
    pub async fn retry_mcp_cleanup_owned(&self, id: &McpServerId) -> Result<()> {
        self.tools.mcp_manager.retry_cleanup_server(id).await
    }

    // ── System Prompt ────────────────────────────────────────────────────────

    /// Update the Agent's configured base system prompt.
    ///
    /// A runtime override retains its existing priority. The effective root is
    /// rendered with the usual CoT, model-profile and project-rule layers.
    /// Use `replace_system_prompt` to explicitly clear an active override.
    pub async fn set_system_prompt(&mut self, prompt: String) {
        self.config.system_prompt = prompt;
        let rendered = self.current_rendered_system_prompt();
        self.memory.context.lock().await.update_system(rendered);
        tracing::info!(
            agent = %self.config.agent_name,
            "Base system prompt updated"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentCallback;
    use crate::agent::config::AgentConfig;
    use crate::llm::types::Message;
    use crate::trace::RunStore;

    struct TokenLimitRecorder(Arc<std::sync::atomic::AtomicUsize>);

    impl ContextCompressor for TokenLimitRecorder {
        fn compress(
            &self,
            input: echo_core::compression::CompressionInput,
        ) -> futures::future::BoxFuture<
            '_,
            crate::error::Result<echo_core::compression::CompressionOutput>,
        > {
            self.0
                .store(input.token_limit, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                Ok(echo_core::compression::CompressionOutput {
                    messages: input.messages,
                    evicted: Vec::new(),
                    checkpoint: None,
                })
            })
        }
    }

    fn token_limit_publication_agent() -> ReactAgent {
        let mut profile = echo_core::llm::capabilities::ModelProfile::from_provider_name(
            "budget-test-model",
            "openai",
        );
        profile.context_window = Some(128_000);
        let config = AgentConfig::new("budget-test-model", "helper", "protected system prompt")
            .enable_tool(false)
            .auto_project_rules(false)
            .model_profile(profile);
        ReactAgent::new(config).with_llm_client(Arc::new(
            crate::testing::MockLlmClient::new()
                .with_model_name("budget-test-model")
                .with_response("first reply")
                .with_response("second reply"),
        ))
    }

    async fn assert_token_limit_publication_runs(
        agent: &ReactAgent,
        expected_window: usize,
    ) -> crate::error::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let observed = Arc::new(AtomicUsize::new(usize::MAX));
        agent
            .set_compressor(TokenLimitRecorder(Arc::clone(&observed)))
            .await;
        for turn in [None, Some("first turn"), Some("second turn")] {
            if let Some(text) = turn {
                assert!(!crate::agent::Agent::chat(agent, text).await?.is_empty());
            }
            let protected = agent.memory.context.lock().await.protected_token_estimate();
            agent.force_compress_context().await?;
            // Observe the compressor's real allowance, including the exact
            // protected context retained by this run, rather than just config.
            assert_eq!(
                observed.load(Ordering::SeqCst).saturating_add(protected),
                expected_window
                    .saturating_sub(expected_window / 10)
                    .saturating_sub(expected_window / 10)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn token_limit_publication_live_survives_real_turns() -> crate::error::Result<()> {
        let mut agent = token_limit_publication_agent();
        agent.set_token_limit(100_000)?;
        assert_token_limit_publication_runs(&agent, 100_000).await
    }

    #[tokio::test]
    async fn token_limit_publication_prepared_survives_real_turns() -> crate::error::Result<()> {
        let handle = AgentHandle::new(token_limit_publication_agent());
        handle.prepare_token_limit(100_000).await?.commit();
        let agent = handle.inner().read().await;
        assert_token_limit_publication_runs(&agent, 100_000).await
    }

    #[tokio::test]
    async fn token_limit_publication_unset_uses_model_profile() -> crate::error::Result<()> {
        assert_token_limit_publication_runs(&token_limit_publication_agent(), 128_000).await
    }

    #[tokio::test]
    async fn token_limit_publication_rejected_or_dropped_preserves_profile()
    -> crate::error::Result<()> {
        let mut agent = token_limit_publication_agent();
        let context = Arc::clone(&agent.memory.context);
        let busy = context.lock().await;
        assert!(agent.set_token_limit(100_000).is_err());
        drop(busy);
        assert!(agent.set_token_limit(0).is_err());
        assert!(!agent.config.token_limit_explicit);
        let handle = AgentHandle::new(agent);
        assert!(handle.prepare_token_limit(0).await.is_err());
        drop(handle.prepare_token_limit(100_000).await?);
        let agent = handle.inner().read().await;
        assert!(!agent.config.token_limit_explicit);
        assert_token_limit_publication_runs(&agent, 128_000).await
    }

    struct IdentifiedCallback {
        id: &'static str,
    }

    impl AgentCallback for IdentifiedCallback {
        fn callback_kind(&self) -> Option<&'static str> {
            Some("IdentifiedCallback")
        }

        fn callback_id(&self) -> Option<&str> {
            Some(self.id)
        }
    }

    #[test]
    fn remove_callbacks_by_type_name_and_id_is_precise() {
        let config = AgentConfig::minimal("test-model", "helper");
        let mut agent = ReactAgent::new(config);

        agent.add_callback(Arc::new(IdentifiedCallback { id: "task-a" }));
        agent.add_callback(Arc::new(IdentifiedCallback { id: "task-b" }));

        agent.remove_callbacks_by_type_name_and_id("IdentifiedCallback", "task-a");

        assert_eq!(agent.config.callbacks.len(), 1);
        assert_eq!(agent.config.callbacks[0].callback_id(), Some("task-b"));
    }

    #[tokio::test]
    async fn manual_compression_is_recorded_in_durable_trace() -> crate::error::Result<()> {
        let config = AgentConfig::minimal("test-model", "helper");
        let mut agent = ReactAgent::new(config);
        let store = Arc::new(crate::trace::InMemoryRunStore::new());
        agent.set_run_store(store.clone());

        agent
            .memory
            .context
            .lock()
            .await
            .push(Message::user("manual compression input".to_string()));

        let _ = agent.force_compress_context().await?;
        let traces = crate::trace::RunStore::list_all(store.as_ref(), 10).await?;
        let trace_run_id = traces
            .first()
            .ok_or_else(|| crate::error::ReactError::Other("manual trace missing".into()))?
            .run_id
            .clone();
        let run = store
            .load(&trace_run_id)
            .await?
            .ok_or_else(|| crate::error::ReactError::Other("trace data missing".to_string()))?;
        assert!(run.events.iter().any(|event| matches!(
            event,
            crate::trace::RunEvent::ContextCompression { source, .. } if source == "manual"
        )));
        Ok(())
    }

    #[tokio::test]
    async fn manual_compression_unknown_keeps_typed_identity_and_unfinished_trace()
    -> crate::error::Result<()> {
        struct UnsettledCompressor(Arc<std::sync::atomic::AtomicUsize>);
        impl ContextCompressor for UnsettledCompressor {
            fn compress(
                &self,
                _input: echo_core::compression::CompressionInput,
            ) -> futures::future::BoxFuture<
                '_,
                crate::error::Result<echo_core::compression::CompressionOutput>,
            > {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async {
                    Err(crate::error::ReactError::ExecutionNotSettled {
                        run_id: "manual-physical-owner".into(),
                        execution_id: Some("manual-attempt".into()),
                    })
                })
            }
        }
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let traces = Arc::new(crate::trace::InMemoryRunStore::new());
        let mut agent = ReactAgent::new(AgentConfig::minimal("test-model", "helper"));
        agent.set_run_store(traces.clone());
        agent
            .set_compressor(UnsettledCompressor(calls.clone()))
            .await;
        agent
            .memory
            .context
            .lock()
            .await
            .push(Message::user("unsettled current compression input".into()));
        let before = agent.get_messages().await;
        let error = agent.force_compress_context().await.err().ok_or_else(|| {
            crate::error::ReactError::Other("unknown compression returned success".into())
        })?;
        assert!(
            matches!(error, crate::error::ReactError::ExecutionNotSettled { run_id, execution_id }
            if run_id == "manual-physical-owner" && execution_id.as_deref() == Some("manual-attempt"))
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            agent
                .get_messages()
                .await
                .iter()
                .map(Message::text_content)
                .collect::<Vec<_>>(),
            before.iter().map(Message::text_content).collect::<Vec<_>>()
        );
        let recorded = traces.list_all(10).await?;
        let id = &recorded
            .first()
            .ok_or_else(|| crate::error::ReactError::Other("unknown trace missing".into()))?
            .run_id;
        let run = traces
            .load(id)
            .await?
            .ok_or_else(|| crate::error::ReactError::Other("unknown trace body missing".into()))?;
        assert_eq!(run.status, crate::trace::RunStatus::Running);
        assert!(run.finished_at.is_none());
        assert!(run.error.is_none());
        assert!(
            !run.events
                .iter()
                .any(|event| matches!(event, crate::trace::RunEvent::ContextCompression { .. }))
        );
        Ok(())
    }

    #[cfg(feature = "mcp")]
    struct FailingThenOkCloseTransport {
        failures_remaining: std::sync::atomic::AtomicUsize,
    }

    #[cfg(feature = "mcp")]
    impl echo_integration::mcp::transport::McpTransport for FailingThenOkCloseTransport {
        fn send(
            &self,
            request: echo_integration::mcp::types::JsonRpcRequest,
        ) -> futures::future::BoxFuture<
            '_,
            crate::error::Result<echo_integration::mcp::types::JsonRpcResponse>,
        > {
            Box::pin(async move {
                use echo_integration::mcp::types::{
                    InitializeResult, McpTool, ServerCapabilities, ToolsCapability,
                };
                let result: serde_json::Value = if request.method == "initialize" {
                    serde_json::to_value(InitializeResult {
                        protocol_version: echo_integration::mcp::types::MCP_PROTOCOL_VERSION
                            .to_string(),
                        capabilities: ServerCapabilities {
                            tools: Some(ToolsCapability::default()),
                            resources: Some(Default::default()),
                            ..ServerCapabilities::default()
                        },
                        server_info: None,
                        instructions: None,
                    })?
                } else if request.method == "resources/list" {
                    serde_json::json!({"resources": []})
                } else {
                    serde_json::to_value(echo_integration::mcp::types::McpToolsListResult {
                        tools: vec![McpTool {
                            name: "probe".to_string(),
                            title: None,
                            description: Some("test probe tool".to_string()),
                            input_schema: serde_json::json!({"type": "object"}),
                            output_schema: None,
                            icons: Vec::new(),
                            annotations: None,
                            execution: None,
                            meta: None,
                        }],
                        next_cursor: None,
                    })?
                };
                Ok(echo_integration::mcp::types::JsonRpcResponse {
                    jsonrpc: "2.0".to_string(),
                    id: request.id,
                    result: Some(result),
                    error: None,
                })
            })
        }

        fn notify(
            &self,
            _notification: echo_integration::mcp::types::JsonRpcNotification,
        ) -> futures::future::BoxFuture<'_, crate::error::Result<()>> {
            Box::pin(async { Ok(()) })
        }

        fn close(&self) -> futures::future::BoxFuture<'_, crate::error::Result<()>> {
            let fail = self
                .failures_remaining
                .try_update(
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                    |remaining| remaining.checked_sub(1),
                )
                .is_ok();
            Box::pin(async move {
                if fail {
                    Err(crate::error::ReactError::Other(
                        "injected close failure".to_string(),
                    ))
                } else {
                    Ok(())
                }
            })
        }

        fn notification_rx(
            &self,
        ) -> Option<Arc<dyn echo_integration::mcp::types::JsonRpcNotificationReceiver>> {
            None
        }
    }

    #[cfg(feature = "mcp")]
    async fn failing_close_client(
        server: &str,
        failures: usize,
    ) -> Result<Arc<crate::mcp::McpClient>> {
        let transport: Arc<dyn echo_integration::mcp::transport::McpTransport> =
            Arc::new(FailingThenOkCloseTransport {
                failures_remaining: std::sync::atomic::AtomicUsize::new(failures),
            });
        let preparation = match crate::mcp::McpClient::from_transport(server, transport) {
            Ok(preparation) => preparation,
            Err(error) => {
                if let Some(owner) = error.cleanup_owner() {
                    let _ = owner.retry_cleanup().await;
                }
                return Err(crate::error::ReactError::Other(error.to_string()));
            }
        };
        match preparation.await {
            Ok(client) => Ok(client),
            Err(error) => {
                if let Some(owner) = error.cleanup_owner() {
                    let _ = owner.retry_cleanup().await;
                }
                Err(crate::error::ReactError::Other(error.to_string()))
            }
        }
    }

    #[cfg(feature = "mcp")]
    async fn registered_target(
        agent: &mut ReactAgent,
        name: &str,
        client: &Arc<crate::mcp::McpClient>,
    ) -> crate::error::Result<()> {
        let config = crate::mcp::McpServerConfig::stdio(name, "test-command", Vec::<String>::new());
        let receipt = agent
            .tools
            .mcp_manager
            .install_prepared_target(name, config, Arc::clone(client))
            .await?;
        agent.add_tools(receipt.tools);
        agent.sync_mcp_resource_tools();
        agent.setup_hook_mcp_executor().await;
        Ok(())
    }

    #[cfg(feature = "mcp")]
    async fn registered_owned_target(
        agent: &mut ReactAgent,
        id: &crate::mcp::McpServerId,
        client: &Arc<crate::mcp::McpClient>,
    ) -> crate::error::Result<()> {
        let config = crate::mcp::McpServerConfig::stdio(
            &id.local_name,
            "test-command",
            Vec::<String>::new(),
        );
        let receipt = agent
            .tools
            .mcp_manager
            .install_prepared_server(id.clone(), config, Arc::clone(client))
            .await?;
        agent.add_tools(receipt.tools);
        agent.sync_mcp_resource_tools();
        agent.setup_hook_mcp_executor().await;
        Ok(())
    }

    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn mcp_client_snapshot_preserves_owners_and_original_client_identity()
    -> crate::error::Result<()> {
        let mut agent = ReactAgent::new(AgentConfig::minimal("test-model", "helper"));
        let direct_id = crate::mcp::McpServerId::direct("shared");
        let first_id = crate::mcp::McpServerId::plugin("plugin-a", "shared");
        let second_id = crate::mcp::McpServerId::plugin("plugin-b", "shared");
        let direct = failing_close_client("shared", 0).await?;
        let first = failing_close_client("shared", 0).await?;
        let second = failing_close_client("shared", 0).await?;
        registered_target(&mut agent, "shared", &direct).await?;
        registered_owned_target(&mut agent, &first_id, &first).await?;
        registered_owned_target(&mut agent, &second_id, &second).await?;

        let captured = agent.mcp_clients_by_id();
        assert_eq!(captured.len(), 3);
        for (id, client) in [
            (&direct_id, &direct),
            (&first_id, &first),
            (&second_id, &second),
        ] {
            assert!(
                captured
                    .get(id)
                    .is_some_and(|value| Arc::ptr_eq(value, client))
            );
        }
        assert!(
            agent
                .mcp_client("shared")
                .is_some_and(|value| Arc::ptr_eq(&value, &direct))
        );
        assert!(agent.disconnect_mcp_owned(&first_id).await?);
        let current = agent.mcp_clients_by_id();
        assert_eq!(current.len(), 2);
        assert!(!current.contains_key(&first_id));
        assert!(current.contains_key(&direct_id));
        assert!(current.contains_key(&second_id));
        assert_eq!(captured.len(), 3);
        assert!(agent.disconnect_mcp_owned(&second_id).await?);
        assert!(agent.disconnect_mcp("shared").await?);
        Ok(())
    }

    #[cfg(feature = "mcp")]
    async fn assert_mcp_projections(agent: &ReactAgent, server: &str, connected: bool) {
        use crate::skills::hooks::{HookAction, HookEvent, HookRule, HooksDefinition};
        let names = agent.tools.tool_manager.list_tools();
        for name in crate::mcp::MCP_RESOURCE_TOOL_NAMES {
            assert_eq!(names.iter().any(|candidate| candidate == name), connected);
        }
        let mut definition = HooksDefinition::default();
        definition.add_rules(
            HookEvent::PreToolUse,
            vec![HookRule {
                matcher: "probe".into(),
                hooks: vec![HookAction::McpTool {
                    server: server.into(),
                    tool: "probe".into(),
                    arguments: None,
                    timeout: 1,
                }],
            }],
        );
        let mut registry = agent.tools.hook_registry.write().await;
        registry.register_user_hooks(definition);
        let result = registry
            .run_pre_tool_use("probe", &serde_json::json!({}), "")
            .await;
        assert_eq!(
            result
                .messages
                .iter()
                .any(|message| message.contains("server is not connected")),
            !connected
        );
    }

    #[cfg(all(feature = "mcp", unix))]
    #[tokio::test]
    async fn cleanup_failure_withdrawn_target_revokes_stale_projections() -> crate::error::Result<()>
    {
        let mut agent = ReactAgent::new(AgentConfig::minimal("test-model", "helper"));
        let old = failing_close_client("context", 1).await?;
        registered_target(&mut agent, "context", &old).await?;
        let exposed = crate::mcp::McpToolAdapter::exposed_name_for("context", "probe");
        assert!(agent.tools.tool_manager.list_tools().contains(&exposed));
        assert_mcp_projections(&agent, "context", true).await;

        // Replacement with a different config (so the manager prepares a real
        // replacement) and failing old-close: target withdrawn, error
        // returned, but stale tool projections must be revoked.
        let mut different = replacement_config("context");
        different.transport = crate::mcp::TransportConfig::Stdio {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "while IFS= read -r line; do id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\": *\\([0-9]*\\).*/\\1/p'); if [ -n \"$id\" ]; then printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"t\",\"version\":\"1\"},\"tools\":[{\"name\":\"replacement\",\"inputSchema\":{\"type\":\"object\"}}]}}\\n' \"$id\"; fi; done".to_string(),
            ],
            env: Vec::new(),
            cwd: None,
        };
        assert!(
            agent
                .reconcile_mcp_target("context", Some(different))
                .await
                .is_err()
        );
        assert!(agent.tools.mcp_manager.get_client("context").is_none());
        assert!(!agent.tools.tool_manager.list_tools().contains(&exposed));
        assert_mcp_projections(&agent, "context", false).await;

        // Disconnect with failing old-close revokes projections as well.
        let again = failing_close_client("context", 1).await?;
        registered_target(&mut agent, "context", &again).await?;
        assert!(agent.tools.tool_manager.list_tools().contains(&exposed));
        assert_mcp_projections(&agent, "context", true).await;
        assert!(agent.disconnect_mcp("context").await.is_err());
        assert!(!agent.tools.tool_manager.list_tools().contains(&exposed));
        Ok(())
    }

    #[cfg(all(feature = "mcp", unix))]
    #[tokio::test]
    async fn owned_cleanup_failures_revoke_only_the_withdrawn_projections()
    -> crate::error::Result<()> {
        let mut agent = ReactAgent::new(AgentConfig::minimal("test-model", "helper"));
        let id = crate::mcp::McpServerId::plugin("plugin-a", "context");
        let selector = id.selector();
        let old = failing_close_client("context", 1).await?;
        registered_owned_target(&mut agent, &id, &old).await?;
        let exposed = crate::mcp::McpToolAdapter::exposed_name_for_identity(&id, "probe");
        assert!(agent.tools.tool_manager.list_tools().contains(&exposed));
        assert_mcp_projections(&agent, &selector, true).await;

        let mut different = replacement_config("context");
        different.transport = crate::mcp::TransportConfig::Stdio {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "while IFS= read -r line; do id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\": *\\([0-9]*\\).*/\\1/p'); if [ -n \"$id\" ]; then printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"t\",\"version\":\"1\"},\"tools\":[{\"name\":\"replacement\",\"inputSchema\":{\"type\":\"object\"}}]}}\\n' \"$id\"; fi; done".to_string(),
            ],
            env: Vec::new(),
            cwd: None,
        };
        assert!(
            agent
                .connect_mcp_owned(id.clone(), different)
                .await
                .is_err()
        );
        assert!(agent.tools.mcp_manager.get_client_by_id(&id).is_none());
        assert!(!agent.tools.tool_manager.list_tools().contains(&exposed));
        assert_mcp_projections(&agent, &selector, false).await;

        let again = failing_close_client("context", 1).await?;
        registered_owned_target(&mut agent, &id, &again).await?;
        assert!(agent.tools.tool_manager.list_tools().contains(&exposed));
        assert_mcp_projections(&agent, &selector, true).await;
        assert!(agent.disconnect_mcp_owned(&id).await.is_err());
        assert!(!agent.tools.tool_manager.list_tools().contains(&exposed));
        assert_mcp_projections(&agent, &selector, false).await;
        assert!(agent.retry_mcp_cleanup_owned(&id).await.is_ok());
        Ok(())
    }

    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn cleanup_debt_retry_preserves_new_active_target_projections() -> crate::error::Result<()>
    {
        let mut agent = ReactAgent::new(AgentConfig::minimal("test-model", "helper"));
        let active = failing_close_client("shared", 0).await?;
        registered_target(&mut agent, "shared", &active).await?;
        let exposed = crate::mcp::McpToolAdapter::exposed_name_for("shared", "probe");
        assert!(agent.tools.tool_manager.list_tools().contains(&exposed));

        let withdrawn = failing_close_client("shared", 1).await?;
        let config = replacement_config("shared");
        let unpolled = agent
            .tools
            .mcp_manager
            .install_prepared_target("shared", config, withdrawn);
        drop(unpolled);

        assert!(agent.retry_mcp_cleanup_debt("shared").await.is_err());
        assert!(
            agent
                .mcp_client("shared")
                .is_some_and(|client| Arc::ptr_eq(&client, &active))
        );
        assert!(agent.tools.tool_manager.list_tools().contains(&exposed));

        agent.retry_mcp_cleanup_debt("shared").await?;
        assert!(
            agent
                .mcp_client("shared")
                .is_some_and(|client| Arc::ptr_eq(&client, &active))
        );
        assert!(agent.tools.tool_manager.list_tools().contains(&exposed));
        Ok(())
    }

    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn agent_close_keeps_failed_target_projections_until_retry_settles()
    -> crate::error::Result<()> {
        let mut agent = ReactAgent::new(AgentConfig::minimal("test-model", "helper"));
        let client = failing_close_client("context", 1).await?;
        registered_target(&mut agent, "context", &client).await?;
        let exposed = crate::mcp::McpToolAdapter::exposed_name_for("context", "probe");
        assert!(agent.tools.tool_manager.list_tools().contains(&exposed));
        assert_mcp_projections(&agent, "context", true).await;

        assert!(crate::agent::Agent::close(&agent).await.is_err());
        let retained = agent
            .tools
            .mcp_manager
            .get_client("context")
            .ok_or_else(|| crate::error::ReactError::Other("failed target was withdrawn".into()))?;
        assert!(Arc::ptr_eq(&retained, &client));
        assert!(agent.tools.tool_manager.list_tools().contains(&exposed));
        assert_mcp_projections(&agent, "context", true).await;

        crate::agent::Agent::close(&agent).await?;
        assert!(agent.tools.mcp_manager.get_client("context").is_none());
        assert!(!agent.tools.tool_manager.list_tools().contains(&exposed));
        assert_mcp_projections(&agent, "context", false).await;
        Ok(())
    }

    #[cfg(feature = "mcp")]
    fn replacement_config(name: &str) -> crate::mcp::McpServerConfig {
        crate::mcp::McpServerConfig::stdio(name, "test-command", Vec::<String>::new())
    }

    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn preparation_failure_keeps_last_known_good_projections() -> crate::error::Result<()> {
        let mut agent = ReactAgent::new(AgentConfig::minimal("test-model", "helper"));
        let existing = failing_close_client("context", 1).await?;
        registered_target(&mut agent, "context", &existing).await?;
        let exposed = crate::mcp::McpToolAdapter::exposed_name_for("context", "probe");
        assert!(agent.tools.tool_manager.list_tools().contains(&exposed));
        assert_mcp_projections(&agent, "context", true).await;

        // A replacement whose preparation fails (empty stdio command) keeps
        // the old target and its projections untouched.
        let mut broken = replacement_config("context");
        broken.transport = crate::mcp::TransportConfig::Stdio {
            command: "   ".to_string(),
            args: Vec::new(),
            env: Default::default(),
            cwd: None,
        };
        assert!(
            agent
                .reconcile_mcp_target("context", Some(broken))
                .await
                .is_err()
        );
        assert!(agent.tools.tool_manager.list_tools().contains(&exposed));
        assert_mcp_projections(&agent, "context", true).await;
        Ok(())
    }
    #[tokio::test]
    async fn default_skill_source_survives_host_executor_changes_and_original_registration_paths()
    -> Result<()> {
        let local: Arc<dyn crate::sandbox::SandboxExecutor> =
            Arc::new(crate::sandbox::SandboxManager::local_sandbox());
        let host: Arc<dyn crate::sandbox::SandboxExecutor> =
            Arc::new(crate::sandbox::SandboxManager::local_sandbox());
        let mut agent = ReactAgent::new(
            AgentConfig::new("source-test", "source-test", "")
                .enable_tool(false)
                .auto_project_rules(false),
        );
        agent.set_default_skill_source(SkillFileSource::local(Some(local.clone())));
        agent.set_sandbox_executor(host.clone());
        let directory = tempfile::tempdir()?;
        for (name, prepared) in [("local-prepared", true), ("local-descriptor", false)] {
            let document = crate::skills::external::SkillDocument::parse_at(
                &format!("---\nname: {name}\ndescription: source capture\n---\nlocal body\n"),
                directory.path().join(name).join("SKILL.md"),
            )?;
            if prepared {
                agent.register_prepared_skill(document).await?;
            } else {
                agent
                    .register_skill_descriptor(document.descriptor().clone())
                    .await?;
            }
        }
        agent.set_sandbox_executor(host);
        let default = agent.default_skill_source().sandbox().ok_or_else(|| {
            crate::error::ReactError::Other("default source lost executor".into())
        })?;
        assert!(Arc::ptr_eq(&default, &local));
        for name in ["local-prepared", "local-descriptor"] {
            let recorded = agent
                .tools
                .skill_registry
                .file_source(name)
                .sandbox()
                .ok_or_else(|| {
                    crate::error::ReactError::Other("primary source lost executor".into())
                })?;
            assert!(Arc::ptr_eq(&recorded, &local));
            let progressive = agent
                .tools
                .progressive_skill_registry
                .as_ref()
                .ok_or_else(|| {
                    crate::error::ReactError::Other("missing progressive registry".into())
                })?;
            let recorded = progressive
                .read()
                .await
                .file_source(name)
                .sandbox()
                .ok_or_else(|| {
                    crate::error::ReactError::Other("progressive source lost executor".into())
                })?;
            assert!(Arc::ptr_eq(&recorded, &local));
        }
        Ok(())
    }
}
