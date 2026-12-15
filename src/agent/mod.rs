//! Agent module
//!
//! Defines the core [`Agent`] trait, event enum [`AgentEvent`], and callback interface [`AgentCallback`].
//!
//! ## Architecture
//!
//! The framework provides a single, robust [`ReactAgent`] that implements the ReAct
//! (Think-Act-Observe) pattern. Different execution paradigms are expressed through
//! composable tools and configurations rather than separate agent types:
//!
//! | Capability | Mechanism |
//! |------------|-----------|
//! | ReAct reasoning | [`react`] — the default loop |
//! | Task planning | task_create/task_update/task_list 的单一 TaskRun graph |
//! | Self-reflection | [`critic`] — evaluation and feedback tools |
//! | Subagent coordination | `subagent` — multi-agent orchestration |
//!
//! # Quick Start
//!
//! ```rust,no_run
//! use echo_agent::prelude::*;
//!
//! # fn main() -> echo_agent::error::Result<()> {
//! let agent = ReactAgentBuilder::new()
//!     .model("qwen3-max")
//!     .system_prompt("You are a helpful assistant")
//!     .enable_tools()
//!     .build()?;
//!
//! println!("Agent name: {}", agent.name());
//! println!("Model: {}", agent.model_name());
//! # Ok(())
//! # }
//! ```

pub use echo_core::agent::builder::AgentBuilder as AgentBuilderTrait;
pub use echo_core::agent::{
    AGENT_EVENT_SCHEMA_VERSION, Agent, AgentCallback, AgentEvent, AgentInputLifecycle,
    AgentInvocationContext, AgentOutputProjection, AgentPhase, AgentSteerError, AgentSteerPhase,
    AgentSteerReceipt, AgentSteerState, AgentSteerTurnOutcome, AssistantMessageBlock,
    AssistantPhase, AssistantPreviewEvent, AssistantPreviewRequest, AssistantPreviewResetReason,
    AssistantPreviewSink, AssistantTextDelta, BudgetDecision, CancellationToken, EventEnvelope,
    EventId, EventIdentity, ExecutionStatus, ExecutionStatusKind, ExecutionUsage,
    InterventionCallback, InterventionResult, ModelCallObservation, ModelCallOutcome, StepType,
    StreamId, ToolInvocation, ToolInvocationRewrite, ToolVisibilityPolicy, envelope_event_stream,
    envelope_event_stream_after, validate_envelope_trajectory, validate_event_trajectory,
};

#[cfg(feature = "eval")]
pub(crate) const AGENT_CANCELLATION_SETTLE_PERIOD: std::time::Duration =
    std::time::Duration::from_secs(12);

// ── Core sub-modules ───────────────────────────────────────────────────────

pub mod admission;
pub mod callbacks;
pub mod config;
pub mod critic;
pub mod default_factory;
pub mod handle;
mod host_scope;
pub mod react;
pub mod snapshot;
mod steer;

#[cfg(feature = "subagent")]
pub mod subagent;

// ── Re-exports ──────────────────────────────────────────────────────────────

pub use crate::agent::handle::AgentHandle;
pub use crate::agent::react::builder::ReactAgentBuilder;
pub use crate::agent::react::run::pipeline::ToolExecutionPipeline;
pub use crate::agent::react::structured::StructuredAgent;
pub use crate::agent::react::{
    PreparedAgentModelDeactivation, PreparedAgentModelGeneration, PreparedCriticUpdate,
    PreparedTokenLimit, ReactAgent,
};
pub use crate::agent::snapshot::AgentRunSnapshot;
pub use crate::agent::steer::TurnSteerError;
pub use config::AgentConfig;
pub use echo_core::agent::{
    ExecutionAdmission, KeyedExecutionAdmission, KeyedExecutionAdmissionError, KeyedExecutionLease,
    KeyedExecutionRetirement,
};

/// Agent factory types — re-exported from echo-core with facade-level overrides.
///
/// This module provides [`factory::AgentFactory`], [`factory::AgentFactoryConfig`],
/// and [`factory::DefaultAgentFactory`] (the concrete facade implementation that uses
/// `ReactAgentBuilder`).
pub mod factory {
    pub use crate::agent::default_factory::DefaultAgentFactory;
    pub use echo_core::agent::factory::{AgentFactory, AgentFactoryConfig};
}

/// Alias for backward compatibility with macros and minimal API.
pub type AgentBuilder = ReactAgentBuilder;
