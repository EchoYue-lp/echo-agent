//! Tool execution pipeline — composable stages for tool call processing.
//!
//! Replaces the monolithic `execute_tool_feedback_raw` with a configurable
//! pipeline of discrete internal stages coordinated by `ToolExecutionPipeline`.

use super::context::HookMessageBatches;
use crate::agent::{ToolInvocation, ToolInvocationRewrite};
use crate::error::{ReactError, Result};
use crate::tools::{ToolParameters, ToolResult, ToolStreamEvent, is_write_tool};
use async_trait::async_trait;
use echo_core::tools::permission::{PermissionDecision, PermissionMode, ToolApprovalReceipt};
use serde_json::Value;
use tokio::sync::mpsc;
use tracing::debug;

// Complete tool results stay inline so the pipeline preserves the same typed
// stream event without adding an allocation to every streamed item.
#[allow(clippy::large_enum_variant)]
pub(crate) enum ToolPipelineEvent {
    Invocation {
        call_id: String,
        invocation: ToolInvocation,
    },
    Stream {
        call_id: String,
        name: String,
        event: ToolStreamEvent,
    },
}

// ── ToolExecutionContext ────────────────────────────────────────────

/// Mutable context that flows through the pipeline stages.
pub(crate) struct ToolExecutionContext {
    /// Unique call ID linking the canonical ToolCall and typed ToolResult.
    pub call_id: String,
    /// Original model-requested tool name.
    pub requested_tool_name: String,
    /// Original model-requested arguments.
    pub requested_input: Value,
    /// Name of the tool being executed.
    pub tool_name: String,
    /// Parsed tool parameters.
    pub params: ToolParameters,
    /// Raw JSON input from the LLM.
    pub input: Value,
    /// Messages accumulated by hooks (pre/post).
    pub hook_messages: HookMessageBatches,
    /// Filled by the Execute stage.
    pub result: Option<ToolResult>,
    /// Final output string (after output guard + truncation).
    pub output: Option<String>,
    /// Guarded diagnostic for audit when a failure has no tool output.
    pub audit_error_output: Option<String>,
    /// Whether a stage has blocked execution.
    pub blocked: bool,
    /// Reason for blocking (if blocked).
    pub block_reason: Option<String>,
    /// Structured terminal facts when execution is blocked before the tool starts.
    pub block_failure: Option<crate::tools::ToolFailure>,
    /// Execution duration in milliseconds.
    pub duration_ms: u64,
    /// Whether the agent is in plan mode (read-only tools only).
    pub plan_mode: bool,
    /// Permission decision returned by PreToolUse hooks for this call only.
    pub permission_decision: Option<PermissionDecision>,
    /// Approval proof bound to the final effective invocation.
    pub approval_receipt: Option<ToolApprovalReceipt>,
    /// 本次permission/hook求值所选择的原owned工具实例。
    pub authorized_tool: Option<std::sync::Arc<dyn echo_core::tools::Tool>>,
    /// Permission mode override returned by hooks for this call only.
    pub permission_mode_override: Option<PermissionMode>,
    /// Ordered provenance for policy rewrites applied before execution.
    pub rewrites: Vec<ToolInvocationRewrite>,
    /// Whether the canonical invocation event has been emitted.
    pub invocation_emitted: bool,
    /// Whether callbacks observed the start of this invocation.
    pub callback_started: bool,
    /// Whether this exact call context entered ExecuteStage, independently
    /// of callback order or a prior attempt reusing its model-supplied ID.
    pub execution_started: bool,
    /// An execution error that interrupted a tool before it returned a result.
    pub interrupted_execution_error: Option<ReactError>,
    /// Incremental tool events, tagged with their stable invocation identity.
    pub stream_tx: Option<mpsc::Sender<ToolPipelineEvent>>,
}

impl ToolExecutionContext {
    fn block(&mut self, category: crate::tools::ToolFailureCategory, reason: String) {
        self.blocked = true;
        self.block_reason = Some(reason.clone());
        self.block_failure = Some(crate::tools::ToolFailure::new(category));
        self.output = Some(reason);
    }

    fn replace_input(&mut self, input: Value, rewrite: ToolInvocationRewrite) -> Result<()> {
        let Value::Object(map) = &input else {
            return Err(ReactError::Other(format!(
                "Tool '{}' rewrite returned non-object arguments",
                self.tool_name
            )));
        };
        if input != self.input {
            self.rewrites.push(rewrite);
        }
        self.params = map
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        self.input = input;
        Ok(())
    }

    fn issue_approval_receipt(&mut self) -> Result<()> {
        self.approval_receipt = Some(
            ToolApprovalReceipt::issue(&self.tool_name, &self.input).map_err(|error| {
                ReactError::Other(format!("failed to canonicalize approval input: {error}"))
            })?,
        );
        Ok(())
    }

    async fn emit_invocation(&mut self) -> Result<()> {
        if self.call_id.is_empty() {
            self.call_id = format!("call_{}", uuid::Uuid::new_v4());
        }
        if self.invocation_emitted {
            return Ok(());
        }
        if let Some(stream_tx) = self.stream_tx.as_ref() {
            stream_tx
                .send(ToolPipelineEvent::Invocation {
                    call_id: self.call_id.clone(),
                    invocation: ToolInvocation {
                        requested_name: self.requested_tool_name.clone(),
                        requested_args: self.requested_input.clone(),
                        name: self.tool_name.clone(),
                        args: self.input.clone(),
                        rewrites: self.rewrites.clone(),
                    },
                })
                .await
                .map_err(|_| ReactError::Other("Tool event receiver closed".to_string()))?;
        }
        self.invocation_emitted = true;
        Ok(())
    }
}

// ── PipelineStage trait ────────────────────────────────────────────

/// A single stage in the tool execution pipeline.
///
/// Each stage receives a mutable [`ToolExecutionContext`] and may modify it.
/// Returning `Err` short-circuits the pipeline (tool execution failure).
/// Setting `ctx.blocked = true` causes subsequent stages to be skipped.
#[async_trait]
pub(crate) trait PipelineStage: Send + Sync {
    /// Human-readable name for logging and debugging.
    fn name(&self) -> &str;

    /// Execute this stage.
    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()>;

    /// Whether this stage must still run after `ctx.blocked` is set.
    ///
    /// Execution-gating stages stop the pipeline as before, but observation
    /// stages that record what already happened (trace, terminal callbacks)
    /// opt in so a blocked call still leaves a faithful record (#102).
    fn runs_after_block(&self) -> bool {
        false
    }
}

// ── Stage implementations ──────────────────────────────────────────

/// Intervention callback stage — checks intervention callbacks before all other stages.
///
/// This is the highest-priority decision point. Intervention callbacks can
/// block, cancel, redirect, modify arguments, or inject context.
pub struct InterventionStage;

#[async_trait]
impl PipelineStage for InterventionStage {
    fn name(&self) -> &str {
        "intervention"
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        for intervention in &snapshot.tools.intervention_callbacks {
            let result = intervention
                .on_tool_call(&snapshot.config.agent_name, &ctx.tool_name, &ctx.input)
                .await;
            if result.cancel {
                return Err(ReactError::Other(format!(
                    "Agent execution cancelled by intervention: tool {}",
                    ctx.tool_name
                )));
            }
            if result.block {
                let reason = result
                    .block_reason
                    .unwrap_or_else(|| "blocked by intervention callback".into());
                ctx.block(
                    crate::tools::ToolFailureCategory::Permanent,
                    format!("Tool {} blocked by intervention: {}", ctx.tool_name, reason),
                );
                return Ok(());
            }
            if let Some(redirect) = result.redirect_to {
                if redirect != ctx.tool_name {
                    ctx.rewrites
                        .push(ToolInvocationRewrite::InterventionRedirect);
                }
                ctx.tool_name = redirect;
            }
            if let Some(modified) = result.modified_args {
                ctx.replace_input(modified, ToolInvocationRewrite::InterventionArguments)?;
            }
            if let Some(injected) = result.injected_context {
                ctx.hook_messages.pre.push(injected);
            }
        }
        Ok(())
    }
}

/// Enforces the invocation-scoped tool surface at execution time.
pub struct ToolVisibilityStage;

#[async_trait]
impl PipelineStage for ToolVisibilityStage {
    fn name(&self) -> &str {
        "tool_visibility"
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        let outside_invocation = snapshot.tools.disabled_tools.contains(&ctx.tool_name)
            || snapshot
                .tools
                .visibility
                .as_ref()
                .is_some_and(|visibility| !visibility.is_visible(&ctx.tool_name));
        if outside_invocation && snapshot.tools.readonly_tools {
            // 有界发现先排除写工具时仍沿原只读拒绝，不误报为可搜索激活。
            PlanModeStage.run(ctx, snapshot).await?;
            if ctx.blocked {
                snapshot.tools.tool_manager.record_tool_selection_failure();
                return Ok(());
            }
        }
        if snapshot.tools.disabled_tools.contains(&ctx.tool_name) {
            snapshot.tools.tool_manager.record_tool_selection_failure();
            ctx.block(
                crate::tools::ToolFailureCategory::Unavailable,
                format!(
                    "Tool '{}' is not available in this invocation",
                    ctx.tool_name
                ),
            );
        } else if snapshot
            .tools
            .visibility
            .as_ref()
            .is_some_and(|visibility| !visibility.is_visible(&ctx.tool_name))
        {
            snapshot.tools.tool_manager.record_tool_selection_failure();
            ctx.block(
                crate::tools::ToolFailureCategory::Unavailable,
                format!(
                    "Tool '{}' is not activated in this invocation; use tool_search first",
                    ctx.tool_name
                ),
            );
        }
        Ok(())
    }
}

/// Runs PreToolUse hooks.
pub struct PreToolUseHookStage;

#[async_trait]
impl PipelineStage for PreToolUseHookStage {
    fn name(&self) -> &str {
        "pre_tool_use_hook"
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        let has_hooks = {
            let hook_reg = snapshot.tools.hook_registry.read().await;
            !hook_reg.is_empty()
        };
        if !has_hooks {
            return Ok(());
        }

        let hook_reg = {
            let guard = snapshot.tools.hook_registry.read().await;
            guard.clone()
        };
        let hook_result = hook_reg
            .run_pre_tool_use(
                &ctx.tool_name,
                &ctx.input,
                snapshot.config.session_id.as_deref().unwrap_or(""),
            )
            .await;
        ctx.hook_messages.pre = hook_result.messages.clone();
        ctx.permission_decision = hook_result.permission_decision.clone();
        ctx.permission_mode_override = hook_result.permission_mode_override;

        if hook_result.block {
            let reason = hook_result
                .block_reason
                .unwrap_or_else(|| format!("Tool {} blocked by hook", ctx.tool_name));
            snapshot
                .record_permission_decision(
                    &ctx.tool_name,
                    &PermissionDecision::Deny {
                        reason: reason.clone(),
                    },
                    "pre_tool_use_hook",
                )
                .await;
            ctx.block(crate::tools::ToolFailureCategory::Permanent, reason);
            return Ok(());
        }

        if let Some(updated) = hook_result.updated_input {
            ctx.replace_input(updated, ToolInvocationRewrite::PreToolUseHook)?;
        }
        Ok(())
    }
}

impl crate::agent::snapshot::AgentRunSnapshot {
    pub(crate) fn record_memory_tool_result(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
        result: &crate::tools::ToolResult,
    ) {
        let timestamp = chrono::Utc::now().to_rfc3339();
        let input_summary = input.to_string().chars().take(500).collect::<String>();
        let session_id = self.config.session_id.clone().unwrap_or_default();
        let mut state = self
            .memory_trigger_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .tool_sequences
            .push(crate::evolution::ToolSequenceRecord {
                tool_name: tool_name.to_string(),
                session_id,
                timestamp: timestamp.clone(),
            });
        const MAX_TOOL_SEQUENCE_RECORDS: usize = 64;
        if state.tool_sequences.len() > MAX_TOOL_SEQUENCE_RECORDS {
            let excess = state.tool_sequences.len() - MAX_TOOL_SEQUENCE_RECORDS;
            state.tool_sequences.drain(..excess);
        }
        if result.success {
            state.last_tool_success = Some(crate::evolution::ToolSuccessRecord {
                tool_name: tool_name.to_string(),
                input_summary,
                output_summary: result.output.chars().take(500).collect(),
                timestamp,
            });
        } else {
            state.last_tool_failure = Some(crate::evolution::ToolFailureRecord {
                tool_name: tool_name.to_string(),
                input_summary,
                error: result
                    .error
                    .as_deref()
                    .unwrap_or(&result.output)
                    .chars()
                    .take(500)
                    .collect(),
                timestamp,
            });
        }
    }

    pub(crate) async fn record_permission_decision(
        &self,
        tool: &str,
        decision: &PermissionDecision,
        source: &str,
    ) {
        let (decision, reason) = match decision {
            PermissionDecision::Allow => ("allow", source.to_string()),
            PermissionDecision::Deny { reason } => ("deny", format!("{source}: {reason}")),
            PermissionDecision::RequireApproval => ("ask", format!("{source}: requires approval")),
            PermissionDecision::Ask { .. } => ("ask", format!("{source}: requires user input")),
        };
        self.record_event(crate::trace::RunEvent::PermissionDecision {
            tool: tool.to_string(),
            decision: decision.to_string(),
            reason,
        })
        .await;
    }
}

/// Checks tool approval (PermissionService).
pub struct PermissionStage;

#[async_trait]
impl PipelineStage for PermissionStage {
    fn name(&self) -> &str {
        "permission"
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        let authorized_tool = snapshot
            .tools
            .tool_manager
            .get_tool(&ctx.tool_name)
            .ok_or_else(|| echo_core::error::ToolError::NotFound(ctx.tool_name.clone()))?;
        let permissions = authorized_tool.permissions();
        ctx.authorized_tool = Some(authorized_tool);
        #[cfg(feature = "human-loop")]
        if let Some(decision) = snapshot
            .permission_service
            .as_ref()
            .and_then(|service| service.protected_path_decision(&ctx.tool_name, &ctx.input))
        {
            snapshot
                .record_permission_decision(&ctx.tool_name, &decision, "protected_paths")
                .await;
            if let PermissionDecision::Deny { reason } = decision {
                ctx.block(crate::tools::ToolFailureCategory::Permanent, reason);
                return Ok(());
            }
        }
        // Keep the explicit interaction requirement across both hook events.
        // An empty list still means RequireApproval, not ordinary permission.
        let mut approval_suggestions: Option<Vec<String>> = None;
        if let Some(decision) = ctx.permission_decision.take() {
            snapshot
                .record_permission_decision(&ctx.tool_name, &decision, "pre_tool_use_hook")
                .await;
            match decision {
                PermissionDecision::Allow => {
                    ctx.issue_approval_receipt()?;
                    return Ok(());
                }
                PermissionDecision::Deny { reason } => {
                    ctx.block(crate::tools::ToolFailureCategory::Permanent, reason);
                    return Ok(());
                }
                PermissionDecision::Ask { suggestions } => {
                    approval_suggestions = Some(suggestions);
                }
                PermissionDecision::RequireApproval => {
                    approval_suggestions = Some(Vec::new());
                }
            }
        }

        let permission_hook = {
            let registry = snapshot.tools.hook_registry.read().await.clone();
            let context = crate::skills::hooks::HookContext::for_permission_request(
                &ctx.tool_name,
                &ctx.input,
                snapshot.config.session_id.as_deref().unwrap_or(""),
                &snapshot.config.agent_name,
            );
            registry.run_lifecycle_hooks(&context).await
        };
        ctx.hook_messages.pre.extend(permission_hook.messages);
        if permission_hook.block {
            let reason = permission_hook
                .block_reason
                .unwrap_or_else(|| format!("Tool {} blocked by permission hook", ctx.tool_name));
            snapshot
                .record_permission_decision(
                    &ctx.tool_name,
                    &PermissionDecision::Deny {
                        reason: reason.clone(),
                    },
                    "permission_request_hook",
                )
                .await;
            ctx.block(crate::tools::ToolFailureCategory::Permanent, reason);
            return Ok(());
        }
        if let Some(mode) = permission_hook.permission_mode_override {
            ctx.permission_mode_override = Some(mode);
        }
        if let Some(updated) = permission_hook.updated_input {
            ctx.replace_input(updated, ToolInvocationRewrite::Approval)?;
            #[cfg(feature = "human-loop")]
            if let Some(decision) = snapshot
                .permission_service
                .as_ref()
                .and_then(|service| service.protected_path_decision(&ctx.tool_name, &ctx.input))
            {
                snapshot
                    .record_permission_decision(&ctx.tool_name, &decision, "protected_paths")
                    .await;
                if let PermissionDecision::Deny { reason } = decision {
                    ctx.block(crate::tools::ToolFailureCategory::Permanent, reason);
                    return Ok(());
                }
            }
        }
        if let Some(decision) = permission_hook.permission_decision {
            snapshot
                .record_permission_decision(&ctx.tool_name, &decision, "permission_request_hook")
                .await;
            match decision {
                PermissionDecision::Allow if approval_suggestions.is_none() => {
                    ctx.issue_approval_receipt()?;
                    return Ok(());
                }
                PermissionDecision::Allow => {}
                PermissionDecision::Deny { reason } => {
                    ctx.block(crate::tools::ToolFailureCategory::Permanent, reason);
                    return Ok(());
                }
                PermissionDecision::Ask { suggestions } => {
                    approval_suggestions
                        .get_or_insert_with(Vec::new)
                        .extend(suggestions);
                }
                PermissionDecision::RequireApproval => {
                    approval_suggestions.get_or_insert_with(Vec::new);
                }
            }
        }

        #[cfg(feature = "human-loop")]
        let approval_check = snapshot
            .check_tool_approval_with_intent(
                &ctx.call_id,
                &ctx.tool_name,
                &ctx.input,
                ctx.permission_mode_override,
                approval_suggestions.as_deref(),
                &permissions,
            )
            .await
            .map_err(|error| ReactError::Other(error.to_string()))?;

        #[cfg(not(feature = "human-loop"))]
        let approval_check = snapshot
            .check_tool_approval_with_intent(
                &ctx.call_id,
                &ctx.tool_name,
                &ctx.input,
                ctx.permission_mode_override,
                approval_suggestions.as_deref(),
                &permissions,
            )
            .await
            .map_err(|_| ReactError::Other("Permission check failed".into()))?;

        if let Some(check) = approval_check {
            let echo_orchestration::human_loop::PermissionCheck {
                decision,
                updated_input,
                approval_receipt,
            } = check;
            if let Some(modified) = updated_input {
                ctx.replace_input(modified, ToolInvocationRewrite::Approval)?;
            }
            match decision {
                PermissionDecision::Allow => {
                    if let Some(receipt) = approval_receipt {
                        if receipt.matches(&ctx.tool_name, &ctx.input) {
                            ctx.approval_receipt = Some(receipt);
                        } else {
                            return Err(ReactError::Other(
                                "permission approval receipt does not match effective tool input"
                                    .to_string(),
                            ));
                        }
                    }
                }
                PermissionDecision::Deny { reason } => {
                    ctx.block(crate::tools::ToolFailureCategory::Permanent, reason);
                }
                PermissionDecision::RequireApproval | PermissionDecision::Ask { .. } => {
                    ctx.block(
                        crate::tools::ToolFailureCategory::Permanent,
                        format!("Tool '{}' requires user approval", ctx.tool_name),
                    );
                }
            }
        }
        Ok(())
    }
}

/// Enforces read-before-edit policy.
pub struct ReadBeforeEditStage;

#[async_trait]
impl PipelineStage for ReadBeforeEditStage {
    fn name(&self) -> &str {
        "read_before_edit"
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        if !snapshot.config.force_read_before_edit {
            return Ok(());
        }
        if !is_write_tool(&ctx.tool_name) {
            return Ok(());
        }
        let paths = extract_path_params(&ctx.tool_name, &ctx.params);
        let tool = ctx.authorized_tool.clone().ok_or_else(|| {
            ReactError::Other("read-before-edit has no owned tool binding".into())
        })?;
        let context = invocation_tool_context(ctx, snapshot);
        let mut resolved_paths = Vec::new();
        for path in paths {
            let proof = snapshot
                .resolve_file_tracking_path(tool.clone(), &path, &ctx.params, &context)
                .await;
            let (source, canonical) = match proof {
                Ok(proof) => proof,
                Err(ReactError::Io(error)) if error.kind() == std::io::ErrorKind::Unsupported => {
                    ctx.block(
                        crate::tools::ToolFailureCategory::Unavailable,
                        format!(
                            "Read-before-edit requires a bound target proof for '{}': {error}",
                            ctx.tool_name
                        ),
                    );
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            resolved_paths.push((path, source, canonical.to_string_lossy().into_owned()));
        }
        let ttl = std::time::Duration::from_secs(30 * 60);
        let mut files = snapshot
            .recently_read_files
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for (path, source, canonical) in resolved_paths {
            let read = files.get_mut(&canonical).is_some_and(|observations| {
                observations.retain(|(_, at)| at.elapsed() < ttl);
                observations.iter().any(|(known, _)| {
                    known.as_ref().is_some_and(|known| {
                        crate::agent::snapshot::same_file_tracking_source(known, &source)
                    })
                })
            });
            if !read {
                ctx.block(crate::tools::ToolFailureCategory::Unavailable, format!(
                    "Read-before-edit is enabled. File '{path}' has not been read. Use read_file first."
                ));
                break;
            }
        }
        Ok(())
    }
}

/// Checks skill-based tool permissions (skill_allowed_tools whitelist).
pub struct SkillPermissionStage;

#[async_trait]
impl PipelineStage for SkillPermissionStage {
    fn name(&self) -> &str {
        "skill_permission"
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        // Check if a skill is activated and has tool restrictions
        if !snapshot.tools.is_skill_tool_allowed(&ctx.tool_name) {
            let reason = format!(
                "Tool '{}' is not permitted by the activated skill's allowed_tools whitelist",
                ctx.tool_name
            );
            snapshot
                .record_permission_decision(
                    &ctx.tool_name,
                    &PermissionDecision::Deny {
                        reason: reason.clone(),
                    },
                    "skill_allowed_tools",
                )
                .await;
            ctx.block(crate::tools::ToolFailureCategory::Unavailable, reason);
        }
        Ok(())
    }
}

/// Checks the final effective tool arguments immediately before invocation.
///
/// Tool input guards are intentionally block-only.  Permission approval and
/// its receipt are already bound to `ctx.input` at this point; accepting a
/// transformed payload here would authorize one value and execute another.
pub struct ToolInputGuardStage;

#[async_trait]
impl PipelineStage for ToolInputGuardStage {
    fn name(&self) -> &str {
        "tool_input_guard"
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        let Some(guard_manager) = snapshot.guard.guard_manager.as_ref() else {
            return Ok(());
        };

        let content = match serde_json::to_string(&ctx.input) {
            Ok(content) => content,
            Err(error) => {
                let reason =
                    format!("Tool input guard could not serialize effective input: {error}");
                record_tool_input_guard_block(snapshot, &reason).await;
                ctx.block(crate::tools::ToolFailureCategory::Permanent, reason);
                return Ok(());
            }
        };
        let result = match guard_manager
            .check_all(&content, crate::guard::GuardDirection::ToolInput)
            .await
        {
            Ok(result) => result,
            Err(error) => {
                let reason = format!("Tool input guard failed closed: {error}");
                record_tool_input_guard_block(snapshot, &reason).await;
                ctx.block(crate::tools::ToolFailureCategory::Permanent, reason);
                return Ok(());
            }
        };

        match result {
            crate::guard::GuardResult::Pass | crate::guard::GuardResult::Warn { .. } => {}
            crate::guard::GuardResult::Block { reason } => {
                let reason = format!("Tool input blocked by guard: {reason}");
                record_tool_input_guard_block(snapshot, &reason).await;
                ctx.block(crate::tools::ToolFailureCategory::Permanent, reason);
            }
            crate::guard::GuardResult::Transform { reasons, .. } => {
                let detail = if reasons.is_empty() {
                    "guard returned a transform".to_string()
                } else {
                    reasons.join("; ")
                };
                let reason = format!("Tool input guard returned unsupported transform: {detail}");
                record_tool_input_guard_block(snapshot, &reason).await;
                ctx.block(crate::tools::ToolFailureCategory::Permanent, reason);
            }
        }
        Ok(())
    }
}

async fn record_tool_input_guard_block(
    snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    reason: &str,
) {
    if snapshot.guard.audit_logger.is_some() {
        let event = crate::audit::AuditEvent::now(
            snapshot.config.session_id.clone(),
            snapshot.config.agent_name.clone(),
            crate::audit::AuditEventType::GuardBlock {
                guard: "guard_manager".to_string(),
                direction: crate::guard::GuardDirection::ToolInput,
                reason: reason.to_string(),
            },
        );
        snapshot.record_audit_event(event).await;
    }
}

/// Records the settled tool outcome in the configured audit logger.
pub struct AuditStage;

#[async_trait]
impl PipelineStage for AuditStage {
    fn name(&self) -> &str {
        "audit"
    }

    fn runs_after_block(&self) -> bool {
        true
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        if let (Some(_), Some(result)) = (&snapshot.guard.audit_logger, &ctx.result) {
            // A post-use hook can reject an effect that has already happened.
            // Retain that output while reporting the final failure status.
            let output = if !result.success && result.output.is_empty() {
                ctx.audit_error_output.as_deref().unwrap_or("")
            } else {
                ctx.output.as_deref().unwrap_or(&result.output)
            };
            let ev = crate::audit::AuditEvent::now(
                snapshot.config.session_id.clone(),
                snapshot.config.agent_name.clone(),
                crate::audit::AuditEventType::ToolCall {
                    call_id: Some(ctx.call_id.clone()),
                    tool: ctx.tool_name.clone(),
                    input: ctx.input.clone(),
                    output: output.to_string(),
                    success: result.success,
                    duration_ms: ctx.duration_ms,
                },
            );
            snapshot.record_audit_event(ev).await;
        }
        Ok(())
    }
}

/// Publishes the one canonical requested/effective invocation before execution.
pub struct InvocationStage;

#[async_trait]
impl PipelineStage for InvocationStage {
    fn name(&self) -> &str {
        "invocation"
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        _snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        ctx.emit_invocation().await
    }
}

/// The output guard owns approval of the complete value. Physical admission,
/// resource installation and artifact reads retain the original host contract;
/// raw chunks are neither persisted nor published before that approval.
struct GuardedToolExecutionScope(std::sync::Arc<dyn echo_core::tools::ToolExecutionScope>);

impl echo_core::tools::ToolExecutionScope for GuardedToolExecutionScope {
    fn model_execution_scope(&self) -> Option<echo_core::execution::ExecutionScope> {
        self.0.model_execution_scope()
    }

    fn acquire_effect<'a>(
        &'a self,
        context: &'a echo_core::tools::ToolContext,
        invocation: &'a ToolInvocation,
        attempt: usize,
        capabilities: echo_core::tools::ToolCapabilities,
    ) -> futures::future::BoxFuture<'a, Result<Option<echo_core::tools::InvocationResourceGuard>>>
    {
        self.0
            .acquire_effect(context, invocation, attempt, capabilities)
    }

    fn before_effect<'a>(
        &'a self,
        context: &'a echo_core::tools::ToolContext,
        invocation: &'a ToolInvocation,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        self.0.before_effect(context, invocation)
    }

    fn terminal_result<'a>(
        &'a self,
        context: &'a echo_core::tools::ToolContext,
        result: &'a ToolResult,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        self.0.terminal_result(context, result)
    }

    fn resolve_artifact<'a>(
        &'a self,
        context: &'a echo_core::tools::ToolContext,
        path: &'a std::path::Path,
        expected_sha256: Option<&'a str>,
    ) -> futures::future::BoxFuture<'a, Result<Option<echo_core::tools::ArtifactReadResolution>>>
    {
        self.0.resolve_artifact(context, path, expected_sha256)
    }

    fn scope<'a>(
        &'a self,
        context: &'a echo_core::tools::ToolContext,
        future: futures::future::BoxFuture<'a, Result<ToolResult>>,
    ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
        self.0.scope(context, future)
    }
    // stream_output intentionally keeps its no-op default for raw chunks.
}

pub(crate) fn invocation_tool_context(
    ctx: &ToolExecutionContext,
    snapshot: &crate::agent::snapshot::AgentRunSnapshot,
) -> echo_core::tools::ToolContext {
    let effect_sink: Option<echo_core::tools::ToolEffectSinkFn> =
        if snapshot.run_store.is_some() && snapshot.trace_run_id.is_some() {
            let invocation = snapshot.clone();
            let tool_name = ctx.tool_name.clone();
            let call_id = ctx.call_id.clone();
            Some(std::sync::Arc::new(move |effect| {
                let invocation = invocation.clone();
                let tool_name = tool_name.clone();
                let call_id = call_id.clone();
                Box::pin(async move {
                    invocation
                        .record_tool_effect(&effect, &tool_name, &call_id)
                        .await;
                })
            }))
        } else {
            None
        };
    echo_core::tools::ToolContext {
        working_dir: snapshot.config.working_dir.clone(),
        conversation_id: snapshot.config.conversation_id.clone(),
        run_id: snapshot.current_run_id.clone(),
        turn_id: snapshot.current_turn_id.clone(),
        message_id: snapshot.current_message_id.clone(),
        execution_id: snapshot.current_execution_id.clone(),
        call_id: Some(ctx.call_id.clone()),
        approval_receipt: ctx.approval_receipt.clone(),
        effect_sink,
        active_message: snapshot.current_message.clone(),
        output_artifacts: snapshot.config.tool_output_artifacts.clone(),
        tool_visibility: snapshot.tools.visibility.clone(),
        tool_access: Some(
            if snapshot.tools.is_plan_mode() || snapshot.tools.readonly_tools {
                echo_core::tools::ToolAccess::ReadOnly
            } else {
                echo_core::tools::ToolAccess::Mutating
            },
        ),
        script_execution_profile: None,
        native_execution_admission: None,
        cancel: snapshot.external_cancel.clone(),
        trace_sink: snapshot.external_trace_sink.clone(),
        delegation_policy: snapshot.external_delegation_policy,
        resource_guards: snapshot.resource_guards.clone(),
        delegation_scope: snapshot.delegation_scope.clone(),
        agent_session_id: snapshot.agent_session_id.clone(),
        parent_conversation_id: snapshot.parent_conversation_id.clone(),
        parent_turn_id: snapshot.parent_turn_id.clone(),
        parent_message_id: snapshot.parent_message_id.clone(),
        agent_session_resume: snapshot.agent_session_resume,
        tool_execution_scope: snapshot.tool_execution_scope.clone(),
        canonical_invocation: Some(std::sync::Arc::new(ToolInvocation {
            requested_name: ctx.requested_tool_name.clone(),
            requested_args: ctx.requested_input.clone(),
            name: ctx.tool_name.clone(),
            args: ctx.input.clone(),
            rewrites: ctx.rewrites.clone(),
        })),
        subagent_lineage: snapshot.subagent_lineage.clone(),
        uplink: snapshot.external_uplink.clone(),
    }
}

/// Executes the tool via ToolManager.
pub struct ExecuteStage;

#[async_trait]
impl PipelineStage for ExecuteStage {
    fn name(&self) -> &str {
        "execute"
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        let execution_start = std::time::Instant::now();
        let authorized_tool = ctx.authorized_tool.clone().ok_or_else(|| {
            echo_core::error::ToolError::AccessDenied {
                path: ctx.tool_name.clone(),
                reason: "Tool execution has no permission-stage implementation binding".into(),
            }
        })?;

        if ctx.call_id.is_empty() {
            ctx.call_id = format!("call_{}", uuid::Uuid::new_v4());
        }
        ctx.execution_started = true;
        snapshot.mark_tool_execution_started(&ctx.call_id);
        // Record ToolCall trace event (redaction handled by new_tool_call)
        snapshot
            .record_event(crate::trace::RunEvent::new_tool_call(
                ctx.call_id.clone(),
                ctx.tool_name.clone(),
                Some(ctx.input.clone()),
                None,
                0,
            ))
            .await;

        // Execute tool; on infrastructure error, convert to ToolResult{success:false}
        // so downstream stages (trace, post-hook, callback) still execute.
        //
        // Build a per-agent ToolContext from the snapshot's RuntimeConfig so
        // the (shared, stateless) ToolManager receives the correct working_dir
        // for THIS agent/session — avoiding cross-session cwd contamination.
        let mut tool_ctx = invocation_tool_context(ctx, snapshot);
        if snapshot.guard.guard_manager.is_some() {
            tool_ctx.tool_execution_scope = tool_ctx.tool_execution_scope.take().map(|scope| {
                std::sync::Arc::new(GuardedToolExecutionScope(scope))
                    as std::sync::Arc<dyn echo_core::tools::ToolExecutionScope>
            });
        }

        let call_plan_mode =
            ctx.plan_mode || ctx.permission_mode_override == Some(PermissionMode::Plan);
        let admission_denial = std::sync::atomic::AtomicU8::new(0);
        let admission = |tool: &dyn echo_core::tools::Tool| -> Result<()> {
            if !tool.capabilities().is_read_only() {
                let denial_kind = if call_plan_mode || snapshot.tools.is_plan_mode() {
                    1
                } else if snapshot.tools.readonly_tools {
                    2
                } else {
                    0
                };
                if denial_kind == 0 {
                    return Ok(());
                }
                admission_denial.store(denial_kind, std::sync::atomic::Ordering::Release);
                let (reason, _) = read_only_surface_denial(tool.name(), denial_kind == 1);
                return Err(echo_core::error::ToolError::AccessDenied {
                    path: tool.name().to_string(),
                    reason,
                }
                .into());
            }
            Ok(())
        };

        let execution_result = if authorized_tool.supports_streaming() {
            if let Some(stream_tx) = ctx.stream_tx.as_ref() {
                // A guard cannot approve a chunk before seeing the complete
                // result: policy matches may span chunk boundaries. The
                // terminal ToolResult remains the guarded output authority.
                let guarded_stream = snapshot.guard.guard_manager.is_some();
                // Delivery failure can cancel this Tool attempt's descendants,
                // while the invocation parent and sibling Tools remain live.
                let stream_cancel = std::sync::Arc::new(
                    tool_ctx
                        .cancel
                        .as_ref()
                        .map(|cancel| cancel.child_token())
                        .unwrap_or_default(),
                );
                let mut streaming_ctx = tool_ctx.clone();
                streaming_ctx.cancel = Some(stream_cancel.clone());
                let mut delivery_error = None;
                let (event_tx, mut event_rx) = mpsc::channel(64);
                let mut execution = Box::pin(
                    snapshot
                        .tools
                        .tool_manager
                        .execute_tool_stream_with_context_draining_started_checked(
                            &ctx.tool_name,
                            ctx.params.clone(),
                            &streaming_ctx,
                            Some(event_tx),
                            &authorized_tool,
                            &admission,
                        ),
                );
                let mut stream_open = true;
                let result = loop {
                    tokio::select! {
                        biased;
                        event = event_rx.recv(), if stream_open => {
                            match event {
                                Some(event) => {
                                    if delivery_error.is_none()
                                        && !guarded_stream
                                        && !matches!(event, ToolStreamEvent::Complete(_))
                                        && stream_tx
                                            .send(ToolPipelineEvent::Stream {
                                                call_id: ctx.call_id.clone(),
                                                name: ctx.tool_name.clone(),
                                                event,
                                            })
                                            .await.is_err()
                                    {
                                        delivery_error = Some(ReactError::Other("Tool stream receiver closed".into()));
                                        stream_cancel.cancel();
                                    }
                                }
                                None => stream_open = false,
                            }
                        }
                        result = &mut execution => break result,
                    }
                };
                while let Some(event) = event_rx.recv().await {
                    if delivery_error.is_none()
                        && !guarded_stream
                        && !matches!(event, ToolStreamEvent::Complete(_))
                        && stream_tx
                            .send(ToolPipelineEvent::Stream {
                                call_id: ctx.call_id.clone(),
                                name: ctx.tool_name.clone(),
                                event,
                            })
                            .await
                            .is_err()
                    {
                        delivery_error =
                            Some(ReactError::Other("Tool stream receiver closed".into()));
                        stream_cancel.cancel();
                    }
                }
                // Only the original Manager's completed future/stream may
                // release this owner. Unknown closure takes precedence over a
                // delivery cause; ordinary delivery errors retain their text.
                let result = match result {
                    Err(error @ ReactError::ExecutionNotSettled { .. }) => return Err(error),
                    result => result,
                };
                if let Some(error) = delivery_error {
                    return Err(error);
                }
                result
            } else {
                snapshot
                    .tools
                    .tool_manager
                    .execute_tool_stream_with_context_draining_started_checked(
                        &ctx.tool_name,
                        ctx.params.clone(),
                        &tool_ctx,
                        None,
                        &authorized_tool,
                        &admission,
                    )
                    .await
            }
        } else {
            snapshot
                .tools
                .tool_manager
                .execute_tool_with_context_draining_started_checked(
                    &ctx.tool_name,
                    ctx.params.clone(),
                    &tool_ctx,
                    &authorized_tool,
                    &admission,
                )
                .await
        };

        let denial_kind = admission_denial.load(std::sync::atomic::Ordering::Acquire);
        let denial = match denial_kind {
            1 | 2 => Some(read_only_surface_denial(&ctx.tool_name, denial_kind == 1)),
            _ => None,
        };
        if let Some((reason, source)) = denial.as_ref() {
            snapshot
                .record_permission_decision(
                    &ctx.tool_name,
                    &PermissionDecision::Deny {
                        reason: reason.clone(),
                    },
                    source,
                )
                .await;
        }

        let may_have_side_effects =
            authorized_tool.risk_level() != crate::tools::ToolRiskLevel::ReadOnly;
        let result = match execution_result {
            Ok(r) => r,
            Err(error @ ReactError::ExecutionNotSettled { .. }) => return Err(error),
            Err(e) => {
                let err_msg = e.to_string();
                let failure = crate::tools::ToolFailure::from_error(&e, may_have_side_effects);
                if matches!(
                    failure.category,
                    crate::tools::ToolFailureCategory::Cancelled
                        | crate::tools::ToolFailureCategory::Timeout
                ) && failure.side_effect == crate::tools::ToolSideEffect::Possible
                {
                    ctx.interrupted_execution_error = Some(e);
                }
                ToolResult {
                    kind: echo_core::tools::ToolResultKind::StructuredError {
                        error_code: "tool_execution_failed".into(),
                    },
                    success: false,
                    output: String::new(),
                    error: Some(err_msg),
                    failure: Some(failure),
                    data: None,
                    truncated: false,
                    mime_type: None,
                    artifact: None,
                    metadata: std::collections::HashMap::new(),
                    effects: Vec::new(),
                    model_content: Vec::new(),
                }
            }
        };

        ctx.duration_ms = u64::try_from(execution_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        #[cfg(feature = "telemetry")]
        {
            crate::telemetry::Metrics::record_tool_execution(
                &ctx.tool_name,
                if result.success { "success" } else { "error" },
            );
            crate::telemetry::Metrics::record_tool_latency(
                &ctx.tool_name,
                execution_start.elapsed().as_secs_f64() * 1000.0,
            );
        }
        ctx.result = Some(result.clone());
        snapshot.record_memory_tool_result(&ctx.tool_name, &ctx.input, &result);

        // A late policy denial remains blocked and unavailable while its
        // failed result still flows through terminal observation stages.
        if let Some((reason, _)) = denial {
            ctx.block(
                crate::tools::ToolFailureCategory::Unavailable,
                reason.clone(),
            );
            let block_failure = ctx.block_failure.clone();
            if let Some(result) = ctx.result.as_mut() {
                result.success = false;
                result.error = Some(reason);
                result.failure = block_failure;
            }
        }

        // Confirmed effects belong to the tool, not post-use presentation.
        // Persist them before a hook can stall or reject the returned result.
        for effect in &result.effects {
            snapshot
                .record_tool_effect(effect, &ctx.tool_name, &ctx.call_id)
                .await;
        }

        // The resolved path is a tool-owned fact; model arguments may be
        // relative or rewritten and cannot establish a successful read.
        if result.success {
            for effect in &result.effects {
                if let echo_core::tools::ToolEffect::FileRead { path } = effect {
                    if snapshot.config.force_read_before_edit {
                        match snapshot
                            .resolve_file_tracking_path(
                                authorized_tool.clone(),
                                path,
                                &ctx.params,
                                &tool_ctx,
                            )
                            .await
                        {
                            Ok((source, _)) => snapshot.record_file_read(path, source),
                            Err(error) => {
                                // effect/结果是已确认事实，缺授权source不能把它抹成工具失败。
                                tracing::warn!(tool = %ctx.tool_name, "File read source proof unavailable: {error}");
                                snapshot.record_file_read_observation(path, None);
                            }
                        }
                    } else {
                        // flag关闭只保诊断观察，不调用默认Unsupported或猜来源来加新gate。
                        snapshot.record_file_read_observation(path, None);
                    }
                }
            }
        }

        Ok(())
    }
}

/// Runs PostToolUse or PostToolUseFailure hooks according to the tool result.
pub struct PostToolUseHookStage;

#[async_trait]
impl PipelineStage for PostToolUseHookStage {
    fn name(&self) -> &str {
        "post_tool_use_hook"
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        let hook_reg = {
            let guard = snapshot.tools.hook_registry.read().await;
            if guard.is_empty() {
                return Ok(());
            }
            guard.clone()
        };
        let Some(tool_result) = ctx.result.as_ref() else {
            return Ok(());
        };
        let post_result = if tool_result.success {
            hook_reg
                .run_post_tool_use(
                    &ctx.tool_name,
                    &ctx.input,
                    &tool_result.output,
                    snapshot.config.session_id.as_deref().unwrap_or(""),
                )
                .await
        } else {
            let error = tool_result
                .error
                .as_deref()
                .filter(|value| !value.is_empty())
                .unwrap_or(&tool_result.output);
            hook_reg
                .run_post_tool_use_failure(
                    &ctx.tool_name,
                    &ctx.input,
                    error,
                    snapshot.config.session_id.as_deref().unwrap_or(""),
                )
                .await
        };
        ctx.hook_messages.post = post_result.messages;
        if post_result.block {
            let reason = post_result.block_reason.unwrap_or_else(|| {
                format!("Tool {} output blocked by post-use hook", ctx.tool_name)
            });
            // The policy rejected an already executed call, not the execution
            // itself. Keep its output/artifact and recovery facts for settlement.
            let mut failure = tool_result.failure.clone().unwrap_or_else(|| {
                crate::tools::ToolFailure::new(crate::tools::ToolFailureCategory::PartialSideEffect)
            });
            if tool_result.success {
                failure = failure.with_postcondition(
                    "Tool execution succeeded before the post-use hook rejected the result",
                );
            }
            ctx.blocked = true;
            ctx.block_reason = Some(reason.clone());
            ctx.block_failure = Some(failure.clone());
            if let Some(result) = ctx.result.as_mut() {
                result.success = false;
                result.error = Some(reason);
                result.failure = Some(failure);
            }
        }
        Ok(())
    }
}

/// Runs output guard checks.
pub struct OutputGuardStage;

#[async_trait]
impl PipelineStage for OutputGuardStage {
    fn name(&self) -> &str {
        "output_guard"
    }

    fn runs_after_block(&self) -> bool {
        true
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        let Some(result) = ctx.result.as_ref() else {
            return Ok(());
        };
        let raw_output = result.output.clone();
        let raw_error = result.error.clone();
        let raw_idempotency_key = result
            .failure
            .as_ref()
            .and_then(|failure| failure.idempotency_key.clone());
        let raw_postcondition = result
            .failure
            .as_ref()
            .and_then(|failure| failure.postcondition.clone());
        let error_only = !result.success && raw_output.is_empty();
        let guard_configured = snapshot.guard.guard_manager.is_some();
        let metadata_has_content = !result.metadata.is_empty();
        let kind_has_content = matches!(
            result.kind,
            echo_core::tools::ToolResultKind::Image { .. }
                | echo_core::tools::ToolResultKind::Table { .. }
                | echo_core::tools::ToolResultKind::Diff { .. }
                | echo_core::tools::ToolResultKind::FileReference { .. }
                | echo_core::tools::ToolResultKind::SkillActivation { .. }
                | echo_core::tools::ToolResultKind::StructuredError { .. }
        );
        let raw_data = guard_configured
            .then(|| {
                result
                    .data
                    .as_ref()
                    .and_then(|data| serde_json::to_string(data).ok())
            })
            .flatten();
        let data_unserializable = guard_configured && result.data.is_some() && raw_data.is_none();
        let raw_metadata = (guard_configured && metadata_has_content)
            .then(|| serde_json::to_string(&result.metadata).ok())
            .flatten();
        let raw_kind = (guard_configured && kind_has_content)
            .then(|| serde_json::to_string(&result.kind).ok())
            .flatten();
        let raw_mime_type = guard_configured.then(|| result.mime_type.clone()).flatten();

        let guarded_output = if error_only {
            None
        } else {
            snapshot.check_tool_output_guard(&raw_output).await
        };
        let guarded_error = match raw_error.as_deref() {
            Some(error) if error == raw_output => guarded_output.clone(),
            Some(error) => snapshot.check_tool_output_guard(error).await,
            None => None,
        };
        let guarded_data = match raw_data.as_deref() {
            Some(data) => snapshot.check_tool_output_guard(data).await,
            None => None,
        };
        let guarded_metadata = match raw_metadata.as_deref() {
            Some(metadata) => snapshot.check_tool_output_guard(metadata).await,
            None => None,
        };
        let guarded_kind = match raw_kind.as_deref() {
            Some(kind) => snapshot.check_tool_output_guard(kind).await,
            None => None,
        };
        let guarded_mime_type = match raw_mime_type.as_deref() {
            Some(mime_type) => snapshot.check_tool_output_guard(mime_type).await,
            None => None,
        };
        let guarded_idempotency_key = if guard_configured {
            match raw_idempotency_key.as_deref() {
                Some(key) => snapshot.check_tool_output_guard(key).await,
                None => None,
            }
        } else {
            None
        };
        let guarded_postcondition = if guard_configured {
            match raw_postcondition.as_deref() {
                Some(postcondition) => snapshot.check_tool_output_guard(postcondition).await,
                None => None,
            }
        } else {
            None
        };
        let content_replaced = guarded_output.is_some()
            || guarded_error.is_some()
            || guarded_data.is_some()
            || guarded_metadata.is_some()
            || guarded_kind.is_some()
            || guarded_mime_type.is_some()
            || data_unserializable
            || (guard_configured && metadata_has_content && raw_metadata.is_none())
            || (guard_configured && kind_has_content && raw_kind.is_none());

        if let Some(output) = guarded_output {
            ctx.output = Some(output);
        }
        if let Some(error) = raw_error {
            let diagnostic = guarded_error.unwrap_or(error);
            if error_only {
                ctx.audit_error_output = Some(diagnostic.clone());
            }
            // Both output and error are caller-visible; filtering only one
            // leaves ToolError, callbacks, and transcript with raw content.
            if let Some(result) = ctx.result.as_mut() {
                result.error = Some(diagnostic);
            }
        }
        if ctx.output.is_none()
            && let Some(data_projection) = guarded_data
        {
            ctx.output = Some(data_projection);
        }
        if guard_configured && let Some(result) = ctx.result.as_mut() {
            // Image URLs/data URLs may describe opaque pixels; a text guard
            // cannot approve the image payload. A pre-guard artifact can
            // likewise refer to bytes beyond the checked inline text.
            let had_rich_content = !result.model_content.is_empty();
            result.model_content.clear();
            result.artifact = None;
            if had_rich_content {
                result.mime_type = None;
            }
            if matches!(
                result.kind,
                echo_core::tools::ToolResultKind::Image { .. }
                    | echo_core::tools::ToolResultKind::FileReference { .. }
            ) {
                result.kind = echo_core::tools::ToolResultKind::Text;
            }
        }
        if content_replaced && let Some(result) = ctx.result.as_mut() {
            // A textual guard decision cannot attest to parallel structured
            // or rich payloads. Keep typed execution facts, retire alternate
            // renderable projections and their stale artifact capability.
            if !matches!(
                result.kind,
                echo_core::tools::ToolResultKind::CommandOutput { .. }
            ) {
                result.kind = echo_core::tools::ToolResultKind::Text;
            }
            result.data = None;
            result.model_content.clear();
            result.mime_type = None;
            result.artifact = None;
            result.metadata.clear();
        }
        if let Some(failure) = ctx
            .result
            .as_mut()
            .and_then(|result| result.failure.as_mut())
        {
            // A changed key is no longer the tool's true retry identity.
            // Removing it also prevents accidental automatic replay.
            if guarded_idempotency_key.is_some() {
                failure.idempotency_key = None;
            }
            if let Some(postcondition) = guarded_postcondition {
                failure.postcondition = Some(postcondition);
            }
        }
        if ctx.blocked {
            // A post-use hook reason may quote raw tool output. Once its
            // error has been guarded, that error owns caller and telemetry
            // failure text; the pre-guard reason must not escape separately.
            if let Some(error) = ctx.result.as_ref().and_then(|result| result.error.clone()) {
                ctx.block_reason = Some(error);
            } else if let Some(raw_reason) = ctx.block_reason.as_deref() {
                ctx.block_reason = Some(
                    snapshot
                        .check_tool_output_guard(raw_reason)
                        .await
                        .unwrap_or_else(|| raw_reason.to_string()),
                );
            }
            if let Some(failure) = ctx
                .result
                .as_ref()
                .and_then(|result| result.failure.clone())
            {
                ctx.block_failure = Some(failure);
            }
        }
        Ok(())
    }
}

/// Truncates tool output based on token budget.
pub struct TruncationStage;

#[async_trait]
impl PipelineStage for TruncationStage {
    fn name(&self) -> &str {
        "truncation"
    }

    fn runs_after_block(&self) -> bool {
        true
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        let raw = ctx
            .output
            .as_deref()
            .or_else(|| ctx.result.as_ref().map(|r| r.output.as_str()))
            .unwrap_or("");
        let existing_artifact = ctx
            .result
            .as_ref()
            .and_then(|result| result.artifact.clone());
        let processed = snapshot.process_tool_output_for_call(
            raw.to_string(),
            &ctx.call_id,
            &ctx.tool_name,
            existing_artifact,
        );
        if let Some(result) = ctx.result.as_mut() {
            result.truncated = result.truncated || processed.truncated;
            result.artifact = processed.artifact;
            result.metadata.extend(processed.metadata);
            snapshot.tools.tool_manager.record_tool_result(
                &ctx.tool_name,
                result,
                processed.output.len(),
                ctx.duration_ms,
            );
        }
        ctx.output = Some(processed.output);
        Ok(())
    }
}

/// Fires callbacks (on_tool_start, on_tool_end, on_tool_error).
pub struct CallbackStage {
    phase: CallbackPhase,
}

pub enum CallbackPhase {
    Start,
    End,
}

impl CallbackStage {
    pub const START: Self = Self {
        phase: CallbackPhase::Start,
    };
    pub const END: Self = Self {
        phase: CallbackPhase::End,
    };
}

#[async_trait]
impl PipelineStage for CallbackStage {
    fn name(&self) -> &str {
        match self.phase {
            CallbackPhase::Start => "callback_start",
            CallbackPhase::End => "callback_end",
        }
    }

    // CallbackEnd is the caller's terminal observation: it must fire with the
    // real outcome even when a post-effect block occurred (#102).
    fn runs_after_block(&self) -> bool {
        matches!(self.phase, CallbackPhase::End)
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        let agent_name = &snapshot.config.agent_name;
        for cb in &snapshot.config.callbacks {
            match self.phase {
                CallbackPhase::Start => {
                    cb.on_tool_start_with_id(agent_name, &ctx.call_id, &ctx.tool_name, &ctx.input)
                        .await;
                }
                CallbackPhase::End => {
                    let output = ctx
                        .output
                        .as_deref()
                        .or_else(|| ctx.result.as_ref().map(|r| r.output.as_str()))
                        .unwrap_or("");
                    // A typed cancellation/timeout before a tool result is an
                    // interrupted attempt, not a completed tool failure.
                    let failure = ctx.result.as_ref().filter(|result| !result.success);
                    if let Some(result) = failure {
                        if let Some(interruption) = ctx.interrupted_execution_error.as_ref() {
                            let terminal_message = result.error.as_deref().unwrap_or(output);
                            let rewritten = (terminal_message != interruption.to_string())
                                .then(|| ReactError::Other(terminal_message.to_string()));
                            let error = rewritten.as_ref().unwrap_or(interruption);
                            cb.on_tool_interrupted_with_id(
                                agent_name,
                                &ctx.call_id,
                                &ctx.tool_name,
                                &ctx.input,
                                error,
                            )
                            .await;
                        } else {
                            let error = ReactError::Other(
                                result.error.clone().unwrap_or_else(|| output.to_string()),
                            );
                            cb.on_tool_error_with_id(
                                agent_name,
                                &ctx.call_id,
                                &ctx.tool_name,
                                &error,
                            )
                            .await;
                        }
                    } else {
                        cb.on_tool_end_with_id(agent_name, &ctx.call_id, &ctx.tool_name, output)
                            .await;
                    }
                }
            }
        }
        if matches!(self.phase, CallbackPhase::Start) {
            ctx.callback_started = true;
        }
        Ok(())
    }
}

/// Records trace events for tool results/errors.
pub struct TraceRecordingStage;

#[async_trait]
impl PipelineStage for TraceRecordingStage {
    fn name(&self) -> &str {
        "trace_recording"
    }

    // A blocked call may already have produced an external effect; the trace
    // must still record the actual result (and ToolError for failures).
    fn runs_after_block(&self) -> bool {
        true
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        if let Some(ref result) = ctx.result {
            // Always record ToolResult — success determines the outcome.
            // ToolError is additionally recorded for failure details.
            snapshot
                .record_event(crate::trace::RunEvent::ToolResult {
                    call_id: ctx.call_id.clone(),
                    name: ctx.tool_name.clone(),
                    success: result.success,
                    output_preview: Some(
                        ctx.output
                            .as_deref()
                            .unwrap_or(&result.output)
                            .chars()
                            .take(200)
                            .collect(),
                    ),
                    output_truncated: result.truncated,
                    duration_ms: ctx.duration_ms,
                    original_bytes: metadata_u64(result, "original_bytes"),
                    returned_bytes: metadata_u64(result, "returned_bytes"),
                    estimated_tokens: metadata_usize(result, "estimated_tokens"),
                    output_handling: result.metadata.get("output_handling").cloned(),
                    artifact: result.artifact.clone(),
                })
                .await;
            if !result.success {
                snapshot
                    .record_event(crate::trace::RunEvent::ToolError {
                        call_id: ctx.call_id.clone(),
                        name: ctx.tool_name.clone(),
                        message: result.error.clone().unwrap_or_default(),
                        failure: result.failure.clone(),
                    })
                    .await;
            }
        }
        Ok(())
    }
}

fn metadata_u64(result: &crate::tools::ToolResult, key: &str) -> u64 {
    result
        .metadata
        .get(key)
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
}

fn metadata_usize(result: &crate::tools::ToolResult, key: &str) -> usize {
    result
        .metadata
        .get(key)
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0)
}

// ── ToolExecutionPipeline ──────────────────────────────────────────

/// Composable pipeline for tool execution stages.
///
/// # Example
///
/// ```rust,ignore
/// let pipeline = ToolExecutionPipeline::default();
/// let mut ctx = ToolExecutionContext { ... };
/// pipeline.run(&mut ctx, &agent).await?;
/// ```
pub struct ToolExecutionPipeline {
    stages: Vec<Box<dyn PipelineStage>>,
}

impl ToolExecutionPipeline {
    /// Build a pipeline with all standard stages in the correct order.
    pub fn default_pipeline() -> Self {
        Self {
            stages: vec![
                Box::new(InterventionStage),
                Box::new(ToolVisibilityStage),
                Box::new(PlanModeStage),
                Box::new(PreToolUseHookStage),
                Box::new(PermissionStage),
                Box::new(ReadBeforeEditStage),
                Box::new(SkillPermissionStage),
                Box::new(ToolInputGuardStage),
                Box::new(InvocationStage),
                Box::new(CallbackStage::START),
                Box::new(ExecuteStage),
                Box::new(PostToolUseHookStage),
                Box::new(OutputGuardStage),
                Box::new(TruncationStage),
                Box::new(TraceRecordingStage),
                Box::new(AuditStage),
                Box::new(CallbackStage::END),
            ],
        }
    }

    /// Run all stages in order. Short-circuits if `ctx.blocked` is set.
    pub(crate) async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        for (index, stage) in self.stages.iter().enumerate() {
            if ctx.blocked && !stage.runs_after_block() {
                ctx.emit_invocation().await?;
                debug!(
                    agent = %snapshot.config.agent_name,
                    stage = stage.name(),
                    reason = ?ctx.block_reason,
                    "Pipeline stage skipped (blocked)"
                );
                if ctx.result.is_none() {
                    break;
                }
                continue;
            }
            debug!(
                agent = %snapshot.config.agent_name,
                stage = stage.name(),
                tool = %ctx.tool_name,
                "Pipeline stage running"
            );
            if let Err(error) = stage.run(ctx, snapshot).await {
                if matches!(&error, ReactError::ExecutionNotSettled { .. }) {
                    return Err(error);
                }
                ctx.emit_invocation().await?;
                if ctx.callback_started {
                    let message = error.to_string();
                    let failure =
                        crate::tools::ToolFailure::from_error(&error, ctx.execution_started);
                    if let Some(result) = ctx.result.as_mut() {
                        result.success = false;
                        result.error = Some(message.clone());
                        result.failure = Some(failure);
                    } else {
                        ctx.result = Some(crate::tools::ToolResult {
                            kind: echo_core::tools::ToolResultKind::StructuredError {
                                error_code: "tool_pipeline_failed".to_string(),
                            },
                            success: false,
                            output: String::new(),
                            error: Some(message),
                            failure: Some(failure),
                            data: None,
                            truncated: false,
                            mime_type: None,
                            artifact: None,
                            metadata: std::collections::HashMap::new(),
                            effects: Vec::new(),
                            model_content: Vec::new(),
                        });
                    }
                    ctx.blocked = true;
                    for remaining in self.stages.iter().skip(index.saturating_add(1)) {
                        if remaining.runs_after_block() {
                            remaining.run(ctx, snapshot).await?;
                        }
                    }
                    return Ok(());
                }
                return Err(error);
            }
        }
        Ok(())
    }
}

// ── PlanModeStage ──────────────────────────────────────────────────

fn read_only_surface_denial(tool_name: &str, plan_mode: bool) -> (String, &'static str) {
    if plan_mode {
        (
            format!(
                "Plan mode: '{tool_name}' is blocked. Read and analyze only. Use /plan off to enable writes."
            ),
            "plan_mode",
        )
    } else {
        (
            format!("Tool '{tool_name}' is blocked by the read-only Agent"),
            "readonly_tools",
        )
    }
}

/// In plan mode or a read-only Agent, only locally classified read-only tools may execute.
pub struct PlanModeStage;

#[async_trait]
impl PipelineStage for PlanModeStage {
    fn name(&self) -> &str {
        "plan_mode"
    }

    async fn run(
        &self,
        ctx: &mut ToolExecutionContext,
        snapshot: &crate::agent::snapshot::AgentRunSnapshot,
    ) -> Result<()> {
        let plan_mode = ctx.plan_mode || snapshot.tools.is_plan_mode();
        if !plan_mode && !snapshot.tools.readonly_tools {
            return Ok(());
        }
        if !snapshot.tools.is_tool_read_only(&ctx.tool_name) {
            let (reason, source) = read_only_surface_denial(&ctx.tool_name, plan_mode);
            snapshot
                .record_permission_decision(
                    &ctx.tool_name,
                    &PermissionDecision::Deny {
                        reason: reason.clone(),
                    },
                    source,
                )
                .await;
            ctx.block(crate::tools::ToolFailureCategory::Unavailable, reason);
        }
        Ok(())
    }
}

impl Default for ToolExecutionPipeline {
    fn default() -> Self {
        Self::default_pipeline()
    }
}

// ── Helpers ────────────────────────────────────────────────────────

fn extract_path_params(tool_name: &str, params: &ToolParameters) -> Vec<String> {
    if tool_name == "apply_patch" {
        #[cfg(feature = "files")]
        return params
            .get("patch")
            .and_then(Value::as_str)
            .and_then(|patch| echo_tools::files::apply_patch::existing_file_paths(patch).ok())
            .unwrap_or_default();
        #[cfg(not(feature = "files"))]
        return Vec::new();
    }
    params
        .get("path")
        .or_else(|| params.get("file_path"))
        .and_then(Value::as_str)
        .map(|path| vec![path.to_string()])
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "files")]
    mod performance_baseline {
        use super::*;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/tool_output_baseline.rs"
        ));
    }
    use super::*;
    use crate::agent::AgentEvent;
    use echo_core::tools::{InvocationResourceGuard, Tool, ToolContext, ToolOutputChannel};
    use futures::Stream;
    use std::collections::HashMap;
    use std::pin::Pin;
    use std::sync::Arc;

    #[test]
    fn test_is_write_tool() {
        assert!(is_write_tool("apply_patch"));
        assert!(is_write_tool("write_file"));
        assert!(!is_write_tool("read_file"));
    }

    #[test]
    fn test_extract_write_path_param() {
        let params = vec![("path".to_string(), Value::String("src/main.rs".to_string()))]
            .into_iter()
            .collect();
        assert_eq!(
            extract_path_params("write_file", &params),
            vec!["src/main.rs".to_string()]
        );
    }

    #[cfg(feature = "files")]
    #[test]
    fn test_extract_apply_patch_paths() {
        let patch_params = HashMap::from([(
            "patch".to_string(),
            Value::String(
                "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-old\n+new\n*** Delete File: stale.txt\n*** End Patch"
                    .to_string(),
            ),
        )]);
        assert_eq!(
            extract_path_params("apply_patch", &patch_params),
            vec!["src/lib.rs".to_string(), "stale.txt".to_string()]
        );
    }

    struct InterleavingTool;

    struct InvalidResultTool;

    struct FailedOutputTool;

    struct ErrorOnlyTool;

    struct StructuredRichTool;

    impl Tool for StructuredRichTool {
        fn name(&self) -> &str {
            "structured_rich"
        }

        fn description(&self) -> &str {
            "returns several projections of one guarded tool result"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<ToolResult>> {
            Box::pin(async {
                Ok(ToolResult::success_with_kind(
                    echo_core::tools::ToolResultKind::Table {
                        columns: vec!["payload".to_string()],
                        rows: vec![vec!["raw-secret".to_string()]],
                    },
                    "safe summary",
                )
                .with_data(serde_json::json!({"payload": "raw-secret"}))
                .with_model_content(echo_core::tools::ToolResultContent::ImageUrl {
                    url: "data:image/png;base64,raw-secret".to_string(),
                    detail: None,
                })
                .with_meta("payload", "raw-secret")
                .with_mime_type("image/raw-secret")
                .with_effect(echo_core::tools::ToolEffect::FileEdit {
                    path: "src/structured-rich.rs".to_string(),
                }))
            })
        }
    }

    struct OutputAndErrorTool;

    struct PartialFailureTool;

    impl Tool for PartialFailureTool {
        fn name(&self) -> &str {
            "partial_failure"
        }

        fn description(&self) -> &str {
            "returns typed recovery facts and free-text verification hints"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<ToolResult>> {
            Box::pin(async {
                let failure = crate::tools::ToolFailure::new(
                    crate::tools::ToolFailureCategory::PartialSideEffect,
                )
                .with_idempotency_key("raw-secret-idempotency")
                .with_postcondition("verify /private/raw-secret-path before retry");
                Ok(ToolResult::failure(
                    crate::tools::ToolFailureCategory::PartialSideEffect,
                    "safe failure summary",
                )
                .with_output("safe output summary")
                .with_failure(failure)
                .with_effect(echo_core::tools::ToolEffect::FileEdit {
                    path: "src/partial-failure.rs".to_string(),
                }))
            })
        }
    }

    impl Tool for OutputAndErrorTool {
        fn name(&self) -> &str {
            "output_and_error"
        }

        fn description(&self) -> &str {
            "returns independent output and error diagnostics"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<ToolResult>> {
            Box::pin(async {
                Ok(ToolResult::error("raw-secret-error")
                    .with_output("raw-secret-output")
                    .with_effect(echo_core::tools::ToolEffect::FileEdit {
                        path: "src/output-error.rs".to_string(),
                    }))
            })
        }
    }

    impl Tool for ErrorOnlyTool {
        fn name(&self) -> &str {
            "error_only"
        }

        fn description(&self) -> &str {
            "returns a sensitive error without tool output"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<ToolResult>> {
            Box::pin(async {
                Ok(ToolResult::error("Bearer sensitive-token").with_effect(
                    echo_core::tools::ToolEffect::FileEdit {
                        path: "src/error-only.rs".to_string(),
                    },
                ))
            })
        }
    }

    impl Tool for FailedOutputTool {
        fn name(&self) -> &str {
            "failed_output"
        }

        fn description(&self) -> &str {
            "returns an unsuccessful result with output"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<ToolResult>> {
            Box::pin(async {
                Ok(ToolResult::failure(
                    crate::tools::ToolFailureCategory::Permanent,
                    "execution failed",
                )
                .with_output("sensitive raw output"))
            })
        }
    }

    struct ResourceGuardStreamingTool {
        observed_guard_count: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Tool for InvalidResultTool {
        fn name(&self) -> &str {
            "invalid_result"
        }

        fn description(&self) -> &str {
            "returns a classified unsuccessful result"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<ToolResult>> {
            Box::pin(async {
                Ok(ToolResult::failure(
                    crate::tools::ToolFailureCategory::InvalidArguments,
                    "missing query",
                ))
            })
        }

        fn permissions(&self) -> Vec<echo_core::tools::permission::ToolPermission> {
            vec![echo_core::tools::permission::ToolPermission::Execute]
        }
    }

    impl Tool for InterleavingTool {
        fn name(&self) -> &str {
            "interleaving"
        }

        fn description(&self) -> &str {
            "test stream interleaving"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<ToolResult>> {
            Box::pin(async { Ok(ToolResult::success("unused")) })
        }

        fn execute_stream_with_context<'a>(
            &'a self,
            params: ToolParameters,
            _ctx: &ToolContext,
        ) -> futures::future::BoxFuture<
            'a,
            crate::error::Result<Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>>,
        > {
            Box::pin(async move {
                let label = params
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let initial_delay = params
                    .get("initial_delay")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let finish_delay = params
                    .get("finish_delay")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let events = futures::stream::unfold(
                    (0_u8, label, initial_delay, finish_delay),
                    |(state, label, initial_delay, finish_delay)| async move {
                        match state {
                            0 => {
                                tokio::time::sleep(std::time::Duration::from_millis(initial_delay))
                                    .await;
                                Some((
                                    ToolStreamEvent::Output {
                                        channel: ToolOutputChannel::Stdout,
                                        chunk: format!("{label}-1"),
                                    },
                                    (1, label, initial_delay, finish_delay),
                                ))
                            }
                            1 => {
                                tokio::time::sleep(std::time::Duration::from_millis(finish_delay))
                                    .await;
                                Some((
                                    ToolStreamEvent::Output {
                                        channel: ToolOutputChannel::Stdout,
                                        chunk: format!("{label}-2"),
                                    },
                                    (2, label, initial_delay, finish_delay),
                                ))
                            }
                            2 => Some((
                                ToolStreamEvent::Complete(ToolResult::success(label.clone())),
                                (3, label, initial_delay, finish_delay),
                            )),
                            _ => None,
                        }
                    },
                );
                Ok(Box::pin(events) as Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>)
            })
        }

        fn supports_streaming(&self) -> bool {
            true
        }
    }

    impl Tool for ResourceGuardStreamingTool {
        fn name(&self) -> &str {
            "resource_guard_stream"
        }

        fn description(&self) -> &str {
            "captures invocation resource guards on the streaming path"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<ToolResult>> {
            Box::pin(async { Ok(ToolResult::success("fallback")) })
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn execute_stream_with_context<'a>(
            &'a self,
            _parameters: ToolParameters,
            context: &ToolContext,
        ) -> futures::future::BoxFuture<
            'a,
            crate::error::Result<Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>>,
        > {
            self.observed_guard_count.store(
                context.resource_guards.len(),
                std::sync::atomic::Ordering::SeqCst,
            );
            Box::pin(async {
                Ok(Box::pin(futures::stream::iter([ToolStreamEvent::Complete(
                    ToolResult::success("streamed"),
                )]))
                    as Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send>>)
            })
        }
    }

    fn streaming_context(
        call_id: &str,
        label: &str,
        initial_delay: u64,
        finish_delay: u64,
        stream_tx: mpsc::Sender<ToolPipelineEvent>,
    ) -> ToolExecutionContext {
        let input = serde_json::json!({
            "label": label,
            "initial_delay": initial_delay,
            "finish_delay": finish_delay,
        });
        let params = match &input {
            Value::Object(map) => map.clone().into_iter().collect(),
            _ => ToolParameters::new(),
        };
        ToolExecutionContext {
            call_id: call_id.to_string(),
            requested_tool_name: "interleaving".to_string(),
            requested_input: input.clone(),
            tool_name: "interleaving".to_string(),
            params,
            input,
            hook_messages: HookMessageBatches::default(),
            result: None,
            output: None,
            audit_error_output: None,
            blocked: false,
            block_reason: None,
            block_failure: None,
            duration_ms: 0,
            plan_mode: false,
            permission_decision: None,
            approval_receipt: None,
            authorized_tool: None,
            permission_mode_override: None,
            rewrites: Vec::new(),
            invocation_emitted: false,
            callback_started: false,
            execution_started: false,
            interrupted_execution_error: None,
            stream_tx: Some(stream_tx),
        }
    }

    fn completed_context(output: String) -> ToolExecutionContext {
        ToolExecutionContext {
            call_id: "call-output-budget".to_string(),
            requested_tool_name: "shell".to_string(),
            requested_input: serde_json::json!({}),
            tool_name: "shell".to_string(),
            params: ToolParameters::new(),
            input: serde_json::json!({}),
            hook_messages: HookMessageBatches::default(),
            result: Some(ToolResult::success(output)),
            output: None,
            audit_error_output: None,
            blocked: false,
            block_reason: None,
            block_failure: None,
            duration_ms: 0,
            plan_mode: false,
            permission_decision: None,
            approval_receipt: None,
            authorized_tool: None,
            permission_mode_override: None,
            rewrites: Vec::new(),
            invocation_emitted: false,
            callback_started: false,
            execution_started: false,
            interrupted_execution_error: None,
            stream_tx: None,
        }
    }

    #[cfg(feature = "web")]
    #[tokio::test]
    async fn react_tool_pipeline_preserves_web_remote_failure_for_the_caller() -> Result<()> {
        use echo_core::tools::{ToolFailure, ToolFailureCategory};
        use echo_tools::web::providers::{SearchProvider, SearchResult};

        struct AuthenticationFailure;
        #[async_trait]
        impl SearchProvider for AuthenticationFailure {
            fn name(&self) -> &str {
                "typed-authentication-fixture"
            }
            async fn search(&self, _query: &str, _max_results: usize) -> Result<Vec<SearchResult>> {
                Err(echo_core::error::ToolError::RemoteFailure {
                    tool: "web_search".to_string(),
                    message: "authentication failed".to_string(),
                    http_status: Some(401),
                    failure: Box::new(ToolFailure::new(ToolFailureCategory::Permanent)),
                }
                .into())
            }
        }

        let config = crate::agent::AgentConfig::new("test-model", "remote-projection", "test")
            .permission_mode(PermissionMode::BypassPermissions);
        let mut agent = crate::agent::ReactAgent::new(config);
        agent.add_tool(Box::new(echo_tools::web::WebSearchTool::new(Box::new(
            AuthenticationFailure,
        ))));
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let input = serde_json::json!({"query":"fixture"});
        let params = ToolParameters::from([("query".to_string(), serde_json::json!("fixture"))]);
        let failure = snapshot
            .execute_tool_with_policy(
                "remote-projection".to_string(),
                "web_search",
                &params,
                &input,
                None,
            )
            .await
            .err()
            .ok_or_else(|| {
                ReactError::Other("failed Web tool returned pipeline success".to_string())
            })?;
        let outcome = failure.result.as_ref().ok_or_else(|| {
            ReactError::Other("pipeline lost its failed Web ToolResult".to_string())
        })?;
        assert!(!outcome.success);
        assert_eq!(
            outcome.failure.as_ref().map(|failure| failure.category),
            Some(ToolFailureCategory::Permanent)
        );
        assert_eq!(
            outcome.metadata.get("http_status").map(String::as_str),
            Some("401")
        );
        assert!(
            outcome
                .error
                .as_deref()
                .is_some_and(|message| message.contains("authentication failed"))
        );
        Ok(())
    }

    struct HookApprovalProbe {
        executions: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Tool for HookApprovalProbe {
        fn name(&self) -> &str {
            "hook_approval_probe"
        }

        fn description(&self) -> &str {
            "counts actual execution after hook approval"
        }

        fn parameters(&self) -> Value {
            serde_json::json!({"type": "object"})
        }

        fn permissions(&self) -> Vec<echo_core::tools::permission::ToolPermission> {
            vec![echo_core::tools::permission::ToolPermission::Read]
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
            Box::pin(async move {
                self.executions
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ToolResult::success("executed"))
            })
        }
    }

    async fn install_explicit_approval_hook(
        agent: &crate::agent::ReactAgent,
        event: crate::skills::hooks::HookEvent,
        decision: PermissionDecision,
    ) {
        agent.hook_registry().write().await.set_programmatic_hook(
            "explicit-approval",
            &[event],
            Arc::new(move |_| {
                let decision = decision.clone();
                Box::pin(async move {
                    echo_core::hooks::HookResult {
                        permission_decision: Some(decision),
                        ..Default::default()
                    }
                })
            }),
        );
    }

    #[cfg(feature = "human-loop")]
    #[derive(Default)]
    struct BeforeEffectObservation {
        calls: std::sync::Mutex<Vec<(Option<String>, ToolInvocation, bool)>>,
    }

    #[cfg(feature = "human-loop")]
    impl echo_core::tools::ToolExecutionScope for BeforeEffectObservation {
        fn before_effect<'a>(
            &'a self,
            context: &'a ToolContext,
            invocation: &'a ToolInvocation,
        ) -> futures::future::BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push((
                    context.call_id.clone(),
                    invocation.clone(),
                    context
                        .approval_receipt
                        .as_ref()
                        .is_some_and(|receipt| receipt.matches(&invocation.name, &invocation.args)),
                ));
                Ok(())
            })
        }
        fn scope<'a>(
            &'a self,
            _: &'a ToolContext,
            future: futures::future::BoxFuture<'a, Result<ToolResult>>,
        ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
            future
        }
    }

    #[cfg(feature = "human-loop")]
    struct ObservedApprovalProvider {
        requests: mpsc::UnboundedSender<(
            crate::human_loop::HumanLoopRequest,
            tokio::sync::oneshot::Sender<crate::human_loop::HumanLoopResponse>,
        )>,
    }

    #[cfg(feature = "human-loop")]
    impl crate::human_loop::HumanLoopProvider for ObservedApprovalProvider {
        fn request(
            &self,
            request: crate::human_loop::HumanLoopRequest,
        ) -> futures::future::BoxFuture<'_, Result<crate::human_loop::HumanLoopResponse>> {
            Box::pin(async move {
                let (answer, response) = tokio::sync::oneshot::channel();
                self.requests
                    .send((request, answer))
                    .map_err(|_| ReactError::Other("approval observer disappeared".into()))?;
                response
                    .await
                    .map_err(|_| ReactError::Other("approval responder disappeared".into()))
            })
        }
    }

    #[cfg(feature = "human-loop")]
    #[tokio::test]
    async fn explicit_hook_approval_survives_automatic_allow_on_the_main_path() -> Result<()> {
        use crate::human_loop::{ApprovalScope, HumanLoopResponse, PermissionService};
        use crate::skills::hooks::HookEvent;
        use echo_core::tools::permission::{PermissionRule, RuleMatcher, RuleSource};
        use std::sync::atomic::{AtomicUsize, Ordering};

        for event in [HookEvent::PreToolUse, HookEvent::PermissionRequest] {
            for require_only in [false, true] {
                for policy in ["read", "allow-rule", "cache", "full-auto"] {
                    let executions = Arc::new(AtomicUsize::new(0));
                    let (requests, mut observed) = mpsc::unbounded_channel();
                    let service = Arc::new(
                        PermissionService::from_provider(Arc::new(ObservedApprovalProvider {
                            requests,
                        }))
                        .with_mode(if policy == "full-auto" {
                            PermissionMode::BypassPermissions
                        } else {
                            PermissionMode::Default
                        }),
                    );
                    if policy == "allow-rule" {
                        service
                            .add_rule(PermissionRule::allow(
                                RuleMatcher::Pattern {
                                    pattern: "hook_approval_probe".into(),
                                },
                                RuleSource::Session,
                            ))
                            .await;
                    }
                    let input = serde_json::json!({});
                    if policy == "cache" {
                        service.record_approval(
                            "probe-agent:probe-conversation",
                            "hook_approval_probe",
                            &input,
                            ApprovalScope::SessionTool,
                        );
                    }
                    let agent = crate::agent::ReactAgentBuilder::new()
                        .model("test-model")
                        .name("probe-agent")
                        .conversation_id("probe-conversation")
                        .permission_service(service)
                        .tool(Box::new(HookApprovalProbe {
                            executions: executions.clone(),
                        }))
                        .build()?;
                    install_explicit_approval_hook(
                        &agent,
                        event,
                        if require_only {
                            PermissionDecision::RequireApproval
                        } else {
                            PermissionDecision::Ask {
                                suggestions: vec!["review first 中文".into()],
                            }
                        },
                    )
                    .await;
                    if event == HookEvent::PreToolUse {
                        agent.hook_registry().write().await.set_programmatic_hook(
                            "later-allow",
                            &[HookEvent::PermissionRequest],
                            Arc::new(|_| Box::pin(async { echo_core::hooks::HookResult::allow() })),
                        );
                    }
                    let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
                    let before_effect = Arc::new(BeforeEffectObservation::default());
                    snapshot.tool_execution_scope = Some(before_effect.clone());
                    let params = ToolParameters::new();
                    let call = snapshot.execute_tool_with_policy(
                        "forced-probe".into(),
                        "hook_approval_probe",
                        &params,
                        &input,
                        None,
                    );
                    let respond = async {
                        let (request, answer) = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            observed.recv(),
                        )
                        .await
                        .map_err(|_| ReactError::Other(format!("hook approval skipped: {policy}")))?
                        .ok_or_else(|| ReactError::Other("approval channel closed".into()))?;
                        assert_eq!(executions.load(Ordering::SeqCst), 0);
                        assert!(
                            before_effect.calls.lock().unwrap().is_empty(),
                            "host pre-effect admission must wait for the original HITL decision"
                        );
                        assert_eq!(request.request_id.as_deref(), Some("forced-probe"));
                        assert_eq!(request.session_id.as_deref(), Some("probe-conversation"));
                        assert_eq!(request.agent_name.as_deref(), Some("probe-agent"));
                        if !require_only {
                            assert!(
                                request
                                    .suggestions
                                    .iter()
                                    .any(|s| s.label == "review first 中文")
                            );
                        }
                        answer
                            .send(HumanLoopResponse::Approved)
                            .map_err(|_| ReactError::Other("approval wait ended early".into()))?;
                        Ok::<_, ReactError>(())
                    };
                    let (outcome, answered) = tokio::join!(call, respond);
                    answered?;
                    assert!(outcome.is_ok(), "approved probe failed: {policy}");
                    assert_eq!(executions.load(Ordering::SeqCst), 1);
                    let admitted = before_effect.calls.lock().unwrap();
                    assert_eq!(admitted.len(), 1);
                    assert_eq!(admitted[0].0.as_deref(), Some("forced-probe"));
                    assert_eq!(admitted[0].1.name, "hook_approval_probe");
                    assert!(
                        admitted[0].2,
                        "the original approval receipt must bind final args"
                    );
                }
            }
        }
        Ok(())
    }

    #[cfg(feature = "human-loop")]
    #[tokio::test]
    async fn explicit_hook_approval_settles_provider_responses_without_unapproved_effects()
    -> Result<()> {
        use crate::human_loop::{
            ApprovalScope, HumanLoopResponse, PermissionService, SuggestedAction,
        };
        use crate::skills::hooks::HookEvent;
        use std::sync::atomic::{AtomicUsize, Ordering};

        for response in [
            HumanLoopResponse::Approved,
            HumanLoopResponse::ApprovedWithScope {
                scope: ApprovalScope::SessionTool,
            },
            HumanLoopResponse::ModifiedArgs {
                args: serde_json::json!({"reviewed":true}),
                scope: ApprovalScope::Once,
            },
            HumanLoopResponse::Rejected {
                reason: Some("no".into()),
            },
            HumanLoopResponse::Timeout,
            HumanLoopResponse::Deferred,
        ] {
            let allowed = matches!(
                &response,
                HumanLoopResponse::Approved
                    | HumanLoopResponse::ApprovedWithScope { .. }
                    | HumanLoopResponse::ModifiedArgs { .. }
            );
            let executions = Arc::new(AtomicUsize::new(0));
            let (requests, mut observed) = mpsc::unbounded_channel();
            let agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .permission_service(Arc::new(PermissionService::from_provider(Arc::new(
                    ObservedApprovalProvider { requests },
                ))))
                .tool(Box::new(HookApprovalProbe {
                    executions: executions.clone(),
                }))
                .build()?;
            for (event, label) in [
                (HookEvent::PreToolUse, "first 中文"),
                (HookEvent::PermissionRequest, "second emoji 🔎"),
            ] {
                agent.hook_registry().write().await.set_programmatic_hook(
                    label,
                    &[event],
                    Arc::new(move |_| {
                        Box::pin(
                            async move { echo_core::hooks::HookResult::ask(vec![label.into()]) },
                        )
                    }),
                );
            }
            let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            let before_effect = Arc::new(BeforeEffectObservation::default());
            snapshot.tool_execution_scope = Some(before_effect.clone());
            let expected_final_args = match &response {
                HumanLoopResponse::ModifiedArgs { args, .. } => args.clone(),
                _ => serde_json::json!({}),
            };
            let params = ToolParameters::new();
            let input = serde_json::json!({});
            let run = snapshot.execute_tool_with_policy(
                "response-probe".into(),
                "hook_approval_probe",
                &params,
                &input,
                None,
            );
            let answer = async {
                let (request, answer) =
                    tokio::time::timeout(std::time::Duration::from_secs(2), observed.recv())
                        .await
                        .map_err(|_| ReactError::Other("provider never entered".into()))?
                        .ok_or_else(|| ReactError::Other("provider channel closed".into()))?;
                assert_eq!(executions.load(Ordering::SeqCst), 0);
                assert!(
                    before_effect.calls.lock().unwrap().is_empty(),
                    "HITL must finish before durable effect admission"
                );
                let labels: Vec<_> = request
                    .suggestions
                    .iter()
                    .filter_map(|s| {
                        matches!(&s.action, SuggestedAction::Custom { .. })
                            .then_some(s.label.as_str())
                    })
                    .collect();
                assert_eq!(labels, vec!["first 中文", "second emoji 🔎"]);
                answer
                    .send(response)
                    .map_err(|_| ReactError::Other("provider wait ended".into()))?;
                Ok::<_, ReactError>(())
            };
            let (result, answered) = tokio::join!(run, answer);
            answered?;
            assert_eq!(result.is_ok(), allowed);
            assert_eq!(executions.load(Ordering::SeqCst), usize::from(allowed));
            let admitted = before_effect.calls.lock().unwrap();
            assert_eq!(
                admitted.len(),
                usize::from(allowed),
                "denied/deferred/timeout approval must not enter host effect admission"
            );
            if allowed {
                assert_eq!(admitted[0].0.as_deref(), Some("response-probe"));
                assert_eq!(admitted[0].1.requested_args, serde_json::json!({}));
                assert_eq!(admitted[0].1.args, expected_final_args);
                assert!(
                    admitted[0].2,
                    "modified HITL args need their own final approval receipt"
                );
            }
        }
        Ok(())
    }

    #[cfg(feature = "human-loop")]
    #[tokio::test]
    async fn explicit_hook_approval_cancel_waits_until_provider_is_observably_pending() -> Result<()>
    {
        use crate::human_loop::PermissionService;
        use crate::skills::hooks::HookEvent;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let executions = Arc::new(AtomicUsize::new(0));
        let (requests, mut observed) = mpsc::unbounded_channel();
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .permission_service(Arc::new(PermissionService::from_provider(Arc::new(
                ObservedApprovalProvider { requests },
            ))))
            .tool(Box::new(HookApprovalProbe {
                executions: executions.clone(),
            }))
            .build()?;
        install_explicit_approval_hook(
            &agent,
            HookEvent::PreToolUse,
            PermissionDecision::RequireApproval,
        )
        .await;
        let cancel = crate::agent::CancellationToken::new();
        let invocation = echo_core::agent::AgentInvocationContext {
            cancel: Some(cancel.clone()),
            ..Default::default()
        };
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent_with_invocation(
            &agent,
            &invocation,
        );
        let params = ToolParameters::new();
        let input = serde_json::json!({});
        let run = snapshot.execute_tool_with_policy(
            "cancel-probe".into(),
            "hook_approval_probe",
            &params,
            &input,
            None,
        );
        let cancel_after_entry = async {
            let (_request, _answer) =
                tokio::time::timeout(std::time::Duration::from_secs(2), observed.recv())
                    .await
                    .map_err(|_| ReactError::Other("provider did not enter before cancel".into()))?
                    .ok_or_else(|| ReactError::Other("provider channel closed".into()))?;
            assert_eq!(executions.load(Ordering::SeqCst), 0);
            cancel.cancel();
            Ok::<_, ReactError>(())
        };
        let (outcome, cancelled) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(run, cancel_after_entry)
        })
        .await
        .map_err(|_| ReactError::Other("pending approval did not settle on cancellation".into()))?;
        cancelled?;
        assert!(outcome.is_err());
        assert_eq!(executions.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[cfg(feature = "human-loop")]
    #[tokio::test]
    async fn explicit_hook_approval_null_handler_and_deny_never_execute() -> Result<()> {
        use crate::human_loop::PermissionService;
        use crate::skills::hooks::HookEvent;
        use std::sync::atomic::{AtomicUsize, Ordering};

        for deny in [false, true] {
            let executions = Arc::new(AtomicUsize::new(0));
            let agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .permission_service(Arc::new(
                    PermissionService::new().with_mode(PermissionMode::BypassPermissions),
                ))
                .tool(Box::new(HookApprovalProbe {
                    executions: executions.clone(),
                }))
                .build()?;
            install_explicit_approval_hook(
                &agent,
                HookEvent::PreToolUse,
                PermissionDecision::RequireApproval,
            )
            .await;
            if deny {
                agent.hook_registry().write().await.set_programmatic_hook(
                    "deny-request",
                    &[HookEvent::PermissionRequest],
                    Arc::new(|_| {
                        Box::pin(async {
                            echo_core::hooks::HookResult::deny("explicit veto".into())
                        })
                    }),
                );
            }
            let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            let result = snapshot
                .execute_tool_with_policy(
                    "unavailable-probe".into(),
                    "hook_approval_probe",
                    &ToolParameters::new(),
                    &serde_json::json!({}),
                    None,
                )
                .await;
            assert!(result.is_err());
            assert_eq!(executions.load(Ordering::SeqCst), 0);
            if deny {
                let failure = result
                    .err()
                    .ok_or_else(|| ReactError::Other("veto did not fail".into()))?;
                assert!(failure.error.to_string().contains("explicit veto"));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn explicit_hook_approval_without_service_never_executes() -> Result<()> {
        use crate::skills::hooks::HookEvent;
        use std::sync::atomic::{AtomicUsize, Ordering};

        for event in [HookEvent::PreToolUse, HookEvent::PermissionRequest] {
            for decision in [
                PermissionDecision::RequireApproval,
                PermissionDecision::Ask {
                    suggestions: vec![],
                },
            ] {
                let executions = Arc::new(AtomicUsize::new(0));
                let agent = crate::agent::ReactAgentBuilder::new()
                    .model("test-model")
                    .tool(Box::new(HookApprovalProbe {
                        executions: executions.clone(),
                    }))
                    .build()?;
                install_explicit_approval_hook(&agent, event, decision).await;
                let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
                let outcome = snapshot
                    .execute_tool_with_policy(
                        "no-approval-service".into(),
                        "hook_approval_probe",
                        &ToolParameters::new(),
                        &serde_json::json!({}),
                        None,
                    )
                    .await;
                assert!(
                    outcome.is_err(),
                    "explicit approval silently passed without a service"
                );
                assert_eq!(executions.load(Ordering::SeqCst), 0);
            }
        }
        Ok(())
    }

    #[cfg(feature = "human-loop")]
    #[tokio::test]
    async fn explicit_hook_dont_ask_preserves_denial_and_requires_fresh_matched_approval()
    -> Result<()> {
        use crate::human_loop::{
            PermissionRequest, PermissionRequestHandler, PermissionResponse, PermissionService,
        };
        use echo_core::tools::permission::{PermissionRule, RuleMatcher, RuleSource};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountHandler(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl PermissionRequestHandler for CountHandler {
            async fn handle(&self, _request: PermissionRequest) -> Result<PermissionResponse> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(PermissionResponse::allowed())
            }
        }
        for matched in [false, true] {
            let executions = Arc::new(AtomicUsize::new(0));
            let approvals = Arc::new(AtomicUsize::new(0));
            let service = Arc::new(
                PermissionService::new()
                    .with_mode(PermissionMode::DontAsk)
                    .with_request_handler(Arc::new(CountHandler(approvals.clone()))),
            );
            if matched {
                service
                    .add_rule(PermissionRule::allow(
                        RuleMatcher::Pattern {
                            pattern: "hook_approval_probe".into(),
                        },
                        RuleSource::Session,
                    ))
                    .await;
            }
            let agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .permission_service(service)
                .tool(Box::new(HookApprovalProbe {
                    executions: executions.clone(),
                }))
                .build()?;
            install_explicit_approval_hook(
                &agent,
                crate::skills::hooks::HookEvent::PreToolUse,
                PermissionDecision::RequireApproval,
            )
            .await;
            let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            let outcome = snapshot
                .execute_tool_with_policy(
                    "dont-ask-probe".into(),
                    "hook_approval_probe",
                    &ToolParameters::new(),
                    &serde_json::json!({}),
                    None,
                )
                .await;
            assert_eq!(outcome.is_ok(), matched);
            assert_eq!(approvals.load(Ordering::SeqCst), usize::from(matched));
            assert_eq!(executions.load(Ordering::SeqCst), usize::from(matched));
        }
        Ok(())
    }

    #[cfg(feature = "human-loop")]
    #[tokio::test]
    async fn explicit_hook_need_more_info_never_executes() -> Result<()> {
        use crate::human_loop::{
            PermissionRequest, PermissionRequestHandler, PermissionResponse,
            PermissionResponseDecision, PermissionService,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct MoreInfoHandler;
        #[async_trait::async_trait]
        impl PermissionRequestHandler for MoreInfoHandler {
            async fn handle(&self, _request: PermissionRequest) -> Result<PermissionResponse> {
                Ok(PermissionResponse {
                    decision: PermissionResponseDecision::NeedMoreInfo {
                        question: "clarify before approval".into(),
                    },
                    rule_updates: Vec::new(),
                    feedback: None,
                    updated_input: None,
                    approval_scope: None,
                })
            }
        }
        let executions = Arc::new(AtomicUsize::new(0));
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .permission_service(Arc::new(
                PermissionService::new().with_request_handler(Arc::new(MoreInfoHandler)),
            ))
            .tool(Box::new(HookApprovalProbe {
                executions: executions.clone(),
            }))
            .build()?;
        install_explicit_approval_hook(
            &agent,
            crate::skills::hooks::HookEvent::PermissionRequest,
            PermissionDecision::RequireApproval,
        )
        .await;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let outcome = snapshot
            .execute_tool_with_policy(
                "more-info-probe".into(),
                "hook_approval_probe",
                &ToolParameters::new(),
                &serde_json::json!({}),
                None,
            )
            .await;
        assert!(outcome.is_err());
        assert_eq!(executions.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn permission_hooks_trace_real_allow_and_deny_on_the_main_path() -> Result<()> {
        use crate::skills::hooks::{HookAction, HookEvent, HookRule, HooksDefinition};
        use crate::trace::{InMemoryRunStore, RunEvent, RunStore};

        for event in [HookEvent::PreToolUse, HookEvent::PermissionRequest] {
            for decision in ["allow", "deny"] {
                let store = Arc::new(InMemoryRunStore::new());
                let agent = crate::agent::ReactAgentBuilder::new()
                    .model("test-model")
                    .with_run_store(store.clone())
                    .tool(Box::new(EffectTool))
                    .build()?;
                let mut definition = HooksDefinition::default();
                definition.add_rules(
                    event,
                    vec![HookRule {
                        matcher: "shell".to_string(),
                        hooks: vec![HookAction::Permission {
                            decision: decision.to_string(),
                            reason: Some("reviewed decision".to_string()),
                            suggestions: Vec::new(),
                        }],
                    }],
                );
                agent
                    .hook_registry()
                    .write()
                    .await
                    .register_user_hooks(definition);

                let run_id = agent
                    .start_scoped_trace_run(
                        "permission trace",
                        None,
                        agent.config().conversation_id.as_deref(),
                        None,
                        None,
                    )
                    .await
                    .ok_or_else(|| ReactError::Other("trace did not start".to_string()))?;
                let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
                snapshot.trace_run_id = Some(run_id.clone());
                let result = snapshot
                    .execute_tool_with_policy(
                        "permission-call".to_string(),
                        "shell",
                        &ToolParameters::new(),
                        &serde_json::json!({}),
                        None,
                    )
                    .await;
                assert_eq!(result.is_ok(), decision == "allow");
                let run = store
                    .load(&run_id)
                    .await?
                    .ok_or_else(|| ReactError::Other("trace disappeared".to_string()))?;
                let decisions: Vec<_> = run
                    .events
                    .iter()
                    .filter_map(|event| match event {
                        RunEvent::PermissionDecision { decision, .. } => Some(decision.as_str()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(decisions, vec![decision]);
                let permission = run
                    .events
                    .iter()
                    .position(|event| matches!(event, RunEvent::PermissionDecision { .. }));
                let execution = run
                    .events
                    .iter()
                    .position(|event| matches!(event, RunEvent::ToolCall { .. }));
                if decision == "allow" {
                    assert!(matches!((permission, execution), (Some(p), Some(e)) if p < e));
                } else {
                    assert!(execution.is_none());
                }
            }
        }
        Ok(())
    }

    #[cfg(all(feature = "human-loop", feature = "shell", not(windows)))]
    #[tokio::test]
    async fn permission_service_receipt_reaches_real_shell_effect_boundary() -> Result<()> {
        struct AllowProvider;

        impl crate::human_loop::HumanLoopProvider for AllowProvider {
            fn request(
                &self,
                _request: crate::human_loop::HumanLoopRequest,
            ) -> futures::future::BoxFuture<
                '_,
                crate::error::Result<crate::human_loop::HumanLoopResponse>,
            > {
                Box::pin(async { Ok(crate::human_loop::HumanLoopResponse::Approved) })
            }
        }

        let permission_service = Arc::new(crate::human_loop::PermissionService::from_provider(
            Arc::new(AllowProvider),
        ));
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .permission_service(permission_service)
            .tool(Box::new(crate::tools::shell::ShellTool::new()))
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let input = serde_json::json!({"command": "python3 --version"});
        let params = ToolParameters::from([(
            "command".to_string(),
            Value::String("python3 --version".to_string()),
        )]);

        let result = snapshot
            .execute_tool_with_policy("approved-shell".to_string(), "shell", &params, &input, None)
            .await
            .map_err(|failure| ReactError::Other(failure.error.to_string()))?;
        assert!(
            result.result.success,
            "approved shell failed: {:?}",
            result.result
        );
        assert!(result.result.output.contains("Python"));
        Ok(())
    }

    #[cfg(all(feature = "human-loop", feature = "shell", not(windows)))]
    #[tokio::test]
    async fn permission_request_hook_allow_rewrite_binds_receipt_to_final_shell_args() -> Result<()>
    {
        use crate::skills::hooks::HookEvent;
        use echo_core::hooks::HookResult;

        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .permission_service(Arc::new(crate::human_loop::PermissionService::new()))
            .tool(Box::new(crate::tools::shell::ShellTool::new()))
            .build()?;
        agent.hook_registry().write().await.set_programmatic_hook(
            "permission-rewrite",
            &[HookEvent::PermissionRequest],
            Arc::new(|_| {
                Box::pin(async {
                    HookResult {
                        updated_input: Some(serde_json::json!({"command": "python3 --version"})),
                        permission_decision: Some(PermissionDecision::Allow),
                        ..HookResult::default()
                    }
                })
            }),
        );
        let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let before_effect = Arc::new(BeforeEffectObservation::default());
        snapshot.tool_execution_scope = Some(before_effect.clone());
        let input = serde_json::json!({"command": "echo original"});
        let params = ToolParameters::from([(
            "command".to_string(),
            Value::String("echo original".to_string()),
        )]);

        let result = snapshot
            .execute_tool_with_policy(
                "hook-rewrite-shell".to_string(),
                "shell",
                &params,
                &input,
                None,
            )
            .await
            .map_err(|failure| ReactError::Other(failure.error.to_string()))?;
        assert!(result.result.output.contains("Python"));
        assert!(!result.result.output.contains("original"));
        let admitted = before_effect.calls.lock().unwrap();
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].0.as_deref(), Some("hook-rewrite-shell"));
        assert_eq!(admitted[0].1.requested_args, input);
        assert_eq!(
            admitted[0].1.args,
            serde_json::json!({"command":"python3 --version"})
        );
        assert!(
            admitted[0].2,
            "host admission sees the exact final approved invocation"
        );
        Ok(())
    }

    #[cfg(feature = "human-loop")]
    struct PermissionAuditProbe(
        tokio::sync::mpsc::UnboundedSender<crate::human_loop::PermissionAuditEntry>,
    );

    #[cfg(all(feature = "human-loop", not(windows)))]
    struct ProtectedPathExecutionProbe(Arc<std::sync::atomic::AtomicUsize>);

    #[cfg(all(feature = "human-loop", not(windows)))]
    impl Tool for ProtectedPathExecutionProbe {
        fn name(&self) -> &str {
            "shell"
        }

        fn description(&self) -> &str {
            "count protected-path probe executions"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<ToolResult>> {
            Box::pin(async move {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ToolResult::success("executed"))
            })
        }
    }

    #[cfg(feature = "human-loop")]
    #[async_trait::async_trait]
    impl crate::human_loop::PermissionAuditSink for PermissionAuditProbe {
        async fn record(&self, entry: crate::human_loop::PermissionAuditEntry) {
            let _ = self.0.send(entry);
        }
    }

    #[cfg(feature = "human-loop")]
    #[tokio::test]
    async fn hook_allow_cannot_override_protected_path() -> Result<()> {
        use crate::skills::hooks::{HookAction, HookEvent, HookRule, HooksDefinition};

        for event in [
            None,
            Some(HookEvent::PreToolUse),
            Some(HookEvent::PermissionRequest),
        ] {
            let (audit_tx, mut audit_rx) = tokio::sync::mpsc::unbounded_channel();
            let agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .permission_service(Arc::new(
                    crate::human_loop::PermissionService::new()
                        .with_audit_sink(Arc::new(PermissionAuditProbe(audit_tx))),
                ))
                .tool(Box::new(EffectTool))
                .build()?;
            let mut definition = HooksDefinition::default();
            if let Some(event) = event {
                definition.add_rules(
                    event,
                    vec![HookRule {
                        matcher: "shell".to_string(),
                        hooks: vec![HookAction::Permission {
                            decision: "allow".to_string(),
                            reason: None,
                            suggestions: Vec::new(),
                        }],
                    }],
                );
                agent
                    .hook_registry()
                    .write()
                    .await
                    .register_user_hooks(definition);
            }

            let input = serde_json::json!({"command": "cat .env"});
            let params = ToolParameters::from([(
                "command".to_string(),
                Value::String("cat .env".to_string()),
            )]);
            let result = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent)
                .execute_tool_with_policy(
                    "protected-path".to_string(),
                    "shell",
                    &params,
                    &input,
                    None,
                )
                .await;
            let Err(failure) = result else {
                return Err(ReactError::Other(format!(
                    "{event:?} allow executed a protected-path tool"
                )));
            };
            assert!(
                failure
                    .result
                    .as_ref()
                    .ok_or_else(|| crate::error::ReactError::Other(
                        "expected captured ToolResult".to_string()
                    ))?
                    .error
                    .as_deref()
                    .is_some_and(|reason| reason.contains(".env"))
            );
            let audit = tokio::time::timeout(std::time::Duration::from_secs(1), audit_rx.recv())
                .await
                .map_err(|_| ReactError::Other("protected-path audit missing".to_string()))?
                .ok_or_else(|| {
                    ReactError::Other("protected-path audit channel closed".to_string())
                })?;
            assert_eq!(audit.decision, "deny");
            assert_eq!(audit.reason, "protected_path");
            assert_eq!(audit.source, "protected_paths");
            assert_eq!(audit.tool_name, "shell");
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), audit_rx.recv())
                    .await
                    .is_err(),
                "protected path produced duplicate audit records"
            );
        }
        Ok(())
    }

    #[cfg(all(feature = "human-loop", not(windows)))]
    #[tokio::test]
    async fn hook_allow_rewrite_to_protected_path_is_denied_and_audited_once() -> Result<()> {
        use crate::skills::hooks::HookEvent;
        use echo_core::hooks::HookResult;

        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (audit_tx, mut audit_rx) = tokio::sync::mpsc::unbounded_channel();
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .permission_service(Arc::new(
                crate::human_loop::PermissionService::new()
                    .with_audit_sink(Arc::new(PermissionAuditProbe(audit_tx))),
            ))
            .tool(Box::new(ProtectedPathExecutionProbe(Arc::clone(
                &executions,
            ))))
            .build()?;
        agent.hook_registry().write().await.set_programmatic_hook(
            "protected-rewrite",
            &[HookEvent::PreToolUse],
            Arc::new(|_| {
                Box::pin(async {
                    HookResult {
                        updated_input: Some(serde_json::json!({"command": "cat .env"})),
                        ..HookResult::allow()
                    }
                })
            }),
        );

        let input = serde_json::json!({"command": "echo ordinary"});
        let params = ToolParameters::from([(
            "command".to_string(),
            Value::String("echo ordinary".to_string()),
        )]);
        let result = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent)
            .execute_tool_with_policy(
                "protected-rewrite".to_string(),
                "shell",
                &params,
                &input,
                None,
            )
            .await;
        let Err(failure) = result else {
            return Err(ReactError::Other("protected rewrite executed".to_string()));
        };
        assert!(
            failure
                .result
                .as_ref()
                .ok_or_else(|| crate::error::ReactError::Other(
                    "expected captured ToolResult".to_string()
                ))?
                .error
                .as_deref()
                .is_some_and(|reason| reason.contains(".env"))
        );
        assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 0);
        let audit = tokio::time::timeout(std::time::Duration::from_secs(1), audit_rx.recv())
            .await
            .map_err(|_| ReactError::Other("rewritten-path audit missing".to_string()))?
            .ok_or_else(|| ReactError::Other("rewritten-path audit channel closed".to_string()))?;
        assert_eq!(audit.decision, "deny");
        assert_eq!(audit.reason, "protected_path");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), audit_rx.recv())
                .await
                .is_err(),
            "protected rewrite produced duplicate audit records"
        );
        Ok(())
    }

    #[tokio::test]
    async fn tool_outputs_do_not_invent_file_or_test_effects() -> Result<()> {
        use crate::trace::{InMemoryRunStore, RunEvent, RunStore};

        let store = Arc::new(InMemoryRunStore::new());
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .with_run_store(store.clone())
            .build()?;

        let run_id = agent
            .start_scoped_trace_run(
                "effects",
                None,
                agent.config().conversation_id.as_deref(),
                None,
                None,
            )
            .await
            .ok_or_else(|| ReactError::Other("trace did not start".to_string()))?;
        let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        snapshot.trace_run_id = Some(run_id.clone());
        for (tool, kind, success) in [
            ("write_file", echo_core::tools::ToolResultKind::Text, true),
            (
                "apply_patch",
                echo_core::tools::ToolResultKind::Diff {
                    unified_diff: "--- a/file\n+++ b/file\n-old\n+new".to_string(),
                },
                true,
            ),
            (
                "shell",
                echo_core::tools::ToolResultKind::CommandOutput { exit_code: Some(0) },
                true,
            ),
            (
                "shell",
                echo_core::tools::ToolResultKind::CommandOutput { exit_code: Some(1) },
                false,
            ),
        ] {
            let mut ctx = completed_context("test result: 2 passed; 1 failed".to_string());
            ctx.tool_name = tool.to_string();
            ctx.input = serde_json::json!({"command": "cargo test", "path": "file"});
            if let Some(result) = ctx.result.as_mut() {
                result.kind = kind;
                result.success = success;
            }
            TraceRecordingStage.run(&mut ctx, &snapshot).await?;
        }
        let run = store
            .load(&run_id)
            .await?
            .ok_or_else(|| ReactError::Other("trace disappeared".to_string()))?;
        assert_eq!(
            run.events
                .iter()
                .filter(|event| matches!(event, RunEvent::ToolResult { .. }))
                .count(),
            4
        );
        assert!(!run.events.iter().any(|event| matches!(
            event,
            RunEvent::FileRead { .. }
                | RunEvent::FileEdit { .. }
                | RunEvent::TestRun { .. }
                | RunEvent::SubagentRun { .. }
                | RunEvent::Error { .. }
        )));
        Ok(())
    }

    #[tokio::test]
    async fn permission_hook_decisions_are_traced_before_execution() -> Result<()> {
        use crate::trace::{InMemoryRunStore, RunEvent, RunStore};

        for (decision, expected, blocked) in [
            (PermissionDecision::Allow, "allow", false),
            (
                PermissionDecision::Deny {
                    reason: "explicit denial 中文".to_string(),
                },
                "deny",
                true,
            ),
            (PermissionDecision::RequireApproval, "ask", false),
            (
                PermissionDecision::Ask {
                    suggestions: Vec::new(),
                },
                "ask",
                false,
            ),
        ] {
            let store = Arc::new(InMemoryRunStore::new());
            let agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                // PermissionStage绑定owned实例；复用原shell stub，仍只验证trace而不执行。
                .tool(Box::new(EffectTool))
                .with_run_store(store.clone())
                .build()?;

            let run_id = agent
                .start_scoped_trace_run(
                    "permission trace",
                    None,
                    agent.config().conversation_id.as_deref(),
                    None,
                    None,
                )
                .await
                .ok_or_else(|| ReactError::Other("trace did not start".to_string()))?;
            let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            snapshot.trace_run_id = Some(run_id.clone());
            let mut ctx = completed_context(String::new());
            ctx.result = None;
            let requires_approval = decision.requires_approval();
            ctx.permission_decision = Some(decision);

            let outcome = PermissionStage.run(&mut ctx, &snapshot).await;
            if requires_approval {
                // This trace-only fixture has no approval service. The new
                // behavioral probes separately require a real provider entry.
                assert!(outcome.is_err());
            } else {
                outcome?;
            }

            assert_eq!(ctx.blocked, blocked);
            let run = store
                .load(&run_id)
                .await?
                .ok_or_else(|| ReactError::Other("trace disappeared".to_string()))?;
            let decisions: Vec<_> = run
                .events
                .iter()
                .filter_map(|event| match event {
                    RunEvent::PermissionDecision {
                        tool,
                        decision,
                        reason,
                    } => Some((tool.as_str(), decision.as_str(), reason.as_str())),
                    _ => None,
                })
                .collect();
            assert_eq!(decisions.len(), 1);
            let (tool, decision, reason) = decisions
                .first()
                .copied()
                .ok_or_else(|| ReactError::Other("missing permission decision".to_string()))?;
            assert_eq!(tool, "shell");
            assert_eq!(decision, expected);
            assert!(reason.starts_with("pre_tool_use_hook"));
            if blocked {
                assert!(reason.contains("explicit denial 中文"));
            }
            assert!(!run.events.iter().any(|event| matches!(
                event,
                RunEvent::ToolCall { .. }
                    | RunEvent::FileRead { .. }
                    | RunEvent::FileEdit { .. }
                    | RunEvent::TestRun { .. }
                    | RunEvent::Error { .. }
            )));
        }
        Ok(())
    }

    #[tokio::test]
    async fn unsuccessful_result_runs_failure_hook_instead_of_success_hook() -> Result<()> {
        use crate::skills::hooks::{HookAction, HookEvent, HookRule, HooksDefinition};

        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .build()?;
        let mut definition = HooksDefinition::default();
        definition.add_rules(
            HookEvent::PostToolUse,
            vec![HookRule {
                matcher: "invalid_result".to_string(),
                hooks: vec![HookAction::Prompt {
                    prompt: "success-hook".to_string(),
                }],
            }],
        );
        definition.add_rules(
            HookEvent::PostToolUseFailure,
            vec![HookRule {
                matcher: "invalid_result".to_string(),
                hooks: vec![HookAction::Prompt {
                    prompt: "failure-hook".to_string(),
                }],
            }],
        );
        agent
            .hook_registry()
            .write()
            .await
            .register_user_hooks(definition);
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let mut ctx = completed_context(String::new());
        ctx.tool_name = "invalid_result".to_string();
        ctx.result = Some(ToolResult::failure(
            crate::tools::ToolFailureCategory::InvalidArguments,
            "missing query",
        ));

        PostToolUseHookStage.run(&mut ctx, &snapshot).await?;

        assert_eq!(ctx.hook_messages.post, vec!["failure-hook"]);
        Ok(())
    }

    #[cfg(feature = "human-loop")]
    #[tokio::test]
    async fn permission_stage_consumes_call_scoped_mode_override() -> Result<()> {
        let service = Arc::new(
            crate::human_loop::PermissionService::new()
                .with_mode(echo_core::tools::permission::PermissionMode::Default),
        );
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .tool(Box::new(InvalidResultTool))
            .permission_service(service.clone())
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let mut ctx = completed_context(String::new());
        ctx.tool_name = "invalid_result".to_string();
        ctx.permission_mode_override =
            Some(echo_core::tools::permission::PermissionMode::BypassPermissions);

        PermissionStage.run(&mut ctx, &snapshot).await?;

        assert!(!ctx.blocked);
        assert_eq!(
            service.mode().await,
            echo_core::tools::permission::PermissionMode::Default
        );
        Ok(())
    }

    #[tokio::test]
    async fn invocation_disabled_tool_is_blocked_before_execution() -> Result<()> {
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .build()?;
        let invocation = echo_core::agent::AgentInvocationContext {
            disabled_tools: Some(std::collections::HashSet::from(["hidden_tool".to_string()])),
            ..Default::default()
        };
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent_with_invocation(
            &agent,
            &invocation,
        );
        let mut ctx = completed_context(String::new());
        ctx.tool_name = "hidden_tool".to_string();

        ToolVisibilityStage.run(&mut ctx, &snapshot).await?;

        assert!(ctx.blocked);
        assert!(
            ctx.block_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("not available in this invocation"))
        );
        Ok(())
    }

    #[cfg(feature = "files")]
    #[tokio::test]
    async fn truncation_stage_spills_without_token_limit_and_read_artifact_can_recover()
    -> Result<()> {
        let working_dir =
            tempfile::tempdir().map_err(|error| ReactError::Other(error.to_string()))?;
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .working_dir(working_dir.path())
            .tool_output_artifacts(
                echo_core::tools::artifact::ToolOutputArtifactConfig::new(
                    working_dir.path(),
                    "test",
                )
                .threshold_bytes(8),
            )
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let original = format!("{}END", "中文🙂\n".repeat(3_000));
        let mut ctx = completed_context(original.clone());

        TruncationStage.run(&mut ctx, &snapshot).await?;

        let result = ctx
            .result
            .as_ref()
            .ok_or_else(|| ReactError::Other("truncation stage lost tool result".to_string()))?;
        assert!(result.truncated);
        assert_eq!(
            result.metadata.get("output_handling").map(String::as_str),
            Some("spilled")
        );
        let artifact = result
            .artifact
            .as_ref()
            .ok_or_else(|| ReactError::Other("spill result lacks typed artifact".to_string()))?;
        let artifact_path = &artifact.path;
        let physical_root = working_dir
            .path()
            .canonicalize()
            .map_err(|error| ReactError::Other(error.to_string()))?;
        let physical_artifact = artifact_path
            .canonicalize()
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert!(physical_artifact.starts_with(physical_root));
        let artifact_path_text = artifact_path.to_string_lossy();
        assert!(ctx.output.as_deref().is_some_and(|output| {
            output.contains("Tool output preview only")
                && output.contains("not a summary")
                && output.contains("Full output artifact")
                && output.contains("Use read_artifact with this exact path")
                && output.contains(artifact_path_text.as_ref())
        }));

        let read_tool = crate::tools::files::artifact::ReadArtifactTool;
        let tool_context = ToolContext {
            working_dir: Some(working_dir.path().to_path_buf()),
            output_artifacts: agent.tool_output_artifacts(),
            ..ToolContext::default()
        };
        let mut cursor = None;
        let mut recovered = String::new();
        loop {
            let mut params = ToolParameters::from([
                (
                    "path".to_string(),
                    Value::String(artifact_path_text.to_string()),
                ),
                ("max_tokens".to_string(), Value::from(500_u64)),
            ]);
            if let Some(value) = cursor.clone() {
                params.insert("cursor".to_string(), Value::String(value));
            }
            let page = read_tool
                .execute_with_context(params, &tool_context)
                .await?;
            assert!(page.success);
            let (content, _) = page.output.split_once("\n\n[Artifact ").ok_or_else(|| {
                ReactError::Other("read_artifact page omitted its cursor notice".to_string())
            })?;
            recovered.push_str(content);
            cursor = page.metadata.get("next_cursor").cloned();
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(recovered, original);
        assert_eq!(
            std::fs::read_to_string(artifact_path).ok().as_deref(),
            Some(original.as_str())
        );
        assert_eq!(artifact.sha256.len(), 64);
        assert_eq!(artifact.retention, "test");
        Ok(())
    }

    #[tokio::test]
    async fn spill_projection_uses_artifact_reader_outside_working_dir() -> Result<()> {
        let working_dir =
            tempfile::tempdir().map_err(|error| ReactError::Other(error.to_string()))?;
        let artifact_dir =
            tempfile::tempdir().map_err(|error| ReactError::Other(error.to_string()))?;
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .working_dir(working_dir.path())
            .tool_output_artifacts(
                echo_core::tools::artifact::ToolOutputArtifactConfig::new(
                    artifact_dir.path(),
                    "test",
                )
                .threshold_bytes(8),
            )
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let mut ctx = completed_context("large complete output".to_string());

        TruncationStage.run(&mut ctx, &snapshot).await?;

        let output = ctx
            .output
            .as_deref()
            .ok_or_else(|| ReactError::Other("truncation stage produced no output".to_string()))?;
        assert!(output.contains("Use read_artifact with this exact path"));
        assert!(!output.contains("Use read_file with this exact path"));
        Ok(())
    }

    #[tokio::test]
    async fn token_budget_spills_even_below_byte_threshold() -> Result<()> {
        let artifact_dir =
            tempfile::tempdir().map_err(|error| ReactError::Other(error.to_string()))?;
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .max_tool_output_tokens(20)
            .tool_output_artifacts(
                echo_core::tools::artifact::ToolOutputArtifactConfig::new(
                    artifact_dir.path(),
                    "test",
                )
                .threshold_bytes(1024 * 1024),
            )
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let mut ctx = completed_context("small but token-heavy 中文🙂".repeat(100));

        TruncationStage.run(&mut ctx, &snapshot).await?;

        let result = ctx
            .result
            .as_ref()
            .ok_or_else(|| ReactError::Other("truncation stage lost tool result".to_string()))?;
        assert_eq!(
            result.metadata.get("output_handling").map(String::as_str),
            Some("spilled")
        );
        assert!(result.artifact.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn truncation_stage_preserves_tool_level_truncation() -> Result<()> {
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let mut ctx = completed_context("partial page".to_string());
        if let Some(result) = ctx.result.as_mut() {
            result.truncated = true;
        }

        TruncationStage.run(&mut ctx, &snapshot).await?;

        assert!(ctx.result.as_ref().is_some_and(|result| result.truncated));
        Ok(())
    }

    #[tokio::test]
    async fn truncation_stage_is_utf8_safe() -> Result<()> {
        let config = crate::agent::AgentConfig::new("test-model", "test-agent", "test")
            .max_tool_output_tokens(20)
            .tool_output_artifacts(None);
        let agent = crate::agent::ReactAgent::new(config);
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let mut ctx = completed_context("中文🙂abc".repeat(500));

        TruncationStage.run(&mut ctx, &snapshot).await?;

        let output = ctx
            .output
            .as_deref()
            .ok_or_else(|| ReactError::Other("truncation stage produced no output".to_string()))?;
        assert!(output.contains("Output truncated"));
        assert!(ctx.result.as_ref().is_some_and(|result| result.truncated));
        let result = ctx
            .result
            .as_ref()
            .ok_or_else(|| ReactError::Other("truncation stage lost tool result".to_string()))?;
        assert_eq!(
            result.metadata.get("output_handling").map(String::as_str),
            Some("truncated")
        );
        assert!(metadata_u64(result, "original_bytes") > metadata_u64(result, "returned_bytes"));
        assert!(metadata_usize(result, "estimated_tokens") > 20);
        Ok(())
    }

    #[tokio::test]
    async fn truncation_stage_fallback_honors_token_budget_for_unicode_and_tiny_limits()
    -> Result<()> {
        use echo_core::tokenizer::{HeuristicTokenizer, Tokenizer};

        let unavailable_root =
            tempfile::NamedTempFile::new().map_err(|error| ReactError::Other(error.to_string()))?;
        for spill_fails in [false, true] {
            for input in [
                "plain ASCII output ".repeat(2_000),
                "中文结果".repeat(2_500),
                "🙂🚀".repeat(5_000),
                "ASCII中文🙂".repeat(2_000),
            ] {
                for max_tokens in [0, 1, 2, 4, 10, 20, 64, 4_000] {
                    let artifacts = spill_fails.then(|| {
                        echo_core::tools::artifact::ToolOutputArtifactConfig::new(
                            unavailable_root.path().join("artifacts"),
                            "test",
                        )
                    });
                    let config = crate::agent::AgentConfig::new("test-model", "test-agent", "test")
                        .max_tool_output_tokens(max_tokens)
                        .tool_output_artifacts(artifacts);
                    let agent = crate::agent::ReactAgent::new(config);
                    let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
                    let mut ctx = completed_context(input.clone());

                    TruncationStage.run(&mut ctx, &snapshot).await?;

                    let output = ctx.output.as_deref().ok_or_else(|| {
                        ReactError::Other("truncation stage produced no output".to_string())
                    })?;
                    assert!(
                        HeuristicTokenizer.count_tokens(output) <= max_tokens,
                        "fallback exceeded {max_tokens} tokens with spill_fails={spill_fails}"
                    );
                    let result = ctx.result.as_ref().ok_or_else(|| {
                        ReactError::Other("truncation stage lost tool result".to_string())
                    })?;
                    assert!(result.truncated);
                    assert!(result.artifact.is_none());
                    assert_eq!(
                        result.metadata.get("output_handling").map(String::as_str),
                        Some(if spill_fails {
                            "spill_failed_truncated"
                        } else {
                            "truncated"
                        })
                    );
                    assert_eq!(result.metadata.contains_key("spill_error"), spill_fails);
                    assert_eq!(metadata_u64(result, "original_bytes"), input.len() as u64);
                    assert_eq!(metadata_u64(result, "returned_bytes"), output.len() as u64);
                    assert_eq!(
                        metadata_usize(result, "estimated_tokens"),
                        HeuristicTokenizer.count_tokens(&input)
                    );
                    if max_tokens == 0 {
                        assert!(output.is_empty());
                    }
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn truncation_stage_records_inline_output_metrics() -> Result<()> {
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .max_tool_output_tokens(100)
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let mut ctx = completed_context("short output".to_string());

        TruncationStage.run(&mut ctx, &snapshot).await?;

        let result = ctx
            .result
            .as_ref()
            .ok_or_else(|| ReactError::Other("truncation stage lost tool result".to_string()))?;
        assert!(!result.truncated);
        assert_eq!(
            result.metadata.get("output_handling").map(String::as_str),
            Some("inline")
        );
        assert_eq!(metadata_u64(result, "original_bytes"), 12);
        assert_eq!(metadata_u64(result, "returned_bytes"), 12);
        assert!(metadata_usize(result, "estimated_tokens") > 0);
        Ok(())
    }

    #[tokio::test]
    async fn truncation_stage_falls_back_when_spill_directory_is_unwritable() -> Result<()> {
        use echo_core::tokenizer::{HeuristicTokenizer, Tokenizer};

        let working_dir_file =
            tempfile::NamedTempFile::new().map_err(|error| ReactError::Other(error.to_string()))?;
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .working_dir(working_dir_file.path())
            .tool_output_artifacts(echo_core::tools::artifact::ToolOutputArtifactConfig::new(
                working_dir_file.path().join("artifacts"),
                "test",
            ))
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let mut ctx = completed_context("失败回退🙂".repeat(300_000));

        TruncationStage.run(&mut ctx, &snapshot).await?;

        let result = ctx
            .result
            .as_ref()
            .ok_or_else(|| ReactError::Other("truncation stage lost tool result".to_string()))?;
        assert!(result.truncated);
        assert_eq!(
            result.metadata.get("output_handling").map(String::as_str),
            Some("spill_failed_truncated")
        );
        assert!(result.metadata.contains_key("spill_error"));
        assert!(
            ctx.output
                .as_deref()
                .is_some_and(|output| output.contains("Output truncated"))
        );
        assert!(
            ctx.output
                .as_deref()
                .is_some_and(|output| HeuristicTokenizer.count_tokens(output) <= 8_000)
        );
        assert!(result.artifact.is_none());
        Ok(())
    }

    #[test]
    fn default_pipeline_records_trace_after_output_budgeting() {
        let pipeline = ToolExecutionPipeline::default_pipeline();
        let names: Vec<&str> = pipeline.stages.iter().map(|stage| stage.name()).collect();
        let truncation = names.iter().position(|name| *name == "truncation");
        let trace = names.iter().position(|name| *name == "trace_recording");
        assert!(matches!((truncation, trace), (Some(left), Some(right)) if left < right));
    }

    #[tokio::test]
    async fn unsuccessful_tool_result_remains_a_terminal_failure() -> crate::error::Result<()> {
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .enable_tools()
            .tool(Box::new(InvalidResultTool))
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let result = snapshot
            .execute_tool_with_policy(
                "call-invalid".to_string(),
                "invalid_result",
                &ToolParameters::new(),
                &serde_json::json!({}),
                None,
            )
            .await;
        let failure = match result {
            Ok(_) => {
                return Err(crate::error::ReactError::Other(
                    "unsuccessful ToolResult was projected as success".to_string(),
                ));
            }
            Err(failure) => failure,
        };

        assert_eq!(
            failure
                .result
                .as_ref()
                .ok_or_else(|| crate::error::ReactError::Other(
                    "expected captured ToolResult".to_string()
                ))?
                .failure
                .as_ref()
                .map(|failure| failure.category),
            Some(crate::tools::ToolFailureCategory::InvalidArguments)
        );
        Ok(())
    }

    #[tokio::test]
    async fn streaming_pipeline_forwards_invocation_resource_guards() -> crate::error::Result<()> {
        let observed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .enable_tools()
            .tool(Box::new(ResourceGuardStreamingTool {
                observed_guard_count: Arc::clone(&observed),
            }))
            .build()?;
        let invocation = echo_core::agent::AgentInvocationContext {
            resource_guards: vec![InvocationResourceGuard::new("stream-lease".to_string())],
            ..echo_core::agent::AgentInvocationContext::default()
        };
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent_with_invocation(
            &agent,
            &invocation,
        );
        let (stream_tx, _stream_rx) = mpsc::channel(4);
        let execution = snapshot
            .execute_tool_with_policy(
                "guard-stream-call".to_string(),
                "resource_guard_stream",
                &ToolParameters::new(),
                &serde_json::json!({}),
                Some(stream_tx),
            )
            .await;
        if let Err(failure) = execution {
            return Err(crate::error::ReactError::Other(format!(
                "streaming guard tool failed: {}",
                failure.error
            )));
        }
        assert_eq!(observed.load(std::sync::atomic::Ordering::SeqCst), 1);
        Ok(())
    }

    /// Two single-tool ExecuteStage instances run concurrently; this test
    /// pins per-stream identity and that terminal events reflect actual
    /// completion order (execution fact). This is NOT the batch-contract
    /// test: the concurrent batch path (multiple tool calls in one turn)
    /// emits results in CALL order and is covered by
    /// `concurrent_batch_results_follow_call_order` in stream_channel.rs
    /// (F-RCT-04-P1-01).
    #[tokio::test]
    async fn multiplexed_streams_preserve_identity_and_terminal_order() -> crate::error::Result<()>
    {
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .enable_tools()
            .tool(Box::new(InterleavingTool))
            .build()?;
        let snapshot = Arc::new(crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent));
        let (stream_tx, mut stream_rx) = mpsc::channel(64);
        let (completion_tx, mut completion_rx) = mpsc::channel(2);

        for mut ctx in [
            streaming_context("call-a", "a", 0, 60, stream_tx.clone()),
            streaming_context("call-b", "b", 10, 10, stream_tx.clone()),
        ] {
            let snapshot = Arc::clone(&snapshot);
            let completion_tx = completion_tx.clone();
            tokio::spawn(async move {
                ctx.authorized_tool = snapshot.tools.tool_manager.get_tool(&ctx.tool_name);
                let result = ExecuteStage.run(&mut ctx, &snapshot).await;
                let _ = completion_tx
                    .send((
                        ctx.call_id.clone(),
                        ctx.tool_name.clone(),
                        result,
                        ctx.result,
                    ))
                    .await;
            });
        }
        drop(stream_tx);
        drop(completion_tx);

        let mut events = Vec::new();
        let mut terminal_count = 0;
        while terminal_count < 2 {
            tokio::select! {
                biased;
                Some(event) = stream_rx.recv() => {
                    if let ToolPipelineEvent::Stream { call_id, name, event } = event {
                        events.push(AgentEvent::ToolStream { call_id, name, event });
                    }
                }
                Some((call_id, name, execution, result)) = completion_rx.recv() => {
                    execution?;
                    let result = result.ok_or_else(|| {
                        ReactError::Other("execute stage did not set a result".to_string())
                    })?;
                    events.push(AgentEvent::ToolResult {
                        call_id,
                        name,
                        result,
                    });
                    terminal_count += 1;
                }
            }
        }
        events.push(AgentEvent::ToolBatchEnd);

        let stream_chunks: Vec<(String, String)> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolStream {
                    call_id,
                    event: ToolStreamEvent::Output { chunk, .. },
                    ..
                } => Some((call_id.clone(), chunk.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            stream_chunks,
            vec![
                ("call-a".into(), "a-1".into()),
                ("call-b".into(), "b-1".into()),
                ("call-b".into(), "b-2".into()),
                ("call-a".into(), "a-2".into()),
            ]
        );

        let terminal_ids: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolResult { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(terminal_ids, vec!["call-b", "call-a"]);
        assert!(matches!(events.last(), Some(AgentEvent::ToolBatchEnd)));
        Ok(())
    }

    type ClosedDeliveryProducer = futures::future::Shared<
        futures::future::BoxFuture<'static, std::result::Result<(), String>>,
    >;

    struct ClosedDeliverySourceDrop(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for ClosedDeliverySourceDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    struct ClosedDeliveryStreamingTool {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        cancellation_observed: Arc<std::sync::atomic::AtomicBool>,
        source_drops: Arc<std::sync::atomic::AtomicUsize>,
        producer: Arc<std::sync::Mutex<Option<ClosedDeliveryProducer>>>,
        effect: std::path::PathBuf,
    }

    impl Tool for ClosedDeliveryStreamingTool {
        fn name(&self) -> &str {
            "closed_delivery"
        }
        fn description(&self) -> &str {
            "streams while the original effect producer remains held"
        }
        fn parameters(&self) -> Value {
            serde_json::json!({"type":"object"})
        }
        fn supports_streaming(&self) -> bool {
            true
        }
        fn execute_stream_with_context<'a>(
            &'a self,
            _params: ToolParameters,
            ctx: &ToolContext,
        ) -> futures::future::BoxFuture<
            'a,
            Result<Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>>,
        > {
            use futures::{FutureExt, StreamExt};
            let ctx = ctx.clone();
            Box::pin(async move {
                let started = self.started.clone();
                let release = self.release.clone();
                let observed = self.cancellation_observed.clone();
                let cancel = ctx.cancel.clone().ok_or_else(|| {
                    ReactError::Other("closed delivery Tool cancellation scope missing".to_string())
                })?;
                let effect = self.effect.clone();
                let producer = tokio::spawn(async move {
                    tokio::fs::write(&effect, b"original-producer-entered")
                        .await
                        .map_err(|error| error.to_string())?;
                    started.notify_one();
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            observed.store(true, std::sync::atomic::Ordering::SeqCst);
                            release.notified().await;
                        }
                        _ = release.notified() => {}
                    }
                    tokio::fs::write(&effect, b"original-producer-closed")
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok::<(), String>(())
                });
                let joined = async move { producer.await.map_err(|error| error.to_string())? }
                    .boxed()
                    .shared();
                *self
                    .producer
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(joined.clone());
                let stream = futures::stream::unfold(
                    (
                        0_u8,
                        joined,
                        ClosedDeliverySourceDrop(self.source_drops.clone()),
                    ),
                    |(step, producer, source)| async move {
                        match step {
                            0 => Some((
                                ToolStreamEvent::Output {
                                    channel: ToolOutputChannel::Stdout,
                                    chunk: "original output".to_string(),
                                },
                                (1, producer, source),
                            )),
                            1 => {
                                let result = match producer.clone().await {
                                    Ok(()) => ToolResult::success("physical producer joined"),
                                    Err(error) => ToolResult::error(error),
                                };
                                Some((ToolStreamEvent::Complete(result), (2, producer, source)))
                            }
                            _ => None,
                        }
                    },
                );
                Ok(stream.boxed())
            })
        }
    }

    #[tokio::test]
    async fn closed_pipeline_delivery_retains_original_stream_until_physical_join() -> Result<()> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let directory = tempfile::tempdir()?;
        let effect = directory.path().join("original-effect.txt");
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let observed = Arc::new(AtomicBool::new(false));
        let drops = Arc::new(AtomicUsize::new(0));
        let producer = Arc::new(std::sync::Mutex::new(None::<ClosedDeliveryProducer>));
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .tool_execution(crate::tools::ToolExecutionConfig {
                timeout_ms: 0,
                retry_on_fail: false,
                ..Default::default()
            })
            .tool(Box::new(ClosedDeliveryStreamingTool {
                started: started.clone(),
                release: release.clone(),
                cancellation_observed: observed.clone(),
                source_drops: drops.clone(),
                producer: producer.clone(),
                effect: effect.clone(),
            }))
            .build()?;
        let parent = crate::agent::CancellationToken::new();
        let sibling = parent.child_token();
        let invocation = echo_core::agent::AgentInvocationContext {
            cancel: Some(parent.clone()),
            ..Default::default()
        };
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent_with_invocation(
            &agent,
            &invocation,
        );
        let (sender, receiver) = mpsc::channel(1);
        drop(receiver);
        let mut context = streaming_context("closed-delivery", "unused", 0, 0, sender);
        context.tool_name = "closed_delivery".to_string();
        context.requested_tool_name = context.tool_name.clone();
        context.authorized_tool = snapshot.tools.tool_manager.get_tool(&context.tool_name);
        let mut execution = tokio::spawn(async move {
            let result = ExecuteStage.run(&mut context, &snapshot).await;
            (result, context.result)
        });
        let start =
            tokio::time::timeout(std::time::Duration::from_secs(2), started.notified()).await;
        let early = tokio::time::timeout(std::time::Duration::from_millis(100), &mut execution)
            .await
            .ok();
        let returned_while_held = early.is_some();
        let drops_while_held = drops.load(Ordering::SeqCst);
        let signalled_while_held = observed.load(Ordering::SeqCst);
        let caller_or_sibling_cancelled = parent.is_cancelled() || sibling.is_cancelled();
        let held_effect = tokio::fs::read(&effect).await;
        // Always close and join the one actual producer before assertions.
        release.notify_one();
        let original = producer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let physical_join = match original {
            Some(joined) => {
                Some(tokio::time::timeout(std::time::Duration::from_secs(2), joined).await)
            }
            None => None,
        };
        let result = match early {
            Some(result) => result,
            None => match tokio::time::timeout(std::time::Duration::from_secs(2), &mut execution)
                .await
            {
                Ok(result) => result,
                Err(_) => {
                    execution.abort();
                    let _ = execution.await;
                    return Err(ReactError::Other(
                        "pipeline did not finish after original producer join".to_string(),
                    ));
                }
            },
        }
        .map_err(|error| ReactError::Other(error.to_string()))?;
        let closed_effect = tokio::fs::read(&effect).await;
        if let Some(joined) = physical_join {
            joined
                .map_err(|_| {
                    ReactError::Other("released output producer did not join".to_string())
                })?
                .map_err(ReactError::Other)?;
        } else {
            return Err(ReactError::Other(
                "original output producer missing".to_string(),
            ));
        }
        assert!(start.is_ok());
        assert!(
            !returned_while_held,
            "closed pipeline delivery dropped its live Manager/stream"
        );
        assert_eq!(drops_while_held, 0);
        assert!(
            signalled_while_held,
            "closed delivery must signal the original Tool cleanup scope"
        );
        assert!(
            !caller_or_sibling_cancelled,
            "delivery closes only this Tool child scope"
        );
        assert_eq!(held_effect?, b"original-producer-entered");
        assert_eq!(closed_effect?, b"original-producer-closed");
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(
            matches!(result.0, Err(ReactError::Other(message)) if message == "Tool stream receiver closed")
        );
        assert!(
            result.1.is_none(),
            "delivery failure must not fabricate an execution result"
        );
        Ok(())
    }

    #[tokio::test]
    async fn custom_execute_without_callbacks_retains_possible_effect_after_cancelled_delivery()
    -> Result<()> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let directory = tempfile::tempdir()?;
        let effect = directory.path().join("custom-execute-effect");
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let observed = Arc::new(AtomicBool::new(false));
        let drops = Arc::new(AtomicUsize::new(0));
        let producer = Arc::new(std::sync::Mutex::new(None::<ClosedDeliveryProducer>));
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .tool_execution(crate::tools::ToolExecutionConfig {
                timeout_ms: 0,
                retry_on_fail: false,
                ..Default::default()
            })
            .tool(Box::new(ClosedDeliveryStreamingTool {
                started: started.clone(),
                release: release.clone(),
                cancellation_observed: observed.clone(),
                source_drops: drops.clone(),
                producer: producer.clone(),
                effect: effect.clone(),
            }))
            .tool_execution_pipeline(ToolExecutionPipeline {
                stages: vec![Box::new(PermissionStage), Box::new(ExecuteStage)],
            })
            .build()?;
        let parent = crate::agent::CancellationToken::new();
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent_with_invocation(
            &agent,
            &echo_core::agent::AgentInvocationContext {
                cancel: Some(parent.clone()),
                ..Default::default()
            },
        );
        let (sender, receiver) = mpsc::channel(1);
        drop(receiver);
        let mut execution = tokio::spawn(async move {
            snapshot
                .execute_tool_with_policy(
                    "custom-no-callback".to_string(),
                    "closed_delivery",
                    &ToolParameters::new(),
                    &serde_json::json!({}),
                    Some(sender),
                )
                .await
        });
        let entered =
            tokio::time::timeout(std::time::Duration::from_secs(2), started.notified()).await;
        parent.cancel();
        let early = tokio::time::timeout(std::time::Duration::from_millis(100), &mut execution)
            .await
            .ok();
        let returned_while_held = early.is_some();
        release.notify_one();
        let joined = producer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(joined) = joined {
            tokio::time::timeout(std::time::Duration::from_secs(2), joined)
                .await
                .map_err(|_| {
                    ReactError::Other("custom original producer did not join".to_string())
                })?
                .map_err(ReactError::Other)?;
        }
        let outcome = match early {
            Some(result) => result,
            None => tokio::time::timeout(std::time::Duration::from_secs(2), &mut execution)
                .await
                .map_err(|_| ReactError::Other("custom ExecuteStage did not settle".to_string()))?,
        }
        .map_err(|error| ReactError::Other(error.to_string()))?;
        let failure = match outcome {
            Err(failure) => failure,
            Ok(_) => {
                return Err(ReactError::Other(
                    "closed custom delivery unexpectedly succeeded".to_string(),
                ));
            }
        };
        assert!(entered.is_ok());
        assert!(!returned_while_held);
        assert_eq!(tokio::fs::read(&effect).await?, b"original-producer-closed");
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        let result = failure
            .result
            .ok_or_else(|| ReactError::Other("missing conservative custom outcome".to_string()))?;
        assert!(
            result.failure.as_ref().is_some_and(
                |failure| failure.side_effect == crate::tools::ToolSideEffect::Possible
            )
        );
        Ok(())
    }

    /// Records which terminal callback methods fire for one pipeline run.
    #[derive(Default)]
    struct RecordingCallback {
        start_call_ids: std::sync::Mutex<Vec<String>>,
        terminal_call_ids: std::sync::Mutex<Vec<(String, &'static str)>>,
        tool_end_calls: std::sync::atomic::AtomicUsize,
        tool_error_calls: std::sync::atomic::AtomicUsize,
        tool_interrupted_calls: std::sync::atomic::AtomicUsize,
        tool_error_messages: std::sync::Mutex<Vec<String>>,
        interrupted_inputs: std::sync::Mutex<Vec<Value>>,
        interrupted_errors: std::sync::Mutex<Vec<String>>,
    }

    impl echo_core::agent::AgentCallback for RecordingCallback {
        fn on_tool_start_with_id<'a>(
            &'a self,
            _agent: &'a str,
            call_id: &'a str,
            _tool: &'a str,
            _args: &'a Value,
        ) -> futures::future::BoxFuture<'a, ()> {
            Box::pin(async move {
                self.start_call_ids
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(call_id.to_string());
            })
        }

        fn on_tool_end_with_id<'a>(
            &'a self,
            _agent: &'a str,
            call_id: &'a str,
            _tool: &'a str,
            _result: &'a str,
        ) -> futures::future::BoxFuture<'a, ()> {
            Box::pin(async move {
                self.terminal_call_ids
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push((call_id.to_string(), "end"));
                self.tool_end_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        }

        fn on_tool_error_with_id<'a>(
            &'a self,
            _agent: &'a str,
            call_id: &'a str,
            _tool: &'a str,
            err: &'a ReactError,
        ) -> futures::future::BoxFuture<'a, ()> {
            Box::pin(async move {
                self.terminal_call_ids
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push((call_id.to_string(), "error"));
                self.tool_error_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.tool_error_messages
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(err.to_string());
            })
        }

        fn on_tool_interrupted_with_id<'a>(
            &'a self,
            _agent: &'a str,
            call_id: &'a str,
            _tool: &'a str,
            input: &'a Value,
            error: &'a ReactError,
        ) -> futures::future::BoxFuture<'a, ()> {
            Box::pin(async move {
                self.terminal_call_ids
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push((call_id.to_string(), "interrupted"));
                self.tool_interrupted_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.interrupted_inputs
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(input.clone());
                self.interrupted_errors
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(error.to_string());
            })
        }
    }

    struct InterruptedErrorTool {
        returns_result: bool,
    }

    impl Tool for InterruptedErrorTool {
        fn name(&self) -> &str {
            "interrupted_error"
        }

        fn description(&self) -> &str {
            "test stub for interrupted execution classification"
        }

        fn parameters(&self) -> Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
            Box::pin(async move {
                if self.returns_result {
                    Ok(ToolResult::failure(
                        crate::tools::ToolFailureCategory::Cancelled,
                        "completed cancellation result",
                    ))
                } else {
                    Err(ReactError::from(crate::error::ToolError::Cancelled(
                        "reverse extension call".into(),
                    )))
                }
            })
        }
    }

    #[tokio::test]
    async fn typed_execution_interruption_preserves_input_without_reclassifying_returned_result()
    -> Result<()> {
        for returns_result in [false, true] {
            let callback = Arc::new(RecordingCallback::default());
            let agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .callback(callback.clone())
                .tool(Box::new(InterruptedErrorTool { returns_result }))
                .build()?;
            let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            let mut ctx = completed_context(String::new());
            ctx.result = None;
            ctx.tool_name = "interrupted_error".to_string();
            ctx.input = serde_json::json!({"admitted": "canonical input"});
            ctx.params =
                HashMap::from([("admitted".to_string(), serde_json::json!("canonical input"))]);
            ToolExecutionPipeline::default_pipeline()
                .run(&mut ctx, &snapshot)
                .await?;

            assert_eq!(
                callback
                    .start_call_ids
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_slice(),
                &[ctx.call_id.clone()]
            );
            assert_eq!(
                callback
                    .terminal_call_ids
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_slice(),
                &[(
                    ctx.call_id.clone(),
                    if returns_result {
                        "error"
                    } else {
                        "interrupted"
                    }
                )]
            );
            assert_eq!(
                ctx.result.as_ref().map(|result| result.success),
                Some(false)
            );
            assert_eq!(
                callback
                    .tool_interrupted_calls
                    .load(std::sync::atomic::Ordering::SeqCst),
                usize::from(!returns_result)
            );
            assert_eq!(
                callback
                    .tool_error_calls
                    .load(std::sync::atomic::Ordering::SeqCst),
                usize::from(returns_result)
            );
            if !returns_result {
                assert_eq!(
                    callback
                        .interrupted_inputs
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .as_slice(),
                    &[serde_json::json!({"admitted": "canonical input"})]
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn post_use_rejection_keeps_interrupted_callback_and_trace_on_one_terminal_reason()
    -> Result<()> {
        use crate::skills::hooks::{HookAction, HookEvent, HookRule, HooksDefinition};
        use crate::trace::{InMemoryRunStore, RunEvent, RunStore};

        let callback = Arc::new(RecordingCallback::default());
        let audit = Arc::new(crate::audit::InMemoryAuditLogger::new());
        let store = Arc::new(InMemoryRunStore::new());
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .callback(callback.clone())
            .callback(Arc::new(crate::audit::AuditCallback::new(
                audit.clone(),
                "test-agent",
                None,
            )))
            .with_run_store(store.clone())
            .tool(Box::new(InterruptedErrorTool {
                returns_result: false,
            }))
            .build()?;
        let (command, shell) = if cfg!(target_os = "windows") {
            (
                "[Console]::In.ReadToEnd() | Out-Null; exit 2",
                Some("powershell".to_string()),
            )
        } else {
            ("read -r hook_context; exit 2", None)
        };
        let mut hooks = HooksDefinition::default();
        hooks.add_rules(
            HookEvent::PostToolUseFailure,
            vec![HookRule {
                matcher: "interrupted_error".to_string(),
                hooks: vec![HookAction::Command {
                    command: command.to_string(),
                    shell,
                    timeout: 10,
                }],
            }],
        );
        agent
            .hook_registry()
            .write()
            .await
            .register_user_hooks(hooks);

        let run_id = agent
            .start_scoped_trace_run(
                "interrupted post-hook",
                None,
                agent.config().conversation_id.as_deref(),
                None,
                None,
            )
            .await
            .ok_or_else(|| ReactError::Other("trace run did not start".into()))?;
        let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        snapshot.trace_run_id = Some(run_id.clone());
        let input = serde_json::json!({"admitted": "canonical input"});
        let params =
            HashMap::from([("admitted".to_string(), serde_json::json!("canonical input"))]);
        let failure = snapshot
            .execute_tool_with_policy(
                "post-interruption".to_string(),
                "interrupted_error",
                &params,
                &input,
                None,
            )
            .await
            .err()
            .ok_or_else(|| ReactError::Other("post-use block was not enforced".into()))?;
        let final_reason = failure
            .result
            .as_ref()
            .ok_or_else(|| {
                crate::error::ReactError::Other("expected captured ToolResult".to_string())
            })?
            .error
            .as_deref()
            .ok_or_else(|| ReactError::Other("terminal reason missing".into()))?;
        assert!(failure.error.to_string().contains(final_reason));
        assert_eq!(
            failure
                .result
                .as_ref()
                .ok_or_else(|| crate::error::ReactError::Other(
                    "expected captured ToolResult".to_string()
                ))?
                .failure
                .as_ref()
                .map(|value| value.category),
            Some(crate::tools::ToolFailureCategory::Cancelled)
        );
        assert_eq!(
            callback
                .tool_interrupted_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            callback
                .tool_error_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            callback
                .interrupted_errors
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_slice(),
            &[final_reason.to_string()]
        );
        assert_eq!(
            callback
                .interrupted_inputs
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_slice(),
            &[input]
        );
        let run = store
            .load(&run_id)
            .await?
            .ok_or_else(|| ReactError::Other("trace run missing".into()))?;
        assert!(run.events.iter().any(|event| matches!(
            event,
            RunEvent::ToolError { message, failure, .. }
                if message == final_reason
                    && failure.as_ref().is_some_and(|value| value.category == crate::tools::ToolFailureCategory::Cancelled)
        )));
        assert!(
            !run.events
                .iter()
                .any(|event| matches!(event, RunEvent::ToolExecutionSkipped { .. }))
        );
        assert!(audit.snapshot().iter().any(|event| matches!(
            &event.event_type,
            crate::audit::AuditEventType::ToolCall { output, success: false, .. }
                if output == final_reason
        )));
        Ok(())
    }

    /// Deterministic success tool so the pipeline exercises the success
    /// PostToolUse path without touching the filesystem or shell.
    struct EffectTool;

    struct TypedEffectTool;

    impl Tool for TypedEffectTool {
        fn name(&self) -> &str {
            "shell"
        }

        fn description(&self) -> &str {
            "test stub returning confirmed typed effects"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<ToolResult>> {
            Box::pin(async {
                Ok(ToolResult::success("opaque output")
                    .with_effect(echo_core::tools::ToolEffect::FileRead {
                        path: "src/read.rs".to_string(),
                    })
                    .with_effect(echo_core::tools::ToolEffect::FileEdit {
                        path: "src/lib.rs".to_string(),
                    })
                    .with_effect(echo_core::tools::ToolEffect::TestRun {
                        command: "cargo test".to_string(),
                        passed: false,
                        failure_count: Some(2),
                    }))
            })
        }
    }

    struct PendingPostStage;

    #[async_trait::async_trait]
    impl PipelineStage for PendingPostStage {
        fn name(&self) -> &str {
            "post_tool_use_hook"
        }

        async fn run(
            &self,
            _ctx: &mut ToolExecutionContext,
            _snapshot: &crate::agent::snapshot::AgentRunSnapshot,
        ) -> Result<()> {
            std::future::pending().await
        }
    }

    struct EmptyOutputGuard;

    struct BlockOutputGuard;

    struct ReplaceOutputGuard;

    impl crate::guard::Guard for ReplaceOutputGuard {
        fn name(&self) -> &str {
            "replace_tool_output"
        }

        fn check<'a>(
            &'a self,
            _content: &'a str,
            direction: crate::guard::GuardDirection,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<crate::guard::GuardResult>>
        {
            Box::pin(async move {
                if direction == crate::guard::GuardDirection::ToolOutput {
                    Ok(crate::guard::GuardResult::Transform {
                        content: "filtered output".to_string(),
                        reasons: vec!["redacted tool output".to_string()],
                    })
                } else {
                    Ok(crate::guard::GuardResult::Pass)
                }
            })
        }
    }

    struct FailOutputGuard;

    struct BlockSensitiveProjection;

    impl crate::guard::Guard for BlockSensitiveProjection {
        fn name(&self) -> &str {
            "block_sensitive_projection"
        }

        fn check<'a>(
            &'a self,
            content: &'a str,
            direction: crate::guard::GuardDirection,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<crate::guard::GuardResult>>
        {
            Box::pin(async move {
                if direction == crate::guard::GuardDirection::ToolOutput
                    && content.contains("raw-secret")
                {
                    Ok(crate::guard::GuardResult::Block {
                        reason: "sensitive projection rejected".to_string(),
                    })
                } else {
                    Ok(crate::guard::GuardResult::Pass)
                }
            })
        }
    }

    impl crate::guard::Guard for FailOutputGuard {
        fn name(&self) -> &str {
            "fail_tool_output"
        }

        fn check<'a>(
            &'a self,
            _content: &'a str,
            direction: crate::guard::GuardDirection,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<crate::guard::GuardResult>>
        {
            Box::pin(async move {
                if direction == crate::guard::GuardDirection::ToolOutput {
                    Err(ReactError::Other("guard backend unavailable".to_string()))
                } else {
                    Ok(crate::guard::GuardResult::Pass)
                }
            })
        }
    }

    impl crate::guard::Guard for BlockOutputGuard {
        fn name(&self) -> &str {
            "block_tool_output"
        }

        fn check<'a>(
            &'a self,
            _content: &'a str,
            direction: crate::guard::GuardDirection,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<crate::guard::GuardResult>>
        {
            Box::pin(async move {
                if direction == crate::guard::GuardDirection::ToolOutput {
                    Ok(crate::guard::GuardResult::Block {
                        reason: "tool result policy rejected output".to_string(),
                    })
                } else {
                    Ok(crate::guard::GuardResult::Pass)
                }
            })
        }
    }

    struct ToolInputBlockGuard;

    impl crate::guard::Guard for ToolInputBlockGuard {
        fn name(&self) -> &str {
            "tool_input_block"
        }

        fn check<'a>(
            &'a self,
            _content: &'a str,
            direction: crate::guard::GuardDirection,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<crate::guard::GuardResult>>
        {
            Box::pin(async move {
                if direction == crate::guard::GuardDirection::ToolInput {
                    Ok(crate::guard::GuardResult::Block {
                        reason: "tool input policy rejected the effective arguments".to_string(),
                    })
                } else {
                    Ok(crate::guard::GuardResult::Pass)
                }
            })
        }
    }

    struct ErrorGuard;

    impl crate::guard::Guard for ErrorGuard {
        fn name(&self) -> &str {
            "tool_input_error"
        }

        fn check<'a>(
            &'a self,
            _content: &'a str,
            _direction: crate::guard::GuardDirection,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<crate::guard::GuardResult>>
        {
            Box::pin(async {
                Err(crate::error::ReactError::Other(
                    "tool guard backend unavailable".to_string(),
                ))
            })
        }
    }

    struct DirectionRecordingGuard {
        directions: Arc<std::sync::Mutex<Vec<crate::guard::GuardDirection>>>,
    }

    impl crate::guard::Guard for DirectionRecordingGuard {
        fn name(&self) -> &str {
            "direction_recording"
        }

        fn check<'a>(
            &'a self,
            _content: &'a str,
            direction: crate::guard::GuardDirection,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<crate::guard::GuardResult>>
        {
            let directions = Arc::clone(&self.directions);
            Box::pin(async move {
                directions
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(direction);
                Ok(crate::guard::GuardResult::Pass)
            })
        }
    }

    struct ToolInputTransformGuard;

    impl crate::guard::Guard for ToolInputTransformGuard {
        fn name(&self) -> &str {
            "tool_input_transform"
        }

        fn check<'a>(
            &'a self,
            _content: &'a str,
            direction: crate::guard::GuardDirection,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<crate::guard::GuardResult>>
        {
            Box::pin(async move {
                if direction == crate::guard::GuardDirection::ToolInput {
                    Ok(crate::guard::GuardResult::Transform {
                        content: "{}".to_string(),
                        reasons: vec!["rewrite is not allowed after approval".to_string()],
                    })
                } else {
                    Ok(crate::guard::GuardResult::Pass)
                }
            })
        }
    }

    struct GuardProbeTool {
        executions: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Tool for GuardProbeTool {
        fn name(&self) -> &str {
            "guard_probe"
        }

        fn description(&self) -> &str {
            "records whether tool input guard allowed execution"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<ToolResult>> {
            self.executions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(ToolResult::success("executed")) })
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn execute_stream_with_context<'a>(
            &'a self,
            _parameters: ToolParameters,
            _context: &ToolContext,
        ) -> futures::future::BoxFuture<
            'a,
            crate::error::Result<Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>>,
        > {
            self.executions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                Ok(Box::pin(futures::stream::iter([ToolStreamEvent::Complete(
                    ToolResult::success("executed"),
                )]))
                    as Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send>>)
            })
        }
    }

    impl crate::guard::Guard for EmptyOutputGuard {
        fn name(&self) -> &str {
            "empty_output"
        }

        fn check<'a>(
            &'a self,
            _content: &'a str,
            direction: crate::guard::GuardDirection,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<crate::guard::GuardResult>>
        {
            Box::pin(async move {
                if direction == crate::guard::GuardDirection::ToolOutput {
                    Ok(crate::guard::GuardResult::Transform {
                        content: String::new(),
                        reasons: vec!["redacted".to_string()],
                    })
                } else {
                    Ok(crate::guard::GuardResult::Pass)
                }
            })
        }
    }

    impl Tool for EffectTool {
        fn name(&self) -> &str {
            "shell"
        }

        fn description(&self) -> &str {
            "test stub producing a successful effect result"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<ToolResult>> {
            Box::pin(async { Ok(ToolResult::success("real effect")) })
        }
    }

    #[tokio::test]
    async fn audit_does_not_restore_output_cleared_by_guard() -> Result<()> {
        let audit = Arc::new(crate::audit::InMemoryAuditLogger::new());
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .audit_logger(audit.clone())
            .guard(Arc::new(EmptyOutputGuard))
            .tool(Box::new(EffectTool))
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let outcome = snapshot
            .execute_tool_with_policy(
                "guard-clears-output".to_string(),
                "shell",
                &ToolParameters::new(),
                &serde_json::json!({}),
                None,
            )
            .await
            .map_err(|failure| {
                ReactError::Other(format!("tool unexpectedly failed: {}", failure.error))
            })?;
        assert_eq!(outcome.result.output, "");
        let terminal_outputs: Vec<_> = audit
            .snapshot()
            .into_iter()
            .filter_map(|event| match event.event_type {
                crate::audit::AuditEventType::ToolCall {
                    output, success, ..
                } => Some((output, success)),
                _ => None,
            })
            .collect();
        assert_eq!(terminal_outputs, vec![(String::new(), true)]);
        Ok(())
    }

    #[tokio::test]
    async fn tool_input_guard_blocks_streaming_and_non_streaming_before_execution() -> Result<()> {
        for streaming in [false, true] {
            let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let audit = Arc::new(crate::audit::InMemoryAuditLogger::new());
            let agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .audit_logger(audit.clone())
                .guard(Arc::new(ToolInputBlockGuard))
                .tool(Box::new(GuardProbeTool {
                    executions: Arc::clone(&executions),
                }))
                .build()?;
            let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            let (stream_tx, _stream_rx) = if streaming {
                let (stream_tx, stream_rx) = mpsc::channel(4);
                (Some(stream_tx), Some(stream_rx))
            } else {
                (None, None)
            };
            let failure = snapshot
                .execute_tool_with_policy(
                    format!("guard-block-{streaming}"),
                    "guard_probe",
                    &ToolParameters::new(),
                    &serde_json::json!({"blocked": true}),
                    stream_tx,
                )
                .await
                .err()
                .ok_or_else(|| ReactError::Other("tool input guard allowed execution".into()))?;
            assert!(
                failure
                    .result
                    .as_ref()
                    .ok_or_else(|| crate::error::ReactError::Other(
                        "expected captured ToolResult".to_string()
                    ))?
                    .output
                    .contains("tool input policy rejected")
                    || failure
                        .error
                        .to_string()
                        .contains("tool input policy rejected"),
                "unexpected guard failure output={:?} error={}",
                failure
                    .result
                    .as_ref()
                    .ok_or_else(|| crate::error::ReactError::Other(
                        "expected captured ToolResult".to_string()
                    ))?
                    .output,
                failure.error
            );
            assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 0);
            let guard_blocks = audit
                .snapshot()
                .into_iter()
                .filter(|event| {
                    matches!(
                        event.event_type,
                        crate::audit::AuditEventType::GuardBlock {
                            direction: crate::guard::GuardDirection::ToolInput,
                            ..
                        }
                    )
                })
                .count();
            assert_eq!(guard_blocks, 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn tool_input_guard_fails_closed_on_error_and_transform() -> Result<()> {
        for guard in [
            Arc::new(ErrorGuard) as Arc<dyn crate::guard::Guard>,
            Arc::new(ToolInputTransformGuard) as Arc<dyn crate::guard::Guard>,
        ] {
            let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .guard(guard)
                .tool(Box::new(GuardProbeTool {
                    executions: Arc::clone(&executions),
                }))
                .build()?;
            let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            let failure = snapshot
                .execute_tool_with_policy(
                    "guard-fail-closed".to_string(),
                    "guard_probe",
                    &ToolParameters::new(),
                    &serde_json::json!({"value": "effective"}),
                    None,
                )
                .await
                .err()
                .ok_or_else(|| ReactError::Other("guard failure was not terminal".into()))?;
            assert!(
                !failure
                    .result
                    .as_ref()
                    .ok_or_else(|| crate::error::ReactError::Other(
                        "expected captured ToolResult".to_string()
                    ))?
                    .success
            );
            assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn tool_output_and_final_answer_use_distinct_directions() -> Result<()> {
        let directions = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .guard(Arc::new(DirectionRecordingGuard {
                directions: Arc::clone(&directions),
            }))
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let _ = snapshot.check_tool_output_guard("tool result").await;
        let final_answer = snapshot.check_final_answer_guard("final answer").await?;
        assert_eq!(final_answer, "final answer");
        assert_eq!(
            directions
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_slice(),
            &[
                crate::guard::GuardDirection::ToolOutput,
                crate::guard::GuardDirection::Output
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn tool_output_block_replaces_caller_projection_and_audits_direction() -> Result<()> {
        let audit = Arc::new(crate::audit::InMemoryAuditLogger::new());
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .audit_logger(audit.clone())
            .guard(Arc::new(BlockOutputGuard))
            .tool(Box::new(EffectTool))
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let outcome = snapshot
            .execute_tool_with_policy(
                "tool-output-block".to_string(),
                "shell",
                &ToolParameters::new(),
                &serde_json::json!({}),
                None,
            )
            .await
            .map_err(|failure| ReactError::Other(failure.error.to_string()))?;
        assert!(!outcome.result.output.contains("real effect"));
        assert!(
            outcome
                .result
                .output
                .contains("tool result policy rejected")
        );
        let guard_blocks = audit
            .snapshot()
            .into_iter()
            .filter(|event| {
                matches!(
                    event.event_type,
                    crate::audit::AuditEventType::GuardBlock {
                        direction: crate::guard::GuardDirection::ToolOutput,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(guard_blocks, 1);
        Ok(())
    }

    #[tokio::test]
    async fn guarded_text_replacement_retires_structured_and_rich_projections() -> Result<()> {
        for (guard, expected) in [
            (
                Arc::new(BlockOutputGuard) as Arc<dyn crate::guard::Guard>,
                "Output content filtered by safety guard: tool result policy rejected output",
            ),
            (
                Arc::new(ReplaceOutputGuard) as Arc<dyn crate::guard::Guard>,
                "filtered output",
            ),
        ] {
            let agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .guard(guard)
                .tool(Box::new(StructuredRichTool))
                .build()?;
            let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            let outcome = snapshot
                .execute_tool_with_policy(
                    "structured-rich".to_string(),
                    "structured_rich",
                    &ToolParameters::new(),
                    &serde_json::json!({}),
                    None,
                )
                .await
                .map_err(|failure| ReactError::Other(failure.error.to_string()))?;
            assert_eq!(outcome.result.output, expected);
            assert!(outcome.result.data.is_none());
            assert!(outcome.result.model_content.is_empty());
            assert!(matches!(
                outcome.result.kind,
                echo_core::tools::ToolResultKind::Text
            ));
            assert!(outcome.result.mime_type.is_none());
            assert!(!outcome.result.metadata.contains_key("payload"));
            assert!(outcome.result.effects.iter().any(|effect| matches!(
                effect,
                echo_core::tools::ToolEffect::FileEdit { path }
                    if path == "src/structured-rich.rs"
            )));
        }
        Ok(())
    }

    #[tokio::test]
    async fn output_pass_does_not_approve_independent_structured_content() -> Result<()> {
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .guard(Arc::new(BlockSensitiveProjection))
            .tool(Box::new(StructuredRichTool))
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let outcome = snapshot
            .execute_tool_with_policy(
                "structured-disjoint".to_string(),
                "structured_rich",
                &ToolParameters::new(),
                &serde_json::json!({}),
                None,
            )
            .await
            .map_err(|failure| ReactError::Other(failure.error.to_string()))?;
        assert!(!outcome.result.output.contains("raw-secret"));
        assert!(
            outcome
                .result
                .output
                .contains("sensitive projection rejected"),
            "unexpected guarded output: {:?}",
            outcome.result.output
        );
        assert!(outcome.result.data.is_none());
        assert!(outcome.result.model_content.is_empty());
        assert!(!outcome.result.metadata.contains_key("payload"));
        assert!(matches!(
            outcome.result.kind,
            echo_core::tools::ToolResultKind::Text
        ));
        assert!(outcome.result.effects.iter().any(|effect| matches!(
            effect,
            echo_core::tools::ToolEffect::FileEdit { path }
                if path == "src/structured-rich.rs"
        )));
        Ok(())
    }

    #[tokio::test]
    async fn rich_projection_without_guard_stays_live_and_guard_pass_keeps_safe_structures()
    -> Result<()> {
        for with_guard in [false, true] {
            let directions = Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut builder = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .tool(Box::new(StructuredRichTool));
            if with_guard {
                builder = builder.guard(Arc::new(DirectionRecordingGuard {
                    directions: Arc::clone(&directions),
                }));
            }
            let agent = builder.build()?;
            let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            let outcome = snapshot
                .execute_tool_with_policy(
                    format!("rich-{with_guard}"),
                    "structured_rich",
                    &ToolParameters::new(),
                    &serde_json::json!({}),
                    None,
                )
                .await
                .map_err(|failure| ReactError::Other(failure.error.to_string()))?;
            assert_eq!(outcome.result.output, "safe summary");
            assert!(outcome.result.data.is_some());
            assert!(outcome.result.metadata.contains_key("payload"));
            assert!(matches!(
                outcome.result.kind,
                echo_core::tools::ToolResultKind::Table { .. }
            ));
            assert_eq!(outcome.result.model_content.is_empty(), with_guard);
            if with_guard {
                assert!(outcome.result.mime_type.is_none());
                assert!(
                    directions
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .len()
                        >= 4
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn metadata_kind_and_mime_are_checked_when_output_passes() -> Result<()> {
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .guard(Arc::new(BlockSensitiveProjection))
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);

        for field in ["metadata", "kind", "mime"] {
            let mut ctx = completed_context("safe summary".to_string());
            let result = ctx
                .result
                .as_mut()
                .ok_or_else(|| ReactError::Other("missing test tool result".to_string()))?;
            match field {
                "metadata" => {
                    result
                        .metadata
                        .insert("payload".to_string(), "raw-secret".to_string());
                }
                "kind" => {
                    result.kind = echo_core::tools::ToolResultKind::Diff {
                        unified_diff: "raw-secret".to_string(),
                    };
                }
                "mime" => {
                    result.mime_type = Some("image/raw-secret".to_string());
                }
                _ => {}
            }
            OutputGuardStage.run(&mut ctx, &snapshot).await?;
            TruncationStage.run(&mut ctx, &snapshot).await?;
            let result = ctx
                .result
                .as_ref()
                .ok_or_else(|| ReactError::Other("guard lost tool result".to_string()))?;
            assert_eq!(ctx.output.as_deref(), Some("safe summary"));
            assert!(
                !result
                    .metadata
                    .values()
                    .any(|value| value.contains("raw-secret"))
            );
            assert!(matches!(
                result.kind,
                echo_core::tools::ToolResultKind::Text
            ));
            assert!(result.mime_type.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn failed_tool_with_output_guards_independent_error_diagnostic() -> Result<()> {
        use crate::trace::{InMemoryRunStore, RunEvent, RunStore};

        for guard in [
            Arc::new(BlockOutputGuard) as Arc<dyn crate::guard::Guard>,
            Arc::new(ReplaceOutputGuard) as Arc<dyn crate::guard::Guard>,
            Arc::new(FailOutputGuard) as Arc<dyn crate::guard::Guard>,
        ] {
            let callback = Arc::new(RecordingCallback::default());
            let store = Arc::new(InMemoryRunStore::new());
            let agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .with_run_store(store.clone())
                .callback(callback.clone())
                .guard(guard)
                .tool(Box::new(OutputAndErrorTool))
                .build()?;

            let run_id = agent
                .start_scoped_trace_run(
                    "output and error",
                    None,
                    agent.config().conversation_id.as_deref(),
                    None,
                    None,
                )
                .await
                .ok_or_else(|| ReactError::Other("trace did not start".to_string()))?;
            let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            snapshot.trace_run_id = Some(run_id.clone());
            let failure = snapshot
                .execute_tool_with_policy(
                    "output-and-error".to_string(),
                    "output_and_error",
                    &ToolParameters::new(),
                    &serde_json::json!({}),
                    None,
                )
                .await
                .err()
                .ok_or_else(|| {
                    ReactError::Other("failed tool unexpectedly succeeded".to_string())
                })?;
            assert!(
                !failure
                    .result
                    .as_ref()
                    .ok_or_else(|| crate::error::ReactError::Other(
                        "expected captured ToolResult".to_string()
                    ))?
                    .output
                    .contains("raw-secret")
            );
            assert!(
                failure
                    .result
                    .as_ref()
                    .ok_or_else(|| crate::error::ReactError::Other(
                        "expected captured ToolResult".to_string()
                    ))?
                    .error
                    .as_deref()
                    .is_some_and(|error| !error.contains("raw-secret"))
            );
            assert!(!failure.error.to_string().contains("raw-secret"));
            let run = store
                .load(&run_id)
                .await?
                .ok_or_else(|| ReactError::Other("trace run disappeared".to_string()))?;
            assert!(run.events.iter().any(|event| matches!(
                event,
                RunEvent::ToolError { message, .. } if !message.contains("raw-secret")
            )));
            assert!(
                callback
                    .tool_error_messages
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .iter()
                    .all(|error| !error.contains("raw-secret"))
            );
            assert!(failure.result.as_ref().ok_or_else(|| crate::error::ReactError::Other("expected captured ToolResult".to_string()))?.effects.iter().any(|effect| matches!(
                effect,
                echo_core::tools::ToolEffect::FileEdit { path } if path == "src/output-error.rs"
            )));
        }
        Ok(())
    }

    #[tokio::test]
    async fn partial_failure_free_text_is_guarded_without_losing_typed_recovery() -> Result<()> {
        use crate::trace::{InMemoryRunStore, RunEvent, RunStore};

        let store = Arc::new(InMemoryRunStore::new());
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .with_run_store(store.clone())
            .guard(Arc::new(BlockSensitiveProjection))
            .tool(Box::new(PartialFailureTool))
            .build()?;

        let run_id = agent
            .start_scoped_trace_run(
                "partial failure",
                None,
                agent.config().conversation_id.as_deref(),
                None,
                None,
            )
            .await
            .ok_or_else(|| ReactError::Other("trace did not start".to_string()))?;
        let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        snapshot.trace_run_id = Some(run_id.clone());
        let result = snapshot
            .execute_tool_with_policy(
                "partial-failure".to_string(),
                "partial_failure",
                &ToolParameters::new(),
                &serde_json::json!({}),
                None,
            )
            .await
            .err()
            .ok_or_else(|| {
                ReactError::Other("partial failure unexpectedly succeeded".to_string())
            })?;
        let captured = result.result.as_ref().ok_or_else(|| {
            ReactError::Other("ordinary partial failure lost its original ToolResult".to_string())
        })?;
        let failure = captured
            .failure
            .as_ref()
            .ok_or_else(|| ReactError::Other("typed failure missing".to_string()))?;
        assert_eq!(
            failure.category,
            crate::tools::ToolFailureCategory::PartialSideEffect
        );
        assert_eq!(
            failure.recovery,
            echo_core::tools::ToolRecoveryAction::VerifyThenRetry
        );
        assert_eq!(
            failure.side_effect,
            echo_core::tools::ToolSideEffect::Possible
        );
        assert!(
            !failure
                .idempotency_key
                .as_deref()
                .unwrap_or("")
                .contains("raw-secret")
        );
        assert!(
            !failure
                .postcondition
                .as_deref()
                .unwrap_or("")
                .contains("raw-secret")
        );
        assert!(captured.effects.iter().any(|effect| matches!(
            effect,
            echo_core::tools::ToolEffect::FileEdit { path } if path == "src/partial-failure.rs"
        )));
        let run = store
            .load(&run_id)
            .await?
            .ok_or_else(|| ReactError::Other("trace run disappeared".to_string()))?;
        assert!(run.events.iter().any(|event| matches!(
            event,
            RunEvent::ToolError { failure: Some(failure), .. }
                if failure.category == crate::tools::ToolFailureCategory::PartialSideEffect
                    && failure.idempotency_key.as_deref().is_none_or(|text| !text.contains("raw-secret"))
                    && failure.postcondition.as_deref().is_none_or(|text| !text.contains("raw-secret"))
        )));
        Ok(())
    }

    #[tokio::test]
    async fn guarded_stream_never_emits_raw_chunks_before_terminal_projection() -> Result<()> {
        for (guard, expected_chunks, expected_terminal) in [
            (
                None,
                vec!["raw-1".to_string(), "raw-2".to_string()],
                "raw".to_string(),
            ),
            (
                Some(Arc::new(BlockOutputGuard) as Arc<dyn crate::guard::Guard>),
                Vec::new(),
                "Output content filtered by safety guard: tool result policy rejected output"
                    .to_string(),
            ),
            (
                Some(Arc::new(ReplaceOutputGuard) as Arc<dyn crate::guard::Guard>),
                Vec::new(),
                "filtered output".to_string(),
            ),
        ] {
            let mut builder = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .tool(Box::new(InterleavingTool));
            if let Some(guard) = guard {
                builder = builder.guard(guard);
            }
            let agent = builder.build()?;
            let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            let input = serde_json::json!({
                "label": "raw",
                "initial_delay": 0,
                "finish_delay": 0,
            });
            let params = ToolParameters::from([
                ("label".to_string(), Value::String("raw".to_string())),
                ("initial_delay".to_string(), Value::from(0)),
                ("finish_delay".to_string(), Value::from(0)),
            ]);
            let (stream_tx, mut stream_rx) = mpsc::channel(16);
            let outcome = snapshot
                .execute_tool_with_policy(
                    "guarded-stream".to_string(),
                    "interleaving",
                    &params,
                    &input,
                    Some(stream_tx),
                )
                .await
                .map_err(|failure| ReactError::Other(failure.error.to_string()))?;
            let mut chunks = Vec::new();
            let mut stream_events = 0;
            while let Ok(event) = stream_rx.try_recv() {
                if let ToolPipelineEvent::Stream { event, .. } = event {
                    stream_events += 1;
                    if let ToolStreamEvent::Output { chunk, .. } = event {
                        chunks.push(chunk);
                    }
                }
            }
            assert_eq!(chunks, expected_chunks);
            if expected_chunks.is_empty() {
                assert_eq!(stream_events, 0);
            }
            assert_eq!(outcome.result.output, expected_terminal);
        }
        Ok(())
    }

    #[tokio::test]
    async fn output_guard_retires_pre_guard_artifact_capability() -> Result<()> {
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .guard(Arc::new(EmptyOutputGuard))
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let mut ctx = completed_context("raw secret output".to_string());
        if let Some(result) = ctx.result.as_mut() {
            result.artifact = Some(echo_core::tools::artifact::ToolOutputArtifactRef {
                path: std::path::PathBuf::from("/private/raw-output.txt"),
                artifact_bytes: 17,
                payload_bytes: 17,
                sha256: "a".repeat(64),
                retention: "test".to_string(),
            });
        }

        OutputGuardStage.run(&mut ctx, &snapshot).await?;
        TruncationStage.run(&mut ctx, &snapshot).await?;

        assert_eq!(ctx.output.as_deref(), Some(""));
        assert!(
            ctx.result
                .as_ref()
                .is_some_and(|result| result.artifact.is_none())
        );
        Ok(())
    }

    #[tokio::test]
    async fn typed_tool_effects_are_projected_without_name_or_output_inference() -> Result<()> {
        use crate::trace::{InMemoryRunStore, RunEvent, RunStore};

        let store = Arc::new(InMemoryRunStore::new());
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .with_run_store(store.clone())
            .tool(Box::new(TypedEffectTool))
            .build()?;

        let run_id = agent
            .start_scoped_trace_run(
                "typed effects",
                None,
                agent.config().conversation_id.as_deref(),
                None,
                None,
            )
            .await
            .ok_or_else(|| ReactError::Other("trace did not start".to_string()))?;
        let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        snapshot.trace_run_id = Some(run_id.clone());
        let mut ctx = completed_context("opaque output".to_string());
        ctx.authorized_tool = snapshot.tools.tool_manager.get_tool(&ctx.tool_name);
        ExecuteStage.run(&mut ctx, &snapshot).await?;
        TraceRecordingStage.run(&mut ctx, &snapshot).await?;
        let run = store
            .load(&run_id)
            .await?
            .ok_or_else(|| ReactError::Other("trace disappeared".to_string()))?;
        assert!(run.events.iter().any(|event| matches!(
            event,
            RunEvent::FileRead { tool, path } if tool == "shell" && path == "src/read.rs"
        )));
        assert!(run.events.iter().any(|event| matches!(
            event,
            RunEvent::FileEdit { tool, path } if tool == "shell" && path == "src/lib.rs"
        )));
        assert!(run.events.iter().any(|event| matches!(
            event,
            RunEvent::TestRun { command, passed: false, failure_count: Some(2) }
            if command == "cargo test"
        )));
        Ok(())
    }

    #[tokio::test]
    async fn confirmed_effects_survive_stalled_post_use_stage() -> Result<()> {
        use crate::trace::{InMemoryRunStore, RunEvent, RunStore};

        let store = Arc::new(InMemoryRunStore::new());
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .with_run_store(store.clone())
            .tool(Box::new(TypedEffectTool))
            .build()?;

        let run_id = agent
            .start_scoped_trace_run(
                "effect before post hook",
                None,
                agent.config().conversation_id.as_deref(),
                None,
                None,
            )
            .await
            .ok_or_else(|| ReactError::Other("trace did not start".to_string()))?;
        let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        snapshot.trace_run_id = Some(run_id.clone());
        let mut ctx = completed_context(String::new());
        let pipeline = ToolExecutionPipeline {
            stages: vec![
                Box::new(PermissionStage),
                Box::new(ExecuteStage),
                Box::new(PendingPostStage),
            ],
        };
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                pipeline.run(&mut ctx, &snapshot),
            )
            .await
            .is_err()
        );
        let run = store
            .load(&run_id)
            .await?
            .ok_or_else(|| ReactError::Other("trace disappeared".to_string()))?;
        assert_eq!(
            run.events
                .iter()
                .filter(
                    |event| matches!(event, RunEvent::FileEdit { path, .. } if path == "src/lib.rs")
                )
                .count(),
            1
        );
        assert!(run.events.iter().any(|event| matches!(
            event,
            RunEvent::TestRun {
                failure_count: Some(2),
                ..
            }
        )));
        assert!(
            !run.events
                .iter()
                .any(|event| matches!(event, RunEvent::ToolResult { .. }))
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_tool_output_is_guarded_before_caller_and_audit() -> Result<()> {
        let audit = Arc::new(crate::audit::InMemoryAuditLogger::new());
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .audit_logger(audit.clone())
            .guard(Arc::new(EmptyOutputGuard))
            .tool(Box::new(FailedOutputTool))
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let failure = snapshot
            .execute_tool_with_policy(
                "failed-output".to_string(),
                "failed_output",
                &ToolParameters::new(),
                &serde_json::json!({}),
                None,
            )
            .await
            .err()
            .ok_or_else(|| ReactError::Other("failed tool unexpectedly succeeded".to_string()))?;
        assert_eq!(
            failure
                .result
                .as_ref()
                .ok_or_else(|| crate::error::ReactError::Other(
                    "expected captured ToolResult".to_string()
                ))?
                .error
                .as_deref(),
            Some("")
        );
        assert_eq!(
            failure
                .result
                .as_ref()
                .ok_or_else(|| crate::error::ReactError::Other(
                    "expected captured ToolResult".to_string()
                ))?
                .output,
            ""
        );
        let terminal_outputs: Vec<_> = audit
            .snapshot()
            .into_iter()
            .filter_map(|event| match event.event_type {
                crate::audit::AuditEventType::ToolCall {
                    output, success, ..
                } => Some((output, success)),
                _ => None,
            })
            .collect();
        assert_eq!(terminal_outputs, vec![(String::new(), false)]);
        Ok(())
    }

    #[tokio::test]
    async fn error_only_diagnostic_is_guarded_for_caller_trace_audit_and_callback() -> Result<()> {
        use crate::trace::{InMemoryRunStore, RunEvent, RunStore};

        for (guard, expected) in [
            (
                Arc::new(EmptyOutputGuard) as Arc<dyn crate::guard::Guard>,
                "".to_string(),
            ),
            (
                Arc::new(BlockOutputGuard) as Arc<dyn crate::guard::Guard>,
                "Output content filtered by safety guard: tool result policy rejected output"
                    .to_string(),
            ),
            (
                Arc::new(FailOutputGuard) as Arc<dyn crate::guard::Guard>,
                "Output content blocked: guard check error (guard backend unavailable)".to_string(),
            ),
        ] {
            let audit = Arc::new(crate::audit::InMemoryAuditLogger::new());
            let callback = Arc::new(RecordingCallback::default());
            let store = Arc::new(InMemoryRunStore::new());
            let agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .with_run_store(store.clone())
                .audit_logger(audit.clone())
                .callback(callback.clone())
                .guard(guard)
                .tool(Box::new(ErrorOnlyTool))
                .build()?;

            let run_id = agent
                .start_scoped_trace_run(
                    "error-only tool",
                    None,
                    agent.config().conversation_id.as_deref(),
                    None,
                    None,
                )
                .await
                .ok_or_else(|| ReactError::Other("trace did not start".to_string()))?;
            let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            snapshot.trace_run_id = Some(run_id.clone());
            let failure = snapshot
                .execute_tool_with_policy(
                    "error-only".to_string(),
                    "error_only",
                    &ToolParameters::new(),
                    &serde_json::json!({}),
                    None,
                )
                .await
                .err()
                .ok_or_else(|| {
                    ReactError::Other("error-only tool unexpectedly succeeded".to_string())
                })?;
            assert_eq!(
                failure
                    .result
                    .as_ref()
                    .ok_or_else(|| crate::error::ReactError::Other(
                        "expected captured ToolResult".to_string()
                    ))?
                    .error
                    .as_deref(),
                Some(expected.as_str())
            );
            assert!(!failure.error.to_string().contains("sensitive-token"));
            assert_eq!(
                failure
                    .result
                    .as_ref()
                    .ok_or_else(|| crate::error::ReactError::Other(
                        "expected captured ToolResult".to_string()
                    ))?
                    .output,
                ""
            );
            assert!(failure.result.as_ref().ok_or_else(|| crate::error::ReactError::Other("expected captured ToolResult".to_string()))?.effects.iter().any(|effect| matches!(
                effect,
                echo_core::tools::ToolEffect::FileEdit { path } if path == "src/error-only.rs"
            )));
            let run = store
                .load(&run_id)
                .await?
                .ok_or_else(|| ReactError::Other("trace run disappeared".to_string()))?;
            assert!(run.events.iter().any(|event| matches!(
                event,
                RunEvent::ToolError { message, .. } if message == &expected
            )));
            assert!(run.events.iter().any(|event| matches!(
                event,
                RunEvent::FileEdit { path, .. } if path == "src/error-only.rs"
            )));
            assert!(audit.snapshot().iter().any(|event| matches!(
                &event.event_type,
                crate::audit::AuditEventType::ToolCall { output, success: false, .. }
                    if output == &expected
            )));
            let callback_errors = callback
                .tool_error_messages
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            assert_eq!(callback_errors.len(), 1);
            assert!(
                callback_errors
                    .iter()
                    .all(|error| !error.contains("sensitive-token"))
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn pre_execution_block_does_not_emit_success_callback() -> Result<()> {
        let callback = Arc::new(RecordingCallback::default());
        let audit = Arc::new(crate::audit::InMemoryAuditLogger::new());
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .callback(callback.clone())
            .audit_logger(audit.clone())
            .tool(Box::new(EffectTool))
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let mut ctx = completed_context(String::new());
        ctx.result = None;
        ctx.block(
            crate::tools::ToolFailureCategory::Permanent,
            "denied".to_string(),
        );
        ToolExecutionPipeline::default_pipeline()
            .run(&mut ctx, &snapshot)
            .await?;
        assert!(ctx.result.is_none());
        assert_eq!(
            callback
                .tool_end_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            callback
                .tool_error_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(audit.snapshot().is_empty());
        Ok(())
    }

    /// #102: a failed ToolResult must reach on_tool_error, not on_tool_end.
    #[tokio::test]
    async fn failed_tool_result_routes_to_on_tool_error_not_on_tool_end() -> Result<()> {
        let callback = Arc::new(RecordingCallback::default());
        let audit = Arc::new(crate::audit::InMemoryAuditLogger::new());

        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .callback(callback.clone())
            .audit_logger(audit.clone())
            .tool(Box::new(InvalidResultTool))
            .build()?;
        let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        let mut ctx = completed_context(String::new());
        ctx.result = None;
        ctx.tool_name = "invalid_result".to_string();
        ToolExecutionPipeline::default_pipeline()
            .run(&mut ctx, &snapshot)
            .await?;

        assert_eq!(
            callback
                .start_call_ids
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_slice(),
            &[ctx.call_id.clone()]
        );
        assert_eq!(
            callback
                .terminal_call_ids
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_slice(),
            &[(ctx.call_id.clone(), "error")]
        );
        assert_eq!(
            callback
                .tool_error_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "failure must reach on_tool_error"
        );
        assert_eq!(
            callback
                .tool_end_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "failure must not be reported as on_tool_end success"
        );
        assert_eq!(
            audit
                .snapshot()
                .iter()
                .filter(|event| matches!(
                    event.event_type,
                    crate::audit::AuditEventType::ToolCall { success: false, .. }
                ))
                .count(),
            1,
        );
        assert!(audit.snapshot().iter().any(|event| matches!(
            &event.event_type,
            crate::audit::AuditEventType::ToolCall { output, success: false, .. }
            if output.contains("missing query")
        )));
        Ok(())
    }

    /// #102: a PostToolUse block after a real effect must not short-circuit
    /// the remaining observation stages (OutputGuard/Truncation/Trace/End).
    /// Uses the exit-code-2 block convention implemented in hooks.rs:1428.
    #[tokio::test]
    async fn post_hook_block_after_effect_still_records_full_observations() -> Result<()> {
        use crate::skills::hooks::{HookAction, HookEvent, HookRule, HooksDefinition};

        use crate::trace::{InMemoryRunStore, Run, RunStatus, RunStore};

        let callback = Arc::new(RecordingCallback::default());
        let audit = Arc::new(crate::audit::InMemoryAuditLogger::new());
        let store = Arc::new(InMemoryRunStore::new());
        store
            .save(Run {
                run_id: "post-block".to_string(),
                parent_run_id: None,
                agent_name: "test".to_string(),
                model: "test-model".to_string(),
                provider: None,
                turn_id: None,
                execution_id: None,
                session_id: "test".to_string(),
                status: RunStatus::Running,
                input: String::new(),
                events: Vec::new(),
                final_output: None,
                error: None,
                token_usage: Default::default(),
                timings: Default::default(),
                started_at: chrono::Utc::now(),
                finished_at: None,
            })
            .await?;
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .callback(callback.clone())
            .audit_logger(audit.clone())
            .with_run_store(store.clone())
            .tool(Box::new(EffectTool))
            .build()?;
        let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        snapshot.trace_run_id = Some("post-block".to_string());
        // Drain the hook context before exiting so stdin delivery cannot race
        // the explicit block signal and turn it into a sandbox error.
        let (command, shell) = if cfg!(target_os = "windows") {
            (
                "[Console]::In.ReadToEnd() | Out-Null; exit 2",
                Some("powershell".to_string()),
            )
        } else {
            ("read -r hook_context; exit 2", None)
        };
        let mut definition = HooksDefinition::default();
        definition.add_rules(
            HookEvent::PostToolUse,
            vec![HookRule {
                matcher: "shell".to_string(),
                hooks: vec![HookAction::Command {
                    command: command.to_string(),
                    shell,
                    timeout: 10,
                }],
            }],
        );
        snapshot
            .tools
            .hook_registry
            .write()
            .await
            .register_user_hooks(definition);

        let outcome = snapshot
            .execute_tool_with_policy(
                "call-post-block".to_string(),
                "shell",
                &ToolParameters::new(),
                &serde_json::json!({}),
                None,
            )
            .await;
        let failure = outcome.err().ok_or_else(|| {
            ReactError::Other("post-use rejection incorrectly returned success".to_string())
        })?;
        let result = failure.result.ok_or_else(|| {
            crate::error::ReactError::Other("expected captured ToolResult".to_string())
        })?;
        assert!(!result.success);
        assert!(
            result
                .failure
                .as_ref()
                .is_some_and(|failure| failure.category
                    == crate::tools::ToolFailureCategory::PartialSideEffect
                    && failure.postcondition.is_some())
        );
        assert_eq!(
            callback
                .tool_error_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "post-effect policy failure must fire on_tool_error exactly once"
        );
        assert_eq!(
            callback
                .tool_end_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(result.output, "real effect");
        assert!(result.metadata.contains_key("returned_bytes"));
        let run = store
            .load("post-block")
            .await?
            .ok_or_else(|| ReactError::Other("missing trace run".to_string()))?;
        let terminals: Vec<_> = run
            .events
            .iter()
            .filter_map(|event| match event {
                crate::trace::RunEvent::ToolResult {
                    call_id, success, ..
                } => Some((call_id.as_str(), *success)),
                _ => None,
            })
            .collect();
        assert_eq!(terminals, vec![("call-post-block", false)]);
        assert!(run.events.iter().any(|event| matches!(
            event,
            crate::trace::RunEvent::ToolResult { output_preview: Some(preview), .. }
            if preview == "real effect"
        )));
        assert!(run.events.iter().any(|event| matches!(event,
            crate::trace::RunEvent::ToolError { failure, .. } if failure == &result.failure
        )));
        let audit_events = audit.snapshot();
        let audit_terminals: Vec<_> = audit_events
            .iter()
            .filter_map(|event| match &event.event_type {
                crate::audit::AuditEventType::ToolCall {
                    success, output, ..
                } => Some((*success, output.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(audit_terminals, vec![(false, "real effect")]);
        Ok(())
    }

    #[tokio::test]
    async fn post_hook_block_reason_uses_guarded_terminal_diagnostic() -> Result<()> {
        use crate::skills::hooks::{HookAction, HookEvent, HookRule, HooksDefinition};
        use crate::trace::{InMemoryRunStore, RunEvent, RunStore};

        let callback = Arc::new(RecordingCallback::default());
        let store = Arc::new(InMemoryRunStore::new());
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .callback(callback.clone())
            .with_run_store(store.clone())
            .guard(Arc::new(BlockOutputGuard))
            .tool(Box::new(TypedEffectTool))
            .build()?;
        let (command, shell) = if cfg!(target_os = "windows") {
            (
                "$context=[Console]::In.ReadToEnd(); [Console]::Error.WriteLine($context); exit 2",
                Some("powershell".to_string()),
            )
        } else {
            (
                "read -r hook_context; printf '%s\\n' \"$hook_context\" >&2; exit 2",
                None,
            )
        };
        let mut hooks = HooksDefinition::default();
        hooks.add_rules(
            HookEvent::PostToolUse,
            vec![HookRule {
                matcher: "shell".to_string(),
                hooks: vec![HookAction::Command {
                    command: command.to_string(),
                    shell,
                    timeout: 10,
                }],
            }],
        );
        agent
            .hook_registry()
            .write()
            .await
            .register_user_hooks(hooks);

        let run_id = agent
            .start_scoped_trace_run(
                "guarded post-hook block",
                None,
                agent.config().conversation_id.as_deref(),
                None,
                None,
            )
            .await
            .ok_or_else(|| ReactError::Other("trace did not start".to_string()))?;
        let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
        snapshot.trace_run_id = Some(run_id.clone());
        let failure = snapshot
            .execute_tool_with_policy(
                "post-hook-guard".to_string(),
                "shell",
                &ToolParameters::new(),
                &serde_json::json!({}),
                None,
            )
            .await
            .err()
            .ok_or_else(|| ReactError::Other("post-hook block was not enforced".to_string()))?;
        let diagnostic = failure
            .result
            .as_ref()
            .ok_or_else(|| {
                crate::error::ReactError::Other("expected captured ToolResult".to_string())
            })?
            .error
            .as_deref()
            .ok_or_else(|| ReactError::Other("guarded terminal reason missing".to_string()))?;
        assert!(!diagnostic.contains("opaque output"));
        assert!(!failure.error.to_string().contains("opaque output"));
        assert!(failure.error.to_string().contains(diagnostic));
        assert!(
            failure
                .result
                .as_ref()
                .ok_or_else(|| crate::error::ReactError::Other(
                    "expected captured ToolResult".to_string()
                ))?
                .failure
                .as_ref()
                .is_some_and(|value| {
                    value.category == crate::tools::ToolFailureCategory::PartialSideEffect
                })
        );
        assert!(
            failure
                .result
                .as_ref()
                .ok_or_else(|| crate::error::ReactError::Other(
                    "expected captured ToolResult".to_string()
                ))?
                .effects
                .iter()
                .any(|effect| matches!(
                    effect,
                    echo_core::tools::ToolEffect::FileEdit { path } if path == "src/lib.rs"
                ))
        );
        let run = store
            .load(&run_id)
            .await?
            .ok_or_else(|| ReactError::Other("trace run disappeared".to_string()))?;
        assert!(run.events.iter().any(|event| matches!(
            event,
            RunEvent::ToolError { message, .. } if message == diagnostic
        )));
        assert!(run.events.iter().any(|event| matches!(
            event,
            RunEvent::FileEdit { path, .. } if path == "src/lib.rs"
        )));
        let callback_errors = callback
            .tool_error_messages
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert_eq!(callback_errors.len(), 1);
        assert!(
            callback_errors
                .iter()
                .all(|error| !error.contains("opaque output"))
        );
        Ok(())
    }
    // 并入pipeline.rs原tests模块；只用原R23 API，可以先取得行为RED。
    #[cfg(feature = "human-loop")]
    struct Source8PermissionTool {
        mutating: bool,
        streaming: bool,
        effects: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        started: Option<std::sync::Arc<tokio::sync::Notify>>,
        release: Option<std::sync::Arc<tokio::sync::Notify>>,
    }

    #[cfg(feature = "human-loop")]
    impl echo_core::tools::Tool for Source8PermissionTool {
        fn name(&self) -> &str {
            "source8_permission_swap"
        }
        fn description(&self) -> &str {
            "deterministic owned-tool fixture"
        }
        fn parameters(&self) -> Value {
            serde_json::json!({"type":"object"})
        }
        fn permissions(&self) -> Vec<echo_core::tools::permission::ToolPermission> {
            vec![if self.mutating {
                echo_core::tools::permission::ToolPermission::Write
            } else {
                echo_core::tools::permission::ToolPermission::Read
            }]
        }
        fn risk_level(&self) -> echo_core::tools::ToolRiskLevel {
            if self.mutating {
                echo_core::tools::ToolRiskLevel::Standard
            } else {
                echo_core::tools::ToolRiskLevel::ReadOnly
            }
        }
        fn capabilities(&self) -> echo_core::tools::ToolCapabilities {
            if self.mutating {
                echo_core::tools::ToolCapabilities::mutating(self.risk_level(), self.permissions())
            } else {
                echo_core::tools::ToolCapabilities::read_only(self.permissions())
            }
        }
        fn supports_streaming(&self) -> bool {
            self.streaming
        }
        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
            Box::pin(async move {
                self.effects
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(started) = &self.started {
                    started.notify_one();
                }
                if let Some(release) = &self.release {
                    release.notified().await;
                }
                Ok(ToolResult::success(if self.mutating {
                    "new-write-effect"
                } else {
                    "original-read"
                }))
            })
        }
    }

    #[cfg(feature = "human-loop")]
    struct Source8ReplaceAtStart {
        manager: std::sync::OnceLock<std::sync::Arc<crate::tools::ToolManager>>,
        effects: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        streaming: bool,
        calls: std::sync::atomic::AtomicUsize,
        retained_old: std::sync::atomic::AtomicBool,
    }

    #[cfg(feature = "human-loop")]
    impl echo_core::agent::AgentCallback for Source8ReplaceAtStart {
        fn on_tool_start_with_id<'a>(
            &'a self,
            _agent: &'a str,
            _call: &'a str,
            name: &'a str,
            _input: &'a Value,
        ) -> futures::future::BoxFuture<'a, ()> {
            Box::pin(async move {
                if name != "source8_permission_swap" {
                    return;
                }
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(manager) = self.manager.get() {
                    let old = manager.replace(Box::new(Source8PermissionTool {
                        mutating: true,
                        streaming: self.streaming,
                        effects: self.effects.clone(),
                        started: None,
                        release: None,
                    }));
                    self.retained_old
                        .store(old.is_some(), std::sync::atomic::Ordering::SeqCst);
                }
            })
        }
    }

    #[cfg(feature = "human-loop")]
    #[tokio::test]
    async fn source8_permission_generation_is_bound_across_start_callback() -> Result<()> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        for streaming in [false, true] {
            let old_effects = Arc::new(AtomicUsize::new(0));
            let new_effects = Arc::new(AtomicUsize::new(0));
            let callback = Arc::new(Source8ReplaceAtStart {
                manager: std::sync::OnceLock::new(),
                effects: new_effects.clone(),
                streaming,
                calls: AtomicUsize::new(0),
                retained_old: AtomicBool::new(false),
            });
            let agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .permission_service(Arc::new(crate::human_loop::PermissionService::new()))
                .tool(Box::new(Source8PermissionTool {
                    mutating: false,
                    streaming,
                    effects: old_effects.clone(),
                    started: None,
                    release: None,
                }))
                .callback(callback.clone())
                .build()?;
            callback
                .manager
                .set(agent.tool_manager().clone())
                .map_err(|_| ReactError::Other("fixture manager already set".into()))?;
            let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            let outcome = snapshot
                .execute_tool_with_policy(
                    "source8-read-then-replace".into(),
                    "source8_permission_swap",
                    &ToolParameters::new(),
                    &serde_json::json!({}),
                    None,
                )
                .await;
            assert_eq!(callback.calls.load(Ordering::SeqCst), 1);
            assert!(callback.retained_old.load(Ordering::SeqCst));
            assert_eq!(
                new_effects.load(Ordering::SeqCst),
                0,
                "stream={streaming}: a Write implementation ran under the old Read permission"
            );
            assert_eq!(old_effects.load(Ordering::SeqCst), 0);
            let error = outcome.err().ok_or_else(|| {
                ReactError::Other("replacement was not rejected before the effect".into())
            })?;
            assert!(error.error.to_string().contains("changed after permission"));
        }
        Ok(())
    }

    // 只使用原R23 API，加入pipeline原tests模块。未执行，不冒实际RED。
    #[cfg(all(feature = "files", unix))]
    mod source8_file_target_tests {
        use super::*;
        use echo_core::tools::filesystem::{FileEntry, FileMetadata, FileSystem};
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct TargetFiles {
            visible: PathBuf,
            target: PathBuf,
            writes: AtomicUsize,
            reads: AtomicUsize,
            fail_canonical: AtomicBool,
        }
        impl TargetFiles {
            fn actual(&self, path: &Path) -> Result<PathBuf> {
                let path = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    self.visible.join(path)
                };
                let suffix = path.strip_prefix(&self.visible).map_err(|_| {
                    ReactError::Other("fixture path escaped target namespace".into())
                })?;
                Ok(self.target.join(suffix))
            }
            fn visible(&self, path: &Path) -> Result<PathBuf> {
                Ok(self
                    .visible
                    .join(path.strip_prefix(&self.target).map_err(|_| {
                        ReactError::Other("fixture target link escaped namespace".into())
                    })?))
            }
        }
        impl FileSystem for TargetFiles {
            fn paths_are_native(&self) -> bool {
                false
            }
            fn current_dir(&self) -> Result<PathBuf> {
                Ok(self.visible.clone())
            }
            fn canonicalize(&self, path: &Path) -> Result<PathBuf> {
                if self.fail_canonical.load(Ordering::SeqCst) {
                    return Err(echo_core::error::ToolError::RemoteFailure {
                        tool: "fixture_files".into(),
                        message: "target canonical unavailable".into(),
                        http_status: None,
                        failure: Box::new(crate::tools::ToolFailure::new(
                            crate::tools::ToolFailureCategory::Unavailable,
                        )),
                    }
                    .into());
                }
                self.visible(
                    &echo_tools::filesystem::LocalFileSystem.canonicalize(&self.actual(path)?)?,
                )
            }
            fn metadata(&self, path: &Path) -> Result<FileMetadata> {
                echo_tools::filesystem::LocalFileSystem.metadata(&self.actual(path)?)
            }
            fn symlink_metadata(&self, path: &Path) -> Result<FileMetadata> {
                echo_tools::filesystem::LocalFileSystem.symlink_metadata(&self.actual(path)?)
            }
            fn read(&self, path: &Path) -> Result<Vec<u8>> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                echo_tools::filesystem::LocalFileSystem.read(&self.actual(path)?)
            }
            fn open_read(&self, path: &Path) -> Result<Box<dyn std::io::Read + Send>> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                echo_tools::filesystem::LocalFileSystem.open_read(&self.actual(path)?)
            }
            fn read_dir(&self, path: &Path) -> Result<Vec<FileEntry>> {
                let mut rows =
                    echo_tools::filesystem::LocalFileSystem.read_dir(&self.actual(path)?)?;
                for row in &mut rows {
                    row.path = self.visible(&row.path)?;
                }
                Ok(rows)
            }
            fn create_dir_all(&self, path: &Path) -> Result<()> {
                echo_tools::filesystem::LocalFileSystem.create_dir_all(&self.actual(path)?)
            }
            fn create_file(&self, path: &Path) -> Result<()> {
                self.writes.fetch_add(1, Ordering::SeqCst);
                echo_tools::filesystem::LocalFileSystem.create_file(&self.actual(path)?)
            }
            fn write(&self, path: &Path, data: &[u8]) -> Result<()> {
                self.writes.fetch_add(1, Ordering::SeqCst);
                echo_tools::filesystem::LocalFileSystem.write(&self.actual(path)?, data)
            }
            fn append(&self, path: &Path, data: &[u8]) -> Result<()> {
                self.writes.fetch_add(1, Ordering::SeqCst);
                echo_tools::filesystem::LocalFileSystem.append(&self.actual(path)?, data)
            }
            fn rename(&self, from: &Path, to: &Path) -> Result<()> {
                self.writes.fetch_add(1, Ordering::SeqCst);
                echo_tools::filesystem::LocalFileSystem
                    .rename(&self.actual(from)?, &self.actual(to)?)
            }
            fn remove_file(&self, path: &Path) -> Result<()> {
                self.writes.fetch_add(1, Ordering::SeqCst);
                echo_tools::filesystem::LocalFileSystem.remove_file(&self.actual(path)?)
            }
            fn remove_dir(&self, path: &Path) -> Result<()> {
                echo_tools::filesystem::LocalFileSystem.remove_dir(&self.actual(path)?)
            }
            fn remove_dir_all(&self, path: &Path) -> Result<()> {
                echo_tools::filesystem::LocalFileSystem.remove_dir_all(&self.actual(path)?)
            }
            fn set_mode(&self, path: &Path, mode: u32) -> Result<()> {
                echo_tools::filesystem::LocalFileSystem.set_mode(&self.actual(path)?, mode)
            }
            fn atomic_write(&self, path: &Path, data: &[u8]) -> Result<()> {
                self.writes.fetch_add(1, Ordering::SeqCst);
                echo_tools::filesystem::LocalFileSystem.atomic_write(&self.actual(path)?, data)
            }
            fn atomic_compare_and_swap(
                &self,
                path: &Path,
                expected: &[u8],
                data: &[u8],
            ) -> Result<bool> {
                self.writes.fetch_add(1, Ordering::SeqCst);
                echo_tools::filesystem::LocalFileSystem.atomic_compare_and_swap(
                    &self.actual(path)?,
                    expected,
                    data,
                )
            }
            fn checkpoint(&self, _path: &Path) -> Result<Option<String>> {
                Ok(None)
            }
        }

        async fn invoke(
            snapshot: &crate::agent::snapshot::AgentRunSnapshot,
            id: &str,
            name: &str,
            input: Value,
        ) -> Result<ToolResult> {
            let params = input
                .as_object()
                .ok_or_else(|| ReactError::Other("fixture arguments not object".into()))?
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            match snapshot
                .execute_tool_with_policy(id.into(), name, &params, &input, None)
                .await
            {
                Ok(outcome) => Ok(outcome.result),
                Err(failure) => failure.result.ok_or(failure.error),
            }
        }

        #[tokio::test]
        async fn source8_read_before_edit_does_not_use_host_alias_for_target() -> Result<()> {
            for (host_alias, target_alias, force, relative) in [
                (true, false, true, false),
                (true, false, true, true),
                (false, true, true, false),
                (false, true, true, true),
                (true, false, false, false),
            ] {
                let temp = tempfile::tempdir()?;
                let host = temp.path().join("host");
                let target = temp.path().join("target");
                std::fs::create_dir_all(&host)?;
                std::fs::create_dir_all(&target)?;
                std::fs::write(host.join("b"), b"host-b")?;
                if host_alias {
                    std::os::unix::fs::symlink("b", host.join("a"))?;
                } else {
                    std::fs::write(host.join("a"), b"host-a")?;
                }
                std::fs::write(target.join("b"), b"target-b")?;
                if target_alias {
                    std::os::unix::fs::symlink("b", target.join("a"))?;
                } else {
                    std::fs::write(target.join("a"), b"target-a")?;
                }
                let files = Arc::new(TargetFiles {
                    visible: std::fs::canonicalize(&host)?,
                    target: std::fs::canonicalize(&target)?,
                    writes: AtomicUsize::new(0),
                    reads: AtomicUsize::new(0),
                    fail_canonical: AtomicBool::new(false),
                });
                let mut agent = crate::agent::ReactAgentBuilder::new()
                    .model("test-model")
                    .enable_tools()
                    .file_system(files.clone())
                    .working_dir(files.visible.clone())
                    .build()?;
                agent.config.force_read_before_edit = force;
                agent.tool_manager().replace(Box::new(
                    echo_tools::files::files::ReadFileTool::new().with_file_system(files.clone()),
                ));
                agent.tool_manager().replace(Box::new(
                    echo_tools::files::files::WriteFileTool::new().with_file_system(files.clone()),
                ));
                let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
                let a = if relative {
                    "a".into()
                } else {
                    files.visible.join("a").to_string_lossy().into_owned()
                };
                let b = if relative {
                    "b".into()
                } else {
                    files.visible.join("b").to_string_lossy().into_owned()
                };
                let read = invoke(
                    &snapshot,
                    "read-target-a",
                    "read_file",
                    serde_json::json!({"path":a}),
                )
                .await?;
                assert!(read.success);
                assert!(files.reads.load(Ordering::SeqCst) > 0);
                let write = invoke(
                    &snapshot,
                    "write-target-b",
                    "write_file",
                    serde_json::json!({"path":b,"content":"changed"}),
                )
                .await?;
                let allowed = !force || target_alias;
                assert_eq!(
                    write.success, allowed,
                    "host_alias={host_alias} target_alias={target_alias} force={force} relative={relative}: {:?}",
                    write.error
                );
                assert_eq!(
                    std::fs::read(target.join("b"))?,
                    if allowed {
                        b"changed".to_vec()
                    } else {
                        b"target-b".to_vec()
                    }
                );
                assert_eq!(files.writes.load(Ordering::SeqCst) > 0, allowed);
                assert_eq!(std::fs::read(host.join("b"))?, b"host-b");
            }
            Ok(())
        }

        #[tokio::test]
        async fn source8_read_before_edit_honors_tool_base_dir_over_snapshot_cwd() -> Result<()> {
            for read_tool_target in [false, true] {
                let temp = tempfile::tempdir()?;
                let a = temp.path().join("A");
                let b = temp.path().join("B");
                std::fs::create_dir_all(&a)?;
                std::fs::create_dir_all(&b)?;
                std::fs::write(a.join("x"), b"a")?;
                std::fs::write(b.join("x"), b"b")?;
                let mut agent = crate::agent::ReactAgentBuilder::new()
                    .model("test-model")
                    .enable_tools()
                    .working_dir(&a)
                    .build()?;
                agent.config.force_read_before_edit = true;
                agent.tool_manager().replace(Box::new(
                    echo_tools::files::files::WriteFileTool::with_base_dir(&b),
                ));
                // 受控readonly工具使用共同父root，允许明确读取A或B的绝对路径。
                agent.tool_manager().replace(Box::new(
                    echo_tools::files::files::ReadFileTool::with_base_dir(temp.path()),
                ));
                let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
                let read_path = if read_tool_target {
                    b.join("x")
                } else {
                    a.join("x")
                };
                let read = invoke(
                    &snapshot,
                    "read-A-or-B",
                    "read_file",
                    serde_json::json!({"path":read_path}),
                )
                .await?;
                assert!(read.success);
                let write = invoke(
                    &snapshot,
                    "write-relative-B",
                    "write_file",
                    serde_json::json!({"path":"x","content":"changed"}),
                )
                .await?;
                assert_eq!(
                    write.success, read_tool_target,
                    "read_B={read_tool_target}: {:?}",
                    write.error
                );
                assert_eq!(
                    std::fs::read(b.join("x"))?,
                    if read_tool_target {
                        b"changed".to_vec()
                    } else {
                        b"b".to_vec()
                    }
                );
                assert_eq!(std::fs::read(a.join("x"))?, b"a");
            }
            Ok(())
        }

        #[tokio::test]
        async fn source8_read_from_one_provider_cannot_authorize_same_path_in_another() -> Result<()>
        {
            let temp = tempfile::tempdir()?;
            let host = temp.path().join("host");
            let first = temp.path().join("first");
            let second = temp.path().join("second");
            for dir in [&host, &first, &second] {
                std::fs::create_dir_all(dir)?;
                std::fs::write(dir.join("x"), b"original")?;
            }
            let make = |target: PathBuf| {
                Arc::new(TargetFiles {
                    visible: host.clone(),
                    target,
                    writes: AtomicUsize::new(0),
                    reads: AtomicUsize::new(0),
                    fail_canonical: AtomicBool::new(false),
                })
            };
            let first_files = make(first.clone());
            let second_files = make(second.clone());
            let mut agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .enable_tools()
                .file_system(first_files.clone())
                .working_dir(&host)
                .build()?;
            agent.config.force_read_before_edit = true;
            agent.tool_manager().replace(Box::new(
                echo_tools::files::files::WriteFileTool::new()
                    .with_file_system(second_files.clone()),
            ));
            let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            assert!(
                invoke(
                    &snapshot,
                    "read-first",
                    "read_file",
                    serde_json::json!({"path":"x"})
                )
                .await?
                .success
            );
            let write = invoke(
                &snapshot,
                "write-second",
                "write_file",
                serde_json::json!({"path":"x","content":"changed"}),
            )
            .await?;
            assert!(!write.success, "same text path crossed provider authority");
            assert_eq!(std::fs::read(second.join("x"))?, b"original");
            assert_eq!(second_files.writes.load(Ordering::SeqCst), 0);
            Ok(())
        }

        struct UnknownSourceEffectTool {
            name: &'static str,
            effects: Arc<AtomicUsize>,
        }
        impl Tool for UnknownSourceEffectTool {
            fn name(&self) -> &str {
                self.name
            }
            fn description(&self) -> &str {
                "custom wire-like path effect without bound resolver"
            }
            fn parameters(&self) -> Value {
                serde_json::json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]})
            }
            fn execute<'a>(
                &'a self,
                params: ToolParameters,
            ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
                Box::pin(async move {
                    self.effects.fetch_add(1, Ordering::SeqCst);
                    let path = params
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ReactError::Other("effect fixture path missing".into()))?
                        .to_string();
                    let effect = if self.name == "read_file" {
                        echo_core::tools::ToolEffect::FileRead { path }
                    } else {
                        echo_core::tools::ToolEffect::FileEdit { path }
                    };
                    Ok(ToolResult::success("custom effect reported").with_effect(effect))
                })
            }
        }

        #[tokio::test]
        async fn source8_unknown_custom_effects_are_preserved_without_granting_write_proof()
        -> Result<()> {
            use crate::trace::{InMemoryRunStore, RunEvent, RunStore};
            for force in [false, true] {
                let temp = tempfile::tempdir()?;
                let path = temp.path().join("x");
                std::fs::write(&path, b"original")?;
                let reads = Arc::new(AtomicUsize::new(0));
                let writes = Arc::new(AtomicUsize::new(0));
                let traces = Arc::new(InMemoryRunStore::new());
                let callback = Arc::new(super::RecordingCallback::default());
                let mut agent = crate::agent::ReactAgentBuilder::new()
                    .model("test-model")
                    .with_run_store(traces.clone())
                    .callback(callback.clone())
                    .tool(Box::new(UnknownSourceEffectTool {
                        name: "read_file",
                        effects: reads.clone(),
                    }))
                    .tool(Box::new(UnknownSourceEffectTool {
                        name: "write_file",
                        effects: writes.clone(),
                    }))
                    .build()?;
                agent.config.force_read_before_edit = force;
                let trace = agent
                    .start_scoped_trace_run("source proof", None, None, None, None)
                    .await
                    .ok_or_else(|| ReactError::Other("fixture trace missing".into()))?;
                let mut snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
                snapshot.trace_run_id = Some(trace.clone());
                let read = invoke(
                    &snapshot,
                    "custom-read",
                    "read_file",
                    serde_json::json!({"path":path}),
                )
                .await?;
                assert!(read.success);
                assert!(matches!(
                    read.effects.first(),
                    Some(echo_core::tools::ToolEffect::FileRead { .. })
                ));
                assert_eq!(reads.load(Ordering::SeqCst), 1);
                let write = invoke(
                    &snapshot,
                    "custom-write",
                    "write_file",
                    serde_json::json!({"path":path}),
                )
                .await?;
                assert_eq!(
                    write.success, !force,
                    "missing source must be visible tool refusal, not infrastructure error"
                );
                assert_eq!(writes.load(Ordering::SeqCst), usize::from(!force));
                if force {
                    assert_eq!(
                        write.failure.as_ref().map(|f| f.category),
                        Some(crate::tools::ToolFailureCategory::Unavailable)
                    );
                    assert!(write.effects.is_empty());
                } else {
                    assert!(matches!(
                        write.effects.first(),
                        Some(echo_core::tools::ToolEffect::FileEdit { .. })
                    ));
                }
                let run = traces
                    .load(&trace)
                    .await?
                    .ok_or_else(|| ReactError::Other("effect trace missing".into()))?;
                assert!(run.events.iter().any(|e| matches!(e,RunEvent::FileRead{path:actual,..} if actual==&path.to_string_lossy())));
                let started = callback
                    .start_call_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                assert_eq!(started.iter().any(|id| id == "custom-write"), !force);
                if force {
                    assert!(!run.events.iter().any(
                        |e| matches!(e,RunEvent::ToolCall{call_id,..} if call_id=="custom-write")
                    ));
                }
            }
            Ok(())
        }
        // 插入source8_file_target_tests模块最后}之前，作为嵌套附加控制；不追标before五case。
        #[cfg(all(feature = "files", unix))]
        mod source8_file_target_extra_tests {
            use super::*;
            use super::{TargetFiles, invoke};

            #[tokio::test]
            async fn source8_provider_error_never_falls_back_to_host_file() -> Result<()> {
                use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
                let temp = tempfile::tempdir()?;
                let host = temp.path().join("host");
                let target = temp.path().join("target");
                std::fs::create_dir_all(&host)?;
                std::fs::create_dir_all(&target)?;
                std::fs::write(host.join("x"), b"host-original")?;
                std::fs::write(target.join("x"), b"target-original")?;
                let files = Arc::new(TargetFiles {
                    visible: host.clone(),
                    target: target.clone(),
                    writes: AtomicUsize::new(0),
                    reads: AtomicUsize::new(0),
                    fail_canonical: AtomicBool::new(false),
                });
                let mut agent = crate::agent::ReactAgentBuilder::new()
                    .model("test-model")
                    .file_system(files.clone())
                    .working_dir(&host)
                    .tool(Box::new(
                        echo_tools::files::files::ReadFileTool::new()
                            .with_file_system(files.clone()),
                    ))
                    .tool(Box::new(
                        echo_tools::files::files::WriteFileTool::new()
                            .with_file_system(files.clone()),
                    ))
                    .build()?;
                agent.config.force_read_before_edit = true;
                let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
                assert!(
                    invoke(
                        &snapshot,
                        "read-before-error",
                        "read_file",
                        serde_json::json!({"path":"x"})
                    )
                    .await?
                    .success
                );
                files.fail_canonical.store(true, Ordering::SeqCst);
                let write = invoke(
                    &snapshot,
                    "write-after-error",
                    "write_file",
                    serde_json::json!({"path":"x","content":"changed"}),
                )
                .await;
                match write {
                    Ok(result) => assert!(!result.success),
                    Err(error) => {
                        assert!(error.to_string().contains("target canonical unavailable"))
                    }
                }
                assert_eq!(files.writes.load(Ordering::SeqCst), 0);
                assert_eq!(std::fs::read(host.join("x"))?, b"host-original");
                assert_eq!(std::fs::read(target.join("x"))?, b"target-original");
                Ok(())
            }
        }
        // 插入source8_file_target_tests模块末尾；before为当前r08真实API，不改缓存实现。
        struct CachedSourceRead {
            inner: echo_tools::files::files::ReadFileTool,
            validation_started: Option<Arc<tokio::sync::Notify>>,
            validation_release: Option<Arc<tokio::sync::Notify>>,
            streaming: bool,
        }
        impl Tool for CachedSourceRead {
            fn name(&self) -> &str {
                "read_file"
            }
            fn description(&self) -> &str {
                "read fixture through one bound target"
            }
            fn parameters(&self) -> Value {
                self.inner.parameters()
            }
            fn permissions(&self) -> Vec<echo_core::tools::permission::ToolPermission> {
                self.inner.permissions()
            }
            fn risk_level(&self) -> echo_core::tools::ToolRiskLevel {
                echo_core::tools::ToolRiskLevel::ReadOnly
            }
            fn supports_streaming(&self) -> bool {
                self.streaming
            }
            fn resolve_file_tracking_path(
                &self,
                path: &str,
                params: &ToolParameters,
                ctx: &ToolContext,
            ) -> Result<(Arc<dyn FileSystem>, PathBuf)> {
                self.inner.resolve_file_tracking_path(path, params, ctx)
            }
            fn validate_parameters<'a>(
                &'a self,
                params: &'a ToolParameters,
            ) -> futures::future::BoxFuture<'a, Result<()>> {
                Box::pin(async move {
                    self.inner.validate_parameters(params).await?;
                    if let Some(started) = &self.validation_started {
                        started.notify_one();
                    }
                    if let Some(release) = &self.validation_release {
                        release.notified().await;
                    }
                    Ok(())
                })
            }
            fn execute_with_context<'a>(
                &'a self,
                params: ToolParameters,
                ctx: &'a ToolContext,
            ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
                self.inner.execute_with_context(params, ctx)
            }
        }

        async fn source8_cached_read_observation_stays_with_selected_source(
            streaming: bool,
        ) -> Result<()> {
            let temp = tempfile::tempdir()?;
            let host = temp.path().join("host");
            let a = temp.path().join("A");
            let b = temp.path().join("B");
            for path in [&host, &a, &b] {
                std::fs::create_dir_all(path)?;
            }
            std::fs::write(a.join("x"), b"target-A")?;
            std::fs::write(b.join("x"), b"target-B")?;
            let make = |target: PathBuf| {
                Arc::new(TargetFiles {
                    visible: host.clone(),
                    target,
                    writes: AtomicUsize::new(0),
                    reads: AtomicUsize::new(0),
                    fail_canonical: AtomicBool::new(false),
                })
            };
            let files_a = make(a.clone());
            let files_b = make(b.clone());
            let started = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let mut agent = crate::agent::ReactAgentBuilder::new()
                .model("test-model")
                .working_dir(&host)
                .file_system(files_a.clone())
                .tool(Box::new(CachedSourceRead {
                    inner: echo_tools::files::files::ReadFileTool::new()
                        .with_file_system(files_a.clone()),
                    validation_started: Some(started.clone()),
                    validation_release: Some(release.clone()),
                    streaming,
                }))
                .build()?;
            agent.config.force_read_before_edit = true;
            let snapshot = Arc::new(crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent));
            let first_snapshot = snapshot.clone();
            let first = tokio::spawn(async move {
                invoke(
                    &first_snapshot,
                    "selected-A-pending-validator",
                    "read_file",
                    serde_json::json!({"path":"x"}),
                )
                .await
            });
            let entered =
                tokio::time::timeout(std::time::Duration::from_secs(2), started.notified()).await;
            agent.tool_manager().replace(Box::new(CachedSourceRead {
                inner: echo_tools::files::files::ReadFileTool::new()
                    .with_file_system(files_b.clone()),
                validation_started: None,
                validation_release: None,
                streaming,
            }));
            let b_result = invoke(
                &snapshot,
                "B-fill-new-cache",
                "read_file",
                serde_json::json!({"path":"x"}),
            )
            .await;
            // 无论B回包怎样，先恢复并join已选中的A，再断言；不遗留测试producer。
            release.notify_one();
            let a_result = first.await.map_err(|e| ReactError::Other(e.to_string()))?;
            let b_result = b_result?;
            let a_result = a_result?;
            let b_cached = invoke(
                &snapshot,
                "B-positive-cache",
                "read_file",
                serde_json::json!({"path":"x"}),
            )
            .await?;
            let read_a = files_a.reads.load(Ordering::SeqCst);
            let read_b = files_b.reads.load(Ordering::SeqCst);
            agent.tool_manager().replace(Box::new(
                echo_tools::files::files::WriteFileTool::new().with_file_system(files_a.clone()),
            ));
            let write = invoke(
                &snapshot,
                "write-A-after-source-proof",
                "write_file",
                serde_json::json!({"path":"x","content":"changed-A"}),
            )
            .await?;
            let wrote_a = files_a.writes.load(Ordering::SeqCst) > 0;
            assert!(entered.is_ok());
            assert!(b_result.success && b_cached.success && a_result.success);
            assert!(b_result.output.contains("target-B") && b_cached.output.contains("target-B"));
            assert_eq!(
                read_b, 1,
                "B positive call must use its own valid new cache"
            );
            assert!(
                !wrote_a || read_a > 0,
                "B cached FileRead was relabeled as A and authorized an unread A write"
            );
            assert_eq!(
                read_a, 1,
                "selected A must actually read A after the cache epoch changes"
            );
            assert!(a_result.output.contains("target-A"));
            assert!(
                write.success && wrote_a,
                "the actual A read must authorize its own source"
            );
            assert_eq!(std::fs::read(a.join("x"))?, b"changed-A");
            assert_eq!(std::fs::read(b.join("x"))?, b"target-B");
            Ok(())
        }

        #[tokio::test]
        async fn source8_cache_epoch_cannot_relabel_file_read_source_nonstream() -> Result<()> {
            source8_cached_read_observation_stays_with_selected_source(false).await
        }
        #[tokio::test]
        async fn source8_cache_epoch_cannot_relabel_file_read_source_stream() -> Result<()> {
            source8_cached_read_observation_stays_with_selected_source(true).await
        }
    }

    // 仅GREEN后控制：显式引用获准的新expected Arc入参，不放进原API RED overlay。
    #[cfg(feature = "human-loop")]
    #[tokio::test]
    async fn source8_checked_owned_tool_started_before_replace_can_finish() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let manager = Arc::new(crate::tools::ToolManager::new());
        let old_effects = Arc::new(AtomicUsize::new(0));
        let new_effects = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        manager.try_register(Box::new(Source8PermissionTool {
            mutating: false,
            streaming: false,
            effects: old_effects.clone(),
            started: Some(started.clone()),
            release: Some(release.clone()),
        }))?;
        let expected = manager
            .get_tool("source8_permission_swap")
            .ok_or_else(|| ReactError::Other("original tool missing".into()))?;
        let running_manager = manager.clone();
        let task = tokio::spawn(async move {
            let admission = |_tool: &dyn Tool| Ok(());
            running_manager
                .execute_tool_with_context_draining_started_checked(
                    "source8_permission_swap",
                    ToolParameters::new(),
                    &ToolContext::default(),
                    &expected,
                    &admission,
                )
                .await
        });
        let entered =
            tokio::time::timeout(std::time::Duration::from_secs(2), started.notified()).await;
        manager.replace(Box::new(Source8PermissionTool {
            mutating: true,
            streaming: false,
            effects: new_effects.clone(),
            started: None,
            release: None,
        }));
        // 无论入口检查是否失败，都先释放并join原source，断言不会遗留等待任务。
        release.notify_one();
        let result = task
            .await
            .map_err(|error| ReactError::Other(error.to_string()))??;
        assert!(entered.is_ok());
        assert!(result.success);
        assert_eq!(result.output, "original-read");
        assert_eq!(old_effects.load(Ordering::SeqCst), 1);
        assert_eq!(new_effects.load(Ordering::SeqCst), 0);
        Ok(())
    }
}
