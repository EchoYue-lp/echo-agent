//! Tool execution subsystem
//!
//! Centralized management of tool registration/execution, Skill, Hook, MCP,
//! Subagent, Sandbox, intervention callbacks, and other components directly
//! related to tool invocation.

use crate::agent::InterventionCallback;
#[cfg(feature = "subagent")]
use crate::agent::subagent::SubagentRegistry;
#[cfg(feature = "mcp")]
use crate::mcp::McpManager;
use crate::skills::SkillRegistry;
use crate::skills::hooks::HookRegistry;
use crate::skills::registry::SharedRegistry;
use crate::tools::ToolManager;
use std::sync::Arc;

#[cfg(feature = "subagent")]
type DispatchHookRegistry =
    Arc<std::sync::RwLock<std::sync::Weak<tokio::sync::RwLock<HookRegistry>>>>;

/// Tool execution subsystem
///
/// Aggregates all components directly related to tool invocation: tool registry,
/// Skill/Hook system, MCP connection management, Subagent scheduling, sandbox
/// environment, and intervention callbacks.
pub(crate) struct ToolExecutionSubsystem {
    /// Tool registry (Arc for sharing with StreamRunner).
    pub(crate) tool_manager: Arc<ToolManager>,
    /// Task revision authority this agent's task tools operate through.
    /// Retained so host-side surfaces (SDK task RPC, EKO TUI/GUI) share the
    /// exact service the in-conversation `task_*` tools use instead of
    /// constructing a second, divergent store.
    pub(crate) task_revision_service: Arc<echo_orchestration::tasks::TaskRevisionService>,
    #[cfg(feature = "subagent")]
    pub(crate) subagent_registry: Arc<SubagentRegistry>,
    /// Shared subagent executor (with hook configuration) — reused by
    /// `delegate_task()` and `delegate_to_agent()` instead of creating
    /// throwaway executors.
    #[cfg(feature = "subagent")]
    pub(crate) subagent_executor: Arc<crate::agent::subagent::SubagentExecutor>,
    /// 实际由Framework安装的控制工具记录。投影只重绑同一记录，保留调用方替换。
    #[cfg(feature = "subagent")]
    pub(crate) agent_dispatch_registration: Option<std::sync::Weak<dyn echo_core::tools::Tool>>,
    #[cfg(feature = "subagent")]
    pub(crate) dispatch_hook_registry: DispatchHookRegistry,
    pub(crate) skill_registry: SkillRegistry,
    /// Definition-time origin for registrations without an explicit source.
    /// Public SkillFileSource constructors carry configuration Arcs, not an
    /// invocation lease; registered Skills capture their own immutable clone.
    pub(crate) default_skill_source: Option<crate::skills::external::loader::SkillFileSource>,
    pub(crate) progressive_skill_registry: Option<SharedRegistry>,
    pub(crate) hook_registry: Arc<tokio::sync::RwLock<HookRegistry>>,
    #[cfg(feature = "mcp")]
    pub(crate) mcp_manager: McpManager,
    pub(crate) sandbox_manager: Option<Arc<dyn crate::sandbox::SandboxExecutor>>,
    /// Intervention callbacks that can influence agent behavior before
    /// tool calls, LLM reasoning, and final answers.
    pub(crate) intervention_callbacks: Vec<Arc<dyn InterventionCallback>>,
    /// Agent-level default disabled tool names. Tools in this set are hidden from the LLM
    /// (filtered out of the tool list sent to the model). Populated by the
    /// application layer for durable agent-wide policy. Invocation-specific
    /// exclusions belong in `AgentInvocationContext::disabled_tools`. The
    /// current value is cloned into each run snapshot and never read again by
    /// that run.
    ///
    /// Unlike `ToolManager::unregister` (which mutates the shared registry and
    /// would affect other in-flight turns on pooled agents), this is a
    /// separate runtime flag — the tool stays registered and available to
    /// other agents; only the LLM tool list is filtered.
    pub(crate) tool_visibility: echo_core::agent::ToolVisibilityPolicy,
}

impl ToolExecutionSubsystem {
    /// Set agent-level default disabled tools for subsequent runs.
    ///
    /// Existing snapshots are immutable and are not affected.
    pub(crate) fn set_disabled_tools(&self, names: Option<std::collections::HashSet<String>>) {
        self.tool_visibility.set_disabled(names);
    }

    pub(crate) fn disabled_tool_names(&self) -> std::collections::HashSet<String> {
        self.tool_visibility.disabled_names()
    }
}
