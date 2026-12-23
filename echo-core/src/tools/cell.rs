//! Command cell contract — background shell commands with long-poll wait.
//!
//! Defines the [`CommandCellRegistry`] trait and its data types. The contract
//! lives in `echo_core` (pure data + trait, no runtime) so that `echo_tools`
//! (which only depends on `echo_core`) can launch cells from `ShellTool`,
//! while the concrete implementation ([`crate::sandbox::SandboxExecutor`]-style
//! runtime behavior) lives in higher crates such as `echo_orchestration`.
//!
//! # Cell semantics (Codex-style background commands)
//!
//! - `launch` asynchronously admits and starts a background command, returning
//!   a typed receipt once bounded tracked capacity is available.
//! - `wait` long-polls a cell: it returns when the cell reaches a terminal
//!   phase, new output appears, or the caller's yield budget expires. It is
//!   **retry-safe**: the terminal state is readable repeatedly (multiple
//!   waiters — e.g. a main Agent and a deterministic watcher — can all observe the same
//!   final state), and output is consumed via a byte-cursor the caller passes
//!   back on the next call.
//! - `cancel` checks the original owner and requests cancellation. Only the
//!   supervisor can publish the terminal result after draining the backend.
//!
//! [`CommandCellSnapshot::total_output_bytes`] is a monotonically increasing
//! byte offset into the full (logical) output stream; callers treat the
//! returned [`CommandCellDelta::next_cursor`] as opaque and re-pass it.
//!
//! Cells are process-scoped runtime objects. A product may persist lifecycle
//! events and mark an orphaned cell interrupted after restart, but this trait
//! does not claim cross-process process reattachment or wait continuity.

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use super::artifact::{
    ToolOutputArtifactConfig, ToolOutputArtifactIdentity, ToolOutputArtifactRef,
};

/// Application/runtime ownership metadata carried across the tool boundary.
///
/// The generic cell runtime treats this as opaque correlation data. Product
/// adapters can use it to project cell lifecycle events into their own run
/// store without teaching the framework about an application TaskRun model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandCellOwner {
    pub conversation_id: Option<String>,
    pub run_id: Option<String>,
    pub turn_id: Option<String>,
    pub message_id: Option<String>,
    pub execution_id: Option<String>,
    pub call_id: Option<String>,
}

/// Admission-only context for one background launch.
///
/// The framework observes this while it waits for bounded tracked capacity and
/// the manager admission lock. It deliberately does **not** govern an accepted
/// cell's lifetime — that stays with [`CommandCellRequest::cancel`] plus the
/// cell deadline. Keeping the two apart is what lets a caller withdraw before
/// acceptance (no process, no leaked slot) without killing a cell that was
/// already accepted and whose receipt the caller may still be waiting for.
#[derive(Clone, Default)]
pub struct CommandCellAdmission {
    /// Cancelled when the launching invocation no longer wants the cell, for
    /// example an outer tool-call budget that expired. A Turn token may bound
    /// admission, but must not become the accepted cell's lifetime token.
    pub cancel: Option<Arc<CancellationToken>>,
    /// Absolute admission budget. When it elapses the launch fails with
    /// [`CommandCellError::CapacityDeadline`] and no process is created.
    pub deadline: Option<std::time::Instant>,
}

impl fmt::Debug for CommandCellAdmission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandCellAdmission")
            .field(
                "cancel",
                &self.cancel.as_ref().map(|_| "<CancellationToken>"),
            )
            .field("deadline", &self.deadline)
            .finish()
    }
}

/// One admitted product resource, for example a process-wide shell slot.
///
/// The cell supervisor holds this from successful admission until the terminal
/// drain, so a product policy that limits concurrent processes cannot be
/// released while the admitted process still runs.
#[must_use]
pub struct CommandCellResourceLease {
    release: Option<Box<dyn FnOnce() + Send + 'static>>,
    require_physical_resource_ownership: bool,
}

impl CommandCellResourceLease {
    /// Wrap one already-acquired product resource; `release` runs exactly once
    /// when the lease is dropped.
    pub fn new(release: impl FnOnce() + Send + 'static) -> Self {
        Self {
            release: Some(Box::new(release)),
            require_physical_resource_ownership: false,
        }
    }
}

impl CommandCellResourceLease {
    /// 本 lease 使用新原生资源合同；原 Queued runner 必须要求 backend 兑现物理保有。
    pub fn requiring_physical_resource_ownership(mut self) -> Self {
        self.require_physical_resource_ownership = true;
        self
    }

    /// 原 new 默认为 false，保留未启用新政策的调用行为。
    pub fn requires_physical_resource_ownership(&self) -> bool {
        self.require_physical_resource_ownership
    }
}

impl fmt::Debug for CommandCellResourceLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CommandCellResourceLease")
            .finish_non_exhaustive()
    }
}

impl Drop for CommandCellResourceLease {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// Asynchronous product resource admission for a background cell.
///
/// The framework owns *when* admission happens: after the cell was accepted and
/// queued, before the process is spawned. The application owns the policy (for
/// a desktop host, a process-wide shell ceiling). Implementations must observe
/// `cancel` and `deadline`, must not block the caller, and must not create a
/// side effect when they fail.
pub trait CommandCellResourceAdmission: Send + Sync {
    /// Await one product resource for `cell_id`.
    ///
    /// Failure must leave nothing acquired; `Cancelled` and `CapacityDeadline`
    /// mean the cell never ran, other variants are reported as a launch
    /// failure. The returned lease must be retained until the cell's terminal
    /// drain.
    fn admit<'a>(
        &'a self,
        cell_id: &'a str,
        cancel: &'a CancellationToken,
        deadline: std::time::Instant,
    ) -> BoxFuture<'a, std::result::Result<CommandCellResourceLease, CommandCellError>>;
}

/// Launch request for a background command cell.
///
/// The caller (e.g. `ShellTool`) is responsible for security validation
/// before calling [`CommandCellRegistry::launch`].
#[derive(Clone, Default)]
pub struct CommandCellRequest {
    /// Shell command line to execute (via `sh -c`).
    pub command: String,
    /// Optional working directory for the command.
    pub working_dir: Option<String>,
    /// Optional cell lifetime in seconds. `None` uses the registry default;
    /// zero is invalid because every accepted cell has a finite deadline.
    pub timeout_secs: Option<u64>,
    /// The foreground shell had a sandbox executor, so the cell runtime must
    /// not silently downgrade this launch to direct host execution.
    pub require_sandbox: bool,
    /// Actual invocation backend. A shared registry must not replace it with
    /// another host's configured default executor.
    pub executor: Option<Arc<dyn crate::sandbox::SandboxExecutor>>,
    /// Retained by the original physical cell supervisor through final drain.
    pub resource_guards: Vec<super::InvocationResourceGuard>,
    /// Optional lifetime cancellation supplied by a registry caller. A normal
    /// foreground Turn token should not be used because cells may outlive the
    /// Turn; products with pause/resume semantics should stop cells explicitly
    /// on terminal run cancellation.
    pub cancel: Option<Arc<CancellationToken>>,
    /// Admission-only cancellation and budget. See [`CommandCellAdmission`].
    pub admission: CommandCellAdmission,
    /// Optional asynchronous product resource admission. The runner awaits it
    /// after the cell is queued and before the process is spawned, and keeps
    /// the returned lease until the terminal drain.
    pub resource_admission: Option<Arc<dyn CommandCellResourceAdmission>>,
    /// Opaque application correlation metadata.
    pub owner: CommandCellOwner,
    /// Complete-output spill policy inherited from the tool context.
    pub output_artifacts: Option<ToolOutputArtifactConfig>,
    /// Stable artifact identity paired with `output_artifacts`.
    pub artifact_identity: Option<ToolOutputArtifactIdentity>,
}

impl fmt::Debug for CommandCellRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandCellRequest")
            .field("command", &self.command)
            .field("working_dir", &self.working_dir)
            .field("timeout_secs", &self.timeout_secs)
            .field("require_sandbox", &self.require_sandbox)
            .field(
                "executor",
                &self.executor.as_ref().map(|executor| executor.name()),
            )
            .field("resource_guards", &self.resource_guards)
            .field(
                "cancel",
                &self.cancel.as_ref().map(|_| "<CancellationToken>"),
            )
            .field("admission", &self.admission)
            .field(
                "resource_admission",
                &self.resource_admission.as_ref().map(|_| "<Admission>"),
            )
            .field("owner", &self.owner)
            .field("output_artifacts", &self.output_artifacts)
            .field("artifact_identity", &self.artifact_identity)
            .finish()
    }
}

/// Lifecycle phase of a command cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandCellPhase {
    /// Validated and published, but not yet allowed to execute.
    Prepared,
    /// Start was accepted and the cell is waiting for execution capacity.
    Queued,
    /// The process or sandbox execution is running.
    Running,
    /// Process exited with status success.
    Succeeded,
    /// Process exited with a non-zero status or timed out.
    Failed,
    /// Cancellation was requested and the process was killed.
    Cancelled,
    /// The process could not be spawned at all.
    LaunchFailed,
}

/// Typed reason why a command cell reached its terminal phase.
///
/// [`CommandCellPhase`] remains the coarse renderer state. This value keeps
/// timeout, cancellation, process exit, and runtime failures distinguishable
/// without asking consumers to classify error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandCellTerminalCause {
    /// The process or sandbox returned an exit status.
    Exited,
    /// The cell's launch-time wall-clock deadline elapsed.
    TimedOut,
    /// Explicit cell or owner cancellation won the terminal race.
    Cancelled,
    /// The process/sandbox could not be launched or admitted.
    LaunchFailed,
    /// Waiting for the process terminal status failed.
    WaitFailed,
    /// A stdout/stderr reader or sandbox stream failed before a clean drain.
    OutputDrainFailed,
}

impl CommandCellTerminalCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exited => "exited",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::LaunchFailed => "launch_failed",
            Self::WaitFailed => "wait_failed",
            Self::OutputDrainFailed => "output_drain_failed",
        }
    }
}

/// State of the optional complete-output artifact writer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandCellArtifactStatus {
    /// No artifact policy/identity was supplied for this cell.
    NotRequested,
    /// Output is still being accumulated or written.
    Writing,
    /// The writer completed below its configured spill threshold.
    BelowThreshold,
    /// A durable artifact is available through `output_artifact`.
    Available,
    /// Writing or finalizing the artifact failed.
    Failed,
}

impl CommandCellArtifactStatus {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::NotRequested => "not_requested",
            Self::Writing => "writing",
            Self::BelowThreshold => "below_threshold",
            Self::Available => "available",
            Self::Failed => "failed",
        }
    }
}

impl CommandCellPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::LaunchFailed => "launch_failed",
        }
    }

    /// Whether this phase is terminal (the cell will not change state again).
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Prepared | Self::Queued | Self::Running)
    }
}

/// Why one long-poll round returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandCellWaitReason {
    Output,
    Terminal,
    YieldElapsed,
}

/// Non-blocking snapshot of a cell's current state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandCellSnapshot {
    pub cell_id: String,
    /// UTF-8 safe preview of the command (first N chars).
    pub name: String,
    pub phase: CommandCellPhase,
    /// Typed terminal category. `None` while the cell is running.
    pub terminal_cause: Option<CommandCellTerminalCause>,
    /// Optional diagnostic for launch/wait/drain failures. Consumers must use
    /// `terminal_cause` for control flow rather than parsing this text.
    pub terminal_message: Option<String>,
    /// Exit code, available once the phase is terminal (e.g. `None` for
    /// timeouts and launch failures).
    pub exit_code: Option<i32>,
    /// Monotonic byte count of the full output stream (including any bytes
    /// dropped from the in-memory retention buffer).
    pub total_output_bytes: u64,
    /// Whether the in-memory retention buffer is capped (only the tail is
    /// retained; earlier output bytes were discarded).
    pub output_truncated: bool,
    /// Typed state of the optional complete-output artifact writer.
    pub artifact_status: CommandCellArtifactStatus,
    /// Optional artifact failure diagnostic. Consumers must use
    /// `artifact_status` for control flow rather than parsing this text.
    pub artifact_message: Option<String>,
    /// Complete output artifact once the cell has finished and crossed the
    /// configured spill threshold.
    pub output_artifact: Option<ToolOutputArtifactRef>,
}

/// Result of one `wait` long-poll round.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandCellDelta {
    pub snapshot: CommandCellSnapshot,
    pub wait_reason: CommandCellWaitReason,
    /// Incremental output since the caller's cursor (UTF-8 lossy, byte-capped).
    pub new_output: String,
    /// Byte cursor to re-pass on the next `wait` call.
    pub next_cursor: u64,
    /// Whether `new_output` was elided: either the single-response byte cap
    /// hit, or output before the cursor had already been discarded from the
    /// retention buffer.
    pub output_elided: bool,
}

impl CommandCellDelta {
    /// 终态可以先于最后一页输出到达。只有完整排空后才能移交终态投影。
    pub fn is_drained(&self) -> bool {
        self.snapshot.phase.is_terminal() && self.next_cursor == self.snapshot.total_output_bytes
    }
}

impl CommandCellSnapshot {
    /// 等待或管道异常时，现有证据不足以断定外部效果。
    pub fn effect_unknown(&self) -> bool {
        matches!(
            self.terminal_cause,
            Some(
                CommandCellTerminalCause::WaitFailed | CommandCellTerminalCause::OutputDrainFailed
            )
        )
    }
}

/// 取消回执描述接纳时刻。不能据此宣告进程已退出或资源已释放。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandCellCancelReceipt {
    Requested,
    AlreadyRequested,
    AlreadyTerminal,
}

/// Receipt returned after a prepared cell is accepted for execution.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandCellLaunchReceipt {
    pub cell_id: String,
    pub accepted_at: chrono::DateTime<chrono::Utc>,
    pub deadline: chrono::DateTime<chrono::Utc>,
}

/// Stable failures for cell admission, lookup, and shutdown.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandCellError {
    #[error("invalid command cell request: {message}")]
    Validation { message: String },
    #[error("command cell identity already exists: {cell_id}")]
    DuplicateIdentity { cell_id: String },
    #[error("command cell capacity deadline elapsed")]
    CapacityDeadline,
    #[error("command cell admission was cancelled")]
    Cancelled,
    #[error("command cell registry is shutting down")]
    Shutdown,
    #[error("command cell '{cell_id}' was not found")]
    NotFound { cell_id: String },
    #[error("command cell runtime failed: {message}")]
    Runtime { message: String },
}

/// Keeps one cell retained across multiple wait rounds.
#[must_use]
pub struct CommandCellObservationLease {
    cell_id: String,
    release: Option<Box<dyn FnOnce() + Send + 'static>>,
}

impl CommandCellObservationLease {
    pub fn new(cell_id: impl Into<String>, release: impl FnOnce() + Send + 'static) -> Self {
        Self {
            cell_id: cell_id.into(),
            release: Some(Box::new(release)),
        }
    }

    pub fn cell_id(&self) -> &str {
        &self.cell_id
    }
}

impl fmt::Debug for CommandCellObservationLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CommandCellObservationLease")
            .field("cell_id", &self.cell_id)
            .finish_non_exhaustive()
    }
}

impl Drop for CommandCellObservationLease {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// Registry of background command cells.
///
/// Implementations must be `Send + Sync` and support multiple concurrent
/// waiters on the same cell. `launch` may await bounded capacity; `wait`
/// returns within the caller's yield budget.
pub trait CommandCellRegistry: Send + Sync {
    /// Register and start a background command cell asynchronously.
    ///
    /// Waiting for bounded tracked capacity and the manager admission lock must
    /// honour [`CommandCellRequest::admission`]; withdrawal before preparation
    /// leaves no cell or process. Product resources are acquired after acceptance
    /// under the independent cell lifetime and deadline. Once accepted, the receipt is the
    /// caller's durable handle: a later outer observation budget expiring must
    /// not be reported as "the cell was never created".
    fn launch(
        &self,
        request: CommandCellRequest,
    ) -> BoxFuture<'_, std::result::Result<CommandCellLaunchReceipt, CommandCellError>>;

    /// Long-poll a cell: return when it is terminal, when new output appears
    /// after `cursor`, or when `yield_ms` elapses (whichever comes first).
    /// Retry-safe: calling again with the returned `next_cursor` is valid while
    /// the cell remains within configured process-local retention. An active
    /// wait lease protects the cell from retention pruning until this round
    /// returns its delta.
    /// `yield_ms = 0` is a non-blocking poll.
    fn wait(
        &self,
        cell_id: &str,
        cursor: u64,
        yield_ms: u64,
    ) -> BoxFuture<'_, std::result::Result<CommandCellDelta, CommandCellError>>;

    /// Retain a cell across multiple wait rounds.
    fn observe(
        &self,
        cell_id: &str,
    ) -> std::result::Result<CommandCellObservationLease, CommandCellError>;

    /// Request that a cell's process be killed. Returns whether the cell
    /// exists (cancellation itself is asynchronous).
    fn stop(&self, cell_id: &str) -> bool;

    /// Snapshot every tracked cell (running and terminal).
    fn list(&self) -> BoxFuture<'_, Vec<CommandCellSnapshot>>;

    /// Close admission, cancel active cells, and wait for owned tasks.
    fn shutdown(&self) -> BoxFuture<'_, std::result::Result<(), CommandCellError>>;
}

/// 框架的原始命令执行者。沿用注册表的启动、观察和毫秒等待预算，
/// 增加按完整启动身份取消的能力。宿主的权限投影不能替换原执行者。
pub trait CommandCellRuntime: CommandCellRegistry {
    /// 与原 owner 不符时按不存在处理，不透露另一个作用域的执行状态。
    fn cancel(
        &self,
        cell_id: &str,
        expected_owner: &CommandCellOwner,
    ) -> BoxFuture<'_, Result<CommandCellCancelReceipt, CommandCellError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_as_str_and_terminality() {
        assert_eq!(CommandCellPhase::Prepared.as_str(), "prepared");
        assert_eq!(CommandCellPhase::Queued.as_str(), "queued");
        assert_eq!(CommandCellPhase::Running.as_str(), "running");
        assert_eq!(CommandCellPhase::Succeeded.as_str(), "succeeded");
        assert_eq!(CommandCellPhase::Failed.as_str(), "failed");
        assert_eq!(CommandCellPhase::Cancelled.as_str(), "cancelled");
        assert_eq!(CommandCellPhase::LaunchFailed.as_str(), "launch_failed");

        assert!(!CommandCellPhase::Prepared.is_terminal());
        assert!(!CommandCellPhase::Queued.is_terminal());
        assert!(!CommandCellPhase::Running.is_terminal());
        assert!(CommandCellPhase::Succeeded.is_terminal());
        assert!(CommandCellPhase::Failed.is_terminal());
        assert!(CommandCellPhase::Cancelled.is_terminal());
        assert!(CommandCellPhase::LaunchFailed.is_terminal());
    }

    #[test]
    fn terminal_cause_and_artifact_status_have_stable_names() {
        assert_eq!(CommandCellTerminalCause::Exited.as_str(), "exited");
        assert_eq!(CommandCellTerminalCause::TimedOut.as_str(), "timed_out");
        assert_eq!(
            CommandCellTerminalCause::OutputDrainFailed.as_str(),
            "output_drain_failed"
        );
        assert_eq!(
            CommandCellArtifactStatus::BelowThreshold.as_str(),
            "below_threshold"
        );
        assert_eq!(CommandCellArtifactStatus::Failed.as_str(), "failed");
    }
}
