//! Agent configuration

use crate::agent::AgentCallback;
use crate::llm::ResponseFormat;
use crate::tools::ToolExecutionConfig;
use echo_core::budget::TokenBudgetConfig;
use echo_core::tools::permission::PermissionMode;
use std::path::PathBuf;
use std::sync::Arc;

/// Conservative context limit used when no model profile or explicit limit is available.
pub const DEFAULT_TOKEN_LIMIT: usize = 128_000;

/// Agent runtime configuration
///
/// Configure parameters via builder chain calls, then pass to `ReactAgent::new`.
pub struct AgentConfig {
    pub(crate) model_name: String,
    pub(crate) system_prompt: String,
    pub(crate) agent_name: String,
    /// Maximum iteration rounds, prevents infinite loops (default: 100, effectively unlimited for most tasks)
    pub(crate) max_iterations: usize,
    /// Optional soft run budgets. All fields default to disabled.
    pub(crate) run_budget: echo_core::agent::RunBudgetPolicy,
    /// Resolved provider/model capabilities that affect harness behavior.
    pub(crate) model_profile: Option<echo_core::llm::capabilities::ModelProfileResolution>,
    /// 模型HTTP传输模式；与Agent公开方法返回String还是事件流相互独立。
    pub(crate) model_streaming: bool,
    /// Tool allowlist (empty = no restriction, all registered tools can be called)
    pub(crate) allowed_tools: Vec<String>,
    /// Whether to allow registering and calling business tools (e.g., math, weather, etc.)
    pub(crate) enable_tool: bool,
    #[cfg(feature = "files")]
    pub(crate) file_system: Option<Arc<dyn echo_core::tools::filesystem::FileSystem>>,
    /// 可选远端内容搜索接缝，只交给标准工具包里的 `grep`。`None`（默认）
    /// 时 grep 保持本机遍历，工具定义与本机行为都不变。
    #[cfg(feature = "files")]
    pub(crate) content_search_provider:
        Option<Arc<dyn echo_core::tools::search::ContentSearchProvider>>,
    /// Restrict custom registration, invocation visibility, and execution to
    /// read-only capabilities.
    pub(crate) readonly_tools: bool,
    /// Shared background-command cell registry. When set, `ShellTool` gains
    /// `background=true` support and the wait/stop_cell/list_cells tools are
    /// registered. Applications inject ONE registry here so the main agent
    /// and its subagents observe the same cells; `None` (default) = cells
    /// unavailable.
    pub(crate) command_cells:
        Option<std::sync::Arc<dyn echo_core::tools::cell::CommandCellRegistry>>,
    /// Whether to enable human-in-loop tool
    pub(crate) enable_human_in_loop: bool,
    /// Whether to enable subagent dispatch tool (agent_tool)
    pub(crate) enable_subagent: bool,
    /// Default timeout (seconds) for ANY subagent dispatch mode
    /// (Sync/Fork/Teammate). 0 = no timeout. Default 600 (10 min) — deep tasks
    /// on large projects routinely exceed the old 5-min/none limits.
    /// Per-subagent `SubagentDefinition.timeout_secs` (>0) overrides this.
    pub(crate) subagent_timeout_secs: u64,
    /// Optional application-owned isolation provider for Fork dispatches.
    #[cfg(feature = "subagent")]
    pub(crate) subagent_isolation_provider:
        Option<std::sync::Arc<dyn crate::agent::subagent::IsolationProvider>>,
    /// Prompt compiler shared by direct tool dispatch and programmatic delegation.
    #[cfg(feature = "subagent")]
    pub(crate) subagent_prompt_compiler:
        std::sync::Arc<dyn crate::agent::subagent::SubagentPromptCompiler>,
    /// Whether to register the `agent_tool` LLM-callable dispatch tool.
    ///
    /// Decoupled from `enable_subagent` (which controls the subagent registry
    /// infrastructure that `delegate_to_agent_with_parent_and_cancel` depends on).
    /// When `false`, the LLM cannot call `agent_tool`; subagent dispatch still
    /// works via the framework's `delegate_to_agent*` methods (TaskRuntime path A).
    /// Default: `false` (product layers should opt in explicitly only if they
    /// want the LLM-driven dispatch escape hatch).
    pub(crate) register_agent_dispatch_tool: bool,
    /// Register `subagent_message` + `subagent_list` so a dispatched Subagent
    /// can report/escalate to its parent and address sibling attempts.
    /// Decoupled from `register_agent_dispatch_tool` (delegation) because
    /// uplink messaging is useful for every dispatched Subagent, including
    /// roles that cannot delegate. Default: `false` (product layers opt in).
    #[cfg(feature = "subagent")]
    pub(crate) register_subagent_message_tools: bool,
    /// Context token limit; auto-triggers compression when exceeded (`usize::MAX` means no limit)
    pub(crate) token_limit: usize,
    pub(crate) token_limit_explicit: bool,
    /// Streaming channel buffer size (default 256). When full, events are dropped with a warning.
    pub(crate) stream_buffer_size: usize,
    pub(crate) callbacks: Vec<Arc<dyn AgentCallback>>,
    /// Maximum retry count after LLM call failure (0 = no retry, default 3)
    pub(crate) llm_max_retries: usize,
    /// LLM retry initial delay (ms), doubles with exponential backoff (default 500)
    pub(crate) llm_retry_delay_ms: u64,
    /// On tool execution failure, feed the error back to the LLM instead of failing the Agent directly (default true)
    pub(crate) tool_error_feedback: bool,
    /// Require that a file be explicitly read (via `read_file`) before any
    /// write/edit/delete operation on it. When enabled, tools like
    /// `apply_patch` and other file mutation tools will reject paths
    /// that haven't been read in the current conversation turn. (default false)
    pub(crate) force_read_before_edit: bool,
    /// Whether the agent is in plan mode (read-only tools only).
    pub(crate) plan_mode: bool,
    /// Reasoning effort: low(quick)/medium(standard)/high(thorough).
    pub(crate) _reasoning_effort: String,
    /// Tool execution config: timeout, retry strategy, parallel concurrency
    pub(crate) tool_execution: ToolExecutionConfig,
    /// Whether to enable long-term Store recall/search and automatic context injection.
    pub(crate) enable_memory: bool,
    /// Long-term memory Store file path (default `~/.echo-agent/store.json`)
    pub(crate) memory_path: String,
    /// Session identifier for process-local/logical run grouping.
    ///
    /// Runtime crash recovery uses `conversation_id` together with
    /// [`crate::state::RuntimeStateStore`]; this field is purely an
    /// in-process label and does not drive restore behavior.
    pub(crate) session_id: Option<String>,
    /// Conversation identifier, used by ConversationStore to persist transcript/history projections.
    pub(crate) conversation_id: Option<String>,
    /// Structured output format (None = default text)
    pub(crate) response_format: Option<ResponseFormat>,
    /// Maximum token count for a single tool output (None = no limit).
    /// Automatically truncated when exceeded, with a `[Output truncated, N tokens total]` hint appended.
    pub(crate) max_tool_output_tokens: Option<usize>,
    /// Complete tool-output artifact policy. Applications can redirect the
    /// generic temporary default to a durable product-owned directory.
    pub(crate) tool_output_artifacts:
        std::sync::Mutex<Option<echo_core::tools::artifact::ToolOutputArtifactConfig>>,
    /// LLM temperature parameter (0.0–2.0, None means use model default)
    pub(crate) temperature: Option<f32>,
    /// Maximum generation token count (None means use model default)
    pub(crate) max_tokens: Option<u32>,
    /// Stable user identifier sent to providers for KVCache isolation.
    /// DeepSeek etc. use this to partition prompt cache. A stable, session-scoped
    /// value enables >90% cache hit rate; without it, every request caches separately.
    pub(crate) cache_user_id: Option<String>,
    /// Whether to automatically load project rules file (`.echo-agent/AGENT.md`), default true
    pub(crate) auto_project_rules: bool,
    /// Optional explicit boundary for project instruction discovery.
    pub(crate) project_root: Option<std::path::PathBuf>,
    /// Working directory (for searching project rules files), None means use current directory.
    /// Mutex enables `&self` updates during resume (BUG-3).
    pub(crate) working_dir: std::sync::Mutex<Option<PathBuf>>,
    /// Token budget configuration for fine-grained context window management
    pub(crate) token_budget_config: TokenBudgetConfig,
    /// Permission mode for tool execution.
    pub(crate) permission_mode: PermissionMode,
    /// How often to checkpoint the React loop state (in iterations).
    /// 0 = only checkpoint at end of execution (default).
    /// 1 = checkpoint every iteration.
    /// N = checkpoint every N iterations.
    ///
    /// When a background task crashes mid-execution, the Agent can resume
    /// from the last checkpointed iteration because the conversation history
    /// (including all tool calls and results) is preserved.
    pub(crate) react_checkpoint_interval: usize,
    /// Total budget for one transcript projection settlement safe point.
    /// Applications may shorten this default without changing effect identity.
    pub(crate) persistence_settlement_timeout: std::time::Duration,

    /// Whether the verifier (Critic) is enabled for final response validation.
    pub(crate) verifier_enabled: bool,
    /// Minimum score (0.0-10.0) required for the verifier to pass.
    pub(crate) verifier_min_score: f64,
    /// Critic拒绝后的最大修正次数；耗尽仍是拒绝，不是默认接受。
    pub(crate) verifier_max_retries: usize,
}

impl AgentConfig {
    /// 捕获已配置的原协调Agent。可变路径/产物策略锁独立，值与原owner一致。
    pub(crate) fn capture_task_execution(
        &self,
        runtime_state_id: &str,
    ) -> crate::error::Result<Self> {
        Ok(Self {
            model_name: self.model_name.clone(),
            system_prompt: self.system_prompt.clone(),
            agent_name: self.agent_name.clone(),
            max_iterations: self.max_iterations,
            run_budget: self.run_budget.clone(),
            model_profile: self.model_profile.clone(),
            model_streaming: self.model_streaming,
            allowed_tools: self.allowed_tools.clone(),
            enable_tool: self.enable_tool,
            #[cfg(feature = "files")]
            file_system: self.file_system.clone(),
            #[cfg(feature = "files")]
            content_search_provider: self.content_search_provider.clone(),
            readonly_tools: self.readonly_tools,
            command_cells: self.command_cells.clone(),
            enable_human_in_loop: self.enable_human_in_loop,
            enable_subagent: self.enable_subagent,
            subagent_timeout_secs: self.subagent_timeout_secs,
            #[cfg(feature = "subagent")]
            subagent_isolation_provider: self.subagent_isolation_provider.clone(),
            #[cfg(feature = "subagent")]
            subagent_prompt_compiler: self.subagent_prompt_compiler.clone(),
            register_agent_dispatch_tool: self.register_agent_dispatch_tool,
            #[cfg(feature = "subagent")]
            register_subagent_message_tools: self.register_subagent_message_tools,
            token_limit: self.token_limit,
            token_limit_explicit: self.token_limit_explicit,
            stream_buffer_size: self.stream_buffer_size,
            callbacks: self.callbacks.clone(),
            llm_max_retries: self.llm_max_retries,
            llm_retry_delay_ms: self.llm_retry_delay_ms,
            tool_error_feedback: self.tool_error_feedback,
            force_read_before_edit: self.force_read_before_edit,
            plan_mode: self.plan_mode,
            _reasoning_effort: self._reasoning_effort.clone(),
            tool_execution: self.tool_execution.clone(),
            enable_memory: self.enable_memory,
            memory_path: self.memory_path.clone(),
            session_id: Some(runtime_state_id.to_string()),
            conversation_id: Some(runtime_state_id.to_string()),
            response_format: self.response_format.clone(),
            max_tool_output_tokens: self.max_tool_output_tokens,
            tool_output_artifacts: std::sync::Mutex::new(
                self.tool_output_artifacts
                    .lock()
                    .map_err(|_| {
                        crate::error::ReactError::Other(
                            "task execution projection lost tool_output_artifacts policy".into(),
                        )
                    })?
                    .clone(),
            ),
            temperature: self.temperature,
            max_tokens: self.max_tokens,
            cache_user_id: self.cache_user_id.clone(),
            auto_project_rules: self.auto_project_rules,
            project_root: self.project_root.clone(),
            working_dir: std::sync::Mutex::new(
                self.working_dir
                    .lock()
                    .map_err(|_| {
                        crate::error::ReactError::Other(
                            "task execution projection lost working_dir policy".into(),
                        )
                    })?
                    .clone(),
            ),
            token_budget_config: self.token_budget_config.clone(),
            permission_mode: self.permission_mode,
            react_checkpoint_interval: self.react_checkpoint_interval,
            persistence_settlement_timeout: self.persistence_settlement_timeout,
            verifier_enabled: self.verifier_enabled,
            verifier_min_score: self.verifier_min_score,
            verifier_max_retries: self.verifier_max_retries,
        })
    }

    /// Create a new Agent configuration
    ///
    /// # Parameters
    /// * `model_name` - LLM model name to use (corresponds to model identifier in config)
    /// * `agent_name` - Agent name, used for identification and logging
    /// * `system_prompt` - System prompt, defines the Agent's role and capabilities
    ///
    /// # Returns
    /// Returns a default AgentConfig instance; further configuration via chain calls
    pub fn new(model_name: &str, agent_name: &str, system_prompt: &str) -> Self {
        Self {
            model_name: model_name.to_string(),
            system_prompt: system_prompt.to_string(),
            agent_name: agent_name.to_string(),
            max_iterations: 100,
            run_budget: echo_core::agent::RunBudgetPolicy::default(),
            model_profile: None,
            model_streaming: true,
            allowed_tools: Vec::new(),
            enable_tool: false,
            #[cfg(feature = "files")]
            file_system: None,
            #[cfg(feature = "files")]
            content_search_provider: None,
            readonly_tools: false,
            command_cells: None,
            enable_human_in_loop: false,
            enable_subagent: false,
            subagent_timeout_secs: 600,
            #[cfg(feature = "subagent")]
            subagent_isolation_provider: None,
            #[cfg(feature = "subagent")]
            subagent_prompt_compiler: std::sync::Arc::new(
                crate::agent::subagent::DefaultSubagentPromptCompiler,
            ),
            register_agent_dispatch_tool: false,
            #[cfg(feature = "subagent")]
            register_subagent_message_tools: false,
            token_limit: DEFAULT_TOKEN_LIMIT,
            token_limit_explicit: false,
            stream_buffer_size: 256,
            callbacks: Vec::new(),
            llm_max_retries: 3,
            llm_retry_delay_ms: 500,
            tool_error_feedback: true,
            force_read_before_edit: false,
            plan_mode: false,
            _reasoning_effort: "medium".to_string(),
            tool_execution: ToolExecutionConfig::default(),
            enable_memory: false,
            memory_path: String::new(),
            session_id: None,
            conversation_id: None,
            response_format: None,
            max_tool_output_tokens: None,
            tool_output_artifacts: std::sync::Mutex::new(Some(
                echo_core::tools::artifact::ToolOutputArtifactConfig::default(),
            )),
            temperature: None,
            max_tokens: None,
            cache_user_id: None,
            auto_project_rules: true,
            project_root: None,
            working_dir: std::sync::Mutex::new(None),
            token_budget_config: TokenBudgetConfig::default(),
            permission_mode: PermissionMode::Default,
            react_checkpoint_interval: 0,
            persistence_settlement_timeout: std::time::Duration::from_secs(10),
            verifier_enabled: false,
            verifier_min_score: 7.0,
            verifier_max_retries: 2,
        }
    }

    // ── Preset Configurations (usability optimizations) ───────────────────────────────

    /// Create a minimal Agent (no tools, no memory)
    ///
    /// Suitable for simple conversation scenarios.
    pub fn minimal(model_name: &str, system_prompt: &str) -> Self {
        Self::new(model_name, "assistant", system_prompt)
            .enable_tool(false)
            .enable_memory(false)
    }

    /// 创建启用工具的标准 Agent；原生 reasoning 由模型配置决定。
    ///
    /// Suitable for most Agent scenarios.
    pub fn standard(model_name: &str, agent_name: &str, system_prompt: &str) -> Self {
        Self::new(model_name, agent_name, system_prompt).enable_tool(true)
    }

    /// Create a full-featured Agent (tools, memory, planning)
    ///
    /// Suitable for complex autonomous Agent scenarios.
    pub fn full_featured(model_name: &str, agent_name: &str, system_prompt: &str) -> Self {
        Self::new(model_name, agent_name, system_prompt)
            .enable_tool(true)
            .enable_memory(true)
    }

    /// Enable all features (tools, memory) - Builder chain call version
    pub fn with_full_features(mut self) -> Self {
        self.enable_tool = true;
        self.enable_memory = true;
        self
    }

    /// 启用基本工具能力。
    pub fn with_tools(mut self) -> Self {
        self.enable_tool = true;
        self
    }

    // ── Original Builder Methods ─────────────────────────────────────────────────────

    /// Enable or disable tool calling
    ///
    /// # Parameters
    /// * `enabled` - `true` to enable tool calling, `false` to disable
    ///
    /// # Description
    /// When enabled, the Agent can call registered business tools (e.g., math, file operations, etc.)
    pub fn enable_tool(mut self, enabled: bool) -> Self {
        self.enable_tool = enabled;
        self
    }

    /// Restrict the Agent to read-only tool capabilities, including custom
    /// tools. `enable_tool(true)` separately installs the standard tool pack.
    pub fn readonly_tools(mut self, readonly: bool) -> Self {
        self.readonly_tools = readonly;
        self
    }

    /// Check if only read-only tools should be registered.
    pub fn is_readonly_tools(&self) -> bool {
        self.readonly_tools
    }

    /// Inject a shared background-command cell registry.
    ///
    /// When set, `ShellTool` supports `background=true` (returning a `cell_id`
    /// immediately) and the `wait` / `stop_cell` / `list_cells` tools are
    /// registered. Share one registry across a parent agent and its subagents
    /// so they all observe the same cells.
    #[cfg(feature = "files")]
    pub fn file_system(
        mut self,
        file_system: Arc<dyn echo_core::tools::filesystem::FileSystem>,
    ) -> Self {
        self.file_system = Some(file_system);
        self
    }

    /// 注入可选的远端内容搜索提供者，标准工具包会把它交给 `grep`。
    ///
    /// `None` 是默认值，也是“不接入”的唯一表达：grep 继续本机遍历，
    /// 工具 schema 与输出格式都不受影响。
    #[cfg(feature = "files")]
    pub fn content_search_provider(
        mut self,
        provider: Option<Arc<dyn echo_core::tools::search::ContentSearchProvider>>,
    ) -> Self {
        self.content_search_provider = provider;
        self
    }

    pub fn command_cells(
        mut self,
        cells: std::sync::Arc<dyn echo_core::tools::cell::CommandCellRegistry>,
    ) -> Self {
        self.command_cells = Some(cells);
        self
    }

    /// Enable or disable Human-in-the-Loop functionality
    ///
    /// # Parameters
    /// * `enabled` - `true` to enable human interaction, `false` to disable
    ///
    /// # Description
    /// When enabled, the Agent can request human intervention via the `human_in_loop` tool when approval or confirmation is needed
    pub fn enable_human_in_loop(mut self, enabled: bool) -> Self {
        self.enable_human_in_loop = enabled;
        self
    }

    /// Enable or disable subagent dispatch
    ///
    /// # Parameters
    /// * `enabled` - `true` to enable subagent dispatch, `false` to disable
    ///
    /// # Description
    /// When enabled, the Agent can use the `agent_tool` tool to dispatch other subagents for task execution
    pub fn enable_subagent(mut self, enabled: bool) -> Self {
        self.enable_subagent = enabled;
        self
    }

    /// Set the default subagent dispatch timeout (seconds) for all modes
    /// (Sync/Fork/Teammate). 0 = no timeout. Default 600 (10 min).
    pub fn subagent_timeout_secs(mut self, secs: u64) -> Self {
        self.subagent_timeout_secs = secs;
        self
    }

    /// Supply the application-owned isolation provider for Fork dispatches.
    #[cfg(feature = "subagent")]
    pub fn subagent_isolation_provider(
        mut self,
        provider: std::sync::Arc<dyn crate::agent::subagent::IsolationProvider>,
    ) -> Self {
        self.subagent_isolation_provider = Some(provider);
        self
    }

    /// Supply the compiler used by every subagent dispatch path.
    #[cfg(feature = "subagent")]
    pub fn subagent_prompt_compiler(
        mut self,
        compiler: std::sync::Arc<dyn crate::agent::subagent::SubagentPromptCompiler>,
    ) -> Self {
        self.subagent_prompt_compiler = compiler;
        self
    }

    /// Set whether to register the `agent_tool` LLM-callable dispatch tool.
    ///
    /// Independent of `enable_subagent`. When `true`, the `AgentDispatchTool`
    /// is registered into the tool manager so the LLM can call `agent_tool`.
    /// When `false` (default), the LLM cannot call `agent_tool`, but the
    /// framework's `delegate_to_agent*` methods still work (used by TaskRuntime).
    pub fn register_agent_dispatch_tool(mut self, enabled: bool) -> Self {
        self.register_agent_dispatch_tool = enabled;
        self
    }

    /// Register the in-tree Subagent communication tools
    /// (`subagent_message` + `subagent_list`).
    #[cfg(feature = "subagent")]
    pub fn register_subagent_message_tools(mut self, enabled: bool) -> Self {
        self.register_subagent_message_tools = enabled;
        self
    }

    /// Set tool allowlist
    ///
    /// # Parameters
    /// * `tools` - List of allowed tool names
    ///
    /// # Description
    /// - If the list is empty, no restriction; all registered tools can be called
    /// - If the list is non-empty, only tools in the list can be called
    pub fn allowed_tools(mut self, tools: Vec<String>) -> Self {
        self.allowed_tools.extend(tools);
        self
    }

    /// Get tool allowlist
    ///
    /// # Returns
    /// Returns a slice of currently allowed tool names
    pub fn get_allowed_tools(&self) -> &[String] {
        &self.allowed_tools
    }

    /// Check if tool calling is enabled
    ///
    /// # Returns
    /// `true` if tool calling is enabled, `false` if disabled
    pub fn is_tool_enabled(&self) -> bool {
        self.enable_tool
    }

    /// Check if Human-in-the-Loop is enabled
    ///
    /// # Returns
    /// `true` if human-in-the-loop is enabled, `false` if disabled
    pub fn is_human_in_loop_enabled(&self) -> bool {
        self.enable_human_in_loop
    }

    /// Check if subagent dispatch is enabled
    ///
    /// # Returns
    /// `true` if subagent dispatch is enabled, `false` if disabled
    pub fn is_subagent_enabled(&self) -> bool {
        self.enable_subagent
    }

    /// Default subagent dispatch timeout (seconds) for all modes. 0 = no timeout.
    pub fn get_subagent_timeout_secs(&self) -> u64 {
        self.subagent_timeout_secs
    }

    /// Set maximum iteration rounds
    ///
    /// # Parameters
    /// * `max_iterations` - Maximum iteration count, prevents infinite loops (default: 100)
    ///
    /// # Description
    /// The Agent performs at most the specified number of iterations during execution; exceeding this limit terminates execution.
    /// Default is 100, which is effectively unlimited for most tasks. Set to a lower value for stricter control.
    pub fn max_iterations(mut self, max_iterations: usize) -> Self {
        self.max_iterations = max_iterations;
        self
    }

    /// Set soft run budgets for iteration wind-down and model-token finalization.
    pub fn run_budget(mut self, policy: echo_core::agent::RunBudgetPolicy) -> Self {
        self.run_budget = policy;
        self
    }

    /// Set the non-zero total budget for a transcript persistence safe point.
    pub fn persistence_settlement_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.persistence_settlement_timeout = timeout;
        self
    }

    /// Install a resolved model profile for harness-level behavior.
    pub fn model_profile(mut self, profile: echo_core::llm::capabilities::ModelProfile) -> Self {
        self.model_profile = Some(
            echo_core::llm::capabilities::ModelProfileResolution::from_explicit_profile(
                profile,
                std::time::SystemTime::now(),
            ),
        );
        self
    }

    /// Install the canonical model profile together with source/freshness facts.
    pub fn model_profile_resolution(
        mut self,
        resolution: echo_core::llm::capabilities::ModelProfileResolution,
    ) -> Self {
        self.model_profile = Some(resolution);
        self
    }

    /// Set Agent name
    ///
    /// # Parameters
    /// * `agent_name` - Agent name, used for identification and logging
    pub fn agent_name(mut self, agent_name: &str) -> Self {
        self.agent_name = agent_name.to_string();
        self
    }

    /// Set LLM model name
    ///
    /// # Parameters
    /// * `model_name` - LLM model name to use (corresponds to model identifier in config)
    pub fn model_name(mut self, model_name: &str) -> Self {
        self.model_name = model_name.to_string();
        self
    }

    /// Set model name at runtime (mutable reference version)
    pub fn set_model_name(&mut self, model_name: &str) {
        self.model_name = model_name.to_string();
    }

    /// Set a stable cache user_id for KVCache isolation (DeepSeek, etc.).
    /// A stable session-scoped id enables the provider to reuse prompt cache
    /// across requests. Without this, cache hit rate can drop to <1%.
    pub fn cache_user_id(mut self, id: impl Into<String>) -> Self {
        self.cache_user_id = Some(id.into());
        self
    }

    /// Set cache_user_id at runtime.
    pub fn set_cache_user_id(&mut self, id: impl Into<String>) {
        self.cache_user_id = Some(id.into());
    }

    /// Read the current cache_user_id (accessor; distinct from the builder method).
    pub fn get_cache_user_id(&self) -> Option<&str> {
        self.cache_user_id.as_deref()
    }

    /// Set system prompt
    ///
    /// # Parameters
    /// * `system_prompt` - System prompt, defines the Agent's role and capabilities
    pub fn system_prompt(mut self, system_prompt: &str) -> Self {
        self.system_prompt = system_prompt.to_string();
        self
    }

    /// Set context token limit
    ///
    /// # Parameters
    /// * `limit` - Context token limit; auto-triggers compression when exceeded (`usize::MAX` means no limit)
    pub fn token_limit(mut self, limit: usize) -> Self {
        self.token_limit = limit;
        self.token_limit_explicit = true;
        self
    }

    /// Add Agent callback
    ///
    /// # Parameters
    /// * `callback` - Callback instance implementing the `AgentCallback` trait
    ///
    /// # Description
    /// Callbacks are invoked when different events are triggered during Agent execution, for monitoring, logging, etc.
    pub fn with_callback(mut self, callback: Arc<dyn AgentCallback>) -> Self {
        self.callbacks.push(callback);
        self
    }

    /// Set maximum retry count after LLM call failure
    ///
    /// # Parameters
    /// * `retries` - Maximum retry count (0 = no retry, default 3)
    pub fn llm_max_retries(mut self, retries: usize) -> Self {
        self.llm_max_retries = retries;
        self
    }

    /// 选择模型HTTP传输；默认流式，显式false调用同一LlmClient的chat。
    /// 该选项不改变execute/chat或事件流入口的生命周期和返回类型。
    pub fn model_streaming(mut self, enabled: bool) -> Self {
        self.model_streaming = enabled;
        self
    }

    /// Set LLM retry initial delay
    ///
    /// # Parameters
    /// * `delay_ms` - Initial delay (milliseconds), doubles with exponential backoff (default 500)
    pub fn llm_retry_delay_ms(mut self, delay_ms: u64) -> Self {
        self.llm_retry_delay_ms = delay_ms;
        self
    }

    /// Enable or disable tool error feedback
    ///
    /// # Parameters
    /// * `enabled` - `true` to enable tool error feedback, `false` to disable
    ///
    /// # Description
    /// When enabled, tool execution failures feed the error back to the LLM instead of failing the Agent directly
    pub fn tool_error_feedback(mut self, enabled: bool) -> Self {
        self.tool_error_feedback = enabled;
        self
    }

    /// Get session identifier
    ///
    /// # Returns
    /// Reference to session identifier, or `None` if not set
    ///
    /// # Description
    /// The session identifier is a lightweight run/thread label. Durable runtime
    /// recovery uses `conversation_id` with `RuntimeStateStore`.
    pub fn get_session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Get conversation identifier
    ///
    /// # Returns
    /// Reference to conversation identifier, or `None` if not set
    ///
    /// # Description
    /// The conversation identifier is used for `ConversationStore` transcript/history projections
    /// and `RuntimeStateStore` crash-recovery checkpoints. It is distinct from
    /// `session_id`, which is only a run/thread label.
    pub fn get_conversation_id(&self) -> Option<&str> {
        self.conversation_id.as_deref()
    }

    /// Get maximum retry count after LLM call failure
    ///
    /// # Returns
    /// Maximum retry count
    pub fn get_llm_max_retries(&self) -> usize {
        self.llm_max_retries
    }

    /// Get LLM retry initial delay
    ///
    /// # Returns
    /// Initial delay (milliseconds)
    pub fn get_llm_retry_delay_ms(&self) -> u64 {
        self.llm_retry_delay_ms
    }

    /// Get tool error feedback setting
    ///
    /// # Returns
    /// `true` if tool error feedback is enabled, `false` if disabled
    pub fn get_tool_error_feedback(&self) -> bool {
        self.tool_error_feedback
    }

    /// Get maximum iteration rounds
    ///
    /// # Returns
    /// Maximum iteration count
    pub fn get_max_iterations(&self) -> usize {
        self.max_iterations
    }

    /// Get context token limit
    ///
    /// # Returns
    /// Context token limit, `usize::MAX` means no limit
    pub fn get_token_limit(&self) -> usize {
        self.token_limit
    }

    /// Check if long-term memory is enabled
    ///
    /// # Returns
    /// `true` if long-term memory is enabled, `false` if disabled
    pub fn is_memory_enabled(&self) -> bool {
        self.enable_memory
    }

    /// Get long-term memory store file path
    ///
    /// # Returns
    /// Long-term memory store file path
    pub fn get_memory_path(&self) -> &str {
        &self.memory_path
    }

    /// Get tool execution configuration
    ///
    /// # Returns
    /// Reference to tool execution configuration (includes timeout, retry strategy, parallel concurrency, etc.)
    pub fn get_tool_execution(&self) -> &crate::tools::ToolExecutionConfig {
        &self.tool_execution
    }

    /// Get structured output format
    ///
    /// # Returns
    /// Reference to structured output format, or `None` if not set
    pub fn get_response_format(&self) -> Option<&crate::llm::ResponseFormat> {
        self.response_format.as_ref()
    }

    /// Get LLM model name
    ///
    /// # Returns
    /// LLM model name
    pub fn get_model_name(&self) -> &str {
        &self.model_name
    }

    /// Get system prompt
    ///
    /// # Returns
    /// System prompt
    pub fn get_system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// Get Agent name
    ///
    /// # Returns
    /// Agent name
    pub fn get_agent_name(&self) -> &str {
        &self.agent_name
    }

    /// Enable or disable long-term memory
    ///
    /// # Parameters
    /// * `enabled` - `true` to enable long-term memory, `false` to disable
    ///
    /// # Description
    /// Enables approved-memory recall/search. A layer manager adds journaled remember/forget.
    pub fn enable_memory(mut self, enabled: bool) -> Self {
        self.enable_memory = enabled;
        self
    }

    /// Set long-term memory store file path
    ///
    /// # Parameters
    /// * `path` - Long-term memory store file path
    pub fn memory_path(mut self, path: &str) -> Self {
        self.memory_path = path.to_string();
        self
    }

    /// Set session identifier
    ///
    /// # Parameters
    /// * `id` - Session identifier
    ///
    /// # Description
    /// The session identifier is a lightweight run/thread label. Durable runtime
    /// recovery uses `conversation_id` with `RuntimeStateStore`.
    pub fn session_id(mut self, id: &str) -> Self {
        self.session_id = Some(id.to_string());
        self
    }

    /// Set React loop checkpoint interval (in iterations).
    ///
    /// When > 0, the Agent saves a checkpoint every N iterations during the
    /// React loop. This enables crash recovery: on restart, the Agent restores
    /// the conversation history and continues from where it left off.
    ///
    /// Default: 0 (only checkpoint at end of execution).
    pub fn react_checkpoint_interval(mut self, interval: usize) -> Self {
        self.react_checkpoint_interval = interval;
        self
    }

    /// Enable or disable the verifier (Critic) for final response validation.
    pub fn verifier_enabled(mut self, enabled: bool) -> Self {
        self.verifier_enabled = enabled;
        self
    }

    /// Set the minimum score (0.0-10.0) required for the verifier to pass.
    pub fn verifier_min_score(mut self, score: f64) -> Self {
        self.verifier_min_score = score;
        self
    }

    /// Set the maximum number of verifier retry attempts.
    pub fn verifier_max_retries(mut self, retries: usize) -> Self {
        self.verifier_max_retries = retries;
        self
    }

    /// Set whether the verifier (Critic) is enabled (mutable setter).
    pub fn set_verifier_enabled(&mut self, enabled: bool) {
        self.verifier_enabled = enabled;
    }

    /// Set the verifier minimum pass score (mutable setter).
    pub fn set_verifier_min_score(&mut self, score: f64) {
        self.verifier_min_score = score;
    }

    /// Set the verifier max retry count (mutable setter).
    pub fn set_verifier_max_retries(&mut self, retries: usize) {
        self.verifier_max_retries = retries;
    }

    /// Set conversation identifier
    ///
    /// # Parameters
    /// * `id` - Conversation identifier
    ///
    /// # Description
    /// The conversation identifier is used by `ConversationStore` to persist transcript/history projections.
    /// Unlike `session_id`, it does not handle thread state restoration.
    pub fn conversation_id(mut self, id: &str) -> Self {
        self.conversation_id = Some(id.to_string());
        self
    }

    /// Set tool execution configuration
    ///
    /// # Parameters
    /// * `config` - Tool execution configuration (includes timeout, retry strategy, parallel concurrency, etc.)
    pub fn tool_execution(mut self, config: ToolExecutionConfig) -> Self {
        self.tool_execution = config;
        self
    }

    /// Set structured output format
    ///
    /// # Parameters
    /// * `fmt` - Structured output format
    pub fn response_format(mut self, fmt: ResponseFormat) -> Self {
        self.response_format = Some(fmt);
        self
    }

    /// Set the inline token budget for one tool output.
    ///
    /// Oversized output is persisted as an artifact when artifact storage is
    /// configured, and falls back to UTF-8-safe truncation when it is disabled.
    pub fn max_tool_output_tokens(mut self, max: usize) -> Self {
        self.max_tool_output_tokens = Some(max);
        self
    }

    /// Set the directory and retention policy used for complete tool-output
    /// artifacts. Passing `None` disables artifact persistence.
    pub fn tool_output_artifacts(
        self,
        config: Option<echo_core::tools::artifact::ToolOutputArtifactConfig>,
    ) -> Self {
        *self
            .tool_output_artifacts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
        self
    }

    pub fn get_tool_output_artifacts(
        &self,
    ) -> Option<echo_core::tools::artifact::ToolOutputArtifactConfig> {
        self.tool_output_artifacts
            .lock()
            .ok()
            .and_then(|config| config.clone())
    }

    /// Get maximum token count for a single tool output
    ///
    /// # Returns
    /// Maximum token count, `None` means no limit
    pub fn get_max_tool_output_tokens(&self) -> Option<usize> {
        self.max_tool_output_tokens
    }

    /// Enable or disable automatic project rules loading
    ///
    /// # Parameters
    /// * `enabled` - `true` to automatically search for `.echo-agent/AGENT.md` in the working directory and inject into system prompt
    pub fn auto_project_rules(mut self, enabled: bool) -> Self {
        self.auto_project_rules = enabled;
        self
    }

    /// Set the project root boundary used for instruction discovery.
    pub fn project_root(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.project_root = Some(root.into());
        self
    }

    /// Set working directory (for searching project rules files)
    ///
    /// # Parameters
    /// * `path` - Working directory path, None means use current directory
    pub fn working_dir(self, path: Option<PathBuf>) -> Self {
        // Mutex 中毒 (某持有锁的线程 panic) 时不让整个 agent 崩溃:
        // 用 into_inner() 恢复毒锁内部数据继续写入。对齐 react_loop.rs:811
        // 的 .ok() 思路 — 配置写入失败也不该 panic。
        *self.working_dir.lock().unwrap_or_else(|e| e.into_inner()) = path;
        self
    }

    /// Set token budget configuration for fine-grained context window management.
    pub fn token_budget(mut self, config: TokenBudgetConfig) -> Self {
        self.token_budget_config = config;
        self
    }

    /// Set LLM temperature parameter
    ///
    /// # Parameters
    /// * `temperature` - Temperature value (0.0–2.0, None means use model default)
    pub fn temperature(mut self, temperature: Option<f32>) -> Self {
        self.temperature = temperature;
        self
    }

    /// Get LLM temperature parameter
    ///
    /// # Returns
    /// Temperature value, `None` means use model default
    pub fn get_temperature(&self) -> Option<f32> {
        self.temperature
    }

    /// Set maximum generation token count
    ///
    /// # Parameters
    /// * `max_tokens` - Maximum token count (None means use model default)
    pub fn max_tokens(mut self, max_tokens: Option<u32>) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// Get maximum generation token count
    ///
    /// # Returns
    /// Maximum token count, `None` means use model default
    pub fn get_max_tokens(&self) -> Option<u32> {
        self.max_tokens
    }

    /// Set the typed permission mode.
    pub fn permission_mode(mut self, mode: PermissionMode) -> Self {
        self.permission_mode = mode;
        self
    }

    /// Get the current permission mode.
    pub fn get_permission_mode(&self) -> PermissionMode {
        self.permission_mode
    }

    /// Set the permission mode at runtime (mutable reference).
    pub fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.permission_mode = mode;
    }
}

// ── Unit Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_agent_config_new() {
        let config = AgentConfig::new("qwen3-max", "assistant", "You are a helpful assistant");

        assert_eq!(config.get_model_name(), "qwen3-max");
        assert_eq!(config.get_agent_name(), "assistant");
        assert_eq!(config.get_system_prompt(), "You are a helpful assistant");
        assert_eq!(config.get_max_iterations(), 100);
        assert_eq!(config.get_token_limit(), DEFAULT_TOKEN_LIMIT);
        assert!(!config.is_tool_enabled());
        assert!(!config.is_human_in_loop_enabled());
        assert!(!config.is_subagent_enabled());
    }

    #[test]
    fn test_agent_config_minimal() {
        let config = AgentConfig::minimal("qwen3-max", "Be helpful");

        assert_eq!(config.get_model_name(), "qwen3-max");
        assert!(!config.is_tool_enabled());
        assert!(!config.is_memory_enabled());
    }

    #[test]
    fn test_agent_config_standard() {
        let config = AgentConfig::standard("qwen3-max", "agent1", "You are helpful");

        assert!(config.is_tool_enabled());
    }

    #[test]
    fn test_agent_config_full_featured() {
        let config = AgentConfig::full_featured("qwen3-max", "agent1", "You are helpful");

        assert!(config.is_tool_enabled());
        assert!(config.is_memory_enabled());
    }

    #[test]
    fn test_agent_config_builder_chain() {
        let config = AgentConfig::new("model", "agent", "prompt")
            .max_iterations(20)
            .token_limit(DEFAULT_TOKEN_LIMIT)
            .enable_tool(true)
            .enable_human_in_loop(true)
            .enable_subagent(true)
            .enable_memory(true)
            .llm_max_retries(5)
            .llm_retry_delay_ms(1000)
            .tool_error_feedback(false);

        assert_eq!(config.get_max_iterations(), 20);
        assert_eq!(config.get_token_limit(), DEFAULT_TOKEN_LIMIT);
        assert!(config.is_tool_enabled());
        assert!(config.is_human_in_loop_enabled());
        assert!(config.is_subagent_enabled());
        assert!(config.is_memory_enabled());
        assert_eq!(config.get_llm_max_retries(), 5);
        assert_eq!(config.get_llm_retry_delay_ms(), 1000);
        assert!(!config.get_tool_error_feedback());
    }

    #[test]
    fn permission_mode_round_trips_without_loss() {
        let modes = [
            PermissionMode::Default,
            PermissionMode::Plan,
            PermissionMode::AcceptEdits,
            PermissionMode::BypassPermissions,
            PermissionMode::Auto,
            PermissionMode::Bubble,
            PermissionMode::DontAsk,
            PermissionMode::StrictConfirm,
        ];
        for mode in modes {
            let mut config = AgentConfig::new("model", "agent", "prompt").permission_mode(mode);
            assert_eq!(config.get_permission_mode(), mode);
            config.set_permission_mode(mode);
            assert_eq!(config.get_permission_mode(), mode);
        }
    }

    #[test]
    fn test_agent_config_allowed_tools() {
        let config = AgentConfig::new("model", "agent", "prompt")
            .allowed_tools(vec!["tool1".to_string(), "tool2".to_string()]);

        assert_eq!(config.get_allowed_tools(), &["tool1", "tool2"]);
    }

    #[test]
    fn test_agent_config_session_id() {
        let config = AgentConfig::new("model", "agent", "prompt").session_id("session-123");

        assert_eq!(config.get_session_id(), Some("session-123"));
    }

    #[test]
    fn test_agent_config_conversation_id() {
        let config =
            AgentConfig::new("model", "agent", "prompt").conversation_id("conversation-123");

        assert_eq!(config.get_conversation_id(), Some("conversation-123"));
    }

    #[test]
    fn test_agent_config_model_name_mutation() {
        let mut config = AgentConfig::new("model1", "agent", "prompt");

        config.set_model_name("model2");
        assert_eq!(config.get_model_name(), "model2");
    }

    #[test]
    fn test_agent_config_with_full_features() {
        let config = AgentConfig::new("model", "agent", "prompt").with_full_features();

        assert!(config.is_tool_enabled());
        assert!(config.is_memory_enabled());
    }

    #[test]
    fn test_agent_config_with_tools() {
        let config = AgentConfig::new("model", "agent", "prompt").with_tools();

        assert!(config.is_tool_enabled());
    }

    #[test]
    fn test_agent_config_memory_path() {
        let config =
            AgentConfig::new("model", "agent", "prompt").memory_path("/custom/path/store.json");

        assert_eq!(config.get_memory_path(), "/custom/path/store.json");
    }
}
