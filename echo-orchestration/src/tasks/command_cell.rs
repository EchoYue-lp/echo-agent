//! Background command cells (Codex-style `shell(background=true)` + `wait`).
//!
//! [`BackgroundCommandManager`] implements the
//! [`echo_core::tools::cell::CommandCellRegistry`] contract: long-running
//! commands (hour-scale builds/tests) are launched as *cells* that return a
//! `cell_id` immediately; callers long-poll via `wait(cell_id, cursor,
//! yield_ms)` for incremental output and the terminal state.
//!
//! # Why not reuse `BackgroundTask::wait`?
//!
//! `BackgroundTask`'s result cell is `take()`n once — a single consumer gets
//! the outcome. Cells must support **multiple waiters** (main agent + retained
//! watcher) that can each re-read the same terminal state, so a cell keeps
//! its own repeatedly-readable state (`RwLock<CellState>` + tail-retained
//! output buffer + `Notify::notify_waiters` fan-out).

use dashmap::DashMap;
use echo_core::execution::{CommandCellPersistence, ExecutionLease};
use echo_core::sandbox::{
    SandboxCommand, SandboxExecutor, SandboxOutputChannel, SandboxStreamEvent,
};
use echo_core::tools::ToolOutputChannel;
use echo_core::tools::artifact::{ToolOutputArtifactRef, ToolOutputArtifactWriter};
use echo_core::tools::cell::{
    CommandCellAdmission, CommandCellArtifactStatus, CommandCellCancelReceipt, CommandCellDelta,
    CommandCellError, CommandCellLaunchReceipt, CommandCellObservationLease, CommandCellOwner,
    CommandCellPhase, CommandCellRegistry, CommandCellRequest, CommandCellResourceAdmission,
    CommandCellRuntime, CommandCellSnapshot, CommandCellTerminalCause, CommandCellWaitReason,
};
use echo_core::utils::utf8::IncrementalUtf8Decoder;
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedSemaphorePermit, RwLock, Semaphore, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// UTF-8 safe preview length for a cell's display name (chars).
const NAME_PREVIEW_CHARS: usize = 80;
/// Per-wait round byte cap for `new_output`.
///
/// The cursor is also byte-based, so advancing by exactly the returned raw
/// byte count makes every retained byte drainable across repeated waits.
const MAX_DELTA_BYTES: usize = 16 * 1024;
/// Reader task chunk size (bytes).
const READ_CHUNK_BYTES: usize = 16 * 1024;
/// Maximum cleanup grace after explicit cancellation/shutdown.
const CANCEL_DRAIN_GRACE: Duration = Duration::from_secs(5);

/// Cancellation behavior for a deterministic command-cell watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandCellWatchCancellation {
    /// Return [`CommandCellError::Cancelled`] as soon as cancellation wins.
    Return,
    /// Record cancellation but keep short-polling until the cell publishes its
    /// real terminal state and all observable output is drained.
    DrainToTerminal { yield_ms: u64 },
}

/// Policy for [`CommandCellWatcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandCellWatchConfig {
    pub yield_ms: u64,
    pub excerpt_chars: usize,
    pub cancellation: CommandCellWatchCancellation,
}

impl Default for CommandCellWatchConfig {
    fn default() -> Self {
        Self {
            yield_ms: 30_000,
            excerpt_chars: 1_000,
            cancellation: CommandCellWatchCancellation::Return,
        }
    }
}

/// Terminal cell truth produced by a deterministic watch.
#[derive(Debug, Clone)]
pub struct CommandCellTerminalObservation {
    pub snapshot: CommandCellSnapshot,
    pub output_excerpt: String,
    pub next_cursor: u64,
    pub output_elided: bool,
    pub cancellation_observed: bool,
}

/// Retained, deterministic observer for one command cell.
///
/// The watcher owns a framework observation lease for its complete lifetime
/// and treats the registry's typed snapshot and cursor as the only terminal
/// authority. No model invocation participates in this lifecycle.
pub struct CommandCellWatcher {
    registry: Arc<dyn CommandCellRegistry>,
    cell_id: String,
    config: CommandCellWatchConfig,
    _observation: CommandCellObservationLease,
}

impl std::fmt::Debug for CommandCellWatcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CommandCellWatcher")
            .field("cell_id", &self.cell_id)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl CommandCellWatcher {
    /// Acquire a retained watch before reading any application projection.
    pub fn acquire(
        registry: Arc<dyn CommandCellRegistry>,
        cell_id: impl Into<String>,
        config: CommandCellWatchConfig,
    ) -> std::result::Result<Self, CommandCellError> {
        let cell_id = cell_id.into();
        if cell_id.trim().is_empty() {
            return Err(CommandCellError::Validation {
                message: "command-cell watcher requires a non-empty cell_id".to_string(),
            });
        }
        Self::validate_config(config)?;
        let observation = registry.observe(&cell_id)?;
        Ok(Self {
            registry,
            cell_id,
            config,
            _observation: observation,
        })
    }

    fn validate_config(config: CommandCellWatchConfig) -> Result<(), CommandCellError> {
        if config.yield_ms == 0
            || matches!(
                config.cancellation,
                CommandCellWatchCancellation::DrainToTerminal { yield_ms: 0 }
            )
        {
            return Err(CommandCellError::Validation {
                message: "command-cell watcher yield budgets must be positive".to_string(),
            });
        }
        Ok(())
    }

    pub fn cell_id(&self) -> &str {
        &self.cell_id
    }

    /// Wait until the cell is terminal and every available byte has been
    /// drained through the registry cursor.
    pub async fn wait_terminal(
        self,
        cancel: &CancellationToken,
    ) -> std::result::Result<CommandCellTerminalObservation, CommandCellError> {
        Self::drain(self.registry.as_ref(), &self.cell_id, self.config, cancel).await
    }

    /// 使用宿主在打开执行闸门前取得的观察租约。排空后，原租约仍由宿主保有，
    /// 直到投影成功或交给明确的失败处理路径。
    pub async fn drain_retained(
        registry: &dyn CommandCellRegistry,
        observation: &mut CommandCellObservationLease,
        config: CommandCellWatchConfig,
    ) -> Result<CommandCellTerminalObservation, CommandCellError> {
        Self::validate_config(config)?;
        Self::drain(
            registry,
            observation.cell_id(),
            config,
            &CancellationToken::new(),
        )
        .await
    }

    async fn drain(
        registry: &dyn CommandCellRegistry,
        cell_id: &str,
        config: CommandCellWatchConfig,
        cancel: &CancellationToken,
    ) -> Result<CommandCellTerminalObservation, CommandCellError> {
        let mut cursor = 0_u64;
        let mut excerpt = String::new();
        let mut output_elided = false;
        let mut cancellation_observed = false;
        loop {
            let yield_ms = match (cancellation_observed, config.cancellation) {
                (true, CommandCellWatchCancellation::DrainToTerminal { yield_ms }) => yield_ms,
                _ => config.yield_ms,
            };
            let delta = if cancellation_observed {
                registry.wait(cell_id, cursor, yield_ms).await?
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        match config.cancellation {
                            CommandCellWatchCancellation::Return => {
                                return Err(CommandCellError::Cancelled);
                            }
                            CommandCellWatchCancellation::DrainToTerminal { .. } => {
                                cancellation_observed = true;
                                continue;
                            }
                        }
                    }
                    delta = registry.wait(cell_id, cursor, yield_ms) => delta?,
                }
            };
            if delta.snapshot.cell_id != cell_id
                || delta.next_cursor < cursor
                || delta.next_cursor > delta.snapshot.total_output_bytes
                || (delta.next_cursor == cursor && cursor < delta.snapshot.total_output_bytes)
            {
                return Err(CommandCellError::Runtime {
                    message: "invalid command-cell stream identity or output cursor".into(),
                });
            }
            append_excerpt_tail(&mut excerpt, &delta.new_output, config.excerpt_chars);
            output_elided |= delta.output_elided;
            cursor = delta.next_cursor;
            if !delta.is_drained() {
                continue;
            }
            return Ok(CommandCellTerminalObservation {
                snapshot: delta.snapshot,
                output_excerpt: excerpt,
                next_cursor: cursor,
                output_elided,
                cancellation_observed,
            });
        }
    }
}

fn append_excerpt_tail(target: &mut String, chunk: &str, max_chars: usize) {
    if max_chars == 0 {
        target.clear();
        return;
    }
    target.push_str(chunk);
    let count = target.chars().count();
    if count <= max_chars {
        return;
    }
    *target = target
        .chars()
        .skip(count.saturating_sub(max_chars))
        .collect();
}

// ── Config ──────────────────────────────────────────────────────────

/// Configuration for [`BackgroundCommandManager`].
#[derive(Debug, Clone)]
pub struct BackgroundCommandManagerConfig {
    /// Maximum number of concurrently running cells.
    pub max_concurrent: usize,
    /// Default cell lifetime in seconds (`timeout_secs: None`).
    pub default_timeout_secs: u64,
    /// Upper bound for any cell lifetime.
    pub max_timeout_secs: u64,
    /// In-memory output retention per cell (tail bytes kept).
    pub max_retained_output_bytes: usize,
    /// Maximum number of terminal cells retained for `list`/`wait`.
    /// Running cells are never removed by retention.
    pub max_terminal_history: usize,
}

impl Default for BackgroundCommandManagerConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 4,
            default_timeout_secs: 3600,
            max_timeout_secs: 86400,
            max_retained_output_bytes: 1024 * 1024,
            max_terminal_history: 256,
        }
    }
}

impl BackgroundCommandManagerConfig {
    /// Reject configurations that cannot ever admit a command cell.
    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.max_concurrent == 0 {
            return Err("background command max_concurrent must be greater than zero".to_string());
        }
        if self.default_timeout_secs == 0 || self.max_timeout_secs == 0 {
            return Err("background command timeouts must be greater than zero".to_string());
        }
        self.max_concurrent
            .checked_add(self.max_terminal_history)
            .ok_or_else(|| "background command tracked capacity overflow".to_string())?;
        Ok(())
    }

    fn tracked_capacity(&self) -> usize {
        self.max_concurrent
            .saturating_add(self.max_terminal_history)
    }
}

// ── Output buffer ───────────────────────────────────────────────────

/// Tail-retained output buffer.
///
/// `total_bytes` counts every byte ever written (monotonic cursor space);
/// `retained` keeps at most `max_retained_output_bytes` tail bytes — bytes
/// dropped from the head are still reflected in `total_bytes` and flagged
/// via `truncated`.
#[derive(Default)]
struct OutputBuffer {
    retained: Vec<u8>,
    total_bytes: u64,
    truncated: bool,
}

impl OutputBuffer {
    /// Append bytes, keeping only the tail within `max_retained`.
    fn push(&mut self, bytes: &[u8], max_retained: usize) {
        self.total_bytes = self
            .total_bytes
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        self.retained.extend_from_slice(bytes);
        let overflow = self.retained.len().saturating_sub(max_retained);
        if overflow > 0 {
            // 只保留尾部: 丢弃头部 overflow 字节(字节级运算, &mut Vec 不会 panic)
            self.retained.drain(..overflow);
            self.truncated = true;
        }
    }
}

// ── Cell handle ─────────────────────────────────────────────────────

/// Terminal process state, atomically updated together.
#[derive(Debug, Clone)]
struct CellState {
    phase: CommandCellPhase,
    exit_code: Option<i32>,
    terminal_cause: Option<CommandCellTerminalCause>,
    terminal_message: Option<String>,
}

struct CellArtifactState {
    writer: Option<ToolOutputArtifactWriter>,
    stdout_decoder: IncrementalUtf8Decoder,
    stderr_decoder: IncrementalUtf8Decoder,
    reference: Option<ToolOutputArtifactRef>,
    status: CommandCellArtifactStatus,
    message: Option<String>,
}

/// Shared state of one command cell.
pub struct CommandCellHandle {
    cell_id: String,
    name: String,
    access_scope: Option<String>,
    owner: CommandCellOwner,
    /// 取消与进入最后一次持久化之间的线性化点。
    cancellation: Mutex<CancellationState>,
    /// Terminal-phase + exit code (write-once at completion).
    state: RwLock<CellState>,
    /// Tail-retained output; std Mutex (short critical sections, no await).
    output: Mutex<OutputBuffer>,
    /// Complete-output spill state. The lock is held only for one chunk or
    /// finalization and keeps status/reference changes atomic.
    artifact: Mutex<CellArtifactState>,
    /// Fan-out wakeup for waiters (output appended / phase finalized).
    notify: Notify,
    /// Kill switch for the child process.
    cancel: CancellationToken,
    /// Sync-readable terminal marker for history pruning.
    terminal_flag: AtomicBool,
    /// Active wait calls currently draining or snapshotting this cell.
    waiter_leases: AtomicU64,
    /// Active observers that retain the cell across multiple wait rounds.
    observation_leases: AtomicU64,
    /// Total tracked-capacity permit, held until final entry removal.
    _tracked_permit: Mutex<Option<OwnedSemaphorePermit>>,
    // 原观察 lease 对应持久化 owner；失败债务未结算时不能提前放行下一进程。
    product_lease: Mutex<Option<echo_core::tools::InvocationResourceGuard>>,
    /// Monotonic registration order for bounded terminal retention.
    sequence: u64,
    #[cfg(test)]
    artifact_finalize_hook: Mutex<Option<Arc<TestArtifactFinalizeHook>>>,
}

#[derive(Default)]
struct CancellationState {
    requested: bool,
    completing: bool,
}

#[cfg(test)]
struct TestArtifactFinalizeHook {
    entered: Notify,
    release: Notify,
}

impl CommandCellHandle {
    fn request_cancel(&self) -> CommandCellCancelReceipt {
        let mut state = self
            .cancellation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.completing || self.is_terminal() {
            return CommandCellCancelReceipt::AlreadyTerminal;
        }
        if state.requested {
            return CommandCellCancelReceipt::AlreadyRequested;
        }
        state.requested = true;
        drop(state);
        self.cancel.cancel();
        CommandCellCancelReceipt::Requested
    }

    fn close_cancellation(&self) -> bool {
        let mut state = self
            .cancellation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.completing = true;
        state.requested
    }
    fn cancel_requested(&self) -> bool {
        self.cancellation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .requested
    }
    /// Whether the cell has reached a terminal phase (sync, lock-free).
    fn is_terminal(&self) -> bool {
        self.terminal_flag.load(Ordering::Acquire)
    }

    fn release_product_resource_if_settled(&self) {
        if self.is_terminal() && self.observation_leases.load(Ordering::Acquire) == 0 {
            self.product_lease
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
        }
    }

    /// Current state (phase + terminal cause), cheap to clone.
    async fn current_state(&self) -> CellState {
        self.state.read().await.clone()
    }

    /// Non-blocking snapshot (state + output counters).
    async fn snapshot(&self) -> CommandCellSnapshot {
        self.snapshot_with_state(self.current_state().await)
    }

    fn snapshot_with_state(&self, state: CellState) -> CommandCellSnapshot {
        let output = self
            .output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let artifact = self
            .artifact
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        build_snapshot(&self.cell_id, &self.name, state, &output, &artifact)
    }
}

fn build_snapshot(
    cell_id: &str,
    name: &str,
    state: CellState,
    output: &OutputBuffer,
    artifact: &CellArtifactState,
) -> CommandCellSnapshot {
    CommandCellSnapshot {
        cell_id: cell_id.to_string(),
        name: name.to_string(),
        phase: state.phase,
        exit_code: state.exit_code,
        terminal_cause: state.terminal_cause,
        terminal_message: state.terminal_message,
        total_output_bytes: output.total_bytes,
        output_truncated: output.truncated,
        artifact_status: artifact.status.clone(),
        artifact_message: artifact.message.clone(),
        output_artifact: artifact.reference.clone(),
    }
}

/// Read the cell's output under lock and build the delta for `cursor`.
/// (Keeps the `MutexGuard` scope minimal so callers can stay in async code.)
async fn snapshot_delta(
    handle: &CommandCellHandle,
    cursor: u64,
    state: CellState,
    wait_reason: CommandCellWaitReason,
) -> CommandCellDelta {
    let output = handle
        .output
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let artifact = handle
        .artifact
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    build_delta(
        &handle.cell_id,
        &handle.name,
        cursor,
        state,
        wait_reason,
        &output,
        &artifact,
    )
}

/// Build one wait-round delta from a locked output view.
///
/// All slicing is byte-level on `&[u8]` (never panics via `get`). Valid UTF-8
/// output is capped only at a character boundary; arbitrary process bytes are
/// still supported through lossy conversion.
fn build_delta(
    cell_id: &str,
    name: &str,
    cursor: u64,
    state: CellState,
    wait_reason: CommandCellWaitReason,
    output: &OutputBuffer,
    artifact: &CellArtifactState,
) -> CommandCellDelta {
    let total = output.total_bytes;
    // 非法(超前)cursor 一律收敛为 total, 返回空增量而不是报错。
    let effective_cursor = cursor.min(total);
    let retained_len = u64::try_from(output.retained.len()).unwrap_or(u64::MAX);
    let retained_start = total.saturating_sub(retained_len);

    let mut output_elided = false;
    let mut prefix = String::new();
    let (bytes, output_start): (&[u8], u64) = if effective_cursor < retained_start {
        // cursor 早于保留窗口起点: 头部字节已被丢弃, 只能从 retained 开头取,
        // 并显式告知调用方该段增量之前有被丢弃的字节。
        output_elided = true;
        prefix = format!(
            "[... {} earlier output bytes were discarded (buffer retention cap) ...]\n",
            retained_start - effective_cursor
        );
        (output.retained.as_slice(), retained_start)
    } else {
        let offset =
            usize::try_from(effective_cursor - retained_start).unwrap_or(output.retained.len());
        (
            output.retained.get(offset..).unwrap_or(&[]),
            effective_cursor,
        )
    };

    let consumed = capped_delta_len(bytes);
    let returned = bytes.get(..consumed).unwrap_or_default();
    let text = String::from_utf8_lossy(returned).into_owned();
    if consumed < bytes.len() {
        output_elided = true;
    }
    let consumed_u64 = u64::try_from(consumed).unwrap_or(u64::MAX);
    let next_cursor = output_start.saturating_add(consumed_u64).min(total);

    CommandCellDelta {
        snapshot: build_snapshot(cell_id, name, state, output, artifact),
        wait_reason,
        new_output: format!("{prefix}{text}"),
        next_cursor,
        output_elided,
    }
}

fn capped_delta_len(bytes: &[u8]) -> usize {
    let candidate = bytes.len().min(MAX_DELTA_BYTES);
    let prefix = bytes.get(..candidate).unwrap_or_default();
    match std::str::from_utf8(prefix) {
        Ok(_) => candidate,
        Err(error) if error.error_len().is_none() && error.valid_up_to() > 0 => error.valid_up_to(),
        // Invalid process bytes, or a retained window beginning mid-character,
        // must still make byte-cursor progress.
        Err(_) => candidate,
    }
}

// ── Manager ─────────────────────────────────────────────────────────

/// Registry of background command cells (see module docs).
///
/// `launch` must be called from within a tokio runtime. It may await bounded
/// tracked capacity; `wait` returns within the caller's yield budget.
pub struct BackgroundCommandManager {
    manager_id: uuid::Uuid,
    cells: Arc<DashMap<String, Arc<CommandCellHandle>>>,
    execution: Arc<Semaphore>,
    tracked: Arc<Semaphore>,
    config: BackgroundCommandManagerConfig,
    /// Optional executor used for launches that must preserve foreground
    /// sandbox semantics.
    sandbox: Option<Arc<dyn SandboxExecutor>>,
    /// Monotonic registration sequence for deterministic terminal retention.
    next_sequence: AtomicU64,
    admission: AsyncMutex<()>,
    shutdown: CancellationToken,
    shutting_down: AtomicBool,
    tasks: TaskTracker,
    /// 只保留首个未能落盘的终态。命令不重跑，关停也不能报告成功。
    persistence_failure: Arc<std::sync::OnceLock<CommandCellError>>,
}

impl Default for BackgroundCommandManager {
    fn default() -> Self {
        Self::from_validated_config(BackgroundCommandManagerConfig::default(), None)
    }
}

impl BackgroundCommandManager {
    pub fn new(config: BackgroundCommandManagerConfig) -> std::result::Result<Self, String> {
        config.validate()?;
        Ok(Self::from_validated_config(config, None))
    }

    fn from_validated_config(
        config: BackgroundCommandManagerConfig,
        sandbox: Option<Arc<dyn SandboxExecutor>>,
    ) -> Self {
        let execution = Arc::new(Semaphore::new(config.max_concurrent));
        let tracked = Arc::new(Semaphore::new(config.tracked_capacity()));
        Self {
            manager_id: uuid::Uuid::new_v4(),
            cells: Arc::new(DashMap::new()),
            execution,
            tracked,
            config,
            sandbox,
            next_sequence: AtomicU64::new(0),
            admission: AsyncMutex::new(()),
            shutdown: CancellationToken::new(),
            shutting_down: AtomicBool::new(false),
            tasks: TaskTracker::new(),
            persistence_failure: Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// Create a manager whose cells execute through the supplied sandbox.
    pub fn new_with_sandbox(
        config: BackgroundCommandManagerConfig,
        sandbox: Arc<dyn SandboxExecutor>,
    ) -> std::result::Result<Self, String> {
        config.validate()?;
        Ok(Self::from_validated_config(config, Some(sandbox)))
    }

    /// Retain at most `max_terminal_history` terminal cells (oldest first).
    /// Running cells are never selected. Mirrors `TaskSpawner::prune_terminal_history`.
    fn prune_terminal_history(&self) {
        prune_terminal_history(&self.cells, self.config.max_terminal_history);
    }

    /// Compare the host's opaque identity without exposing it in snapshots.
    pub fn belongs_to_scope(&self, cell_id: &str, access_scope: &str) -> bool {
        self.cells
            .get(cell_id)
            .is_some_and(|entry| entry.access_scope.as_deref() == Some(access_scope))
    }

    fn acquire_waiter_lease(
        &self,
        cell_id: &str,
    ) -> std::result::Result<(Arc<CommandCellHandle>, CellWaiterLease), CommandCellError> {
        let entry = self
            .cells
            .get(cell_id)
            .ok_or_else(|| CommandCellError::NotFound {
                cell_id: cell_id.to_string(),
            })?;
        let handle = entry.value().clone();
        handle.waiter_leases.fetch_add(1, Ordering::AcqRel);
        drop(entry);
        let lease = CellWaiterLease {
            handle: handle.clone(),
            cells: self.cells.clone(),
            max_terminal_history: self.config.max_terminal_history,
        };
        Ok((handle, lease))
    }

    /// Validate and publish a cell without allowing its runner to start.
    pub async fn prepare_launch(
        &self,
        request: CommandCellRequest,
    ) -> std::result::Result<CommandCellReservation, CommandCellError> {
        self.prepare_launch_in_scope(request, None).await
    }

    /// Retain opaque host access identity for the lifetime of the cell entry.
    pub async fn prepare_launch_in_scope(
        &self,
        request: CommandCellRequest,
        access_scope: Option<String>,
    ) -> std::result::Result<CommandCellReservation, CommandCellError> {
        self.prepare(request, access_scope, None).await
    }

    /// 交给同一监督任务保存原始接纳和物理结算。产品投影在准备与启动之间提交。
    pub async fn prepare_persisted(
        &self,
        request: CommandCellRequest,
        access_scope: Option<String>,
        store: Arc<dyn CommandCellPersistence>,
    ) -> Result<CommandCellReservation, CommandCellError> {
        self.prepare(request, access_scope, Some(store)).await
    }

    async fn prepare(
        &self,
        request: CommandCellRequest,
        access_scope: Option<String>,
        store: Option<Arc<dyn CommandCellPersistence>>,
    ) -> Result<CommandCellReservation, CommandCellError> {
        self.validate_request(&request)?;
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|error| CommandCellError::Runtime {
                message: format!("Tokio runtime is unavailable: {error}"),
            })?;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(CommandCellError::Shutdown);
        }
        self.prune_terminal_history();

        let timeout_secs = request
            .timeout_secs
            .unwrap_or(self.config.default_timeout_secs)
            .min(self.config.max_timeout_secs);
        if timeout_secs == 0 {
            return Err(CommandCellError::Validation {
                message: "timeout must be greater than zero".to_string(),
            });
        }
        let timeout = Duration::from_secs(timeout_secs);
        let accepted_at = chrono::Utc::now();
        let deadline_at = accepted_at
            .checked_add_signed(chrono::Duration::seconds(
                i64::try_from(timeout_secs).map_err(|error| CommandCellError::Validation {
                    message: format!("timeout conversion failed: {error}"),
                })?,
            ))
            .ok_or_else(|| CommandCellError::Validation {
                message: "deadline overflow".to_string(),
            })?;
        let deadline =
            Instant::now()
                .checked_add(timeout)
                .ok_or_else(|| CommandCellError::Validation {
                    message: "deadline overflow".to_string(),
                })?;

        let acquire = self.tracked.clone().acquire_owned();
        tokio::pin!(acquire);
        let tracked_permit = tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return Err(CommandCellError::Shutdown),
            // Admission-only: withdrawing here leaves no cell and no process.
            _ = request_cancelled(request.admission.cancel.as_ref()) => {
                return Err(CommandCellError::Cancelled);
            }
            _ = admission_deadline_elapsed(request.admission.deadline) => {
                return Err(CommandCellError::CapacityDeadline);
            }
            _ = request_cancelled(request.cancel.as_ref()) => return Err(CommandCellError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(CommandCellError::CapacityDeadline),
            result = &mut acquire => result.map_err(|_| CommandCellError::Shutdown)?,
        };

        // The admission lock is part of admission, so a caller that has already
        // given up must not wait for it and then publish a cell nobody observes.
        let _admission = tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return Err(CommandCellError::Shutdown),
            _ = request_cancelled(request.admission.cancel.as_ref()) => {
                return Err(CommandCellError::Cancelled);
            }
            _ = admission_deadline_elapsed(request.admission.deadline) => {
                return Err(CommandCellError::CapacityDeadline);
            }
            _ = request_cancelled(request.cancel.as_ref()) => return Err(CommandCellError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(CommandCellError::CapacityDeadline),
            guard = self.admission.lock() => guard,
        };
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(CommandCellError::Shutdown);
        }

        let cell_id = uuid::Uuid::new_v4().to_string();
        if self.cells.contains_key(&cell_id) {
            return Err(CommandCellError::DuplicateIdentity { cell_id });
        }
        let name = request
            .command
            .chars()
            .take(NAME_PREVIEW_CHARS)
            .collect::<String>();
        let handle = Arc::new(CommandCellHandle {
            cell_id: cell_id.clone(),
            name,
            access_scope,
            owner: request.owner,
            cancellation: Mutex::default(),
            state: RwLock::new(CellState {
                phase: CommandCellPhase::Prepared,
                exit_code: None,
                terminal_cause: None,
                terminal_message: None,
            }),
            output: Mutex::new(OutputBuffer::default()),
            artifact: Mutex::new(
                match (
                    request.output_artifacts.clone(),
                    request.artifact_identity.clone(),
                ) {
                    (Some(config), Some(identity)) => CellArtifactState {
                        writer: Some(ToolOutputArtifactWriter::new(config, identity)),
                        stdout_decoder: IncrementalUtf8Decoder::default(),
                        stderr_decoder: IncrementalUtf8Decoder::default(),
                        reference: None,
                        status: CommandCellArtifactStatus::Writing,
                        message: None,
                    },
                    _ => CellArtifactState {
                        writer: None,
                        stdout_decoder: IncrementalUtf8Decoder::default(),
                        stderr_decoder: IncrementalUtf8Decoder::default(),
                        reference: None,
                        status: CommandCellArtifactStatus::NotRequested,
                        message: None,
                    },
                },
            ),
            notify: Notify::new(),
            cancel: CancellationToken::new(),
            terminal_flag: AtomicBool::new(false),
            waiter_leases: AtomicU64::new(0),
            observation_leases: AtomicU64::new(0),
            _tracked_permit: Mutex::new(Some(tracked_permit)),
            product_lease: Mutex::new(None),
            sequence: self.next_sequence.fetch_add(1, Ordering::Relaxed),
            #[cfg(test)]
            artifact_finalize_hook: Mutex::new(None),
        });
        let receipt = CommandCellLaunchReceipt {
            cell_id: cell_id.clone(),
            accepted_at,
            deadline: deadline_at,
        };
        let run_spec = CellRunSpec {
            command: request.command,
            working_dir: request.working_dir.map(PathBuf::from),
            deadline,
            sandbox: request.executor.or_else(|| self.sandbox.clone()),
            resource_guards: request.resource_guards,
            owner_cancel: request.cancel,
            resource_admission: request.resource_admission,
            max_retained: self.config.max_retained_output_bytes,
        };
        let (action_tx, action_rx) = oneshot::channel();
        let (prepared_tx, prepared_rx) = oneshot::channel();
        let persistence_failure = self.persistence_failure.clone();
        let execution = self.execution.clone();
        let cells = self.cells.clone();
        let terminal_history = self.config.max_terminal_history;
        let shutdown = self.shutdown.clone();
        drop(self.tasks.spawn_on(
            async move {
                // 接纳写入归监督任务持有。调用方在 SQLite 提交期间退出时，
                // 闸门自动关闭，仍由原任务结算，绝不启动一个失去接收者的进程。
                let persistence = match store {
                    Some(store) => match PersistentCell::prepare(store, &handle).await {
                        Ok(record) => Some(record),
                        Err(error) => {
                            let _ = prepared_tx.send(Err(error));
                            return;
                        }
                    },
                    None => None,
                };
                cells.insert(handle.cell_id.clone(), handle.clone());
                let _ = prepared_tx.send(Ok(()));
                supervise_prepared_cell(
                    handle,
                    execution,
                    run_spec,
                    action_rx,
                    shutdown,
                    cells,
                    terminal_history,
                    persistence,
                    persistence_failure,
                )
                .await;
            },
            &runtime,
        ));
        drop(_admission);
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return Err(CommandCellError::Shutdown),
            _ = request_cancelled(request.admission.cancel.as_ref()) => return Err(CommandCellError::Cancelled),
            _ = admission_deadline_elapsed(request.admission.deadline) => return Err(CommandCellError::CapacityDeadline),
            _ = tokio::time::sleep_until(deadline) => return Err(CommandCellError::CapacityDeadline),
            response = prepared_rx => response.map_err(|_| CommandCellError::Runtime {
                message: "command-cell admission owner lost before its receipt".into(),
            })??,
        }

        Ok(CommandCellReservation {
            manager_id: self.manager_id,
            receipt,
            admission: request.admission,
            deadline,
            action: Some(action_tx),
        })
    }

    /// Open a prepared cell's execution gate.
    pub async fn start_prepared(
        &self,
        mut reservation: CommandCellReservation,
    ) -> std::result::Result<CommandCellLaunchReceipt, CommandCellError> {
        if reservation.manager_id != self.manager_id {
            return Err(CommandCellError::Runtime {
                message: "prepared reservation belongs to another manager".to_string(),
            });
        }
        // Prepared 的持久化可能已耗尽调用预算；发出 Start 前仍可撤回。
        let _admission = tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return Err(CommandCellError::Shutdown),
            _ = request_cancelled(reservation.admission.cancel.as_ref()) => return Err(CommandCellError::Cancelled),
            _ = admission_deadline_elapsed(reservation.admission.deadline) => return Err(CommandCellError::CapacityDeadline),
            _ = tokio::time::sleep_until(reservation.deadline) => return Err(CommandCellError::CapacityDeadline),
            guard = self.admission.lock() => guard,
        };
        if reservation
            .admission
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
        {
            return Err(CommandCellError::Cancelled);
        }
        if reservation.deadline <= Instant::now()
            || reservation
                .admission
                .deadline
                .is_some_and(|deadline| deadline <= std::time::Instant::now())
        {
            return Err(CommandCellError::CapacityDeadline);
        }
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(CommandCellError::Shutdown);
        }
        let action = reservation
            .action
            .take()
            .ok_or_else(|| CommandCellError::Runtime {
                message: "prepared reservation was already consumed".to_string(),
            })?;
        let (started_tx, started_rx) = oneshot::channel();
        action
            .send(PreparedCellAction::Start(started_tx))
            .map_err(|_| CommandCellError::Runtime {
                message: "prepared cell settled before start".to_string(),
            })?;
        started_rx.await.map_err(|_| {
            if self.shutting_down.load(Ordering::Acquire) {
                CommandCellError::Shutdown
            } else {
                CommandCellError::Runtime {
                    message: "prepared cell settled before start acknowledgement".to_string(),
                }
            }
        })?;
        Ok(reservation.receipt.clone())
    }

    /// Abort a prepared cell without starting a process.
    pub fn abort_prepared(
        &self,
        mut reservation: CommandCellReservation,
        message: impl Into<String>,
    ) -> std::result::Result<CommandCellLaunchReceipt, CommandCellError> {
        if reservation.manager_id != self.manager_id {
            return Err(CommandCellError::Runtime {
                message: "prepared reservation belongs to another manager".to_string(),
            });
        }
        let action = reservation
            .action
            .take()
            .ok_or_else(|| CommandCellError::Runtime {
                message: "prepared reservation was already consumed".to_string(),
            })?;
        action
            .send(PreparedCellAction::Abort(message.into()))
            .map_err(|_| CommandCellError::Runtime {
                message: "prepared cell settled before abort".to_string(),
            })?;
        Ok(reservation.receipt.clone())
    }

    fn validate_request(
        &self,
        request: &CommandCellRequest,
    ) -> std::result::Result<(), CommandCellError> {
        if request.command.trim().is_empty() {
            return Err(CommandCellError::Validation {
                message: "command must not be empty".to_string(),
            });
        }
        if request.timeout_secs == Some(0) {
            return Err(CommandCellError::Validation {
                message: "timeout must be greater than zero".to_string(),
            });
        }
        if request.require_sandbox && request.executor.is_none() && self.sandbox.is_none() {
            return Err(CommandCellError::Validation {
                message: "background command requires a sandbox executor".to_string(),
            });
        }
        if request.output_artifacts.is_some() != request.artifact_identity.is_some() {
            return Err(CommandCellError::Validation {
                message: "artifact config and identity must be supplied together".to_string(),
            });
        }
        Ok(())
    }

    /// 停止接纳并广播取消。异步 shutdown 会在登记闸门关闭后等待原监督者。
    pub fn begin_shutdown(&self) {
        if self.shutting_down.swap(true, Ordering::AcqRel) {
            return;
        }
        self.shutdown.cancel();
        self.execution.close();
        self.tracked.close();
        for entry in self.cells.iter() {
            entry.request_cancel();
            entry.notify.notify_waiters();
        }
    }

    /// 与启动时的不透明访问作用域同时核对。调用方无需先查询再按裸 ID 停止。
    pub fn cancel_in_scope(
        &self,
        cell_id: &str,
        scope: &str,
    ) -> Result<CommandCellCancelReceipt, CommandCellError> {
        self.cancel_matching(cell_id, |handle| {
            handle.access_scope.as_deref() == Some(scope)
        })
    }

    fn cancel_matching(
        &self,
        cell_id: &str,
        matches: impl FnOnce(&CommandCellHandle) -> bool,
    ) -> Result<CommandCellCancelReceipt, CommandCellError> {
        self.cells
            .get(cell_id)
            .filter(|entry| matches(entry))
            .map(|entry| entry.request_cancel())
            .ok_or_else(|| CommandCellError::NotFound {
                cell_id: cell_id.to_owned(),
            })
    }
}

impl CommandCellRuntime for BackgroundCommandManager {
    fn cancel(
        &self,
        cell_id: &str,
        expected_owner: &CommandCellOwner,
    ) -> BoxFuture<'_, Result<CommandCellCancelReceipt, CommandCellError>> {
        let expected_owner = expected_owner.clone();
        let cell_id = cell_id.to_owned();
        Box::pin(
            async move { self.cancel_matching(&cell_id, |handle| handle.owner == expected_owner) },
        )
    }
}

/// Single-use gate for one validated and published command cell.
#[must_use]
pub struct CommandCellReservation {
    manager_id: uuid::Uuid,
    receipt: CommandCellLaunchReceipt,
    admission: CommandCellAdmission,
    deadline: Instant,
    action: Option<oneshot::Sender<PreparedCellAction>>,
}

impl CommandCellReservation {
    pub fn receipt(&self) -> &CommandCellLaunchReceipt {
        &self.receipt
    }
}

impl std::fmt::Debug for CommandCellReservation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CommandCellReservation")
            .field("receipt", &self.receipt)
            .field("pending", &self.action.is_some())
            .finish()
    }
}

impl Drop for CommandCellReservation {
    fn drop(&mut self) {
        if let Some(action) = self.action.take() {
            let _ = action.send(PreparedCellAction::Abort(
                "prepared reservation dropped before start".to_string(),
            ));
        }
    }
}

enum PreparedCellAction {
    Start(oneshot::Sender<()>),
    Abort(String),
}

struct CellWaiterLease {
    handle: Arc<CommandCellHandle>,
    cells: Arc<DashMap<String, Arc<CommandCellHandle>>>,
    max_terminal_history: usize,
}

impl Drop for CellWaiterLease {
    fn drop(&mut self) {
        self.handle.waiter_leases.fetch_sub(1, Ordering::AcqRel);
        prune_terminal_history(&self.cells, self.max_terminal_history);
    }
}

fn prune_terminal_history(
    cells: &DashMap<String, Arc<CommandCellHandle>>,
    max_terminal_history: usize,
) {
    let mut terminal = terminal_retention_candidates(cells);
    let remove_count = terminal.len().saturating_sub(max_terminal_history);
    if remove_count == 0 {
        return;
    }
    terminal.sort_by_key(|(sequence, _)| *sequence);
    for (_, id) in terminal.into_iter().take(remove_count) {
        remove_terminal_candidate(cells, &id);
    }
}

fn terminal_retention_candidates(
    cells: &DashMap<String, Arc<CommandCellHandle>>,
) -> Vec<(u64, String)> {
    cells
        .iter()
        .filter(|entry| {
            entry.value().is_terminal()
                && entry.value().waiter_leases.load(Ordering::Acquire) == 0
                && entry.value().observation_leases.load(Ordering::Acquire) == 0
        })
        .map(|entry| (entry.value().sequence, entry.key().clone()))
        .collect()
}

fn remove_terminal_candidate(cells: &DashMap<String, Arc<CommandCellHandle>>, cell_id: &str) {
    // The candidate scan is only a retention snapshot. A waiter/observer can
    // acquire a lease after the scan, so removal must re-check the predicates
    // while DashMap holds the shard lock.
    let _ = cells.remove_if(cell_id, |_id, handle| {
        handle.is_terminal()
            && handle.waiter_leases.load(Ordering::Acquire) == 0
            && handle.observation_leases.load(Ordering::Acquire) == 0
    });
}

impl CommandCellRegistry for BackgroundCommandManager {
    fn launch(
        &self,
        request: CommandCellRequest,
    ) -> BoxFuture<'_, std::result::Result<CommandCellLaunchReceipt, CommandCellError>> {
        Box::pin(async move {
            let reservation = self.prepare_launch(request).await?;
            self.start_prepared(reservation).await
        })
    }

    fn wait(
        &self,
        cell_id: &str,
        cursor: u64,
        yield_ms: u64,
    ) -> BoxFuture<'_, std::result::Result<CommandCellDelta, CommandCellError>> {
        let cell_id = cell_id.to_string();
        Box::pin(async move {
            // Holding the DashMap entry while incrementing the lease closes
            // the lookup/prune race. Dropping `_lease` acknowledges this wait
            // round and immediately re-runs bounded terminal retention.
            let (handle, _lease) = self.acquire_waiter_lease(&cell_id)?;
            let deadline = Instant::now()
                .checked_add(Duration::from_millis(yield_ms))
                .ok_or_else(|| CommandCellError::Validation {
                    message: "command-cell wait budget overflow".into(),
                })?;

            loop {
                // 先注册 waiter 再快照: 否则 snapshot 与 await 之间的
                // notify_waiters() 会丢失唤醒。用 noop waker 强制完成一次
                // poll 以完成注册。
                let mut notified = std::pin::pin!(handle.notify.notified());
                let registered_pending = {
                    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                    notified.as_mut().poll(&mut cx).is_pending()
                };

                let state = handle.current_state().await;
                // 锁只在块内持有, 避免 MutexGuard 跨 await。
                let (terminal, has_output) = {
                    let output = handle
                        .output
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let bytes_since = output.total_bytes.saturating_sub(cursor);
                    (state.phase.is_terminal(), bytes_since > 0)
                };

                if terminal || has_output {
                    let reason = if terminal {
                        CommandCellWaitReason::Terminal
                    } else {
                        CommandCellWaitReason::Output
                    };
                    return Ok(snapshot_delta(&handle, cursor, state, reason).await);
                }
                if yield_ms == 0 || !registered_pending {
                    // 非阻塞 poll, 或 waiter 已带信号(罕见): 直接返回当前快照。
                    return Ok(snapshot_delta(
                        &handle,
                        cursor,
                        state,
                        CommandCellWaitReason::YieldElapsed,
                    )
                    .await);
                }

                match tokio::time::timeout_at(deadline, notified).await {
                    Ok(()) => continue,
                    Err(_) => {
                        // yield 超时: 重读一次快照(与唤醒可能竞争, 以最后读取为准)。
                        let state = handle.current_state().await;
                        return Ok(snapshot_delta(
                            &handle,
                            cursor,
                            state,
                            CommandCellWaitReason::YieldElapsed,
                        )
                        .await);
                    }
                }
            }
        })
    }

    fn observe(
        &self,
        cell_id: &str,
    ) -> std::result::Result<CommandCellObservationLease, CommandCellError> {
        let entry = self
            .cells
            .get(cell_id)
            .ok_or_else(|| CommandCellError::NotFound {
                cell_id: cell_id.to_string(),
            })?;
        let handle = entry.value().clone();
        handle.observation_leases.fetch_add(1, Ordering::AcqRel);
        drop(entry);
        let weak_handle = Arc::downgrade(&handle);
        let cells = self.cells.clone();
        let terminal_history = self.config.max_terminal_history;
        Ok(CommandCellObservationLease::new(cell_id, move || {
            if let Some(handle) = weak_handle.upgrade() {
                handle.observation_leases.fetch_sub(1, Ordering::AcqRel);
                handle.release_product_resource_if_settled();
            }
            prune_terminal_history(&cells, terminal_history);
        }))
    }

    fn stop(&self, cell_id: &str) -> bool {
        self.cancel_matching(cell_id, |_| true).is_ok()
    }

    fn list(&self) -> BoxFuture<'_, Vec<CommandCellSnapshot>> {
        Box::pin(async move {
            let handles: Vec<_> = self
                .cells
                .iter()
                .map(|entry| entry.value().clone())
                .collect();
            let mut snapshots = Vec::with_capacity(handles.len());
            for handle in handles {
                snapshots.push(handle.snapshot().await);
            }
            snapshots
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, std::result::Result<(), CommandCellError>> {
        Box::pin(async move {
            let _admission = self.admission.lock().await;
            self.begin_shutdown();
            self.tasks.close();
            drop(_admission);
            self.tasks.wait().await;
            self.persistence_failure.get().cloned().map_or(Ok(()), Err)
        })
    }
}

impl Drop for BackgroundCommandManager {
    fn drop(&mut self) {
        self.begin_shutdown();
        self.tasks.close();
    }
}

async fn request_cancelled(cancel: Option<&Arc<CancellationToken>>) {
    match cancel {
        Some(cancel) => cancel.cancelled().await,
        None => std::future::pending().await,
    }
}

fn request_is_cancelled(cancel: Option<&Arc<CancellationToken>>) -> bool {
    cancel.is_some_and(|token| token.is_cancelled())
}

/// Resolves when an admission-only budget elapses; never resolves without one.
async fn admission_deadline_elapsed(deadline: Option<std::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(Instant::from_std(deadline)).await,
        None => std::future::pending().await,
    }
}

/// 存储和原始租约只由监督任务持有。历史缓存不延长数据库句柄的生命周期。
#[derive(Clone)]
struct PersistentCell {
    store: Arc<dyn CommandCellPersistence>,
    lease: ExecutionLease,
}

fn persistence_error(error: impl std::fmt::Display) -> CommandCellError {
    CommandCellError::Runtime {
        message: format!("command-cell persistence: {error}"),
    }
}

impl PersistentCell {
    async fn prepare(
        store: Arc<dyn CommandCellPersistence>,
        handle: &CommandCellHandle,
    ) -> Result<Self, CommandCellError> {
        let id = handle.cell_id.clone();
        let parent = handle.owner.execution_id.clone();
        tokio::task::spawn_blocking(move || {
            let lease = store
                .prepare_cell(&id, parent.as_deref())
                .map_err(persistence_error)?;
            if lease.execution_id != id
                || lease.kind != echo_core::execution::ExecutionKind::CommandCell
            {
                return Err(persistence_error("wrong command-cell admission receipt"));
            }
            Ok(Self { store, lease })
        })
        .await
        .map_err(persistence_error)?
    }

    async fn write(
        &self,
        action: impl FnOnce(
            &dyn CommandCellPersistence,
            &ExecutionLease,
        ) -> echo_core::error::Result<()>
        + Send
        + 'static,
    ) -> Result<(), CommandCellError> {
        let record = self.clone();
        tokio::task::spawn_blocking(move || action(record.store.as_ref(), &record.lease))
            .await
            .map_err(persistence_error)?
            .map_err(persistence_error)
    }

    async fn cancel(&self) -> Result<(), CommandCellError> {
        self.write(|store, lease| store.cancel_cell(lease)).await
    }

    async fn finish(
        &self,
        snapshot: echo_core::execution::CommandCellCompletion,
        mut cancel_pending: bool,
    ) -> Result<(), CommandCellError> {
        // 仅重试原租约和相同的回执。绝不重新打开启动闸门。
        let mut delay = Duration::from_millis(10);
        let mut attempt = 1_u8;
        loop {
            let terminal = snapshot.clone();
            let result = async {
                if cancel_pending {
                    self.cancel().await?;
                    cancel_pending = false;
                }
                self.write(move |store, lease| store.finish_observed(lease, &terminal))
                    .await
            }
            .await;
            match result {
                Err(error) if attempt < 3 => {
                    tracing::warn!(%error, attempt, "retrying original cell receipt");
                    attempt = attempt.saturating_add(1);
                    tokio::time::sleep(delay).await;
                    delay = delay.saturating_mul(2);
                }
                result => return result,
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn supervise_prepared_cell(
    handle: Arc<CommandCellHandle>,
    execution: Arc<Semaphore>,
    run_spec: CellRunSpec,
    action: oneshot::Receiver<PreparedCellAction>,
    shutdown: CancellationToken,
    cells: Arc<DashMap<String, Arc<CommandCellHandle>>>,
    terminal_history: usize,
    persistence: Option<PersistentCell>,
    persistence_failure: Arc<std::sync::OnceLock<CommandCellError>>,
) {
    let _resource_guards = run_spec.resource_guards.clone();
    let deadline = run_spec.deadline;
    let owner_cancel = run_spec.owner_cancel.clone();
    let mut cancel_saved = false;
    let mut outcome = tokio::select! {
        biased;
        _ = shutdown.cancelled() => CellOutcome::cancelled(),
        _ = cancellation_requested(&handle.cancel, run_spec.owner_cancel.as_ref()) => {
            CellOutcome::cancelled()
        }
        _ = tokio::time::sleep_until(run_spec.deadline) => CellOutcome::timed_out(),
        action = action => match action {
            Ok(PreparedCellAction::Start(started)) => {
                *handle.state.write().await = CellState {
                    phase: CommandCellPhase::Queued,
                    exit_code: None,
                    terminal_cause: None,
                    terminal_message: None,
                };
                handle.notify.notify_waiters();
                let _ = started.send(());
                let runner = std::panic::AssertUnwindSafe(run_cell(
                    handle.clone(), execution, run_spec, persistence.as_ref(),
                )).catch_unwind();
                tokio::pin!(runner);
                let result = if let Some(record) = persistence.as_ref() {
                    tokio::select! {
                        outcome = &mut runner => outcome,
                        _ = cancellation_requested(&handle.cancel, owner_cancel.as_ref()) => {
                            // 外部取消与原生 timeout 使用同一 backend token。
                            // 仅前者写取消请求，原 runner 继续排空物理执行。
                            if handle.cancel_requested() || request_is_cancelled(owner_cancel.as_ref()) {
                                let (outcome, request) = tokio::join!(runner, record.cancel());
                                cancel_saved = request.is_ok();
                                outcome
                            } else {
                                runner.await
                            }
                        }
                    }
                } else {
                    runner.await
                };
                result.unwrap_or_else(|_| CellOutcome::runtime_failure(
                    CommandCellTerminalCause::WaitFailed, "command-cell execution owner lost".into()
                ))
            }
            Ok(PreparedCellAction::Abort(message)) => CellOutcome::runtime_failure(
                CommandCellTerminalCause::LaunchFailed,
                message,
            ),
            Err(_) => CellOutcome::runtime_failure(
                CommandCellTerminalCause::LaunchFailed,
                "prepared cell start gate closed".to_string(),
            ),
        },
    };

    let finalization = if deadline <= Instant::now() {
        mark_artifact_finalize_interrupted(&handle, ArtifactFinalizeOutcome::DeadlineElapsed);
        ArtifactFinalizeOutcome::DeadlineElapsed
    } else {
        finish_output_artifact(&handle, deadline, &shutdown, owner_cancel.as_ref()).await
    };
    match finalization {
        ArtifactFinalizeOutcome::DeadlineElapsed
            if outcome.cause == CommandCellTerminalCause::Exited =>
        {
            outcome = CellOutcome::timed_out();
        }
        ArtifactFinalizeOutcome::Shutdown if outcome.cause == CommandCellTerminalCause::Exited => {
            outcome = CellOutcome::cancelled();
        }
        ArtifactFinalizeOutcome::Cancelled if outcome.cause == CommandCellTerminalCause::Exited => {
            outcome = CellOutcome::cancelled();
        }
        ArtifactFinalizeOutcome::Finished
        | ArtifactFinalizeOutcome::DeadlineElapsed
        | ArtifactFinalizeOutcome::Shutdown
        | ArtifactFinalizeOutcome::Cancelled => {}
    }
    let cancellation = handle.close_cancellation()
        || request_is_cancelled(owner_cancel.as_ref())
        || outcome.cause == CommandCellTerminalCause::Cancelled;
    let mut terminal = CellState {
        phase: outcome.phase,
        exit_code: outcome.exit_code,
        terminal_cause: Some(outcome.cause),
        terminal_message: outcome.message,
    };
    if let Some(record) = persistence {
        let snapshot = handle.snapshot_with_state(terminal.clone());
        let output_excerpt = {
            let mut excerpt = String::new();
            let output = handle
                .output
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let limit = CommandCellWatchConfig::default().excerpt_chars;
            let start = output
                .retained
                .len()
                .saturating_sub(limit.saturating_mul(4));
            let tail = output.retained.get(start..).unwrap_or_default();
            append_excerpt_tail(&mut excerpt, &String::from_utf8_lossy(tail), limit);
            excerpt
        };
        let policy = echo_core::utils::retention::ContentRetentionPolicy {
            max_string_chars: 1_200,
            ..Default::default()
        };
        let mut snapshot = snapshot;
        snapshot.name = policy.sanitize_text(&snapshot.name);
        snapshot.terminal_message = snapshot
            .terminal_message
            .as_deref()
            .map(|v| policy.sanitize_text(v));
        snapshot.artifact_message = snapshot
            .artifact_message
            .as_deref()
            .map(|v| policy.sanitize_text(v));
        let receipt = echo_core::execution::CommandCellCompletion {
            snapshot,
            output_excerpt: policy.sanitize_text(&output_excerpt),
            signal: outcome.signal,
        };
        if let Err(error) = record.finish(receipt, cancellation && !cancel_saved).await {
            tracing::error!(cell_id=%handle.cell_id, %error, "command-cell receipt remains unconfirmed");
            terminal.phase = CommandCellPhase::Failed;
            terminal.terminal_cause = Some(CommandCellTerminalCause::WaitFailed);
            terminal.terminal_message = Some(format!(
                "{} receipt unconfirmed: {error}",
                outcome.cause.as_str()
            ));
            let _ = persistence_failure.set(error);
        }
    }
    *handle.state.write().await = terminal;
    handle.terminal_flag.store(true, Ordering::Release);
    handle.release_product_resource_if_settled();
    handle.notify.notify_waiters();
    prune_terminal_history(&cells, terminal_history);
    tracing::info!(
        cell_id = %handle.cell_id,
        phase = outcome.phase.as_str(),
        cause = outcome.cause.as_str(),
        "command cell finished"
    );
}

// ── Runner ──────────────────────────────────────────────────────────

/// Run one cell to completion and return its final phase + exit code.
///
/// Every path (normal exit / timeout / cancel / launch failure / semaphore
/// closed) funnels into a single return so the caller can write the terminal
/// state exactly once.
struct CellRunSpec {
    command: String,
    working_dir: Option<PathBuf>,
    /// Absolute wall-clock deadline computed when `launch` accepts the cell.
    /// Semaphore admission and execution consume the same budget.
    deadline: Instant,
    sandbox: Option<Arc<dyn SandboxExecutor>>,
    resource_guards: Vec<echo_core::tools::InvocationResourceGuard>,
    owner_cancel: Option<Arc<CancellationToken>>,
    /// Product resource policy awaited in the Queued phase, before any process.
    resource_admission: Option<Arc<dyn CommandCellResourceAdmission>>,
    max_retained: usize,
}

#[derive(Debug)]
struct CellOutcome {
    signal: Option<i32>,
    phase: CommandCellPhase,
    exit_code: Option<i32>,
    cause: CommandCellTerminalCause,
    message: Option<String>,
}

impl CellOutcome {
    fn exited(exit_code: Option<i32>, success: bool) -> Self {
        Self {
            signal: None,
            phase: if success {
                CommandCellPhase::Succeeded
            } else {
                CommandCellPhase::Failed
            },
            exit_code,
            cause: CommandCellTerminalCause::Exited,
            message: None,
        }
    }

    fn timed_out() -> Self {
        Self {
            signal: None,
            phase: CommandCellPhase::Failed,
            exit_code: None,
            cause: CommandCellTerminalCause::TimedOut,
            message: None,
        }
    }

    fn cancelled() -> Self {
        Self {
            signal: None,
            phase: CommandCellPhase::Cancelled,
            exit_code: None,
            cause: CommandCellTerminalCause::Cancelled,
            message: None,
        }
    }

    /// 沙箱在物理清理后返回的取消原因属于终态诊断，不占 stdout 或 stderr 游标。
    fn stopped(cause: Option<CommandCellTerminalCause>, message: String) -> Self {
        let mut outcome = if cause == Some(CommandCellTerminalCause::TimedOut) {
            Self::timed_out()
        } else {
            Self::cancelled()
        };
        outcome.message = Some(message);
        outcome
    }

    fn runtime_failure(cause: CommandCellTerminalCause, message: String) -> Self {
        let phase = if cause == CommandCellTerminalCause::LaunchFailed {
            CommandCellPhase::LaunchFailed
        } else {
            CommandCellPhase::Failed
        };
        Self {
            signal: None,
            phase,
            exit_code: None,
            cause,
            message: Some(message),
        }
    }
}

async fn run_cell(
    handle: Arc<CommandCellHandle>,
    semaphore: Arc<Semaphore>,
    spec: CellRunSpec,
    persistence: Option<&PersistentCell>,
) -> CellOutcome {
    let CellRunSpec {
        mut resource_guards,
        command,
        working_dir,
        deadline,
        sandbox,
        owner_cancel,
        resource_admission,
        max_retained,
    } = spec;
    // Product resource policy (e.g. a process-wide shell ceiling) is awaited
    // here, in the Queued phase, so `launch` can hand back the receipt without
    // waiting for it. Cancellation and the cell deadline both interrupt this
    // wait before any process exists.
    let product_lease = match resource_admission {
        Some(admission) => {
            let admitted = admission.admit(&handle.cell_id, &handle.cancel, deadline.into());
            tokio::pin!(admitted);
            match tokio::select! {
                biased;
                _ = cancellation_requested(&handle.cancel, owner_cancel.as_ref()) => {
                    return CellOutcome::cancelled();
                }
                _ = wait_for_deadline(deadline) => {
                    return CellOutcome::timed_out();
                }
                result = &mut admitted => result,
            } {
                Ok(lease) => Some(lease),
                Err(CommandCellError::Cancelled) => return CellOutcome::cancelled(),
                Err(CommandCellError::CapacityDeadline) => return CellOutcome::timed_out(),
                Err(error) => {
                    return CellOutcome::runtime_failure(
                        CommandCellTerminalCause::LaunchFailed,
                        format!("product resource admission failed: {error}"),
                    );
                }
            }
        }
        None => None,
    };
    // 同一个已取得的许可同时进入原 backend 的资源链。远端返回有界 Unknown
    // 时，manager/观察结束不代表原物理操作结束；原 backend 保有的 guard
    // 继续阻止配额提前释放。Mutex 只把 Send 的释放动作包装为现有 guard 所需的 Sync。
    let require_physical_resource_ownership = product_lease
        .as_ref()
        .is_some_and(|lease| lease.requires_physical_resource_ownership());
    let product_guard = product_lease
        .map(|lease| echo_core::tools::InvocationResourceGuard::new(Mutex::new(lease)));
    if let Some(guard) = product_guard.as_ref() {
        resource_guards.push(guard.clone());
    }
    *handle
        .product_lease
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = product_guard;
    // 并发许可: 满则排队等待(不阻塞 launch 调用方)。取消必须能打断
    // 排队本身,不能等前一个小时级命令释放许可后才进入终态。
    let acquire = semaphore.acquire_owned();
    tokio::pin!(acquire);
    let _permit = match tokio::select! {
        biased;
        _ = cancellation_requested(&handle.cancel, owner_cancel.as_ref()) => {
            return CellOutcome::cancelled();
        }
        _ = wait_for_deadline(deadline) => {
            return CellOutcome::timed_out();
        }
        result = &mut acquire => result,
    } {
        Ok(permit) => permit,
        Err(_) => {
            tracing::warn!(cell_id = %handle.cell_id, "cell semaphore closed");
            return CellOutcome::runtime_failure(
                CommandCellTerminalCause::LaunchFailed,
                "background command semaphore closed".to_string(),
            );
        }
    };

    if let Some(record) = persistence
        && let Err(error) = record.write(|store, lease| store.start_cell(lease)).await
    {
        if handle.cancel_requested() || request_is_cancelled(owner_cancel.as_ref()) {
            return CellOutcome::cancelled();
        }
        return CellOutcome::runtime_failure(
            CommandCellTerminalCause::LaunchFailed,
            error.to_string(),
        );
    }
    *handle.state.write().await = CellState {
        phase: CommandCellPhase::Running,
        exit_code: None,
        terminal_cause: None,
        terminal_message: None,
    };
    handle.notify.notify_waiters();

    if handle.cancel.is_cancelled()
        || owner_cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
    {
        return CellOutcome::cancelled();
    }
    if deadline <= Instant::now() {
        return CellOutcome::timed_out();
    }

    if let Some(sandbox) = sandbox {
        let mut sandbox_command = SandboxCommand::shell(command)
            .with_resource_guards(resource_guards)
            .with_cancel(Some(Arc::new(handle.cancel.clone())));
        sandbox_command.require_physical_resource_ownership = require_physical_resource_ownership;
        if let Some(dir) = &working_dir {
            sandbox_command = sandbox_command.with_working_dir(dir);
        }
        return run_sandbox_cell(
            handle,
            sandbox_command,
            deadline,
            sandbox,
            owner_cancel,
            max_retained,
        )
        .await;
    }

    if require_physical_resource_ownership {
        return CellOutcome::runtime_failure(CommandCellTerminalCause::LaunchFailed,
            "Background direct execution does not support the configured physical resource ownership requirement; configure a supported SandboxExecutor".to_string());
    }

    // env_clear + allowlist: 防止把密钥泄漏给后台进程; PATH/HOME 必需,
    // LANG/LC_ALL 保证 UTF-8 输出不被 C locale 破坏, TMPDIR/TZ 是安全的
    // 功能性变量。(与旧 spawn_task 的策略一致。)
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(&command).env_clear();
    for var in ["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "TZ"] {
        if let Ok(val) = std::env::var(var) {
            cmd.env(var, val);
        }
    }
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    if let Some(dir) = &working_dir {
        cmd.current_dir(dir);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(cell_id = %handle.cell_id, error = %error, "cell spawn failed");
            return CellOutcome::runtime_failure(
                CommandCellTerminalCause::LaunchFailed,
                format!("cell spawn failed: {error}"),
            );
        }
    };
    let process_group_id = child.id();

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_join = stdout.map(|pipe| {
        let handle = handle.clone();
        tokio::spawn(async move {
            read_pipe(pipe, handle, max_retained, ToolOutputChannel::Stdout).await
        })
    });
    let stderr_join = stderr.map(|pipe| {
        let handle = handle.clone();
        tokio::spawn(async move {
            read_pipe(pipe, handle, max_retained, ToolOutputChannel::Stderr).await
        })
    });

    let mut outcome = tokio::select! {
        biased;
        _ = cancellation_requested(&handle.cancel, owner_cancel.as_ref()) => {
            kill_process_group(&mut child).await;
            CellOutcome::cancelled()
        }
        _ = wait_for_deadline(deadline) => {
            kill_process_group(&mut child).await;
            CellOutcome::timed_out()
        }
        status = child.wait() => match status {
            Ok(status) => {
                let outcome=CellOutcome::exited(status.code(),status.success());
                #[cfg(unix)]
                let outcome=CellOutcome {signal:std::os::unix::process::ExitStatusExt::signal(&status),..outcome};
                outcome
            },
            Err(error) => CellOutcome::runtime_failure(
                CommandCellTerminalCause::WaitFailed,
                format!("waiting for command process failed: {error}"),
            ),
        },
    };

    // Drain reader tasks under the same absolute deadline. A descendant can
    // keep inherited pipes open after the shell exits, so process status alone
    // is not a safe completion boundary.
    let drain_deadline = if outcome.cause == CommandCellTerminalCause::Cancelled {
        Instant::now()
            .checked_add(CANCEL_DRAIN_GRACE)
            .unwrap_or(deadline)
            .min(deadline)
    } else {
        deadline
    };
    // 父进程退出后，仍可能有子进程持有管道。排空期间也必须响应取消，
    // 保留两个 reader 的原 JoinHandle 直到 EOF 或同一清理预算耗尽。
    let stop_readers = CancellationToken::new();
    let drain = async {
        tokio::join!(
            finish_pipe_reader("stdout", stdout_join, drain_deadline, &stop_readers),
            finish_pipe_reader("stderr", stderr_join, drain_deadline, &stop_readers)
        )
    };
    tokio::pin!(drain);
    let (stdout_finish, stderr_finish) = tokio::select! {
        biased;
        result = &mut drain => result,
        _ = cancellation_requested(&handle.cancel, owner_cancel.as_ref()),
            if outcome.cause == CommandCellTerminalCause::Exited => {
            outcome = CellOutcome::cancelled();
            kill_process_group_id(process_group_id);
            match tokio::time::timeout(CANCEL_DRAIN_GRACE, &mut drain).await {
                Ok(result) => result,
                Err(_) => {
                    stop_readers.cancel();
                    drain.await
                }
            }
        }
    };
    if matches!(stdout_finish, PipeFinish::TimedOut)
        || matches!(stderr_finish, PipeFinish::TimedOut)
    {
        kill_process_group_id(process_group_id);
        if outcome.cause == CommandCellTerminalCause::Cancelled {
            outcome.message = Some("output drain deadline elapsed after cancellation".to_string());
        } else {
            outcome = CellOutcome::timed_out();
        }
    } else if outcome.cause == CommandCellTerminalCause::Exited {
        let failure = stdout_finish.failure().or_else(|| stderr_finish.failure());
        if let Some(message) = failure {
            outcome =
                CellOutcome::runtime_failure(CommandCellTerminalCause::OutputDrainFailed, message);
        }
    }

    outcome
}

async fn run_sandbox_cell(
    handle: Arc<CommandCellHandle>,
    mut sandbox_command: SandboxCommand,
    deadline: Instant,
    sandbox: Arc<dyn SandboxExecutor>,
    owner_cancel: Option<Arc<CancellationToken>>,
    max_retained: usize,
) -> CellOutcome {
    // SandboxCommand has a concrete timeout; the outer absolute deadline is
    // authoritative for queueing, execution, and stream drain.
    let backend_timeout = deadline.saturating_duration_since(Instant::now());
    if backend_timeout.is_zero() {
        return CellOutcome::timed_out();
    }
    sandbox_command.timeout = backend_timeout;

    let mut stop_cause = None;
    let mut cleanup_warning_at = None;
    if let Err(error) = sandbox_command
        .ensure_physical_resource_ownership(sandbox.supports_physical_resource_ownership())
    {
        return CellOutcome::runtime_failure(
            CommandCellTerminalCause::LaunchFailed,
            error.to_string(),
        );
    }
    let mut startup = sandbox.execute_stream(sandbox_command);
    let stream = loop {
        tokio::select! {
            biased;
            _ = cancellation_requested(&handle.cancel, owner_cancel.as_ref()), if stop_cause.is_none() => {
                handle.cancel.cancel();
                stop_cause = Some(CommandCellTerminalCause::Cancelled);
                cleanup_warning_at = Some(Instant::now() + CANCEL_DRAIN_GRACE);
            }
            _ = wait_for_deadline(deadline), if stop_cause.is_none() => {
                handle.cancel.cancel();
                stop_cause = Some(CommandCellTerminalCause::TimedOut);
                cleanup_warning_at = Some(Instant::now() + CANCEL_DRAIN_GRACE);
            }
            result = &mut startup => break result,
            _ = wait_for_cleanup_warning(cleanup_warning_at), if cleanup_warning_at.is_some() => {
                append_unsettled_cleanup(&handle, max_retained);
                cleanup_warning_at = None;
            }
        }
    };
    let mut stream = match stream {
        Ok(stream) => stream,
        Err(error) => {
            let failure = echo_core::tools::ToolFailure::from_error(&error, false);
            if failure.side_effect == echo_core::tools::ToolSideEffect::None {
                if failure.category == echo_core::tools::ToolFailureCategory::Cancelled {
                    return CellOutcome::stopped(stop_cause, error.to_string());
                }
                if failure.category == echo_core::tools::ToolFailureCategory::Timeout {
                    return CellOutcome::stopped(
                        Some(CommandCellTerminalCause::TimedOut),
                        error.to_string(),
                    );
                }
            }
            return CellOutcome::runtime_failure(
                if failure.side_effect == echo_core::tools::ToolSideEffect::None {
                    CommandCellTerminalCause::LaunchFailed
                } else {
                    CommandCellTerminalCause::WaitFailed
                },
                format!("sandbox execution failed: {error}"),
            );
        }
    };
    let mut saw_stream_output = false;
    let mut terminal: Option<CellOutcome> = None;

    loop {
        let event = tokio::select! {
            biased;
            _ = cancellation_requested(&handle.cancel, owner_cancel.as_ref()), if stop_cause.is_none() => {
                handle.cancel.cancel();
                stop_cause = Some(CommandCellTerminalCause::Cancelled);
                cleanup_warning_at = Some(Instant::now() + CANCEL_DRAIN_GRACE);
                continue;
            }
            _ = wait_for_deadline(deadline), if stop_cause.is_none() => {
                handle.cancel.cancel();
                stop_cause = Some(CommandCellTerminalCause::TimedOut);
                cleanup_warning_at = Some(Instant::now() + CANCEL_DRAIN_GRACE);
                continue;
            }
            event = stream.next() => event,
            _ = wait_for_cleanup_warning(cleanup_warning_at), if cleanup_warning_at.is_some() => {
                append_unsettled_cleanup(&handle, max_retained);
                cleanup_warning_at = None;
                continue;
            }
        };
        let Some(event) = event else {
            let Some(outcome) = terminal else {
                return CellOutcome::runtime_failure(
                    CommandCellTerminalCause::OutputDrainFailed,
                    "sandbox output stream ended without a completion event".to_string(),
                );
            };
            return match (outcome.cause, stop_cause) {
                (CommandCellTerminalCause::Exited, Some(CommandCellTerminalCause::TimedOut)) => {
                    CellOutcome::timed_out()
                }
                (CommandCellTerminalCause::Exited, Some(CommandCellTerminalCause::Cancelled)) => {
                    CellOutcome::cancelled()
                }
                _ => outcome,
            };
        };
        // 完成事件与物理 EOF 分离。若同一执行又发来数据，继续排空并保留协议失败。
        if terminal.is_some() {
            terminal = Some(CellOutcome::runtime_failure(
                CommandCellTerminalCause::OutputDrainFailed,
                "sandbox output stream emitted data after its completion event".into(),
            ));
            continue;
        }
        match event {
            SandboxStreamEvent::Output { channel, chunk } => {
                saw_stream_output = true;
                let channel = match channel {
                    SandboxOutputChannel::Stdout => ToolOutputChannel::Stdout,
                    SandboxOutputChannel::Stderr => ToolOutputChannel::Stderr,
                };
                append_output(&handle, chunk.as_bytes(), max_retained, channel);
            }
            SandboxStreamEvent::Complete(result) => {
                if !saw_stream_output {
                    if !result.stdout.is_empty() {
                        append_output(
                            &handle,
                            result.stdout.as_bytes(),
                            max_retained,
                            ToolOutputChannel::Stdout,
                        );
                    }
                    if !result.stderr.is_empty() {
                        append_output(
                            &handle,
                            result.stderr.as_bytes(),
                            max_retained,
                            ToolOutputChannel::Stderr,
                        );
                    }
                }
                if result.output_truncated {
                    let logical_bytes = result.stdout_bytes.saturating_add(result.stderr_bytes);
                    let mut output = handle
                        .output
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    output.total_bytes = output.total_bytes.max(logical_bytes);
                    output.truncated = true;
                }
                // Only the original completed backend/drain permits a terminal
                // cancellation/timeout receipt; dropping its future does not.
                terminal = Some(if stop_cause == Some(CommandCellTerminalCause::TimedOut) {
                    CellOutcome::timed_out()
                } else if result.cancelled
                    || stop_cause == Some(CommandCellTerminalCause::Cancelled)
                {
                    CellOutcome::cancelled()
                } else if result.timed_out {
                    CellOutcome::timed_out()
                } else {
                    CellOutcome::exited(Some(result.exit_code), result.success())
                });
            }
            SandboxStreamEvent::Failed { failure } => {
                let message = failure.message().to_string();
                terminal = Some(if failure.is_cancelled() {
                    CellOutcome::stopped(stop_cause, message)
                } else {
                    CellOutcome::runtime_failure(
                        CommandCellTerminalCause::OutputDrainFailed,
                        message,
                    )
                });
            }
        }
    }
}

/// The original supervisor remains the physical owner after its bounded stop
/// grace. Registry wait calls retain their finite yield budget, so callers can
/// observe an unsettled running cell without releasing its invocation resources.
fn append_unsettled_cleanup(handle: &CommandCellHandle, max_retained: usize) {
    append_output(
        handle,
        b"[stop requested; backend cleanup is not confirmed; cell remains active]\n",
        max_retained,
        ToolOutputChannel::Stderr,
    );
}

async fn wait_for_cleanup_warning(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

async fn wait_for_deadline(deadline: Instant) {
    tokio::time::sleep_until(deadline).await;
}

/// Read a pipe to EOF, appending chunks into the cell's output buffer and
/// waking all waiters after each append.
async fn read_pipe<R: tokio::io::AsyncRead + Unpin>(
    mut pipe: R,
    handle: Arc<CommandCellHandle>,
    max_retained: usize,
    channel: ToolOutputChannel,
) -> std::result::Result<(), String> {
    let mut buffer = vec![0_u8; READ_CHUNK_BYTES];
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) => return Ok(()),
            Err(error) => return Err(error.to_string()),
            Ok(count) => {
                let bytes = buffer.get(..count).unwrap_or_default();
                append_output(&handle, bytes, max_retained, channel);
            }
        }
    }
}

enum PipeFinish {
    Finished(Option<String>),
    TimedOut,
}

impl PipeFinish {
    fn failure(&self) -> Option<String> {
        match self {
            Self::Finished(failure) => failure.clone(),
            Self::TimedOut => None,
        }
    }
}

async fn finish_pipe_reader(
    channel: &str,
    join: Option<tokio::task::JoinHandle<std::result::Result<(), String>>>,
    deadline: Instant,
    stop: &CancellationToken,
) -> PipeFinish {
    let Some(mut join) = join else {
        return PipeFinish::Finished(None);
    };
    let result = tokio::select! {
        biased;
        _ = async {
            tokio::select! {
                _ = stop.cancelled() => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        } => {
            join.abort();
            let _ = join.await;
            return PipeFinish::TimedOut;
        }
        result = &mut join => result,
    };
    match result {
        Ok(Ok(())) => PipeFinish::Finished(None),
        Ok(Err(error)) => PipeFinish::Finished(Some(format!("{channel} drain failed: {error}"))),
        Err(error) => PipeFinish::Finished(Some(format!("{channel} reader task failed: {error}"))),
    }
}

async fn cancellation_requested(
    cell_cancel: &CancellationToken,
    owner_cancel: Option<&Arc<CancellationToken>>,
) {
    tokio::select! {
        _ = cell_cancel.cancelled() => {}
        _ = async {
            match owner_cancel {
                Some(cancel) => cancel.cancelled().await,
                None => std::future::pending().await,
            }
        } => {}
    }
}

fn append_output(
    handle: &CommandCellHandle,
    bytes: &[u8],
    max_retained: usize,
    channel: ToolOutputChannel,
) {
    {
        let mut output = handle
            .output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        output.push(bytes, max_retained);
    }
    let mut artifact = handle
        .artifact
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if artifact.writer.is_some() {
        let chunks = match channel {
            ToolOutputChannel::Stdout => artifact.stdout_decoder.push(bytes),
            ToolOutputChannel::Stderr | ToolOutputChannel::Log => {
                artifact.stderr_decoder.push(bytes)
            }
        };
        for text in chunks {
            if !push_artifact_text(&mut artifact, channel, &text, &handle.cell_id) {
                break;
            }
        }
    }
    drop(artifact);
    handle.notify.notify_waiters();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactFinalizeOutcome {
    Finished,
    DeadlineElapsed,
    Shutdown,
    Cancelled,
}

async fn finish_output_artifact(
    handle: &CommandCellHandle,
    deadline: Instant,
    shutdown: &CancellationToken,
    owner_cancel: Option<&Arc<CancellationToken>>,
) -> ArtifactFinalizeOutcome {
    let writer = {
        let mut artifact = handle
            .artifact
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(text) = artifact.stdout_decoder.finish() {
            push_artifact_text(
                &mut artifact,
                ToolOutputChannel::Stdout,
                &text,
                &handle.cell_id,
            );
        }
        if let Some(text) = artifact.stderr_decoder.finish() {
            push_artifact_text(
                &mut artifact,
                ToolOutputChannel::Stderr,
                &text,
                &handle.cell_id,
            );
        }
        artifact.writer.take()
    };
    let Some(writer) = writer else {
        return ArtifactFinalizeOutcome::Finished;
    };

    #[cfg(test)]
    let finalize_hook = handle
        .artifact_finalize_hook
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    #[cfg(test)]
    if let Some(hook) = finalize_hook {
        hook.entered.notify_one();
        let interrupted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => Some(ArtifactFinalizeOutcome::Shutdown),
            _ = cancellation_requested(&handle.cancel, owner_cancel) => {
                Some(ArtifactFinalizeOutcome::Cancelled)
            }
            _ = tokio::time::sleep_until(deadline) => Some(ArtifactFinalizeOutcome::DeadlineElapsed),
            _ = hook.release.notified() => None,
        };
        if let Some(outcome) = interrupted {
            mark_artifact_finalize_interrupted(handle, outcome);
            return outcome;
        }
    }

    let result = tokio::select! {
        biased;
        _ = shutdown.cancelled() => {
            mark_artifact_finalize_interrupted(handle, ArtifactFinalizeOutcome::Shutdown);
            return ArtifactFinalizeOutcome::Shutdown;
        }
        _ = cancellation_requested(&handle.cancel, owner_cancel) => {
            mark_artifact_finalize_interrupted(handle, ArtifactFinalizeOutcome::Cancelled);
            return ArtifactFinalizeOutcome::Cancelled;
        }
        _ = tokio::time::sleep_until(deadline) => {
            mark_artifact_finalize_interrupted(handle, ArtifactFinalizeOutcome::DeadlineElapsed);
            return ArtifactFinalizeOutcome::DeadlineElapsed;
        }
        result = writer.finish_async() => result,
    };
    let mut artifact = handle
        .artifact
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match result {
        Ok(Some(reference)) => {
            artifact.reference = Some(reference);
            artifact.status = CommandCellArtifactStatus::Available;
            artifact.message = None;
        }
        Ok(None) => {
            artifact.status = CommandCellArtifactStatus::BelowThreshold;
            artifact.message = None;
        }
        Err(error) => {
            tracing::warn!(cell_id = %handle.cell_id, %error, "cell output artifact finalize failed");
            artifact.status = CommandCellArtifactStatus::Failed;
            artifact.message = Some(error.to_string());
        }
    }
    ArtifactFinalizeOutcome::Finished
}

fn mark_artifact_finalize_interrupted(
    handle: &CommandCellHandle,
    outcome: ArtifactFinalizeOutcome,
) {
    let mut artifact = handle
        .artifact
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if artifact.status != CommandCellArtifactStatus::Writing {
        return;
    }
    artifact.status = CommandCellArtifactStatus::Failed;
    artifact.message = Some(match outcome {
        ArtifactFinalizeOutcome::DeadlineElapsed => {
            "artifact finalization exceeded the command-cell deadline".to_string()
        }
        ArtifactFinalizeOutcome::Shutdown => {
            "artifact finalization cancelled during command-cell shutdown".to_string()
        }
        ArtifactFinalizeOutcome::Cancelled => {
            "artifact finalization cancelled with the command cell".to_string()
        }
        ArtifactFinalizeOutcome::Finished => "artifact finalization failed".to_string(),
    });
}

fn push_artifact_text(
    artifact: &mut CellArtifactState,
    channel: ToolOutputChannel,
    text: &str,
    cell_id: &str,
) -> bool {
    let Some(writer) = artifact.writer.as_mut() else {
        return false;
    };
    if let Err(error) = writer.push_channel(channel, text) {
        tracing::warn!(cell_id, %error, "cell output artifact write failed");
        artifact.writer = None;
        artifact.status = CommandCellArtifactStatus::Failed;
        artifact.message = Some(error.to_string());
        return false;
    }
    true
}

/// Kill the child's whole process group, then reap the child. Best-effort:
/// errors are ignored (the cell still converges to a terminal phase).
async fn kill_process_group(child: &mut tokio::process::Child) {
    kill_process_group_id(child.id());
    let _ = tokio::time::timeout(CANCEL_DRAIN_GRACE, async {
        let _ = child.kill().await;
        let _ = child.wait().await;
    })
    .await;
}

fn kill_process_group_id(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        let _ = process_group_kill_command(pid).status();
    }
    #[cfg(not(unix))]
    let _ = pid;
}

#[cfg(unix)]
fn process_group_kill_command(pid: u32) -> std::process::Command {
    let mut command = std::process::Command::new("kill");
    command
        // The negative PGID is a target, not an option. procps kill can
        // otherwise parse it as a signal and target an unrelated process group.
        .args(["-KILL", "--", &format!("-{pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use echo_core::sandbox::{ExecutionResult, IsolationLevel};
    use echo_core::tools::cell::{
        CommandCellAdmission, CommandCellRegistry, CommandCellResourceLease,
    };

    #[cfg(unix)]
    #[test]
    fn cleanup_delimits_negative_process_group_target() {
        let command = process_group_kill_command(2443);
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, ["-KILL", "--", "-2443"]);
    }

    struct StopAwareSandbox {
        entered: Notify,
        release: Notify,
        received_guard_count: AtomicU64,
    }

    impl SandboxExecutor for StopAwareSandbox {
        fn name(&self) -> &str {
            "actual-request-target"
        }
        fn isolation_level(&self) -> IsolationLevel {
            IsolationLevel::None
        }
        fn is_available(&self) -> BoxFuture<'_, bool> {
            Box::pin(async { true })
        }
        fn execute(
            &self,
            command: SandboxCommand,
        ) -> BoxFuture<'_, echo_core::error::Result<ExecutionResult>> {
            Box::pin(async move {
                let _guards = command.resource_guards;
                self.received_guard_count.store(
                    u64::try_from(_guards.len()).unwrap_or(u64::MAX),
                    Ordering::SeqCst,
                );
                let cancel = command.cancel;
                self.entered.notify_one();
                self.release.notified().await;
                Ok(ExecutionResult {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    duration: Duration::ZERO,
                    sandbox_type: self.name().into(),
                    timed_out: false,
                    cancelled: cancel.as_ref().is_some_and(|cancel| cancel.is_cancelled()),
                    output_truncated: false,
                    stdout_bytes: 0,
                    stderr_bytes: 0,
                })
            })
        }
    }

    struct GuardDropSignal {
        dropped: Arc<AtomicU64>,
        settled: Arc<Notify>,
    }
    impl Drop for GuardDropSignal {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
            self.settled.notify_one();
        }
    }

    #[tokio::test]
    async fn request_executor_and_guards_survive_stop_until_original_backend_settles()
    -> std::result::Result<(), String> {
        let manager = BackgroundCommandManager::new(BackgroundCommandManagerConfig::default())?;
        let executor = Arc::new(StopAwareSandbox {
            entered: Notify::new(),
            release: Notify::new(),
            received_guard_count: AtomicU64::new(0),
        });
        let dropped = Arc::new(AtomicU64::new(0));
        let settled = Arc::new(Notify::new());
        let launch = manager
            .launch(CommandCellRequest {
                command: "target-owned command".into(),
                require_sandbox: true,
                executor: Some(executor.clone()),
                resource_guards: vec![echo_core::tools::InvocationResourceGuard::new(
                    GuardDropSignal {
                        dropped: dropped.clone(),
                        settled: settled.clone(),
                    },
                )],
                ..Default::default()
            })
            .await
            .map_err(|error| error.to_string())?;
        tokio::time::timeout(Duration::from_secs(1), executor.entered.notified())
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(executor.received_guard_count.load(Ordering::SeqCst), 1);
        assert!(manager.stop(&launch.cell_id));
        let pending = manager
            .wait(&launch.cell_id, 0, 5)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(pending.snapshot.phase, CommandCellPhase::Running);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        executor.release.notify_one();
        let terminal = manager
            .wait(&launch.cell_id, 0, 1_000)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(terminal.snapshot.phase, CommandCellPhase::Cancelled);
        tokio::time::timeout(Duration::from_secs(1), settled.notified())
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        manager
            .shutdown()
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    struct TestSandbox {
        executions: AtomicU64,
    }

    struct BlockingSandbox {
        executions: AtomicU64,
        started: Notify,
        release: Notify,
    }

    impl SandboxExecutor for TestSandbox {
        fn name(&self) -> &str {
            "cell-test-sandbox"
        }

        fn isolation_level(&self) -> IsolationLevel {
            IsolationLevel::Process
        }

        fn is_available(&self) -> BoxFuture<'_, bool> {
            Box::pin(async { true })
        }

        fn execute(
            &self,
            _command: SandboxCommand,
        ) -> BoxFuture<'_, echo_core::error::Result<ExecutionResult>> {
            self.executions.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {
                Ok(ExecutionResult {
                    exit_code: 0,
                    stdout: "sandbox-cell-ok\n".to_string(),
                    stderr: String::new(),
                    duration: Duration::from_millis(1),
                    sandbox_type: "cell-test-sandbox".to_string(),
                    timed_out: false,
                    cancelled: false,
                    output_truncated: false,
                    stdout_bytes: 16,
                    stderr_bytes: 0,
                })
            })
        }
    }

    impl SandboxExecutor for BlockingSandbox {
        fn name(&self) -> &str {
            "blocking-cell-test-sandbox"
        }

        fn isolation_level(&self) -> IsolationLevel {
            IsolationLevel::Process
        }

        fn is_available(&self) -> BoxFuture<'_, bool> {
            Box::pin(async { true })
        }

        fn execute(
            &self,
            _command: SandboxCommand,
        ) -> BoxFuture<'_, echo_core::error::Result<ExecutionResult>> {
            self.executions.fetch_add(1, Ordering::AcqRel);
            self.started.notify_one();
            Box::pin(async move {
                self.release.notified().await;
                Ok(ExecutionResult {
                    exit_code: 0,
                    stdout: "released\n".to_string(),
                    stderr: String::new(),
                    duration: Duration::from_millis(1),
                    sandbox_type: "blocking-cell-test-sandbox".to_string(),
                    timed_out: false,
                    cancelled: false,
                    output_truncated: false,
                    stdout_bytes: 9,
                    stderr_bytes: 0,
                })
            })
        }
    }

    fn manager() -> BackgroundCommandManager {
        BackgroundCommandManager::default()
    }

    fn test_handle(cell_id: &str) -> Arc<CommandCellHandle> {
        test_handle_with_sequence(cell_id, 0)
    }

    fn test_handle_with_sequence(cell_id: &str, sequence: u64) -> Arc<CommandCellHandle> {
        Arc::new(CommandCellHandle {
            cell_id: cell_id.to_string(),
            name: cell_id.to_string(),
            access_scope: None,
            owner: CommandCellOwner::default(),
            cancellation: Mutex::default(),
            state: RwLock::new(CellState {
                phase: CommandCellPhase::Running,
                exit_code: None,
                terminal_cause: None,
                terminal_message: None,
            }),
            output: Mutex::new(OutputBuffer::default()),
            artifact: Mutex::new(CellArtifactState {
                writer: None,
                stdout_decoder: IncrementalUtf8Decoder::default(),
                stderr_decoder: IncrementalUtf8Decoder::default(),
                reference: None,
                status: CommandCellArtifactStatus::NotRequested,
                message: None,
            }),
            notify: Notify::new(),
            cancel: CancellationToken::new(),
            terminal_flag: AtomicBool::new(false),
            waiter_leases: AtomicU64::new(0),
            observation_leases: AtomicU64::new(0),
            _tracked_permit: Mutex::new(None),
            product_lease: Mutex::new(None),
            sequence,
            artifact_finalize_hook: Mutex::new(None),
        })
    }

    /// Admission policy test double: records the admit call and holds the
    /// returned lease until `release` fires (or returns `cancelled`).
    struct GatedResourceAdmission {
        entered: Notify,
        release: Notify,
        cancelled: AtomicBool,
        held: AtomicBool,
    }

    impl GatedResourceAdmission {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entered: Notify::new(),
                release: Notify::new(),
                cancelled: AtomicBool::new(false),
                held: AtomicBool::new(false),
            })
        }
    }

    impl CommandCellResourceAdmission for GatedResourceAdmission {
        fn admit<'a>(
            &'a self,
            _cell_id: &'a str,
            cancel: &'a CancellationToken,
            _deadline: std::time::Instant,
        ) -> BoxFuture<'a, std::result::Result<CommandCellResourceLease, CommandCellError>>
        {
            Box::pin(async move {
                self.entered.notify_one();
                tokio::select! {
                    _ = cancel.cancelled() => {
                        self.cancelled.store(true, Ordering::SeqCst);
                        Err(CommandCellError::Cancelled)
                    }
                    _ = self.release.notified() => {
                        self.held.store(true, Ordering::SeqCst);
                        Ok(CommandCellResourceLease::new(|| {}))
                    }
                }
            })
        }
    }

    fn request(command: &str) -> CommandCellRequest {
        CommandCellRequest {
            command: command.to_string(),
            working_dir: None,
            timeout_secs: None,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn native_provider_keeps_accepted_receipt_but_rejects_unqualified_direct_workload()
    -> Result<(), String> {
        struct Admission(Arc<Semaphore>);
        impl echo_core::tools::NativeExecutionResourceAdmission for Admission {
            fn admit<'a>(
                &'a self,
                cancel: &'a CancellationToken,
                deadline: std::time::Instant,
            ) -> BoxFuture<
                'a,
                Result<
                    echo_core::tools::InvocationResourceGuard,
                    echo_core::tools::NativeExecutionAdmissionError,
                >,
            > {
                Box::pin(async move {
                    use echo_core::tools::NativeExecutionAdmissionError;
                    let permit = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(NativeExecutionAdmissionError::Cancelled),
                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => return Err(NativeExecutionAdmissionError::Deadline),
                        result = self.0.clone().acquire_owned() => result.map_err(|_| NativeExecutionAdmissionError::Closed)?,
                    };
                    Ok(echo_core::tools::InvocationResourceGuard::new(permit))
                })
            }
        }
        let root =
            std::env::temp_dir().join(format!("native-cell-capability-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let marker = root.join("must-not-exist");
        let capacity = Arc::new(Semaphore::new(1));
        let manager = BackgroundCommandManager::new(BackgroundCommandManagerConfig::default())?;
        let mut request = request("printf effect > must-not-exist");
        request.working_dir = Some(root.display().to_string());
        request.timeout_secs = Some(5);
        request.resource_admission = Some(
            echo_core::tools::native_execution::command_cell_resource_admission(Arc::new(
                Admission(capacity.clone()),
            )),
        );
        let receipt = manager
            .launch(request)
            .await
            .map_err(|error| error.to_string())?;
        let observed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let delta = manager.wait(&receipt.cell_id, 0, 100).await?;
                if delta.snapshot.phase.is_terminal() {
                    return Ok::<_, CommandCellError>(delta);
                }
            }
        })
        .await;
        let shutdown = manager.shutdown().await;
        let effect_exists = marker.exists();
        std::fs::remove_dir_all(root).map_err(|error| error.to_string())?;
        shutdown.map_err(|error| error.to_string())?;
        let delta = observed
            .map_err(|_| "capability rejection did not reach original terminal".to_string())?
            .map_err(|error| error.to_string())?;
        assert_eq!(delta.snapshot.cell_id, receipt.cell_id);
        assert_eq!(delta.snapshot.phase, CommandCellPhase::LaunchFailed);
        assert_eq!(delta.snapshot.exit_code, None);
        assert!(
            !effect_exists,
            "unsupported original direct runner created a workload effect"
        );
        assert_eq!(capacity.available_permits(), 1);
        Ok(())
    }

    async fn launch_cell(
        manager: &BackgroundCommandManager,
        request: CommandCellRequest,
    ) -> std::result::Result<String, String> {
        manager
            .launch(request)
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())
    }

    async fn launch_with_blocking_artifact_finalizer(
        manager: &BackgroundCommandManager,
        root: &std::path::Path,
        owner_cancel: Option<Arc<CancellationToken>>,
        call_id: &str,
    ) -> std::result::Result<(String, Arc<TestArtifactFinalizeHook>), String> {
        let mut launch = request("printf blocking-finalizer-output");
        launch.timeout_secs = Some(30);
        launch.cancel = owner_cancel;
        launch.output_artifacts = Some(
            echo_core::tools::artifact::ToolOutputArtifactConfig::new(root, "test")
                .threshold_bytes(1),
        );
        launch.artifact_identity = Some(echo_core::tools::artifact::ToolOutputArtifactIdentity {
            conversation_id: Some("conversation".to_string()),
            run_id: Some("run".to_string()),
            call_id: call_id.to_string(),
            tool_name: "shell".to_string(),
        });
        let reservation = manager
            .prepare_launch(launch)
            .await
            .map_err(|error| error.to_string())?;
        let cell_id = reservation.receipt().cell_id.clone();
        let hook = Arc::new(TestArtifactFinalizeHook {
            entered: Notify::new(),
            release: Notify::new(),
        });
        let entry = manager
            .cells
            .get(&cell_id)
            .ok_or_else(|| "prepared cell was not published".to_string())?;
        *entry
            .artifact_finalize_hook
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(hook.clone());
        drop(entry);
        let _receipt = manager
            .start_prepared(reservation)
            .await
            .map_err(|error| error.to_string())?;
        tokio::time::timeout(Duration::from_secs(2), hook.entered.notified())
            .await
            .map_err(|_| "artifact finalizer did not enter the injected wait".to_string())?;
        Ok((cell_id, hook))
    }

    /// 循环 wait 直到终态, 拼接全部增量输出。wait 会在"有新输出"时就返回
    /// (可能尚未终态), 因此测试里用它收集完整结果。
    async fn drain_to_terminal(
        manager: &BackgroundCommandManager,
        cell_id: &str,
    ) -> (String, CommandCellDelta) {
        let mut cursor = 0_u64;
        let mut combined = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let delta = manager.wait(cell_id, cursor, 10_000).await.unwrap();
            assert!(
                tokio::time::Instant::now() < deadline,
                "cell {cell_id} did not reach terminal phase in time"
            );
            combined.push_str(&delta.new_output);
            cursor = delta.next_cursor;
            if delta.snapshot.phase.is_terminal() && cursor >= delta.snapshot.total_output_bytes {
                return (combined, delta);
            }
        }
    }

    #[tokio::test]
    async fn echo_cell_completes_and_captures_output() {
        let manager = manager();
        let cell_id = launch_cell(&manager, request("echo hello-cell"))
            .await
            .unwrap();

        let (combined, delta) = drain_to_terminal(&manager, &cell_id).await;
        assert_eq!(delta.snapshot.phase, CommandCellPhase::Succeeded);
        assert_eq!(delta.snapshot.exit_code, Some(0));
        assert_eq!(
            delta.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::Exited)
        );
        assert_eq!(
            delta.snapshot.artifact_status,
            CommandCellArtifactStatus::NotRequested
        );
        assert!(combined.contains("hello-cell"), "got: {combined}");
        assert!(delta.next_cursor > 0);
    }

    #[tokio::test]
    async fn launch_publishes_handle_before_fast_terminal_settlement()
    -> std::result::Result<(), String> {
        let manager = manager();
        let reservation = manager
            .prepare_launch(request("printf fast-terminal"))
            .await
            .map_err(|error| error.to_string())?;
        let cell_id = reservation.receipt().cell_id.clone();
        assert!(manager.cells.contains_key(&cell_id));
        let _receipt = manager
            .start_prepared(reservation)
            .await
            .map_err(|error| error.to_string())?;
        let (output, terminal) = drain_to_terminal(&manager, &cell_id).await;
        assert_eq!(terminal.snapshot.phase, CommandCellPhase::Succeeded);
        assert!(output.contains("fast-terminal"));
        Ok(())
    }

    #[tokio::test]
    async fn wait_short_yield_then_retry_reaches_terminal() {
        let manager = manager();
        let cell_id = launch_cell(&manager, request("sleep 0.4; echo done-retry"))
            .await
            .unwrap();

        // 短 yield: cell 仍在运行, 返回空增量(retry-safe, 不消费任何状态)。
        let first = manager.wait(&cell_id, 0, 50).await.unwrap();
        if !first.snapshot.phase.is_terminal() {
            assert!(first.new_output.is_empty());
            assert_eq!(first.wait_reason, CommandCellWaitReason::YieldElapsed);
        }

        // 再次 wait(长 yield): 继续推进直到终态, 拿到完整输出。
        let (combined, last) = drain_to_terminal(&manager, &cell_id).await;
        assert!(combined.contains("done-retry"));

        // 终态可重复读取(多等待者语义)。
        let third = manager.wait(&cell_id, last.next_cursor, 0).await.unwrap();
        assert_eq!(third.snapshot.phase, CommandCellPhase::Succeeded);
        assert!(third.new_output.is_empty());
    }

    #[tokio::test]
    async fn incremental_output_spliced_across_waits() {
        let manager = manager();
        let cell_id = launch_cell(&manager, request("echo one; sleep 1; echo two"))
            .await
            .unwrap();

        let mut combined = String::new();
        let mut cursor = 0_u64;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let delta = manager.wait(&cell_id, cursor, 10_000).await.unwrap();
            combined.push_str(&delta.new_output);
            cursor = delta.next_cursor;
            if delta.snapshot.phase.is_terminal() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "cell did not finish in time"
            );
        }

        assert!(combined.contains("one"), "combined: {combined}");
        assert!(combined.contains("two"), "combined: {combined}");
    }

    #[tokio::test]
    async fn stop_cancels_long_running_cell() {
        let manager = manager();
        let cell_id = launch_cell(&manager, request("sleep 30")).await.unwrap();

        let running = manager.wait(&cell_id, 0, 200).await.unwrap();
        assert_eq!(running.snapshot.phase, CommandCellPhase::Running);

        assert!(manager.stop(&cell_id));
        let cancelled = manager
            .wait(&cell_id, running.next_cursor, 10_000)
            .await
            .unwrap();
        assert_eq!(cancelled.snapshot.phase, CommandCellPhase::Cancelled);
        assert_eq!(
            cancelled.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::Cancelled)
        );

        // 未知 cell → false。
        assert!(!manager.stop("no-such-cell"));
    }

    #[tokio::test]
    async fn unknown_cell_wait_returns_error() {
        let manager = manager();
        let result = manager.wait("does-not-exist", 0, 10).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn long_unicode_output_is_incrementally_drainable_without_panic() {
        let manager = manager();
        // 多字节输出超过单轮 16 KiB；每一轮都必须推进真实字节游标，不能
        // 因终态或字符截断直接跳到 total 而永久漏掉中间输出。
        let cell_id = launch_cell(
            &manager,
            request("for i in $(seq 1 3000); do echo \"中文输出🦀行$i\"; done"),
        )
        .await
        .unwrap();

        let (combined, last) = drain_to_terminal(&manager, &cell_id).await;
        assert_eq!(last.snapshot.phase, CommandCellPhase::Succeeded);
        assert!(combined.contains('🦀'));

        let first = manager.wait(&cell_id, 0, 0).await.unwrap();
        assert_eq!(first.snapshot.phase, CommandCellPhase::Succeeded);
        assert!(
            first.new_output.len() <= MAX_DELTA_BYTES.saturating_add(80),
            "byte cap exceeded: {}",
            first.new_output.len()
        );
        assert!(
            first.output_elided,
            "expected elided flag for capped output"
        );
        assert!(first.next_cursor < first.snapshot.total_output_bytes);
        assert!(!first.new_output.contains('\u{fffd}'));

        let mut cursor = first.next_cursor;
        let mut rounds = 1_u32;
        while cursor < first.snapshot.total_output_bytes {
            let delta = manager.wait(&cell_id, cursor, 0).await.unwrap();
            assert!(!delta.new_output.contains('\u{fffd}'));
            assert!(
                delta.next_cursor > cursor,
                "cursor must advance on every drain"
            );
            cursor = delta.next_cursor;
            rounds = rounds.saturating_add(1);
        }
        assert!(rounds > 1);
        assert_eq!(cursor, first.snapshot.total_output_bytes);
    }

    #[tokio::test]
    async fn queued_cell_cancellation_does_not_wait_for_a_permit() -> std::result::Result<(), String>
    {
        let manager = BackgroundCommandManager::new(BackgroundCommandManagerConfig {
            max_concurrent: 1,
            ..Default::default()
        })?;
        let occupying = launch_cell(&manager, request("sleep 30")).await.unwrap();
        let first = manager.wait(&occupying, 0, 200).await.unwrap();
        assert_eq!(first.snapshot.phase, CommandCellPhase::Running);

        let queued = launch_cell(&manager, request("echo should-not-run"))
            .await
            .unwrap();
        assert!(manager.stop(&queued));
        let cancelled = manager.wait(&queued, 0, 1_000).await.unwrap();
        assert_eq!(cancelled.snapshot.phase, CommandCellPhase::Cancelled);

        let occupying_state = manager.wait(&occupying, 0, 0).await.unwrap();
        assert_eq!(occupying_state.snapshot.phase, CommandCellPhase::Running);
        manager.stop(&occupying);
        let _ = manager.wait(&occupying, 0, 10_000).await;
        Ok(())
    }

    #[tokio::test]
    async fn owning_run_cancellation_propagates_to_the_cell() {
        let manager = manager();
        let cancel = Arc::new(CancellationToken::new());
        let mut launch = request("sleep 30");
        launch.cancel = Some(cancel.clone());
        let cell_id = launch_cell(&manager, launch).await.unwrap();
        let running = manager.wait(&cell_id, 0, 200).await.unwrap();
        assert_eq!(running.snapshot.phase, CommandCellPhase::Running);

        cancel.cancel();
        let terminal = manager.wait(&cell_id, 0, 10_000).await.unwrap();
        assert_eq!(terminal.snapshot.phase, CommandCellPhase::Cancelled);
        assert_eq!(
            terminal.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::Cancelled)
        );
    }

    #[tokio::test]
    async fn complete_output_spills_to_the_existing_artifact_writer() {
        let root = tempfile::tempdir().unwrap();
        let manager = manager();
        let mut launch = request("printf 'artifact-output-abcdefghijklmnopqrstuvwxyz'");
        launch.output_artifacts = Some(
            echo_core::tools::artifact::ToolOutputArtifactConfig::new(root.path(), "test")
                .threshold_bytes(8),
        );
        launch.artifact_identity = Some(echo_core::tools::artifact::ToolOutputArtifactIdentity {
            conversation_id: Some("conversation".to_string()),
            run_id: Some("run".to_string()),
            call_id: "call".to_string(),
            tool_name: "shell".to_string(),
        });
        let cell_id = launch_cell(&manager, launch).await.unwrap();
        let (_, terminal) = drain_to_terminal(&manager, &cell_id).await;
        let artifact = terminal
            .snapshot
            .output_artifact
            .as_ref()
            .expect("large cell output must spill");
        assert!(artifact.path.exists());
        let persisted = std::fs::read_to_string(&artifact.path).unwrap();
        assert!(persisted.contains("artifact-output-abcdefghijklmnopqrstuvwxyz"));
        assert_eq!(
            terminal.snapshot.artifact_status,
            CommandCellArtifactStatus::Available
        );
    }

    #[tokio::test]
    async fn sandbox_required_launch_uses_the_configured_executor()
    -> std::result::Result<(), String> {
        let sandbox = Arc::new(TestSandbox {
            executions: AtomicU64::new(0),
        });
        let manager = BackgroundCommandManager::new_with_sandbox(
            BackgroundCommandManagerConfig::default(),
            sandbox.clone(),
        )?;
        let mut launch = request("echo ignored-by-test-executor");
        launch.require_sandbox = true;
        let cell_id = launch_cell(&manager, launch).await.unwrap();
        let (output, terminal) = drain_to_terminal(&manager, &cell_id).await;
        assert_eq!(terminal.snapshot.phase, CommandCellPhase::Succeeded);
        assert!(output.contains("sandbox-cell-ok"));
        assert_eq!(sandbox.executions.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn sandbox_required_launch_never_silently_downgrades() {
        let manager = manager();
        let mut launch = request("echo must-not-run-directly");
        launch.require_sandbox = true;
        assert!(launch_cell(&manager, launch).await.is_err());
    }

    #[tokio::test]
    async fn retained_buffer_tail_only_marks_truncation() -> std::result::Result<(), String> {
        let manager = BackgroundCommandManager::new(BackgroundCommandManagerConfig {
            max_retained_output_bytes: 1024,
            ..Default::default()
        })?;
        // ~7 bytes × 400 行 ≈ 2.8 KB > 1 KB retention。
        let cell_id = launch_cell(&manager, request("seq 1 400")).await.unwrap();
        let delta = manager.wait(&cell_id, 0, 20_000).await.unwrap();

        assert!(delta.snapshot.output_truncated);
        assert!(delta.snapshot.total_output_bytes > 1024);
        // cursor=0 早于 retained 起点: 有被丢弃字节的提示。
        assert!(delta.new_output.contains("discarded"));
        assert!(delta.output_elided);

        let (_, last) = drain_to_terminal(&manager, &cell_id).await;
        assert_eq!(last.snapshot.phase, CommandCellPhase::Succeeded);
        Ok(())
    }

    #[tokio::test]
    async fn timeout_marks_cell_failed() -> std::result::Result<(), String> {
        let manager = BackgroundCommandManager::new(BackgroundCommandManagerConfig {
            default_timeout_secs: 1,
            ..Default::default()
        })?;
        let cell_id = launch_cell(&manager, request("sleep 30")).await.unwrap();
        let delta = manager.wait(&cell_id, 0, 10_000).await.unwrap();
        assert_eq!(delta.snapshot.phase, CommandCellPhase::Failed);
        assert_eq!(delta.snapshot.exit_code, None);
        assert_eq!(
            delta.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::TimedOut)
        );
        Ok(())
    }

    #[tokio::test]
    async fn bad_working_dir_marks_launch_failed() {
        let manager = manager();
        let cell_id = launch_cell(
            &manager,
            CommandCellRequest {
                command: "echo x".to_string(),
                working_dir: Some("/nonexistent-cell-dir-xyz".to_string()),
                timeout_secs: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let delta = manager.wait(&cell_id, 0, 10_000).await.unwrap();
        assert_eq!(delta.snapshot.phase, CommandCellPhase::LaunchFailed);
        assert_eq!(
            delta.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::LaunchFailed)
        );
        assert!(delta.snapshot.terminal_message.is_some());
    }

    #[test]
    fn zero_concurrency_configuration_is_rejected() {
        let result = BackgroundCommandManager::new(BackgroundCommandManagerConfig {
            max_concurrent: 0,
            ..Default::default()
        });
        assert!(result.is_err());
        let overflow = BackgroundCommandManager::new(BackgroundCommandManagerConfig {
            max_concurrent: 1,
            max_terminal_history: usize::MAX,
            ..Default::default()
        });
        assert!(overflow.is_err());
    }

    #[tokio::test]
    async fn queued_cell_timeout_uses_the_launch_time_deadline() -> std::result::Result<(), String>
    {
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| error.to_string())?;
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(25))
            .ok_or_else(|| "test deadline overflow".to_string())?;
        let outcome = run_cell(
            test_handle("queued-timeout"),
            semaphore,
            CellRunSpec {
                command: "echo must-not-run".to_string(),
                working_dir: None,
                deadline,
                sandbox: None,
                resource_guards: Vec::new(),
                owner_cancel: None,
                resource_admission: None,
                max_retained: 1024,
            },
            None,
        )
        .await;
        drop(permit);

        assert_eq!(outcome.phase, CommandCellPhase::Failed);
        assert_eq!(outcome.cause, CommandCellTerminalCause::TimedOut);
        assert_eq!(outcome.exit_code, None);
        Ok(())
    }

    #[tokio::test]
    async fn artifact_below_threshold_has_typed_status() -> std::result::Result<(), String> {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let manager = manager();
        let mut launch = request("printf tiny");
        launch.output_artifacts = Some(
            echo_core::tools::artifact::ToolOutputArtifactConfig::new(root.path(), "test")
                .threshold_bytes(1024),
        );
        launch.artifact_identity = Some(echo_core::tools::artifact::ToolOutputArtifactIdentity {
            conversation_id: Some("conversation".to_string()),
            run_id: Some("run".to_string()),
            call_id: "below-threshold".to_string(),
            tool_name: "shell".to_string(),
        });
        let cell_id = launch_cell(&manager, launch).await?;
        let (_, terminal) = drain_to_terminal(&manager, &cell_id).await;
        assert_eq!(
            terminal.snapshot.artifact_status,
            CommandCellArtifactStatus::BelowThreshold
        );
        assert!(terminal.snapshot.output_artifact.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn artifact_write_failure_has_typed_status() -> std::result::Result<(), String> {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let blocked_root = root.path().join("not-a-directory");
        std::fs::write(&blocked_root, b"file").map_err(|error| error.to_string())?;
        let manager = manager();
        let mut launch = request("printf artifact-write-failure");
        launch.output_artifacts = Some(
            echo_core::tools::artifact::ToolOutputArtifactConfig::new(&blocked_root, "test")
                .threshold_bytes(1),
        );
        launch.artifact_identity = Some(echo_core::tools::artifact::ToolOutputArtifactIdentity {
            conversation_id: Some("conversation".to_string()),
            run_id: Some("run".to_string()),
            call_id: "write-failure".to_string(),
            tool_name: "shell".to_string(),
        });
        let cell_id = launch_cell(&manager, launch).await?;
        let (_, terminal) = drain_to_terminal(&manager, &cell_id).await;
        assert_eq!(terminal.snapshot.phase, CommandCellPhase::Succeeded);
        assert_eq!(
            terminal.snapshot.artifact_status,
            CommandCellArtifactStatus::Failed
        );
        assert!(terminal.snapshot.artifact_message.is_some());
        assert!(terminal.snapshot.output_artifact.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn artifact_config_and_identity_must_be_paired() {
        let manager = manager();
        let mut launch = request("echo invalid-artifact-request");
        launch.output_artifacts =
            Some(echo_core::tools::artifact::ToolOutputArtifactConfig::default());
        assert!(launch_cell(&manager, launch).await.is_err());
    }

    #[tokio::test]
    async fn terminal_retention_converges_on_settlement_without_another_launch()
    -> std::result::Result<(), String> {
        let manager = BackgroundCommandManager::new(BackgroundCommandManagerConfig {
            max_terminal_history: 1,
            ..Default::default()
        })?;
        for sequence in 0_u64..3 {
            let cell_id = format!("terminal-{sequence}");
            let handle = test_handle_with_sequence(&cell_id, sequence);
            *handle.state.write().await = CellState {
                phase: CommandCellPhase::Succeeded,
                exit_code: Some(0),
                terminal_cause: Some(CommandCellTerminalCause::Exited),
                terminal_message: None,
            };
            handle.terminal_flag.store(true, Ordering::Release);
            manager.cells.insert(cell_id, handle);
            manager.prune_terminal_history();
        }

        let snapshots = manager.list().await;
        assert_eq!(snapshots.len(), 1);
        assert_eq!(
            snapshots.first().map(|snapshot| snapshot.cell_id.as_str()),
            Some("terminal-2")
        );
        Ok(())
    }

    #[tokio::test]
    async fn waiter_lease_protects_terminal_until_the_wait_round_is_acknowledged()
    -> std::result::Result<(), String> {
        let manager = BackgroundCommandManager::new(BackgroundCommandManagerConfig {
            max_terminal_history: 0,
            ..Default::default()
        })?;
        let handle = test_handle("leased-terminal");
        manager
            .cells
            .insert("leased-terminal".to_string(), handle.clone());
        let (_, lease) = manager
            .acquire_waiter_lease("leased-terminal")
            .map_err(|error| error.to_string())?;

        *handle.state.write().await = CellState {
            phase: CommandCellPhase::Succeeded,
            exit_code: Some(0),
            terminal_cause: Some(CommandCellTerminalCause::Exited),
            terminal_message: None,
        };
        handle.terminal_flag.store(true, Ordering::Release);
        manager.prune_terminal_history();
        assert!(manager.cells.contains_key("leased-terminal"));

        drop(lease);
        assert!(!manager.cells.contains_key("leased-terminal"));
        Ok(())
    }

    #[tokio::test]
    async fn artifact_decoder_preserves_utf8_split_across_pipe_reads()
    -> std::result::Result<(), String> {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let handle = test_handle("split-utf8-artifact");
        {
            let mut artifact = handle
                .artifact
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *artifact = CellArtifactState {
                writer: Some(ToolOutputArtifactWriter::new(
                    echo_core::tools::artifact::ToolOutputArtifactConfig::new(root.path(), "test")
                        .threshold_bytes(1),
                    echo_core::tools::artifact::ToolOutputArtifactIdentity {
                        conversation_id: Some("conversation".to_string()),
                        run_id: Some("run".to_string()),
                        call_id: "split-utf8".to_string(),
                        tool_name: "shell".to_string(),
                    },
                )),
                stdout_decoder: IncrementalUtf8Decoder::default(),
                stderr_decoder: IncrementalUtf8Decoder::default(),
                reference: None,
                status: CommandCellArtifactStatus::Writing,
                message: None,
            };
        }

        append_output(&handle, &[0xe4, 0xb8], 1024, ToolOutputChannel::Stdout);
        append_output(&handle, &[0xad], 1024, ToolOutputChannel::Stdout);
        assert_eq!(
            finish_output_artifact(
                &handle,
                Instant::now() + Duration::from_secs(5),
                &CancellationToken::new(),
                None,
            )
            .await,
            ArtifactFinalizeOutcome::Finished
        );
        let snapshot = handle.snapshot().await;
        let artifact = snapshot
            .output_artifact
            .ok_or_else(|| "split UTF-8 output did not create an artifact".to_string())?;
        let persisted =
            std::fs::read_to_string(&artifact.path).map_err(|error| error.to_string())?;
        assert!(persisted.contains('中'));
        assert!(!persisted.contains('\u{fffd}'));
        assert_eq!(snapshot.total_output_bytes, 3);
        Ok(())
    }

    #[tokio::test]
    async fn launch_rejects_empty_command() {
        let manager = manager();
        assert!(launch_cell(&manager, request("   ")).await.is_err());
        let mut zero_timeout = request("echo invalid-timeout");
        zero_timeout.timeout_secs = Some(0);
        assert!(matches!(
            manager.launch(zero_timeout).await,
            Err(CommandCellError::Validation { .. })
        ));
    }

    #[test]
    fn launch_without_tokio_runtime_returns_typed_error() {
        let manager = manager();
        let result =
            futures::executor::block_on(manager.prepare_launch(request("echo no-runtime")));
        assert!(matches!(result, Err(CommandCellError::Runtime { .. })));
    }

    #[tokio::test]
    async fn prepared_launch_cannot_execute_before_start_and_drop_auto_aborts()
    -> std::result::Result<(), String> {
        let sandbox = Arc::new(TestSandbox {
            executions: AtomicU64::new(0),
        });
        let manager = BackgroundCommandManager::new_with_sandbox(
            BackgroundCommandManagerConfig::default(),
            sandbox.clone(),
        )?;
        let mut first_request = request("prepared-first");
        first_request.require_sandbox = true;
        let first = manager
            .prepare_launch(first_request)
            .await
            .map_err(|error| error.to_string())?;
        let first_id = first.receipt().cell_id.clone();
        let prepared = manager
            .wait(&first_id, 0, 0)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(prepared.snapshot.phase, CommandCellPhase::Prepared);
        assert_eq!(sandbox.executions.load(Ordering::Acquire), 0);

        let _receipt = manager
            .start_prepared(first)
            .await
            .map_err(|error| error.to_string())?;
        let (_, terminal) = drain_to_terminal(&manager, &first_id).await;
        assert_eq!(terminal.snapshot.phase, CommandCellPhase::Succeeded);
        assert_eq!(sandbox.executions.load(Ordering::Acquire), 1);

        let foreign_manager = BackgroundCommandManager::default();
        let foreign = foreign_manager
            .prepare_launch(request("foreign-manager"))
            .await
            .map_err(|error| error.to_string())?;
        let foreign_id = foreign.receipt().cell_id.clone();
        assert!(manager.start_prepared(foreign).await.is_err());
        // The rejected reservation is dropped and aborts on its owning manager.
        // Its receipt cannot appear in this manager's registry.
        assert!(!manager.cells.contains_key(&foreign_id));
        let (_, foreign_terminal) = drain_to_terminal(&foreign_manager, &foreign_id).await;
        assert_eq!(
            foreign_terminal.snapshot.phase,
            CommandCellPhase::LaunchFailed
        );

        let mut dropped_request = request("prepared-dropped");
        dropped_request.require_sandbox = true;
        let dropped = manager
            .prepare_launch(dropped_request)
            .await
            .map_err(|error| error.to_string())?;
        let dropped_id = dropped.receipt().cell_id.clone();
        drop(dropped);
        let (_, dropped_terminal) = drain_to_terminal(&manager, &dropped_id).await;
        assert_eq!(
            dropped_terminal.snapshot.phase,
            CommandCellPhase::LaunchFailed
        );
        assert_eq!(sandbox.executions.load(Ordering::Acquire), 1);
        Ok(())
    }

    #[tokio::test]
    async fn withdrawn_admission_leaves_no_cell_and_no_process() -> std::result::Result<(), String>
    {
        let manager = manager();
        let cancel = Arc::new(CancellationToken::new());
        cancel.cancel();
        let mut launch = request("printf admission-withdrawn");
        launch.admission = CommandCellAdmission {
            cancel: Some(cancel.clone()),
            deadline: None,
        };
        let error = manager
            .launch(launch)
            .await
            .err()
            .ok_or_else(|| "a withdrawn admission must not be accepted".to_string())?;
        assert_eq!(error, CommandCellError::Cancelled);
        assert_eq!(manager.cells.len(), 0);
        assert_eq!(
            manager.tracked.available_permits(),
            BackgroundCommandManagerConfig::default()
                .max_concurrent
                .saturating_add(BackgroundCommandManagerConfig::default().max_terminal_history)
        );
        Ok(())
    }

    #[tokio::test]
    async fn accepted_cell_returns_receipt_before_product_admission_completes()
    -> std::result::Result<(), String> {
        let manager = Arc::new(manager());
        let admission = GatedResourceAdmission::new();
        let mut launch = request("printf product-admission");
        launch.resource_admission = Some(admission.clone());
        let launched = tokio::spawn({
            let manager = manager.clone();
            async move { manager.launch(launch).await }
        });
        // The product slot is still held, yet the receipt and Queued phase must
        // already be observable: a launch call never waits for the slot.
        tokio::time::timeout(Duration::from_secs(1), admission.entered.notified())
            .await
            .map_err(|_| "product admission was not awaited".to_string())?;
        let joined = tokio::time::timeout(Duration::from_secs(1), launched)
            .await
            .map_err(|_| "launch waited for product admission".to_string())?
            .map_err(|error| error.to_string())?;
        let receipt = joined.map_err(|error| error.to_string())?;
        let queued = manager
            .wait(&receipt.cell_id, 0, 5)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(queued.snapshot.phase, CommandCellPhase::Queued);
        assert_eq!(queued.snapshot.exit_code, None);
        assert!(!admission.held.load(Ordering::SeqCst));
        admission.release.notify_one();
        let (_, terminal) = drain_to_terminal(&manager, &receipt.cell_id).await;
        assert_eq!(terminal.snapshot.phase, CommandCellPhase::Succeeded);
        assert!(admission.held.load(Ordering::SeqCst));
        manager
            .shutdown()
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_cell_settles_while_product_admission_is_pending()
    -> std::result::Result<(), String> {
        let manager = manager();
        let admission = GatedResourceAdmission::new();
        let owner_cancel = Arc::new(CancellationToken::new());
        let mut launch = request("printf product-admission-cancel");
        launch.resource_admission = Some(admission.clone());
        launch.cancel = Some(owner_cancel.clone());
        let receipt = manager
            .launch(launch)
            .await
            .map_err(|error| error.to_string())?;
        tokio::time::timeout(Duration::from_secs(1), admission.entered.notified())
            .await
            .map_err(|_| "product admission was not awaited".to_string())?;
        owner_cancel.cancel();
        let (_, terminal) = drain_to_terminal(&manager, &receipt.cell_id).await;
        assert_eq!(terminal.snapshot.phase, CommandCellPhase::Cancelled);
        // The pending admission is dropped by the supervisor's cancellation
        // arm, so no product resource is ever acquired for a cancelled cell.
        assert!(!admission.held.load(Ordering::SeqCst));
        assert!(!admission.cancelled.load(Ordering::SeqCst));
        manager
            .shutdown()
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn total_tracked_capacity_backpressures_prepared_launches()
    -> std::result::Result<(), String> {
        let manager = Arc::new(BackgroundCommandManager::new(
            BackgroundCommandManagerConfig {
                max_concurrent: 1,
                max_terminal_history: 1,
                ..Default::default()
            },
        )?);
        let first = manager
            .prepare_launch(request("prepared-capacity-1"))
            .await
            .map_err(|error| error.to_string())?;
        let second = manager
            .prepare_launch(request("prepared-capacity-2"))
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(manager.cells.len(), 2);
        assert_eq!(manager.tracked.available_permits(), 0);

        let third_manager = manager.clone();
        let third = tokio::spawn(async move {
            third_manager
                .prepare_launch(request("prepared-capacity-3"))
                .await
        });
        tokio::task::yield_now().await;
        assert!(!third.is_finished());

        drop(first);
        drop(second);
        let third = tokio::time::timeout(Duration::from_secs(2), third)
            .await
            .map_err(|_| "tracked capacity did not converge".to_string())?
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(manager.cells.len() <= 2);
        drop(third);
        manager
            .shutdown()
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn saturated_admission_cancel_and_deadline_never_create_a_late_cell()
    -> std::result::Result<(), String> {
        for expired in [false, true] {
            let manager = Arc::new(BackgroundCommandManager::new(
                BackgroundCommandManagerConfig {
                    max_concurrent: 1,
                    max_terminal_history: 1,
                    ..Default::default()
                },
            )?);
            let first = manager
                .prepare_launch(request("first"))
                .await
                .map_err(|e| e.to_string())?;
            let second = manager
                .prepare_launch(request("second"))
                .await
                .map_err(|e| e.to_string())?;
            let cancel = Arc::new(CancellationToken::new());
            let mut third = request("must-never-start");
            third.admission.cancel = Some(cancel.clone());
            if expired {
                third.admission.deadline =
                    std::time::Instant::now().checked_add(Duration::from_millis(20));
            }
            let pending = tokio::spawn({
                let manager = manager.clone();
                async move { manager.launch(third).await }
            });
            tokio::task::yield_now().await;
            if !expired {
                cancel.cancel();
            }
            let result = tokio::time::timeout(Duration::from_secs(1), pending)
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            assert_eq!(
                result.err(),
                Some(if expired {
                    CommandCellError::CapacityDeadline
                } else {
                    CommandCellError::Cancelled
                })
            );
            assert_eq!(manager.cells.len(), 2);
            drop(first);
            drop(second);
            manager.shutdown().await.map_err(|e| e.to_string())?;
            assert!(manager.cells.len() <= 2);
            assert!(manager.cells.iter().all(|cell| cell.is_terminal()));
        }
        Ok(())
    }

    #[tokio::test]
    async fn prepared_admission_can_withdraw_before_start() -> std::result::Result<(), String> {
        let manager = manager();
        let cancel = Arc::new(CancellationToken::new());
        let mut launch = request("must-never-start");
        launch.admission.cancel = Some(cancel.clone());
        let reservation = manager
            .prepare_launch(launch)
            .await
            .map_err(|e| e.to_string())?;
        let id = reservation.receipt().cell_id.clone();
        cancel.cancel();
        assert_eq!(
            manager.start_prepared(reservation).await.err(),
            Some(CommandCellError::Cancelled)
        );
        let (_, terminal) = drain_to_terminal(&manager, &id).await;
        assert_eq!(
            terminal.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::LaunchFailed)
        );
        manager.shutdown().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn product_resource_stays_owned_until_terminal_observer_settles()
    -> std::result::Result<(), String> {
        let manager = manager();
        let admission = GatedResourceAdmission::new();
        let mut launch = request("exit 101");
        launch.resource_admission = Some(admission.clone());
        let prepared = manager
            .prepare_launch(launch)
            .await
            .map_err(|e| e.to_string())?;
        let id = prepared.receipt().cell_id.clone();
        let observation = manager.observe(&id).map_err(|e| e.to_string())?;
        let _receipt = manager
            .start_prepared(prepared)
            .await
            .map_err(|e| e.to_string())?;
        admission.release.notify_one();
        let (_, terminal) = drain_to_terminal(&manager, &id).await;
        assert_eq!(terminal.snapshot.exit_code, Some(101));
        let handle = manager
            .cells
            .get(&id)
            .ok_or_else(|| "cell disappeared".to_string())?
            .clone();
        assert!(
            handle
                .product_lease
                .lock()
                .map_err(|e| e.to_string())?
                .is_some()
        );
        drop(observation);
        assert!(
            handle
                .product_lease
                .lock()
                .map_err(|e| e.to_string())?
                .is_none()
        );
        manager.shutdown().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn bounded_unknown_backend_retains_product_resource_in_original_physical_owner()
    -> std::result::Result<(), String> {
        // 对应 ProjectSshSandbox 的真实合同：观察返回 Unknown，原资源 owner
        // 仍持有 SandboxCommand.resource_guards，直到原物理操作结算。
        struct OriginalUnknownOwner {
            guards: Mutex<Vec<echo_core::tools::InvocationResourceGuard>>,
        }
        impl SandboxExecutor for OriginalUnknownOwner {
            fn name(&self) -> &str {
                "original-unknown-owner"
            }
            fn isolation_level(&self) -> echo_core::sandbox::IsolationLevel {
                echo_core::sandbox::IsolationLevel::None
            }
            fn is_available(&self) -> BoxFuture<'_, bool> {
                Box::pin(async { true })
            }
            fn execute(
                &self,
                command: SandboxCommand,
            ) -> BoxFuture<'_, echo_core::error::Result<echo_core::sandbox::ExecutionResult>>
            {
                *self
                    .guards
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = command.resource_guards;
                Box::pin(async {
                    // 与 ProjectSshSandbox 的 bounded Unknown 完全同型，
                    // 不修改生产分类器来迁就夹具。
                    Err(echo_core::error::ToolError::RemoteFailure {
                        tool: "project_ssh".to_string(),
                        message: "original remote physical operation is still unknown".to_string(),
                        http_status: None,
                        failure: Box::new(echo_core::tools::ToolFailure::new(
                            echo_core::tools::ToolFailureCategory::PartialSideEffect,
                        )),
                    }
                    .into())
                })
            }
            fn execute_with_limits(
                &self,
                command: SandboxCommand,
                _limits: echo_core::sandbox::ResourceLimits,
            ) -> BoxFuture<'_, echo_core::error::Result<echo_core::sandbox::ExecutionResult>>
            {
                self.execute(command)
            }
        }
        struct ProductAdmission(Arc<Semaphore>);
        impl CommandCellResourceAdmission for ProductAdmission {
            fn admit<'a>(
                &'a self,
                _cell_id: &'a str,
                _cancel: &'a CancellationToken,
                _deadline: std::time::Instant,
            ) -> BoxFuture<'a, std::result::Result<CommandCellResourceLease, CommandCellError>>
            {
                Box::pin(async move {
                    let permit = self
                        .0
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| CommandCellError::Shutdown)?;
                    Ok(CommandCellResourceLease::new(move || drop(permit)))
                })
            }
        }
        let backend = Arc::new(OriginalUnknownOwner {
            guards: Mutex::new(Vec::new()),
        });
        let manager = BackgroundCommandManager::new_with_sandbox(
            BackgroundCommandManagerConfig::default(),
            backend.clone(),
        )?;
        let resource = Arc::new(Semaphore::new(1));
        let mut launch = request("bounded-unknown-owned-operation");
        launch.resource_admission = Some(Arc::new(ProductAdmission(resource.clone())));
        let prepared = manager
            .prepare_launch(launch)
            .await
            .map_err(|e| e.to_string())?;
        let id = prepared.receipt().cell_id.clone();
        let observation = manager.observe(&id).map_err(|e| e.to_string())?;
        let _receipt = manager
            .start_prepared(prepared)
            .await
            .map_err(|e| e.to_string())?;
        let (_, terminal) = drain_to_terminal(&manager, &id).await;
        assert_eq!(terminal.snapshot.exit_code, None);
        assert_eq!(
            terminal.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::WaitFailed)
        );
        drop(observation);
        let while_unknown = resource.available_permits();
        backend
            .guards
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        let after_original_settlement = resource.available_permits();
        manager.shutdown().await.map_err(|e| e.to_string())?;
        assert_eq!(
            while_unknown, 0,
            "bounded unknown observation released the original physical owner's product resource"
        );
        assert_eq!(after_original_settlement, 1);
        Ok(())
    }

    #[tokio::test]
    async fn queued_launch_timeout_never_enters_the_sandbox() -> std::result::Result<(), String> {
        let sandbox = Arc::new(BlockingSandbox {
            executions: AtomicU64::new(0),
            started: Notify::new(),
            release: Notify::new(),
        });
        let manager = BackgroundCommandManager::new_with_sandbox(
            BackgroundCommandManagerConfig {
                max_concurrent: 1,
                ..Default::default()
            },
            sandbox.clone(),
        )?;
        let mut occupying_request = request("occupying");
        occupying_request.require_sandbox = true;
        occupying_request.timeout_secs = Some(10);
        let occupying = manager
            .launch(occupying_request)
            .await
            .map_err(|error| error.to_string())?;
        tokio::time::timeout(Duration::from_secs(2), sandbox.started.notified())
            .await
            .map_err(|_| "occupying sandbox launch did not start".to_string())?;

        let mut queued_request = request("must-not-enter-sandbox");
        queued_request.require_sandbox = true;
        queued_request.timeout_secs = Some(1);
        let queued = manager
            .launch(queued_request)
            .await
            .map_err(|error| error.to_string())?;
        let (_, queued_terminal) = drain_to_terminal(&manager, &queued.cell_id).await;
        assert_eq!(
            queued_terminal.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::TimedOut)
        );
        assert_eq!(sandbox.executions.load(Ordering::Acquire), 1);

        sandbox.release.notify_waiters();
        let (_, occupying_terminal) = drain_to_terminal(&manager, &occupying.cell_id).await;
        assert_eq!(
            occupying_terminal.snapshot.phase,
            CommandCellPhase::Succeeded
        );
        Ok(())
    }

    #[tokio::test]
    async fn observation_lease_retains_terminal_across_multiple_drain_rounds()
    -> std::result::Result<(), String> {
        let manager = BackgroundCommandManager::new(BackgroundCommandManagerConfig {
            max_terminal_history: 0,
            ..Default::default()
        })?;
        let mut launch_request = request("sleep 0.1; seq 1 5000");
        launch_request.timeout_secs = Some(10);
        let receipt = manager
            .launch(launch_request)
            .await
            .map_err(|error| error.to_string())?;
        let lease = manager
            .observe(&receipt.cell_id)
            .map_err(|error| error.to_string())?;
        let (_, terminal) = drain_to_terminal(&manager, &receipt.cell_id).await;
        assert!(terminal.snapshot.phase.is_terminal());
        assert!(manager.cells.contains_key(&receipt.cell_id));
        let first = manager
            .wait(&receipt.cell_id, 0, 0)
            .await
            .map_err(|error| error.to_string())?;
        assert!(first.next_cursor < first.snapshot.total_output_bytes);

        let mut cursor = first.next_cursor;
        while cursor < first.snapshot.total_output_bytes {
            let delta = manager
                .wait(&receipt.cell_id, cursor, 0)
                .await
                .map_err(|error| error.to_string())?;
            assert!(delta.next_cursor > cursor);
            cursor = delta.next_cursor;
        }
        drop(lease);
        assert!(!manager.cells.contains_key(&receipt.cell_id));
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_terminalizes_prepared_and_running_cells_and_rejects_launch()
    -> std::result::Result<(), String> {
        let manager = BackgroundCommandManager::default();
        let running = manager
            .launch(request("sleep 30"))
            .await
            .map_err(|error| error.to_string())?;
        let prepared = manager
            .prepare_launch(request("echo never-started"))
            .await
            .map_err(|error| error.to_string())?;
        let prepared_id = prepared.receipt().cell_id.clone();

        manager
            .shutdown()
            .await
            .map_err(|error| error.to_string())?;
        manager
            .shutdown()
            .await
            .map_err(|error| error.to_string())?;
        let running_state = manager
            .wait(&running.cell_id, 0, 0)
            .await
            .map_err(|error| error.to_string())?;
        let prepared_state = manager
            .wait(&prepared_id, 0, 0)
            .await
            .map_err(|error| error.to_string())?;
        assert!(running_state.snapshot.phase.is_terminal());
        assert!(prepared_state.snapshot.phase.is_terminal());
        assert!(matches!(
            manager.launch(request("echo rejected")).await,
            Err(CommandCellError::Shutdown)
        ));
        assert!(manager.start_prepared(prepared).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_aborts_blocking_artifact_finalizer_at_deadline()
    -> std::result::Result<(), String> {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let manager = BackgroundCommandManager::default();
        let mut launch = request("printf finalizer-output");
        launch.timeout_secs = Some(30);
        launch.output_artifacts = Some(
            echo_core::tools::artifact::ToolOutputArtifactConfig::new(root.path(), "test")
                .threshold_bytes(1),
        );
        launch.artifact_identity = Some(echo_core::tools::artifact::ToolOutputArtifactIdentity {
            conversation_id: Some("conversation".to_string()),
            run_id: Some("run".to_string()),
            call_id: "call".to_string(),
            tool_name: "shell".to_string(),
        });
        let reservation = manager
            .prepare_launch(launch)
            .await
            .map_err(|error| error.to_string())?;
        let cell_id = reservation.receipt().cell_id.clone();
        let hook = Arc::new(TestArtifactFinalizeHook {
            entered: Notify::new(),
            release: Notify::new(),
        });
        let entry = manager
            .cells
            .get(&cell_id)
            .ok_or_else(|| "prepared cell was not published".to_string())?;
        *entry
            .artifact_finalize_hook
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(hook.clone());
        drop(entry);
        let _receipt = manager
            .start_prepared(reservation)
            .await
            .map_err(|error| error.to_string())?;
        tokio::time::timeout(Duration::from_secs(2), hook.entered.notified())
            .await
            .map_err(|_| "artifact finalizer did not enter the injected wait".to_string())?;

        tokio::time::timeout(Duration::from_secs(2), manager.shutdown())
            .await
            .map_err(|_| "shutdown waited for the blocked artifact finalizer".to_string())?
            .map_err(|error| error.to_string())?;
        let terminal = manager
            .wait(&cell_id, 0, 0)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(terminal.snapshot.phase, CommandCellPhase::Cancelled);
        assert_eq!(
            terminal.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::Cancelled)
        );
        assert_eq!(
            terminal.snapshot.artifact_status,
            CommandCellArtifactStatus::Failed
        );
        assert!(
            terminal
                .snapshot
                .artifact_message
                .as_deref()
                .is_some_and(|message| message.contains("shutdown"))
        );
        assert_eq!(manager.tasks.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn owner_cancellation_aborts_blocking_artifact_finalizer()
    -> std::result::Result<(), String> {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let manager = BackgroundCommandManager::default();
        let owner_cancel = Arc::new(CancellationToken::new());
        let (cell_id, _hook) = launch_with_blocking_artifact_finalizer(
            &manager,
            root.path(),
            Some(owner_cancel.clone()),
            "owner-cancel",
        )
        .await?;

        let running = manager
            .wait(&cell_id, 0, 0)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(running.snapshot.phase, CommandCellPhase::Running);
        owner_cancel.cancel();
        let terminal = tokio::time::timeout(
            Duration::from_secs(2),
            manager.wait(&cell_id, running.next_cursor, 1_000),
        )
        .await
        .map_err(|_| "owner cancellation waited for the blocked artifact finalizer".to_string())?
        .map_err(|error| error.to_string())?;
        assert_eq!(terminal.snapshot.phase, CommandCellPhase::Cancelled);
        assert_eq!(
            terminal.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::Cancelled)
        );
        assert_eq!(
            terminal.snapshot.artifact_status,
            CommandCellArtifactStatus::Failed
        );
        assert!(
            terminal
                .snapshot
                .artifact_message
                .as_deref()
                .is_some_and(|message| message.contains("command cell"))
        );
        assert_eq!(manager.tasks.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn stop_aborts_blocking_artifact_finalizer() -> std::result::Result<(), String> {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let manager = BackgroundCommandManager::default();
        let (cell_id, _hook) =
            launch_with_blocking_artifact_finalizer(&manager, root.path(), None, "cell-stop")
                .await?;
        let running = manager
            .wait(&cell_id, 0, 0)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(running.snapshot.phase, CommandCellPhase::Running);

        assert!(manager.stop(&cell_id));
        let terminal = tokio::time::timeout(
            Duration::from_secs(2),
            manager.wait(&cell_id, running.next_cursor, 1_000),
        )
        .await
        .map_err(|_| "cell stop waited for the blocked artifact finalizer".to_string())?
        .map_err(|error| error.to_string())?;
        assert_eq!(terminal.snapshot.phase, CommandCellPhase::Cancelled);
        assert_eq!(
            terminal.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::Cancelled)
        );
        assert_eq!(
            terminal.snapshot.artifact_status,
            CommandCellArtifactStatus::Failed
        );
        assert!(
            terminal
                .snapshot
                .artifact_message
                .as_deref()
                .is_some_and(|message| message.contains("command cell"))
        );
        assert_eq!(manager.tasks.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn retention_rechecks_a_new_lease_before_removal() -> std::result::Result<(), String> {
        let manager = BackgroundCommandManager::new(BackgroundCommandManagerConfig {
            max_terminal_history: 0,
            ..Default::default()
        })?;
        let handle = test_handle_with_sequence("racing-terminal", 0);
        *handle.state.write().await = CellState {
            phase: CommandCellPhase::Succeeded,
            exit_code: Some(0),
            terminal_cause: Some(CommandCellTerminalCause::Exited),
            terminal_message: None,
        };
        handle.terminal_flag.store(true, Ordering::Release);
        manager.cells.insert("racing-terminal".to_string(), handle);

        // Snapshot candidates first, then acquire the lease in the same window
        // that production prune has between its scan and remove step.
        let candidates = terminal_retention_candidates(&manager.cells);
        assert_eq!(
            candidates.first().map(|(_, id)| id.as_str()),
            Some("racing-terminal")
        );
        let (_, lease) = manager
            .acquire_waiter_lease("racing-terminal")
            .map_err(|error| error.to_string())?;
        remove_terminal_candidate(&manager.cells, "racing-terminal");
        assert!(manager.cells.contains_key("racing-terminal"));

        drop(lease);
        assert!(!manager.cells.contains_key("racing-terminal"));
        Ok(())
    }

    #[tokio::test]
    async fn inherited_pipe_cannot_outlive_the_cell_deadline() -> std::result::Result<(), String> {
        let manager = manager();
        let mut launch_request = request("sleep 30 &");
        launch_request.timeout_secs = Some(1);
        let started = Instant::now();
        let cell_id = launch_cell(&manager, launch_request).await?;
        let (_, terminal) = drain_to_terminal(&manager, &cell_id).await;
        assert_eq!(
            terminal.snapshot.terminal_cause,
            Some(CommandCellTerminalCause::TimedOut)
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        Ok(())
    }

    #[tokio::test]
    async fn list_contains_running_and_terminal_cells() {
        let manager = manager();
        let quick = launch_cell(&manager, request("echo quick")).await.unwrap();
        let slow = launch_cell(&manager, request("sleep 30")).await.unwrap();

        let (_, done) = drain_to_terminal(&manager, &quick).await;
        assert_eq!(done.snapshot.phase, CommandCellPhase::Succeeded);

        let listed = manager.list().await;
        let quick_snapshot = listed.iter().find(|s| s.cell_id == quick);
        let slow_snapshot = listed.iter().find(|s| s.cell_id == slow);
        assert!(quick_snapshot.is_some_and(|s| s.phase.is_terminal()));
        assert!(slow_snapshot.is_some_and(|s| !s.phase.is_terminal()));

        manager.stop(&slow);
        let _ = manager.wait(&slow, 0, 10_000).await;
    }
}
