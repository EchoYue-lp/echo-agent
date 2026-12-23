//! Scheduler runner — periodic tick loop that fires cron tasks.
//!
//! The [`SchedulerRunner`] accepts an application callback and remains
//! decoupled from any specific Agent or task service.

use super::cron_task::{
    CronTask, CronTaskEdit, CronTaskStatus, CronTaskStore, LastRunUpdate, SchedulerEditError,
    SchedulerMutationOwner,
};
#[cfg(feature = "sqlite")]
use super::definition_sqlite::{
    DefinitionChange, DefinitionError, DefinitionReceipt, ExpectedDefinition, HostChange,
    ScheduleAdmissionHost, SqliteDefinitionStore,
};
#[cfg(feature = "sqlite")]
use super::schedule_sqlite::SqliteScheduleStore;
use super::schedule_store::{
    ScheduleClaim, ScheduleConfig, ScheduleOccurrence, ScheduleOccurrenceDraft,
    ScheduleOccurrenceStatus, ScheduleSettlement, ScheduleStore, ScheduleStoreError,
    definition_generation, scheduled_occurrence_id,
};
use chrono::{DateTime, Utc};
use echo_state::delivery::{DeliveryEnvelope, DeliveryEvent, DeliveryOutcome};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// Type alias for the fire function: takes a CronTask, returns a future with the result.
pub type FireFn =
    Arc<dyn Fn(CronTask) -> BoxFuture<'static, echo_core::error::Result<String>> + Send + Sync>;

/// Callback that receives durable identity for one scheduler delivery attempt.
///
/// `occurrence_id` remains stable when an owner-loss recovery retries a
/// callback. `attempt_id` changes for every physical execution attempt. A
/// callback that performs non-idempotent external effects should use
/// `occurrence_id` as its idempotency key.
pub type OccurrenceFireFn = Arc<
    dyn Fn(SchedulerInvocation) -> BoxFuture<'static, echo_core::error::Result<String>>
        + Send
        + Sync,
>;

/// Source of one durable scheduler occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum SchedulerTrigger {
    /// A cron expression produced the occurrence.
    Scheduled,
    /// A caller requested an immediate one-off execution.
    Manual,
}

/// Facts captured by the original durable occurrence, independent of application runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerOccurrenceRef {
    pub task_id: String,
    pub definition_id: String,
    pub occurrence_id: String,
    pub scheduled_at: DateTime<Utc>,
    pub trigger: SchedulerTrigger,
}

impl SchedulerOccurrenceRef {
    fn captured(id: &str, payload: &OccurrencePayload) -> Self {
        Self {
            task_id: payload.task.id.clone(),
            definition_id: payload.task.definition_id.clone(),
            occurrence_id: id.to_string(),
            scheduled_at: payload.scheduled_at,
            trigger: payload.trigger,
        }
    }
}

/// Commit boundary of one scheduler business-store operation.
///
/// `NotCommitted` means no store write could have happened, `Committed` means
/// the store confirmed the write and the failure is only about observation, and
/// `Unknown` means the backend failed without telling us whether it committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulerCommitOutcome {
    NotCommitted,
    Committed,
    Unknown,
}

/// Typed failure of one scheduler business-store operation.
///
/// The store contract is atomic per call, so there is no per-batch receipt to
/// retain: the occurrence/attempt identity and the outcome category are the whole
/// recovery fact.
#[derive(Debug)]
pub struct SchedulerStoreFailure {
    pub outcome: SchedulerCommitOutcome,
    /// True only when the failed operation is known to be safe to repeat.
    pub retry_safe: bool,
    pub cause: Box<dyn std::error::Error + Send + Sync>,
}

impl SchedulerStoreFailure {
    fn before(error: echo_core::error::ReactError) -> Self {
        Self {
            outcome: SchedulerCommitOutcome::NotCommitted,
            retry_safe: false,
            cause: Box::new(error),
        }
    }

    /// A backend failure whose effect is unknown by definition.
    fn store(error: ScheduleStoreError) -> Self {
        Self {
            outcome: SchedulerCommitOutcome::Unknown,
            retry_safe: false,
            cause: Box::new(error),
        }
    }

    /// A failure observed after the store already committed the change.
    #[cfg(test)]
    fn committed(error: echo_core::error::ReactError) -> Self {
        Self {
            outcome: SchedulerCommitOutcome::Committed,
            retry_safe: false,
            cause: Box::new(error),
        }
    }
}

impl std::fmt::Display for SchedulerStoreFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "scheduler store {:?}: {}", self.outcome, self.cause)
    }
}
impl std::error::Error for SchedulerStoreFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}
impl From<echo_core::error::ReactError> for SchedulerStoreFailure {
    fn from(error: echo_core::error::ReactError) -> Self {
        Self::before(error)
    }
}
impl From<ScheduleStoreError> for SchedulerStoreFailure {
    fn from(error: ScheduleStoreError) -> Self {
        Self::store(error)
    }
}
impl From<SchedulerStoreFailure> for echo_core::error::ReactError {
    fn from(error: SchedulerStoreFailure) -> Self {
        let text = error.to_string();
        match error.cause.downcast::<Self>() {
            Ok(error) => *error,
            Err(_) => Self::Other(text),
        }
    }
}

/// Which original operation failed. No category is inferred from error text.
#[derive(Debug)]
#[non_exhaustive]
pub enum SchedulerManualCause {
    NotFound,
    Disabled,
    Closed,
    /// The caller's observed definition identity no longer matches the
    /// current definition before manual admission.
    DefinitionConflict,
    Authority(echo_core::error::ReactError),
    Callback(echo_core::error::ReactError),
    PhysicalSettlement(echo_core::error::ReactError),
    Projection(echo_core::error::ReactError),
    Store(SchedulerStoreFailure),
    Internal(echo_core::error::ReactError),
}

/// A failed observation preserves known identity and the callback/store boundaries.
#[derive(Debug)]
pub struct SchedulerManualError {
    pub occurrence: Option<Box<SchedulerOccurrenceRef>>,
    pub attempt_id: Option<String>,
    pub attempt: Option<u32>,
    pub cause: Box<SchedulerManualCause>,
    pub callback_result: Option<String>,
    pub callback_error: Option<Box<echo_core::error::ReactError>>,
    pub projection_error: Option<Box<echo_core::error::ReactError>>,
    pub terminal_receipt: Option<Box<SchedulerSettlementRecord>>,
}

impl SchedulerManualError {
    fn before(cause: SchedulerManualCause) -> Self {
        Self {
            occurrence: None,
            attempt_id: None,
            attempt: None,
            cause: Box::new(cause),
            callback_result: None,
            callback_error: None,
            projection_error: None,
            terminal_receipt: None,
        }
    }
    fn claimed(cause: SchedulerManualCause, claim: &DeliveredOccurrence) -> Self {
        Self {
            occurrence: Some(Box::new(claim.captured())),
            attempt_id: Some(claim.attempt_id.clone()),
            attempt: Some(claim.attempt),
            ..Self::before(cause)
        }
    }
    fn store(error: SchedulerStoreFailure) -> Self {
        Self::before(SchedulerManualCause::Store(error))
    }
    fn into_react(self) -> echo_core::error::ReactError {
        match *self.cause {
            SchedulerManualCause::NotFound => ledger_error("manual run", "cron task not found"),
            SchedulerManualCause::Disabled => ledger_error("manual run", "cron task is disabled"),
            SchedulerManualCause::Closed => {
                ledger_error("manual run", "scheduler is cancelled before admission")
            }
            SchedulerManualCause::DefinitionConflict => ledger_error(
                "manual run",
                "cron task definition changed before manual admission",
            ),
            SchedulerManualCause::Authority(error)
            | SchedulerManualCause::Callback(error)
            | SchedulerManualCause::PhysicalSettlement(error)
            | SchedulerManualCause::Projection(error)
            | SchedulerManualCause::Internal(error) => error,
            SchedulerManualCause::Store(error) => error.into(),
        }
    }
}
impl std::fmt::Display for SchedulerManualError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.cause.as_ref() {
            SchedulerManualCause::NotFound => f.write_str("cron task not found"),
            SchedulerManualCause::Disabled => f.write_str("cron task is disabled"),
            SchedulerManualCause::Closed => f.write_str("scheduler is cancelled before admission"),
            SchedulerManualCause::DefinitionConflict => {
                f.write_str("cron task definition changed before manual admission")
            }
            SchedulerManualCause::Authority(error)
            | SchedulerManualCause::Callback(error)
            | SchedulerManualCause::PhysicalSettlement(error)
            | SchedulerManualCause::Projection(error)
            | SchedulerManualCause::Internal(error) => std::fmt::Display::fmt(error, f),
            SchedulerManualCause::Store(error) => std::fmt::Display::fmt(error, f),
        }
    }
}
impl std::error::Error for SchedulerManualError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self.cause.as_ref() {
            SchedulerManualCause::Authority(error)
            | SchedulerManualCause::Callback(error)
            | SchedulerManualCause::PhysicalSettlement(error)
            | SchedulerManualCause::Projection(error)
            | SchedulerManualCause::Internal(error) => Some(error),
            SchedulerManualCause::Store(error) => Some(error),
            _ => None,
        }
    }
}
impl From<SchedulerManualError> for echo_core::error::ReactError {
    fn from(error: SchedulerManualError) -> Self {
        error.into_react()
    }
}

/// Store record returned when one claim was settled.
///
/// This replaces the original journal `ApplyReceipt`: it names the occurrence,
/// the exact attempt and the terminal status the business table now holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulerSettlementRecord {
    pub occurrence_id: String,
    pub attempt_id: String,
    pub attempt: u32,
    pub status: ScheduleOccurrenceStatus,
    pub store_identity: String,
}

/// Success requires physical callback completion and a confirmed store commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulerManualReceipt {
    pub occurrence: SchedulerOccurrenceRef,
    pub attempt_id: String,
    pub attempt: u32,
    pub result: String,
    pub terminal_receipt: SchedulerSettlementRecord,
}

/// Public read projection of an existing occurrence payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerOccurrenceSnapshot {
    pub task: CronTask,
    pub scheduled_at: DateTime<Utc>,
    pub trigger: SchedulerTrigger,
    pub control_revision: u64,
}

/// The delivery-envelope event semantics, with the private payload projected.
pub type SchedulerHistoryEvent = DeliveryEvent<String, SchedulerOccurrenceSnapshot>;

/// Bounded-history cursor over the schedule store.
///
/// `retained_floor` is kept for wire compatibility and is always `0`: a business
/// table keeps current rows instead of a truncating log. `snapshot_end_sequence`
/// freezes the page's upper bound; `after_sequence` is the last returned row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerHistoryCursor {
    pub store_identity: String,
    pub retained_floor: u64,
    pub snapshot_end_sequence: u64,
    pub after_sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchedulerHistoryRecord {
    pub batch_id: String,
    pub sequence: u64,
    pub event: SchedulerHistoryEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchedulerHistoryPage {
    pub store_identity: String,
    pub retained_floor: u64,
    pub snapshot_end_sequence: u64,
    pub events: Vec<SchedulerHistoryRecord>,
    pub next_cursor: Option<SchedulerHistoryCursor>,
}

#[derive(Debug)]
pub enum SchedulerHistoryReadError {
    InvalidLimit { limit: usize },
    StoreMismatch { current: String },
    InvalidCursor,
    Store(ScheduleStoreError),
}
impl std::fmt::Display for SchedulerHistoryReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidLimit { limit } => write!(f, "history limit {limit} must be 1..=512"),
            Self::StoreMismatch { current } => {
                write!(f, "history schedule store changed to {current}")
            }
            Self::InvalidCursor => f.write_str("invalid history cursor or missing sequence"),
            Self::Store(error) => write!(f, "history schedule store unavailable: {error}"),
        }
    }
}
impl std::error::Error for SchedulerHistoryReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            _ => None,
        }
    }
}

pub const SCHEDULER_HISTORY_DEFAULT_LIMIT: usize = 128;
pub const SCHEDULER_HISTORY_MAX_LIMIT: usize = 512;

/// Bounded startup scan of the due index; a longer backlog is read page by page
/// by the ordinary tick instead of blocking startup.
const SCHEDULER_RECOVERY_SCAN_LIMIT: usize = 256;

/// Exact callback attempt delivered by [`SchedulerRunner`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SchedulerInvocation {
    /// Stable idempotency identity shared by every retry of this occurrence.
    pub occurrence_id: String,
    /// Opaque identity for this physical callback attempt.
    pub attempt_id: String,
    /// Monotonic attempt number within the occurrence.
    pub attempt: u32,
    /// Task definition captured when the occurrence was durably persisted.
    pub task: CronTask,
    /// Original scheduled time, or the request time for a manual run.
    pub scheduled_at: DateTime<Utc>,
    /// Whether the occurrence came from cron polling or `run_once`.
    pub trigger: SchedulerTrigger,
    /// True when a prior callback owner disappeared after effect admission.
    pub recovered_after_owner_loss: bool,
    /// Host-owned snapshot captured inside the occurrence admission transaction.
    ///
    /// `None` for legacy records and when no admission host was configured; the
    /// framework never interprets this opaque value.
    #[doc(hidden)]
    pub host_snapshot: Option<serde_json::Value>,
}

impl SchedulerInvocation {
    /// Construct a first callback attempt for an application-owned occurrence.
    ///
    /// The durable scheduler overwrites these attempt fields when it delivers
    /// its own journaled occurrences. This constructor exists for embedding
    /// adapters and source-compatible callback wrappers, which cannot use a
    /// struct literal because this contract is non-exhaustive.
    pub fn new(
        occurrence_id: impl Into<String>,
        task: CronTask,
        scheduled_at: DateTime<Utc>,
        trigger: SchedulerTrigger,
    ) -> Self {
        Self {
            occurrence_id: occurrence_id.into(),
            attempt_id: uuid::Uuid::new_v4().to_string(),
            attempt: 1,
            task,
            scheduled_at,
            trigger,
            recovered_after_owner_loss: false,
            host_snapshot: None,
        }
    }

    /// Host-owned snapshot captured inside the occurrence admission transaction.
    ///
    /// Returns `None` for legacy records (field absent) and when the host chose
    /// not to record a snapshot. An explicit "no destination" fact is encoded by
    /// the host as a value (for example `{"kind":"none"}`), never as this `None`.
    pub fn host_snapshot(&self) -> Option<&serde_json::Value> {
        self.host_snapshot.as_ref()
    }
}

/// Durable definition snapshot captured at occurrence admission.
///
/// This is the payload stored with the occurrence business row; the current
/// definition may change afterwards without rewriting an admitted occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OccurrencePayload {
    task: CronTask,
    scheduled_at: DateTime<Utc>,
    trigger: SchedulerTrigger,
    control_revision: u64,
    /// Host snapshot written by the admission host inside the admission
    /// transaction. Absent (`None`, skipped) for legacy records and when no
    /// host is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_snapshot: Option<serde_json::Value>,
}

impl From<OccurrencePayload> for SchedulerOccurrenceSnapshot {
    fn from(value: OccurrencePayload) -> Self {
        Self {
            task: value.task,
            scheduled_at: value.scheduled_at,
            trigger: value.trigger,
            control_revision: value.control_revision,
        }
    }
}

/// One claimed occurrence decoded into the scheduler's private payload.
#[derive(Debug, Clone)]
struct DeliveredOccurrence {
    occurrence_id: String,
    attempt_id: String,
    attempt: u32,
    claimed_at: DateTime<Utc>,
    payload: OccurrencePayload,
    recovered_after_owner_loss: bool,
}

impl DeliveredOccurrence {
    fn captured(&self) -> SchedulerOccurrenceRef {
        SchedulerOccurrenceRef::captured(&self.occurrence_id, &self.payload)
    }

    /// Rebuild the store claim for a settlement call.
    ///
    /// The attempt identity already came from the store; only the occurrence row
    /// is needed again, so the payload is re-encoded rather than cached.
    fn store_claim(&self) -> Result<ScheduleClaim, SchedulerStoreFailure> {
        let payload = serde_json::to_value(&self.payload).map_err(|error| {
            SchedulerStoreFailure::before(echo_core::error::ReactError::Other(format!(
                "encode scheduler occurrence payload: {error}"
            )))
        })?;
        Ok(ScheduleClaim {
            occurrence: ScheduleOccurrence {
                occurrence_id: self.occurrence_id.clone(),
                schedule_id: self.payload.task.id.clone(),
                generation: definition_generation(&self.payload.task),
                scheduled_at: self.payload.scheduled_at,
                status: ScheduleOccurrenceStatus::InProgress,
                delivery_id: None,
                payload,
            },
            attempt_id: self.attempt_id.clone(),
            attempt: self.attempt,
            claimed_at: self.claimed_at,
            recovered_after_owner_loss: self.recovered_after_owner_loss,
        })
    }
}

/// Occurrence claim/settlement authority backed by the injected [`ScheduleStore`].
///
/// The store is the only occurrence authority: admission is one idempotent insert
/// keyed by `(schedule_id, generation, scheduled_at)`, claims carry the store's
/// physical attempt, and settlement compares that exact attempt. No file journal,
/// checkpoint, watermark cache or replay scan exists any more.
struct OccurrenceAuthority {
    claims: Arc<dyn ScheduleStore>,
    operation: StdMutex<()>,
    delivery_lock: Mutex<()>,
    #[cfg(test)]
    settle_after_commit_fault: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    claim_after_commit_fault: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    enqueue_after_commit_fault: std::sync::atomic::AtomicBool,
}

/// A scheduled occurrence retains the definition snapshot captured at admission.
#[derive(Debug, Clone)]
struct ScheduledOccurrence {
    task: CronTask,
    scheduled_at: DateTime<Utc>,
}

type LastFiredByTask = HashMap<String, (String, DateTime<Utc>)>;

fn definition_identity(task: &CronTask) -> &str {
    if task.definition_id.is_empty() {
        &task.created_at
    } else {
        &task.definition_id
    }
}

fn operation_error(operation: &str, error: impl std::fmt::Display) -> echo_core::error::ReactError {
    echo_core::error::ReactError::Other(format!(
        "Scheduler occurrence authority: {operation}: {error}"
    ))
}

impl OccurrenceAuthority {
    fn open(claims: Arc<dyn ScheduleStore>) -> Arc<Self> {
        Arc::new(Self {
            claims,
            operation: StdMutex::new(()),
            delivery_lock: Mutex::new(()),
            #[cfg(test)]
            settle_after_commit_fault: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            claim_after_commit_fault: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            enqueue_after_commit_fault: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn operation_guard(&self) -> Result<std::sync::MutexGuard<'_, ()>, SchedulerStoreFailure> {
        self.operation
            .lock()
            .map_err(|error| SchedulerStoreFailure::before(operation_error("lock poisoned", error)))
    }

    /// Keep the schedule configuration row in step with the definition cache.
    ///
    /// The row is the due-index projection of the file definition store: the
    /// generation/identity come from the definition, `enabled` from its status and
    /// `next_due_at` from the cron expression. The row must exist before an
    /// occurrence can reference it (foreign key), so admission also syncs.
    fn sync_schedule(
        &self,
        task: &CronTask,
        next_due_at: Option<DateTime<Utc>>,
    ) -> Result<ScheduleConfig, SchedulerStoreFailure> {
        let revision = self
            .claims
            .load_schedule(&task.id)?
            .map(|config| config.revision)
            .unwrap_or(0);
        let enabled = task.status == CronTaskStatus::Enabled;
        let config =
            ScheduleConfig::for_task(task, revision, enabled.then_some(next_due_at).flatten())?;
        self.claims.store_schedule(&config)?;
        Ok(config)
    }

    fn enqueue_if_absent(
        &self,
        occurrence_id: &str,
        payload: OccurrencePayload,
    ) -> echo_core::error::Result<bool> {
        self.enqueue_if_absent_detailed(occurrence_id, payload, false)
            .map_err(Into::into)
    }

    fn enqueue_generated_manual(
        &self,
        payload: OccurrencePayload,
    ) -> Result<String, SchedulerManualError> {
        if payload.trigger != SchedulerTrigger::Manual {
            return Err(SchedulerManualError::before(
                SchedulerManualCause::Internal(operation_error(
                    "manual admission",
                    "generated manual admission received a scheduled payload",
                )),
            ));
        }
        let _operation = self
            .operation_guard()
            .map_err(SchedulerManualError::store)?;
        let occurrence_id = format!("cron-manual:{}", uuid::Uuid::new_v4());
        let captured = SchedulerOccurrenceRef::captured(&occurrence_id, &payload);
        let inserted = self
            .enqueue_if_absent_unlocked(&occurrence_id, payload, true)
            .map_err(|error| {
                let mut failure = SchedulerManualError::store(error);
                failure.occurrence = Some(Box::new(captured));
                failure
            })?;
        if !inserted {
            return Err(SchedulerManualError {
                occurrence: Some(Box::new(SchedulerOccurrenceRef::captured(
                    &occurrence_id,
                    &OccurrencePayload {
                        task: CronTask::new("", "* * * * *", ""),
                        scheduled_at: Utc::now(),
                        trigger: SchedulerTrigger::Manual,
                        control_revision: 0,
                        host_snapshot: None,
                    },
                ))),
                ..SchedulerManualError::before(SchedulerManualCause::Internal(operation_error(
                    "manual admission",
                    "generated occurrence identity was already retained",
                )))
            });
        }
        Ok(occurrence_id)
    }

    fn enqueue_if_absent_detailed(
        &self,
        occurrence_id: &str,
        payload: OccurrencePayload,
        generated_manual: bool,
    ) -> Result<bool, SchedulerStoreFailure> {
        let _operation = self.operation_guard()?;
        self.enqueue_if_absent_unlocked(occurrence_id, payload, generated_manual)
    }

    fn enqueue_if_absent_unlocked(
        &self,
        occurrence_id: &str,
        payload: OccurrencePayload,
        _generated_manual: bool,
    ) -> Result<bool, SchedulerStoreFailure> {
        // The schedule row is the occurrence's foreign-key target.
        self.sync_schedule(&payload.task, None)?;
        let draft = ScheduleOccurrenceDraft {
            schedule_id: payload.task.id.clone(),
            generation: definition_generation(&payload.task),
            scheduled_at: payload.scheduled_at,
            occurrence_id: Some(occurrence_id.to_string()),
            payload: serde_json::to_value(&payload).map_err(|error| {
                SchedulerStoreFailure::before(operation_error("encode occurrence", error))
            })?,
        };
        let admission = self.claims.admit_occurrence(&draft)?;
        #[cfg(test)]
        if self
            .enqueue_after_commit_fault
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return Err(SchedulerStoreFailure::committed(operation_error(
                "persist scheduler occurrence",
                format!("injected error after committing {occurrence_id}"),
            )));
        }
        Ok(admission.was_enqueued())
    }

    fn claim_next(&self) -> Result<Option<(DeliveredOccurrence, bool)>, SchedulerManualError> {
        let _operation = self
            .operation_guard()
            .map_err(SchedulerManualError::store)?;
        let Some(claim) = self
            .claims
            .claim_occurrence(Utc::now())
            .map_err(SchedulerStoreFailure::store)
            .map_err(SchedulerManualError::store)?
        else {
            return Ok(None);
        };
        let recovered_after_owner_loss = claim.recovered_after_owner_loss;
        let payload: OccurrencePayload = serde_json::from_value(claim.occurrence.payload.clone())
            .map_err(|error| {
            SchedulerManualError::store(SchedulerStoreFailure::before(operation_error(
                "decode scheduler occurrence payload",
                error,
            )))
        })?;
        let delivered = DeliveredOccurrence {
            occurrence_id: claim.occurrence.occurrence_id.clone(),
            attempt_id: claim.attempt_id.clone(),
            attempt: claim.attempt,
            claimed_at: claim.claimed_at,
            payload,
            recovered_after_owner_loss,
        };
        #[cfg(test)]
        if self
            .claim_after_commit_fault
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return Err(SchedulerManualError::claimed(
                SchedulerManualCause::Store(SchedulerStoreFailure::committed(operation_error(
                    "claim observation",
                    "injected after claim commit",
                ))),
                &delivered,
            ));
        }
        Ok(Some((delivered, recovered_after_owner_loss)))
    }

    fn begin_effect(&self, claim: &DeliveredOccurrence) -> Result<(), SchedulerStoreFailure> {
        let _operation = self.operation_guard()?;
        let store_claim = claim.store_claim()?;
        self.claims
            .begin_occurrence_effect(&store_claim, Utc::now())?;
        Ok(())
    }

    fn settle(
        &self,
        claim: &DeliveredOccurrence,
        settlement: DeliveryOutcome,
        reason: Option<String>,
    ) -> Result<SchedulerSettlementRecord, SchedulerStoreFailure> {
        let _operation = self.operation_guard()?;
        let store_claim = claim.store_claim()?;
        let terminal = match settlement {
            DeliveryOutcome::Completed => ScheduleSettlement::settled(reason),
            _ => ScheduleSettlement::failed(reason),
        };
        let applied = self
            .claims
            .settle_occurrence_claim(&store_claim, &terminal, Utc::now())?;
        if !applied {
            return Err(SchedulerStoreFailure::before(operation_error(
                "settle scheduler occurrence",
                format!(
                    "occurrence '{}' attempt '{}' is no longer current",
                    claim.occurrence_id, claim.attempt_id
                ),
            )));
        }
        let receipt = SchedulerSettlementRecord {
            occurrence_id: claim.occurrence_id.clone(),
            attempt_id: claim.attempt_id.clone(),
            attempt: claim.attempt,
            status: terminal.status,
            store_identity: self.claims.store_identity(),
        };
        #[cfg(test)]
        if self
            .settle_after_commit_fault
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return Err(SchedulerStoreFailure::committed(operation_error(
                "settle scheduler occurrence",
                "injected error after durable terminal commit",
            )));
        }
        Ok(receipt)
    }

    fn settled_occurrence(
        &self,
        occurrence_id: &str,
    ) -> Result<Option<ScheduleOccurrence>, SchedulerStoreFailure> {
        Ok(self.claims.load_occurrence(occurrence_id)?)
    }

    /// Whether the occurrence is terminal in the store, so a claimed attempt must
    /// not run again.
    fn is_terminal(&self, occurrence_id: &str) -> Result<bool, SchedulerStoreFailure> {
        Ok(self
            .settled_occurrence(occurrence_id)?
            .is_some_and(|occurrence| occurrence.status.is_terminal()))
    }

    /// Whether one occurrence already owns an unreleased started effect.
    fn in_flight(&self, occurrence_id: &str) -> Result<bool, SchedulerStoreFailure> {
        Ok(self.claims.in_flight_occurrence(occurrence_id)?)
    }

    /// Whether every unsettled occurrence already owns a started effect.
    ///
    /// This is the original manual-admission rule: a manual run may be queued
    /// behind running effects, but never ahead of an unexplored backlog.
    fn frontier_all_started(&self) -> Result<bool, SchedulerStoreFailure> {
        for occurrence in self.claims.unsettled_occurrences(64)? {
            if !self
                .claims
                .in_flight_occurrence(&occurrence.occurrence_id)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
fn ledger_error(operation: &str, error: impl std::fmt::Display) -> echo_core::error::ReactError {
    echo_core::error::ReactError::Other(format!("Failed to {operation}: {error}"))
}

async fn run_owned_mutation<T, F>(operation: &str, future: F) -> echo_core::error::Result<T>
where
    T: Send + 'static,
    F: std::future::Future<Output = echo_core::error::Result<T>> + Send + 'static,
{
    let runtime = tokio::runtime::Handle::try_current()
        .map_err(|error| ledger_error(operation, format!("Tokio runtime unavailable: {error}")))?;
    runtime
        .spawn(future)
        .await
        .map_err(|error| ledger_error(operation, error))?
}

/// Owned handle for a running scheduler loop.
pub struct SchedulerHandle {
    cancel: CancellationToken,
    join: Option<JoinHandle<()>>,
    join_error: Option<String>,
    owner: Arc<SchedulerRunner>,
}

impl SchedulerHandle {
    /// Signal the existing scheduler token; admitted callbacks keep their owner.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Whether the loop ended, independently of physical callback settlement.
    pub fn is_finished(&self) -> bool {
        self.join.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Observe the same loop without consuming its parent. Retain this handle
    /// after an uncertain result; repeated observation never executes again.
    pub async fn join(&mut self) -> echo_core::error::Result<()> {
        if let Some(join) = self.join.as_mut() {
            let result = join.await;
            self.join.take();
            self.join_error = result.err().map(|error| error.to_string());
        }
        if let Some(error) = self.owner.unsettled_occurrence() {
            return Err(error);
        }
        match self.join_error.as_ref() {
            Some(error) => Err(ledger_error("scheduler loop join", error)),
            None => Ok(()),
        }
    }

    /// Signal shutdown and observe its loop. An unknown callback is not a
    /// successful physical shutdown; the same caller-held parent is preserved.
    pub async fn shutdown(&mut self) -> echo_core::error::Result<()> {
        self.cancel();
        self.join().await
    }
}

#[cfg(test)]
fn memory_schedule_store() -> Arc<super::schedule_store::InMemoryScheduleStore> {
    Arc::new(super::schedule_store::InMemoryScheduleStore::new())
}

/// Definition snapshot captured at admission, as the runner encodes it.
#[cfg(test)]
fn scheduled_payload(
    task: &CronTask,
    scheduled_at: DateTime<Utc>,
    trigger: SchedulerTrigger,
) -> OccurrencePayload {
    OccurrencePayload {
        task: task.clone(),
        scheduled_at,
        trigger,
        control_revision: task.control_revision,
        host_snapshot: None,
    }
}

/// Terminal/pending status of one stored occurrence.
#[cfg(test)]
fn stored_status(
    store: &dyn ScheduleStore,
    occurrence_id: &str,
) -> Option<ScheduleOccurrenceStatus> {
    store
        .load_occurrence(occurrence_id)
        .ok()
        .flatten()
        .map(|occurrence| occurrence.status)
}

/// First stored occurrence of a runner's injected schedule store.
#[cfg(test)]
fn first_occurrence(runner: &SchedulerRunner) -> Option<ScheduleOccurrence> {
    runner
        .schedule_store()
        .occurrence_history(0, 1)
        .ok()?
        .into_iter()
        .next()
        .map(|record| record.occurrence)
}

/// Periodic scheduler that checks and fires cron tasks.
///
/// Runs a tokio background task that polls every 30 seconds.
/// Uses `last_fired` tracking to prevent double-firing.
pub struct SchedulerRunner {
    store: CronTaskStore,
    mutation_owner: SchedulerMutationOwner,
    fire_fn: OccurrenceFireFn,
    occurrence_authority: Arc<OccurrenceAuthority>,
    schedule_store: Arc<dyn ScheduleStore>,
    tasks: Arc<RwLock<Vec<CronTask>>>,
    last_fired: Arc<RwLock<LastFiredByTask>>,
    last_tick_at: Arc<RwLock<DateTime<Utc>>>,
    control_lock: Arc<Mutex<()>>,
    cancel: CancellationToken,
    /// Present only for a runner created by
    /// [`SchedulerRunner::new_with_sqlite_definitions`]; enables the row-level
    /// definition path (`compare_and_apply`, `run_once_if_current`).
    #[cfg(feature = "sqlite")]
    sqlite_definitions: Option<SqliteDefinitionStore>,
}

struct AdmittedOccurrence {
    claim: DeliveredOccurrence,
    recovered_after_owner_loss: bool,
    completion: JoinHandle<Result<SchedulerManualReceipt, SchedulerManualError>>,
}

struct CallbackSettlementOwner {
    store: CronTaskStore,
    mutation_owner: SchedulerMutationOwner,
    fire_fn: OccurrenceFireFn,
    occurrence_authority: Arc<OccurrenceAuthority>,
    tasks: Arc<RwLock<Vec<CronTask>>>,
    control_lock: Arc<Mutex<()>>,
    #[cfg(feature = "sqlite")]
    sqlite_definitions: Option<SqliteDefinitionStore>,
}

impl CallbackSettlementOwner {
    async fn run(
        self,
        claim: DeliveredOccurrence,
        recovered_after_owner_loss: bool,
    ) -> Result<SchedulerManualReceipt, SchedulerManualError> {
        let payload = claim.payload.clone();
        let callback_result = (self.fire_fn)(SchedulerInvocation {
            occurrence_id: claim.occurrence_id.clone(),
            attempt_id: claim.attempt_id.clone(),
            attempt: claim.attempt,
            task: payload.task.clone(),
            scheduled_at: payload.scheduled_at,
            trigger: payload.trigger,
            recovered_after_owner_loss,
            host_snapshot: payload.host_snapshot.clone(),
        })
        .await;
        let (outcome, result_text, callback_error) = match callback_result {
            Err(error @ echo_core::error::ReactError::ExecutionNotSettled { .. }) => {
                // Observation cannot retire the original protected physical owner.
                return Err(SchedulerManualError::claimed(
                    SchedulerManualCause::PhysicalSettlement(error),
                    &claim,
                ));
            }
            Ok(result) => (DeliveryOutcome::Completed, result, None),
            Err(error) => {
                let error_text = error.to_string();
                (
                    DeliveryOutcome::Failed,
                    format!("ERROR: {error_text}"),
                    Some(error),
                )
            }
        };
        let projection_result = {
            let store = self.store.clone();
            let owner = self.mutation_owner.clone();
            let control = Arc::clone(&self.control_lock);
            let tasks = Arc::clone(&self.tasks);
            let task = payload.task.clone();
            let result = result_text.clone();
            #[cfg(feature = "sqlite")]
            let sqlite_definitions = self.sqlite_definitions.clone();
            run_owned_mutation("last-run projection owner", async move {
                let _control = control.lock().await;
                let mut tasks = tasks.write().await;
                let projection = {
                    #[cfg(feature = "sqlite")]
                    let row_update = sqlite_definitions
                        .as_ref()
                        .map(|definitions| definitions.update_last_run(&task, &result));
                    #[cfg(feature = "sqlite")]
                    let projection = match row_update {
                        Some(update) => update.map_err(|error| {
                            echo_core::error::ReactError::Other(error.to_string())
                        }),
                        None => {
                            store
                                .update_last_run_for_task(&task, &result, Some(&owner))
                                .await
                        }
                    };
                    #[cfg(not(feature = "sqlite"))]
                    let projection = store
                        .update_last_run_for_task(&task, &result, Some(&owner))
                        .await;
                    projection
                };
                let updated = match projection {
                    Ok(LastRunUpdate::Applied(updated)) => *updated,
                    Ok(LastRunUpdate::Superseded) => return Ok(()),
                    Err(error) => {
                        if store.is_authority_poisoned() {
                            tasks.clear();
                        }
                        return Err(error);
                    }
                };
                if let Some(cached) = tasks
                    .iter_mut()
                    .find(|candidate| candidate.same_definition(&updated))
                {
                    *cached = updated;
                } else {
                    tasks.push(updated);
                }
                Ok::<(), echo_core::error::ReactError>(())
            })
            .await
        };
        let settlement_reason = match (&callback_error, &projection_result) {
            (Some(callback), Err(projection)) => Some(format!(
                "callback failed: {callback}; last-run projection failed: {projection}"
            )),
            (Some(callback), Ok(())) => Some(callback.to_string()),
            (None, Err(projection)) => Some(format!("last-run projection failed: {projection}")),
            (None, Ok(())) => None,
        };
        let settlement_result = {
            let _delivery = self.occurrence_authority.delivery_lock.lock().await;
            self.occurrence_authority
                .settle(&claim, outcome, settlement_reason)
        };

        let receipt = match settlement_result {
            Ok(receipt) => receipt,
            Err(error) => {
                let mut failure =
                    SchedulerManualError::claimed(SchedulerManualCause::Store(error), &claim);
                failure.callback_result = callback_error.is_none().then_some(result_text);
                failure.callback_error = callback_error.map(Box::new);
                failure.projection_error = projection_result.err().map(Box::new);
                return Err(failure);
            }
        };
        if let Err(error) = projection_result {
            let mut failure =
                SchedulerManualError::claimed(SchedulerManualCause::Projection(error), &claim);
            failure.callback_result = callback_error.is_none().then_some(result_text);
            failure.callback_error = callback_error.map(Box::new);
            failure.terminal_receipt = Some(Box::new(receipt));
            return Err(failure);
        }
        match callback_error {
            Some(error) => {
                let mut failure =
                    SchedulerManualError::claimed(SchedulerManualCause::Callback(error), &claim);
                failure.terminal_receipt = Some(Box::new(receipt));
                Err(failure)
            }
            None => Ok(SchedulerManualReceipt {
                occurrence: claim.captured(),
                attempt_id: claim.attempt_id,
                attempt: claim.attempt,
                result: result_text,
                terminal_receipt: receipt,
            }),
        }
    }
}

#[cfg(feature = "sqlite")]
fn sqlite_definition_mode_rejection() -> echo_core::error::ReactError {
    echo_core::error::ReactError::Other(
        "row-level sqlite definition mode requires SchedulerRunner::compare_and_apply".into(),
    )
}

/// Caller-observed definition identity checked before a manual admission.
///
/// Only the sqlite definition mode constructs it; in other builds the type is
/// still named by `admit_manual` but never instantiated.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExpectedManualDefinition {
    id: String,
    generation: String,
    control_revision: u64,
}

impl SchedulerRunner {
    /// Create a scheduler with the source-compatible task-only callback.
    ///
    /// The callback still uses the canonical durable occurrence ledger, but it
    /// cannot observe the stable idempotency identity. New integrations that
    /// perform external effects should use
    /// [`Self::new_with_occurrence_context`].
    pub async fn new(
        store: CronTaskStore,
        cancel: CancellationToken,
        fire_fn: FireFn,
    ) -> echo_core::error::Result<Self> {
        let occurrence_fire_fn: OccurrenceFireFn =
            Arc::new(move |invocation| (fire_fn)(invocation.task));
        Self::new_with_occurrence_context(store, cancel, occurrence_fire_fn).await
    }

    /// Create a scheduler whose callback can make external effects idempotent.
    ///
    /// Occurrences stay process-local here: an embedding that needs restart
    /// recovery injects its own store with
    /// [`Self::new_with_schedule_store`]. Claims definition mutation ownership
    /// before loading the task cache.
    pub async fn new_with_occurrence_context(
        store: CronTaskStore,
        cancel: CancellationToken,
        fire_fn: OccurrenceFireFn,
    ) -> echo_core::error::Result<Self> {
        let schedule_store: Arc<dyn ScheduleStore> =
            Arc::new(super::schedule_store::InMemoryScheduleStore::new());
        Self::new_with_schedule_store(store, cancel, fire_fn, schedule_store).await
    }

    /// Create a scheduler whose occurrence authority is the injected business
    /// store.
    ///
    /// Admission, claims, settlement and restart recovery all go through
    /// `schedule_store`; no occurrence journal, checkpoint or watermark file is
    /// opened. The store must be durable if the host wants occurrences to survive
    /// a restart.
    pub async fn new_with_schedule_store(
        store: CronTaskStore,
        cancel: CancellationToken,
        fire_fn: OccurrenceFireFn,
        schedule_store: Arc<dyn ScheduleStore>,
    ) -> echo_core::error::Result<Self> {
        let (mutation_owner, tasks) = store.claim_runner().await?;
        let occurrence_authority = OccurrenceAuthority::open(schedule_store.clone());
        let runner = Self {
            store,
            mutation_owner,
            fire_fn,
            occurrence_authority,
            schedule_store,
            tasks: Arc::new(RwLock::new(tasks)),
            last_fired: Arc::new(RwLock::new(HashMap::new())),
            last_tick_at: Arc::new(RwLock::new(Utc::now())),
            control_lock: Arc::new(Mutex::new(())),
            cancel,
            #[cfg(feature = "sqlite")]
            sqlite_definitions: None,
        };
        runner.recover_schedules_at_startup().await?;
        Ok(runner)
    }

    /// Create a scheduler with the task-only callback and an injected store.
    pub async fn new_with_store(
        store: CronTaskStore,
        cancel: CancellationToken,
        fire_fn: FireFn,
        schedule_store: Arc<dyn ScheduleStore>,
    ) -> echo_core::error::Result<Self> {
        let occurrence_fire_fn: OccurrenceFireFn =
            Arc::new(move |invocation| (fire_fn)(invocation.task));
        Self::new_with_schedule_store(store, cancel, occurrence_fire_fn, schedule_store).await
    }

    /// Create a scheduler whose definitions are authoritative schedule rows.
    ///
    /// Available only with the `sqlite` feature. Definition writes must go
    /// through [`Self::compare_and_apply`]; the legacy `add_task`/`edit_task`/
    /// `set_status`/`remove_task_exact` entry points reject in this mode. The
    /// optional `host` is called inside occurrence admission transactions.
    #[cfg(feature = "sqlite")]
    pub async fn new_with_sqlite_definitions(
        store: SqliteScheduleStore,
        cancel: CancellationToken,
        fire_fn: OccurrenceFireFn,
        host: Option<Arc<dyn ScheduleAdmissionHost>>,
    ) -> echo_core::error::Result<Self> {
        let database = store.database().clone();
        let scope_id = store.scope_id().to_string();
        let definitions =
            SqliteDefinitionStore::open_with_tables(&database, scope_id, store.tables)?;
        let mut cron_store = CronTaskStore::from_store(Arc::new(definitions.clone()));
        // `with_path` shares mutation ownership/health by path. Every
        // in-memory SQLite database reports the same ":memory:" path, so
        // anchoring those would make unrelated in-memory runners look like
        // handles of one authority. Only real file databases get the anchor;
        // in-memory stores keep the per-backend health from `from_store`.
        if database.path() != std::path::Path::new(":memory:") {
            cron_store = cron_store.with_path(database.path().to_path_buf());
        }
        let store = store.with_authoritative_definitions();
        let store = match host {
            Some(host) => store.with_admission_host(host),
            None => store,
        };
        let schedule_store: Arc<dyn ScheduleStore> = Arc::new(store);
        let mut runner =
            Self::new_with_schedule_store(cron_store, cancel, fire_fn, schedule_store).await?;
        runner.sqlite_definitions = Some(definitions);
        Ok(runner)
    }

    /// Apply one versioned definition change in a single SQLite transaction.
    ///
    /// The optional `apply` callback runs inside that transaction and may
    /// change host-owned rows in the same database. Its `before`/`proposed`
    /// arguments are `None` for create (`before`) and retire (`proposed`).
    /// Returning `Err` rolls back the definition row, content and host writes.
    /// The runner cache is updated only after a confirmed commit, and an
    /// unobserved commit outcome poisons the authority until `reload()`.
    ///
    /// Returns [`DefinitionError::Unsupported`] for a runner created with an
    /// old constructor (no authoritative row-level definition mode).
    #[cfg(feature = "sqlite")]
    pub async fn compare_and_apply<T, H>(
        &self,
        change: DefinitionChange,
        cancel: CancellationToken,
        apply: H,
    ) -> Result<DefinitionReceipt<T>, DefinitionError>
    where
        T: Send + 'static,
        H: FnOnce(
                &echo_state::sqlite::rusqlite::Transaction<'_>,
                &str,
                Option<&CronTask>,
                Option<&CronTask>,
            ) -> Result<(HostChange, T), DefinitionError>
            + Send
            + 'static,
    {
        let definitions = self
            .sqlite_definitions
            .as_ref()
            .ok_or(DefinitionError::Unsupported)?;
        if cancel.is_cancelled() {
            return Err(DefinitionError::Closed);
        }
        let _control = self.control_lock.lock().await;
        if cancel.is_cancelled() {
            return Err(DefinitionError::Closed);
        }
        let receipt = match definitions.compare_and_apply(change, &cancel, apply) {
            Ok(receipt) => receipt,
            Err(error) => {
                if matches!(error, DefinitionError::CommitOutcomeUnknown(_)) {
                    // The write may have committed; block ticks/manual admission
                    // and discard the stale cache until `reload()` re-reads.
                    let _ = self.store.poison_authority(format!(
                        "sqlite definition change outcome unknown: {error}"
                    ));
                    self.tasks.write().await.clear();
                    self.last_fired.write().await.clear();
                }
                return Err(error);
            }
        };
        if receipt.changed {
            {
                let mut tasks = self.tasks.write().await;
                match receipt.current.as_ref() {
                    Some(current) => {
                        if let Some(cached) = tasks.iter_mut().find(|task| task.id == current.id) {
                            *cached = current.clone();
                        } else {
                            tasks.push(current.clone());
                        }
                    }
                    None => {
                        if let Some(previous) = receipt.previous.as_ref() {
                            tasks.retain(|task| task.id != previous.id);
                        }
                    }
                }
            }
            if receipt.current.is_none()
                && let Some(previous) = receipt.previous.as_ref()
            {
                self.last_fired.write().await.remove(&previous.id);
            }
        }
        Ok(receipt)
    }

    /// Occurrence business store this runner was created with.
    ///
    /// Exposed so an embedding can inspect the durable occurrence/attempt rows
    /// (bounded history, receipts) without owning a second scheduler.
    pub fn schedule_store(&self) -> Arc<dyn ScheduleStore> {
        self.schedule_store.clone()
    }

    /// Project every current definition into the schedule business rows and
    /// advance due rows that were missed while the process was down.
    ///
    /// The original missed-run policy is unchanged: a plan time that elapsed
    /// while the scheduler was not running is *not* replayed. The due index is
    /// therefore advanced, not fired. Unsettled occurrences are recovered
    /// separately by [`Self::drain_pending`] on the first loop pass.
    async fn recover_schedules_at_startup(&self) -> echo_core::error::Result<()> {
        let now = Utc::now();
        let tasks = self.tasks.read().await.clone();
        for task in &tasks {
            let next_due = task.next_run_after(&now);
            self.occurrence_authority
                .sync_schedule(task, next_due)
                .map_err(echo_core::error::ReactError::from)?;
        }
        let due = self
            .schedule_store
            .due_schedules(now, SCHEDULER_RECOVERY_SCAN_LIMIT)
            .map_err(echo_core::error::ReactError::from)?;
        for config in due {
            info!(
                schedule_id = %config.schedule_id,
                next_due_at = ?config.next_due_at,
                "Scheduler schedule was due while the process was not running; missed run is not replayed"
            );
        }
        Ok(())
    }

    // Construct exactly one retained execution after original durable admission.
    fn start_admitted_callback(
        &self,
        claim: DeliveredOccurrence,
        recovered_after_owner_loss: bool,
    ) -> Result<AdmittedOccurrence, SchedulerManualError> {
        let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
            SchedulerManualError::claimed(
                SchedulerManualCause::Authority(ledger_error("callback owner runtime", error)),
                &claim,
            )
        })?;
        let owner = CallbackSettlementOwner {
            store: self.store.clone(),
            mutation_owner: self.mutation_owner.clone(),
            fire_fn: self.fire_fn.clone(),
            occurrence_authority: self.occurrence_authority.clone(),
            tasks: self.tasks.clone(),
            control_lock: self.control_lock.clone(),
            #[cfg(feature = "sqlite")]
            sqlite_definitions: self.sqlite_definitions.clone(),
        };
        self.occurrence_authority
            .begin_effect(&claim)
            .map_err(|error| {
                SchedulerManualError::claimed(SchedulerManualCause::Store(error), &claim)
            })?;
        let owned_claim = claim.clone();
        let completion =
            runtime.spawn(async move { owner.run(owned_claim, recovered_after_owner_loss).await });
        Ok(AdmittedOccurrence {
            claim,
            recovered_after_owner_loss,
            completion,
        })
    }

    fn unsettled_occurrence(&self) -> Option<echo_core::error::ReactError> {
        self.schedule_store
            .in_flight_claims(1)
            .ok()
            .and_then(|claims| {
                claims
                    .first()
                    .map(|claim| echo_core::error::ReactError::ExecutionNotSettled {
                        run_id: claim.occurrence.occurrence_id.clone(),
                        execution_id: Some(claim.attempt_id.clone()),
                    })
            })
    }

    /// Spawn the existing loop and return its explicit parent owner. Keep the
    /// handle when join/shutdown reports unresolved physical callbacks.
    pub fn spawn(self: Arc<Self>) -> SchedulerHandle {
        let cancel = self.cancel.clone();
        let owner = self.clone();
        let join = tokio::spawn(async move {
            self.run_loop().await;
        });
        SchedulerHandle {
            cancel,
            join: Some(join),
            join_error: None,
            owner,
        }
    }

    /// Main loop: tick every 30 seconds, checking and firing due tasks.
    async fn run_loop(&self) {
        info!("Scheduler runner started (30s tick interval)");
        if let Err(error) = self.drain_pending(None).await {
            warn!(%error, "Failed to replay pending scheduler occurrences");
        }
        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    info!("Scheduler runner cancelled");
                    return;
                }
                _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                    if let Err(error) = self.drain_pending(None).await {
                        warn!(%error, "Failed to retry pending scheduler occurrences");
                    }
                    self.tick().await;
                }
            }
        }
    }

    /// Single tick: check all enabled tasks and fire those that are due.
    async fn tick(&self) {
        let now = Utc::now();
        self.tick_at(now).await;
    }

    async fn tick_at(&self, now: DateTime<Utc>) {
        if let Err(error) = self.store.check_authority() {
            warn!(%error, "Scheduler definition authority is unavailable; tick blocked");
            return;
        }
        let window_start = *self.last_tick_at.read().await;
        let tasks = self.tasks.read().await;

        let mut to_fire: Vec<ScheduledOccurrence> = Vec::new();
        let last_fired = self.last_fired.read().await;

        for task in tasks.iter() {
            if task.status != CronTaskStatus::Enabled {
                continue;
            }
            if let Some(next) = task.next_run_after(&window_start) {
                // Check if next_run is within the window
                if next <= now {
                    // The in-process reservation is made only after durable
                    // admission or an explicit control-gate suppression.
                    if let Some((definition_id, last)) = last_fired.get(&task.id)
                        && definition_id == definition_identity(task)
                        && *last == next
                    {
                        debug!(task = %task.name, "Skipping double-fire");
                        continue;
                    }
                    to_fire.push(ScheduledOccurrence {
                        task: task.clone(),
                        scheduled_at: next,
                    });
                }
            }
        }
        drop(tasks);
        drop(last_fired);

        // Persist the whole due set before awaiting any callback. A hung
        // callback cannot prevent later tasks in the same tick from reaching
        // the journal, and an interrupted admission leaves the window open.
        let mut failed_admission = false;
        let mut admitted = Vec::new();
        for occurrence in to_fire {
            let identity = (
                definition_identity(&occurrence.task).to_string(),
                occurrence.scheduled_at,
            );
            let task_id = occurrence.task.id.clone();
            match self.enqueue_scheduled(&occurrence).await {
                Ok(occurrence_id) => {
                    let _control = self.control_lock.lock().await;
                    let still_present = self
                        .tasks
                        .read()
                        .await
                        .iter()
                        .any(|task| task.id == task_id);
                    if still_present {
                        self.last_fired.write().await.insert(task_id, identity);
                    } else {
                        self.last_fired.write().await.remove(&task_id);
                    }
                    if let Some(occurrence_id) = occurrence_id {
                        admitted.push(occurrence_id);
                    }
                }
                Err(error) => {
                    warn!(%error, "Failed to persist scheduled occurrence");
                    failed_admission = true;
                }
            }
        }
        if !failed_admission {
            let mut last_tick_at = self.last_tick_at.write().await;
            if *last_tick_at < now {
                *last_tick_at = now;
            }
        }

        for result in futures::future::join_all(
            admitted
                .iter()
                .map(|id| self.drain_pending(Some(id.as_str()))),
        )
        .await
        {
            if let Err(error) = result {
                warn!(%error, "Failed to deliver scheduled occurrence");
            }
        }
    }

    async fn enqueue_scheduled(
        &self,
        occurrence: &ScheduledOccurrence,
    ) -> echo_core::error::Result<Option<String>> {
        self.store.check_authority()?;
        let occurrence_id = scheduled_occurrence_id(
            &occurrence.task.id,
            definition_identity(&occurrence.task),
            occurrence.scheduled_at,
        );
        let payload = OccurrencePayload {
            task: occurrence.task.clone(),
            scheduled_at: occurrence.scheduled_at,
            trigger: SchedulerTrigger::Scheduled,
            control_revision: occurrence.task.control_revision,
            host_snapshot: None,
        };
        {
            let _delivery = self.occurrence_authority.delivery_lock.lock().await;
            let _control = self.control_lock.lock().await;
            self.store.check_authority()?;
            let tasks = self.tasks.read().await;
            let current = tasks.iter().any(|candidate| {
                candidate.same_definition(&occurrence.task)
                    && candidate.status == CronTaskStatus::Enabled
                    && candidate.control_revision == occurrence.task.control_revision
            });
            if !current {
                debug!(
                    task_id = %occurrence.task.id,
                    scheduled_at = %occurrence.scheduled_at,
                    "Skipping occurrence disabled or removed before durable admission"
                );
                return Ok(None);
            };
            let inserted = self
                .occurrence_authority
                .enqueue_if_absent(&occurrence_id, payload)?;
            if !inserted
                && self
                    .occurrence_authority
                    .is_terminal(&occurrence_id)
                    .map_err(echo_core::error::ReactError::from)?
            {
                // The trigger slot already settled; never run it again.
                return Ok(None);
            }
        }
        Ok(Some(occurrence_id))
    }

    async fn drain_pending(
        &self,
        target_occurrence_id: Option<&str>,
    ) -> echo_core::error::Result<Option<String>> {
        self.drain_pending_with_admitted(target_occurrence_id, None)
            .await
            .map(|receipt| receipt.map(|receipt| receipt.result))
            .map_err(SchedulerManualError::into_react)
    }

    async fn drain_pending_with_admitted(
        &self,
        target_occurrence_id: Option<&str>,
        mut admitted: Option<AdmittedOccurrence>,
    ) -> Result<Option<SchedulerManualReceipt>, SchedulerManualError> {
        loop {
            // New-admission gates cannot short-circuit an original owner
            // which already durably started its effect. Its result/projection
            // retains the existing post-closure error policy.
            if admitted.is_none() {
                self.store.check_authority().map_err(|error| {
                    SchedulerManualError::before(SchedulerManualCause::Authority(error))
                })?;
                if self.cancel.is_cancelled() {
                    return Err(SchedulerManualError::before(SchedulerManualCause::Closed));
                }
            }
            let admitted = if let Some(admitted) = admitted.take() {
                admitted
            } else {
                let _delivery = self.occurrence_authority.delivery_lock.lock().await;
                if let Some(target) = target_occurrence_id {
                    let target_terminal = self
                        .occurrence_authority
                        .is_terminal(target)
                        .map_err(SchedulerManualError::store)?;
                    let target_in_flight = self
                        .occurrence_authority
                        .in_flight(target)
                        .map_err(SchedulerManualError::store)?;
                    if target_terminal || target_in_flight {
                        return Ok(None);
                    }
                }
                let Some((claim, recovered_after_owner_loss)) =
                    self.occurrence_authority.claim_next()?
                else {
                    return Ok(None);
                };
                let occurrence_id = claim.occurrence_id.clone();
                let is_target = target_occurrence_id == Some(occurrence_id.as_str());
                let payload = claim.payload.clone();
                // Durable effect admission is the linearization point relative
                // to disable/remove. A replay whose prior effect already began
                // stays admitted even when the definition was later removed.
                let _control = self.control_lock.lock().await;
                self.store.check_authority().map_err(|error| {
                    SchedulerManualError::claimed(SchedulerManualCause::Authority(error), &claim)
                })?;
                if self.cancel.is_cancelled() {
                    return Err(SchedulerManualError::claimed(
                        SchedulerManualCause::Closed,
                        &claim,
                    ));
                }
                let current = self.tasks.read().await.iter().any(|candidate| {
                    candidate.same_definition(&payload.task)
                        && candidate.status == CronTaskStatus::Enabled
                        && candidate.control_revision == payload.control_revision
                });
                if !current && !recovered_after_owner_loss {
                    self.occurrence_authority
                        .settle(
                            &claim,
                            DeliveryOutcome::Dropped,
                            Some(
                                "task definition was disabled or removed before callback admission"
                                    .into(),
                            ),
                        )
                        .map_err(|error| {
                            SchedulerManualError::claimed(
                                SchedulerManualCause::Store(error),
                                &claim,
                            )
                        })?;
                    if is_target {
                        return Err(SchedulerManualError::claimed(
                            SchedulerManualCause::Internal(echo_core::error::ReactError::Other(
                                format!(
                                    "Scheduler occurrence '{occurrence_id}' was withdrawn before admission"
                                ),
                            )),
                            &claim,
                        ));
                    }
                    continue;
                }
                self.start_admitted_callback(claim, recovered_after_owner_loss)?
            };
            let AdmittedOccurrence {
                claim,
                recovered_after_owner_loss,
                completion,
            } = admitted;
            let occurrence_id = claim.occurrence_id.clone();
            let is_target = target_occurrence_id == Some(occurrence_id.as_str());
            let payload = claim.payload.clone();

            info!(
                task_id = %payload.task.id,
                task_name = %payload.task.name,
                %occurrence_id,
                attempt_id = %claim.attempt_id,
                attempt = claim.attempt,
                recovered_after_owner_loss,
                "Firing cron task"
            );
            let result = completion.await.unwrap_or_else(|_| {
                Err(SchedulerManualError::claimed(
                    SchedulerManualCause::PhysicalSettlement(
                        echo_core::error::ReactError::ExecutionNotSettled {
                            run_id: claim.occurrence_id.clone(),
                            execution_id: Some(claim.attempt_id.clone()),
                        },
                    ),
                    &claim,
                ))
            });
            match result {
                Ok(result) => {
                    info!(task = %payload.task.name, %occurrence_id, "Cron task completed");
                    if is_target {
                        return Ok(Some(result));
                    }
                }
                Err(error) => {
                    if matches!(
                        error.cause.as_ref(),
                        SchedulerManualCause::PhysicalSettlement(_)
                    ) {
                        warn!(task = %payload.task.name, %occurrence_id, %error, "Cron callback physical settlement is unknown");
                    } else {
                        warn!(task = %payload.task.name, %occurrence_id, %error, "Cron task failed");
                    }
                    if is_target {
                        return Err(error);
                    }
                }
            }
        }
    }

    /// Drive one captured occurrence through the production admission path.
    #[cfg(test)]
    async fn fire_task(&self, occurrence: ScheduledOccurrence) -> echo_core::error::Result<()> {
        if let Some(occurrence_id) = self.enqueue_scheduled(&occurrence).await? {
            let _ = self.drain_pending(Some(occurrence_id.as_str())).await?;
        }
        Ok(())
    }

    // ── Management API ────────────────────────────────────────────

    /// Read a bounded occurrence page from the injected schedule store.
    ///
    /// `None` selects the 128-record default; an explicit limit must be 1..=512.
    /// The page is a frozen snapshot of current occurrence rows: no claim,
    /// reconciliation or replay is driven by reading it.
    pub fn read_occurrence_history(
        &self,
        cursor: Option<SchedulerHistoryCursor>,
        limit: Option<usize>,
    ) -> Result<SchedulerHistoryPage, SchedulerHistoryReadError> {
        let limit = limit.unwrap_or(SCHEDULER_HISTORY_DEFAULT_LIMIT);
        if limit == 0 || limit > SCHEDULER_HISTORY_MAX_LIMIT {
            return Err(SchedulerHistoryReadError::InvalidLimit { limit });
        }
        let identity = self.schedule_store.store_identity();
        let last = self
            .schedule_store
            .history_snapshot()
            .map_err(SchedulerHistoryReadError::Store)?;
        let cursor = cursor.unwrap_or(SchedulerHistoryCursor {
            store_identity: identity.clone(),
            retained_floor: 0,
            snapshot_end_sequence: last,
            after_sequence: 0,
        });
        if cursor.store_identity != identity {
            return Err(SchedulerHistoryReadError::StoreMismatch { current: identity });
        }
        if cursor.retained_floor != 0
            || cursor.after_sequence > cursor.snapshot_end_sequence
            || cursor.snapshot_end_sequence > last
        {
            return Err(SchedulerHistoryReadError::InvalidCursor);
        }
        let records = self
            .schedule_store
            .occurrence_history(cursor.after_sequence, limit)
            .map_err(SchedulerHistoryReadError::Store)?;
        let mut after = cursor.after_sequence;
        let mut events = Vec::with_capacity(limit);
        for record in records {
            if record.sequence > cursor.snapshot_end_sequence {
                break;
            }
            if record.sequence <= after {
                // A page must advance strictly; anything else is a broken cursor.
                return Err(SchedulerHistoryReadError::InvalidCursor);
            }
            after = record.sequence;
            let payload: OccurrencePayload =
                serde_json::from_value(record.occurrence.payload.clone()).map_err(|error| {
                    SchedulerHistoryReadError::Store(ScheduleStoreError::Backend(format!(
                        "occurrence '{}' payload is not a scheduler definition: {error}",
                        record.occurrence.occurrence_id
                    )))
                })?;
            events.push(SchedulerHistoryRecord {
                batch_id: record.occurrence.occurrence_id.clone(),
                sequence: record.sequence,
                event: DeliveryEvent::Persisted {
                    envelope: DeliveryEnvelope {
                        message_id: record.occurrence.occurrence_id.clone(),
                        route: record.occurrence.schedule_id.clone(),
                        payload: payload.into(),
                        metadata: Default::default(),
                        correlation_id: None,
                        causation_id: None,
                    },
                    persisted_at: record.occurrence.scheduled_at,
                },
            });
        }
        let next_cursor =
            (after < cursor.snapshot_end_sequence).then_some(SchedulerHistoryCursor {
                after_sequence: after,
                ..cursor.clone()
            });
        Ok(SchedulerHistoryPage {
            store_identity: identity,
            retained_floor: 0,
            snapshot_end_sequence: cursor.snapshot_end_sequence,
            events,
            next_cursor,
        })
    }

    /// Atomically edit the captured definition without overwriting current status.
    /// An admitted callback keeps its old snapshot; only later admission sees the edit.
    pub async fn edit_task(
        &self,
        expected: CronTask,
        edit: CronTaskEdit,
    ) -> Result<CronTask, SchedulerEditError> {
        #[cfg(feature = "sqlite")]
        if self.sqlite_definitions.is_some() {
            return Err(SchedulerEditError::NotCommitted(
                sqlite_definition_mode_rejection(),
            ));
        }
        tokio::runtime::Handle::try_current().map_err(|error| {
            SchedulerEditError::AuthorityUnavailable(ledger_error("edit runtime", error))
        })?;
        let store = self.store.clone();
        let owner = self.mutation_owner.clone();
        let control = Arc::clone(&self.control_lock);
        let tasks = Arc::clone(&self.tasks);
        let cancel = self.cancel.clone();
        run_owned_mutation("edit scheduler task owner", async move {
            // Nest the typed edit result inside the original owned operation.
            // Cancelling the observer does not cancel a possibly committed write.
            let result = async {
                let _control = control.lock().await;
                if cancel.is_cancelled() {
                    return Err(SchedulerEditError::Closed);
                }
                let mut tasks = tasks.write().await;
                match store.edit_owned(&expected, edit, &owner).await {
                    Ok(committed) => {
                        if let Some(cached) = tasks.iter_mut().find(|task| task.id == committed.id)
                        {
                            *cached = committed.clone();
                        } else {
                            tasks.push(committed.clone());
                        }
                        Ok(committed)
                    }
                    Err(error) => {
                        if store.is_authority_poisoned() {
                            tasks.clear();
                        }
                        Err(error)
                    }
                }
            }
            .await;
            Ok::<_, echo_core::error::ReactError>(result)
        })
        .await
        .map_err(SchedulerEditError::CommitOutcomeUnknown)?
    }

    /// Add a new cron task and persist it.
    pub async fn add_task(&self, task: CronTask) -> echo_core::error::Result<()> {
        #[cfg(feature = "sqlite")]
        if self.sqlite_definitions.is_some() {
            return Err(sqlite_definition_mode_rejection());
        }
        let store = self.store.clone();
        let owner = self.mutation_owner.clone();
        let control = Arc::clone(&self.control_lock);
        let tasks = Arc::clone(&self.tasks);
        run_owned_mutation("add scheduler task owner", async move {
            let _control = control.lock().await;
            let mut tasks = tasks.write().await;
            match store.add_owned(task, &owner).await {
                Ok(stored) => {
                    tasks.push(stored);
                    Ok(())
                }
                Err(error) => {
                    if store.is_authority_poisoned() {
                        tasks.clear();
                    }
                    Err(error)
                }
            }
        })
        .await
    }

    /// Remove a cron task by its unique ID.
    pub async fn remove_task(&self, id: &str) -> echo_core::error::Result<bool> {
        self.remove_task_exact(id).await
    }

    /// Remove exactly one cron task by its complete ID.
    pub async fn remove_task_exact(&self, id: &str) -> echo_core::error::Result<bool> {
        #[cfg(feature = "sqlite")]
        if self.sqlite_definitions.is_some() {
            return Err(sqlite_definition_mode_rejection());
        }
        let id = id.to_string();
        let store = self.store.clone();
        let owner = self.mutation_owner.clone();
        let control = Arc::clone(&self.control_lock);
        let tasks = Arc::clone(&self.tasks);
        let last_fired = Arc::clone(&self.last_fired);
        let authority = Arc::clone(&self.occurrence_authority);
        run_owned_mutation("remove scheduler task owner", async move {
            let _control = control.lock().await;
            let mut tasks = tasks.write().await;
            match store.remove_with_snapshot(&id, Some(&owner)).await {
                Ok(Some(committed)) => {
                    *tasks = committed;
                    last_fired.write().await.remove(&id);
                    // The schedule row and admitted occurrences stay: dropping
                    // them would orphan the history this identity already owns.
                    let _ = &authority;
                    Ok(true)
                }
                Ok(None) => Ok(false),
                Err(error) => {
                    if store.is_authority_poisoned() {
                        tasks.clear();
                    }
                    Err(error)
                }
            }
        })
        .await
    }

    /// Enable or disable a task.
    pub async fn set_status(
        &self,
        id: &str,
        status: CronTaskStatus,
    ) -> echo_core::error::Result<bool> {
        #[cfg(feature = "sqlite")]
        if self.sqlite_definitions.is_some() {
            return Err(sqlite_definition_mode_rejection());
        }
        let id = id.to_string();
        let store = self.store.clone();
        let owner = self.mutation_owner.clone();
        let control = Arc::clone(&self.control_lock);
        let tasks = Arc::clone(&self.tasks);
        run_owned_mutation("status scheduler task owner", async move {
            let _control = control.lock().await;
            let mut tasks = tasks.write().await;
            match store
                .set_status_with_snapshot(&id, status, Some(&owner))
                .await
            {
                Ok(Some(committed)) => {
                    *tasks = committed;
                    Ok(true)
                }
                Ok(None) => Ok(false),
                Err(error) => {
                    if store.is_authority_poisoned() {
                        tasks.clear();
                    }
                    Err(error)
                }
            }
        })
        .await
    }

    /// List all cron tasks.
    pub async fn list_tasks(&self) -> Vec<CronTask> {
        let _control = self.control_lock.lock().await;
        self.tasks.read().await.clone()
    }

    /// Manually fire a task immediately (bypassing schedule).
    pub async fn run_once(&self, id: &str) -> echo_core::error::Result<String> {
        self.run_once_with_receipt(id)
            .await
            .map(|receipt| receipt.result)
            .map_err(SchedulerManualError::into_react)
    }

    /// Observe the same original admission and callback owner with typed identity.
    /// A failed or unknown observation is not permission to repeat the manual run.
    pub async fn run_once_with_receipt(
        &self,
        id: &str,
    ) -> Result<SchedulerManualReceipt, SchedulerManualError> {
        self.run_once_inner(id, None).await
    }

    /// Manually trigger one task only if its current definition still matches
    /// the caller's observed identity (`id`, generation, control revision).
    ///
    /// The identity is checked inside the same `control_lock` that serializes
    /// definition changes and manual admission, before any occurrence is
    /// persisted. A mismatch returns the typed `DefinitionConflict` cause with
    /// zero side effects; everything after admission matches
    /// [`Self::run_once_with_receipt`].
    #[cfg(feature = "sqlite")]
    pub async fn run_once_if_current(
        &self,
        expected: ExpectedDefinition,
    ) -> Result<SchedulerManualReceipt, SchedulerManualError> {
        let id = expected.id.clone();
        let expected = ExpectedManualDefinition {
            id: expected.id,
            generation: expected.generation,
            control_revision: expected.control_revision,
        };
        self.run_once_inner(&id, Some(expected)).await
    }

    async fn run_once_inner(
        &self,
        id: &str,
        expected: Option<ExpectedManualDefinition>,
    ) -> Result<SchedulerManualReceipt, SchedulerManualError> {
        let requested_at = Utc::now();
        loop {
            if self.cancel.is_cancelled() {
                return Err(SchedulerManualError::before(SchedulerManualCause::Closed));
            }
            if let Some((occurrence_id, admitted)) = self
                .admit_manual(id, requested_at, expected.as_ref())
                .await?
            {
                let claim = admitted.claim.clone();
                return self
                    .drain_pending_with_admitted(Some(&occurrence_id), Some(admitted))
                    .await?
                    .ok_or_else(|| {
                        SchedulerManualError::claimed(
                            SchedulerManualCause::Internal(ledger_error(
                                "manual run",
                                "admitted callback did not settle",
                            )),
                            &claim,
                        )
                    });
            }
            // Older unstarted work owns the FIFO frontier. Drive it before
            // persisting this manual occurrence so caller cancellation cannot
            // leave a surprise unadmitted manual run behind.
            self.drain_pending_with_admitted(None, None).await?;
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
                _ = self.cancel.cancelled() => {
                    return Err(SchedulerManualError::before(SchedulerManualCause::Closed));
                }
            }
        }
    }

    async fn admit_manual(
        &self,
        id: &str,
        requested_at: DateTime<Utc>,
        expected: Option<&ExpectedManualDefinition>,
    ) -> Result<Option<(String, AdmittedOccurrence)>, SchedulerManualError> {
        self.store.check_authority().map_err(|error| {
            SchedulerManualError::before(SchedulerManualCause::Authority(error))
        })?;
        let _delivery = self.occurrence_authority.delivery_lock.lock().await;
        let _control = self.control_lock.lock().await;
        self.store.check_authority().map_err(|error| {
            SchedulerManualError::before(SchedulerManualCause::Authority(error))
        })?;
        let tasks = self.tasks.read().await;
        let task = tasks
            .iter()
            .find(|task| task.id == id)
            .cloned()
            .ok_or_else(|| SchedulerManualError::before(SchedulerManualCause::NotFound))?;
        if task.status != CronTaskStatus::Enabled {
            return Err(SchedulerManualError::before(SchedulerManualCause::Disabled));
        }
        if let Some(expected) = expected
            && (expected.id != task.id
                || expected.generation != definition_generation(&task)
                || expected.control_revision != task.control_revision)
        {
            return Err(SchedulerManualError::before(
                SchedulerManualCause::DefinitionConflict,
            ));
        }
        if self.cancel.is_cancelled() {
            return Err(SchedulerManualError::before(SchedulerManualCause::Closed));
        }
        // A manual run may be queued behind running effects, but never ahead of
        // an unexplored backlog.
        let can_admit = self
            .occurrence_authority
            .frontier_all_started()
            .map_err(SchedulerManualError::store)?;
        if !can_admit {
            return Ok(None);
        }
        let payload = OccurrencePayload {
            control_revision: task.control_revision,
            task,
            scheduled_at: requested_at,
            trigger: SchedulerTrigger::Manual,
            host_snapshot: None,
        };
        let occurrence_id = self
            .occurrence_authority
            .enqueue_generated_manual(payload.clone())?;
        let captured = SchedulerOccurrenceRef::captured(&occurrence_id, &payload);
        let (claim, recovered_after_owner_loss) = self
            .occurrence_authority
            .claim_next()
            .map_err(|mut error| {
                if error.occurrence.is_none() {
                    error.occurrence = Some(Box::new(captured.clone()));
                }
                error
            })?
            .ok_or_else(|| SchedulerManualError {
                occurrence: Some(Box::new(captured)),
                ..SchedulerManualError::before(SchedulerManualCause::Internal(ledger_error(
                    "manual run",
                    "admitted occurrence has no claim",
                )))
            })?;
        if claim.occurrence_id != occurrence_id {
            return Err(SchedulerManualError::claimed(
                SchedulerManualCause::Internal(ledger_error(
                    "manual run",
                    "a previous unstarted occurrence crossed manual admission",
                )),
                &claim,
            ));
        }
        let admitted = self.start_admitted_callback(claim, recovered_after_owner_loss)?;
        Ok(Some((occurrence_id, admitted)))
    }

    /// Reload tasks from the store.
    pub async fn reload(&self) -> echo_core::error::Result<usize> {
        let _control = self.control_lock.lock().await;
        self.refresh_cache().await
    }

    async fn refresh_cache(&self) -> echo_core::error::Result<usize> {
        let tasks = self.store.recover_authority().await?;
        let count = tasks.len();
        let ids = tasks
            .iter()
            .map(|task| task.id.clone())
            .collect::<HashSet<_>>();
        // Keep the schedule/due projection in step with the definition authority;
        // occurrences are never rebuilt from history here.
        let now = Utc::now();
        for task in &tasks {
            let next_due = task.next_run_after(&now);
            self.occurrence_authority
                .sync_schedule(task, next_due)
                .map_err(echo_core::error::ReactError::from)?;
        }
        let mut current = self.tasks.write().await;
        self.last_fired
            .write()
            .await
            .retain(|id, _| ids.contains(id.as_str()));
        *current = tasks;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;
    async fn current_task(
        runner: &SchedulerRunner,
        id: &str,
    ) -> echo_core::error::Result<CronTask> {
        runner
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == id)
            .ok_or_else(|| {
                echo_core::error::ReactError::Other(format!("current cron task '{id}' is missing"))
            })
    }

    #[tokio::test]
    async fn interrupted_recovery_preserves_admission_after_definition_withdrawal()
    -> echo_core::error::Result<()> {
        for remove in [false, true] {
            let temp = tempfile::tempdir()?;
            let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
            let schedule_store = memory_schedule_store();
            let calls = Arc::new(AtomicUsize::new(0));
            let expected_id = "original-occurrence";
            let calls_for_fn = Arc::clone(&calls);
            let fire_fn: OccurrenceFireFn = Arc::new(move |invocation| {
                assert_eq!(invocation.occurrence_id, expected_id);
                assert!(invocation.recovered_after_owner_loss);
                assert_eq!(invocation.attempt, 2);
                calls_for_fn.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok("replayed".into()) })
            });
            let runner = SchedulerRunner::new_with_schedule_store(
                store.clone(),
                CancellationToken::new(),
                Arc::clone(&fire_fn),
                schedule_store.clone(),
            )
            .await?;
            let task = CronTask::new("恢复", "* * * * *", "run");
            runner.add_task(task.clone()).await?;
            let task = current_task(&runner, &task.id).await?;
            runner.occurrence_authority.enqueue_if_absent(
                expected_id,
                scheduled_payload(&task, Utc::now(), SchedulerTrigger::Manual),
            )?;
            // One prior attempt started its effect and lost its owner without
            // settling; recovery releases it explicitly and the reopened runner
            // replays the same occurrence with a new attempt.
            let claim = runner
                .occurrence_authority
                .claim_next()?
                .map(|(claim, _)| claim)
                .ok_or_else(|| ledger_error("legacy claim", "missing"))?;
            runner
                .occurrence_authority
                .begin_effect(&claim)
                .map_err(|error| ledger_error("legacy effect", error))?;
            assert!(schedule_store.release_occurrence_claim(
                &claim.store_claim()?,
                "owner lost",
                Utc::now()
            )?);
            if remove {
                runner.remove_task_exact(&task.id).await?;
            } else {
                runner
                    .set_status(&task.id, CronTaskStatus::Disabled)
                    .await?;
            }
            drop(runner);
            let reopened = SchedulerRunner::new_with_schedule_store(
                store,
                CancellationToken::new(),
                fire_fn,
                schedule_store.clone(),
            )
            .await?;
            reopened.drain_pending(None).await?;
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                stored_status(schedule_store.as_ref(), expected_id),
                Some(ScheduleOccurrenceStatus::Settled)
            );
        }
        Ok(())
    }

    struct ReloadFailureStore {
        inner: echo_state::memory::InMemoryStore,
        fault: AtomicUsize,
        committed: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    impl echo_core::memory::Store for ReloadFailureStore {
        fn put<'a>(
            &'a self,
            ns: &'a [&'a str],
            key: &'a str,
            value: serde_json::Value,
        ) -> BoxFuture<'a, echo_core::error::Result<()>> {
            Box::pin(async move {
                if self.fault.load(Ordering::SeqCst) == 5 {
                    return Err(echo_core::error::ReactError::Memory(Box::new(
                        echo_core::error::MemoryError::TransientNoCommit(
                            "injected pre-commit failure".to_string(),
                        ),
                    )));
                }
                self.inner.put(ns, key, value).await?;
                if self.fault.load(Ordering::SeqCst) == 7 {
                    return Err(ledger_error(
                        "write",
                        "injected ambiguous error after backend commit",
                    ));
                }
                if self.fault.load(Ordering::SeqCst) == 6 {
                    self.committed.notify_one();
                    self.release.notified().await;
                    return Ok(());
                }
                if self.fault.load(Ordering::SeqCst) > 0 {
                    self.committed.notify_one();
                    self.fault.fetch_add(2, Ordering::SeqCst);
                }
                Ok(())
            })
        }
        fn get<'a>(
            &'a self,
            ns: &'a [&'a str],
            key: &'a str,
        ) -> BoxFuture<'a, echo_core::error::Result<Option<echo_core::memory::StoreItem>>> {
            Box::pin(async move {
                match self.fault.load(Ordering::SeqCst) {
                    3 => return Err(ledger_error("reload", "injected post-commit failure")),
                    4 => return std::future::pending().await,
                    _ => {}
                }
                self.inner.get(ns, key).await
            })
        }
        fn search<'a>(
            &'a self,
            ns: &'a [&'a str],
            query: &'a str,
            limit: usize,
        ) -> BoxFuture<'a, echo_core::error::Result<Vec<echo_core::memory::StoreItem>>> {
            self.inner.search(ns, query, limit)
        }
        fn delete<'a>(
            &'a self,
            ns: &'a [&'a str],
            key: &'a str,
        ) -> BoxFuture<'a, echo_core::error::Result<bool>> {
            self.inner.delete(ns, key)
        }
        fn list_namespaces<'a>(
            &'a self,
            prefix: Option<&'a [&'a str]>,
        ) -> BoxFuture<'a, echo_core::error::Result<Vec<Vec<String>>>> {
            self.inner.list_namespaces(prefix)
        }
        fn list<'a>(
            &'a self,
            ns: &'a [&'a str],
        ) -> BoxFuture<'a, echo_core::error::Result<Vec<echo_core::memory::StoreItem>>> {
            self.inner.list(ns)
        }
    }

    #[tokio::test]
    async fn committed_control_updates_cache_without_a_post_commit_read()
    -> echo_core::error::Result<()> {
        for operation in 0..3 {
            let temp = tempfile::tempdir()?;
            let backend = Arc::new(ReloadFailureStore {
                inner: echo_state::memory::InMemoryStore::new(),
                fault: AtomicUsize::new(0),
                committed: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
            });
            let store = CronTaskStore::with_backend_path_for_test(
                backend.clone(),
                temp.path().join("tasks.json"),
            );
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_for_fn = Arc::clone(&calls);
            let fire_fn: FireFn = Arc::new(move |_| {
                calls_for_fn.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok("done".into()) })
            });
            let runner =
                Arc::new(SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?);
            let task = CronTask::new("fenced", "* * * * *", "run");
            runner.add_task(task.clone()).await?;
            let task = current_task(&runner, &task.id).await?;
            runner.occurrence_authority.enqueue_if_absent(
                "queued",
                scheduled_payload(&task, Utc::now(), SchedulerTrigger::Manual),
            )?;
            backend.fault.store(1, Ordering::SeqCst);
            let management = tokio::spawn({
                let runner = Arc::clone(&runner);
                let id = task.id.clone();
                async move {
                    match operation {
                        0 => runner.set_status(&id, CronTaskStatus::Disabled).await,
                        1 => runner.remove_task(&id).await,
                        _ => runner.remove_task_exact(&id).await,
                    }
                }
            });
            backend.committed.notified().await;
            assert!(
                management
                    .await
                    .map_err(|error| ledger_error("join", error))??
            );
            runner.drain_pending(None).await?;
            assert!(runner.run_once(&task.id).await.is_err());
            runner
                .fire_task(ScheduledOccurrence {
                    task: task.clone(),
                    scheduled_at: Utc::now(),
                })
                .await?;
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert!(runner.reload().await.is_err());
            backend.fault.store(0, Ordering::SeqCst);
            runner.reload().await?;
            assert!(runner.run_once(&task.id).await.is_err());
            if operation == 0 {
                runner.set_status(&task.id, CronTaskStatus::Enabled).await?;
            } else {
                runner.add_task(task.clone()).await?;
            }
            runner.run_once(&task.id).await?;
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn rejected_mutation_preserves_store_and_runner_cache() -> echo_core::error::Result<()> {
        for operation in 0..4 {
            let temp = tempfile::tempdir()?;
            let backend = Arc::new(ReloadFailureStore {
                inner: echo_state::memory::InMemoryStore::new(),
                fault: AtomicUsize::new(0),
                committed: Notify::new(),
                release: Notify::new(),
            });
            let store = CronTaskStore::with_backend_path_for_test(
                backend.clone(),
                temp.path().join("tasks.json"),
            );
            let fire_fn: FireFn = Arc::new(|_| Box::pin(async { Ok("done".into()) }));
            let runner = SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?;
            let task = CronTask::new("kept", "* * * * *", "run");
            runner.add_task(task.clone()).await?;
            let extra = CronTask::new("not added", "* * * * *", "run");

            backend.fault.store(5, Ordering::SeqCst);
            let failed = match operation {
                0 => runner
                    .set_status(&task.id, CronTaskStatus::Disabled)
                    .await
                    .map(|_| ()),
                1 => runner.remove_task(&task.id).await.map(|_| ()),
                2 => runner.remove_task_exact(&task.id).await.map(|_| ()),
                _ => runner.add_task(extra.clone()).await,
            };
            assert!(failed.is_err());
            backend.fault.store(0, Ordering::SeqCst);
            let cached = runner.list_tasks().await;
            let committed = runner.store.load_all().await?;
            assert_eq!(cached, committed);
            assert_eq!(cached.len(), 1);
            assert_eq!(
                cached.first().map(|task| task.status),
                Some(CronTaskStatus::Enabled)
            );
            assert_eq!(runner.run_once(&task.id).await?, "done");
        }
        Ok(())
    }

    #[tokio::test]
    async fn visible_file_commit_after_sync_error_updates_runner_cache()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let fire_fn: FireFn = Arc::new(|_| Box::pin(async { Ok("done".into()) }));
        let runner = SchedulerRunner::new(store.clone(), CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("reconciled", "* * * * *", "run");
        runner.add_task(task.clone()).await?;

        store.inject_file_after_replace_fault();
        assert!(
            runner
                .set_status(&task.id, CronTaskStatus::Disabled)
                .await?
        );

        let cached = runner.list_tasks().await;
        let committed = store.load_all().await?;
        assert_eq!(cached, committed);
        assert_eq!(cached.len(), 1);
        assert_eq!(
            cached.first().map(|current| current.status),
            Some(CronTaskStatus::Disabled)
        );
        assert!(runner.run_once(&task.id).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn ambiguous_file_commit_poison_blocks_callbacks_until_reload()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_fire = Arc::clone(&calls);
        let fire_fn: FireFn = Arc::new(move |_| {
            calls_for_fire.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("unexpected".into()) })
        });
        let runner = SchedulerRunner::new(store.clone(), CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("ambiguous", "* * * * *", "run");
        runner.add_task(task.clone()).await?;

        store.inject_file_after_replace_reconcile_read_fault();
        assert!(
            runner
                .set_status(&task.id, CronTaskStatus::Disabled)
                .await
                .is_err()
        );
        assert!(store.is_authority_poisoned());
        assert!(runner.list_tasks().await.is_empty());
        assert!(runner.run_once(&task.id).await.is_err());
        runner
            .tick_at(Utc::now() + chrono::Duration::minutes(2))
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        assert_eq!(runner.reload().await?, 1);
        assert!(!store.is_authority_poisoned());
        let recovered = runner.list_tasks().await;
        assert_eq!(recovered.len(), 1);
        assert_eq!(
            recovered.first().map(|current| current.status),
            Some(CronTaskStatus::Disabled)
        );
        assert!(runner.run_once(&task.id).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn ambiguous_store_commit_poison_blocks_callbacks_until_reload()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let backend = Arc::new(ReloadFailureStore {
            inner: echo_state::memory::InMemoryStore::new(),
            fault: AtomicUsize::new(0),
            committed: Notify::new(),
            release: Notify::new(),
        });
        let store = CronTaskStore::with_backend_path_for_test(
            backend.clone(),
            temp.path().join("tasks.json"),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_fire = Arc::clone(&calls);
        let fire_fn: FireFn = Arc::new(move |_| {
            calls_for_fire.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("unexpected".into()) })
        });
        let runner = SchedulerRunner::new(store.clone(), CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("ambiguous backend", "* * * * *", "run");
        runner.add_task(task.clone()).await?;

        backend.fault.store(7, Ordering::SeqCst);
        assert!(
            runner
                .set_status(&task.id, CronTaskStatus::Disabled)
                .await
                .is_err()
        );
        assert!(store.is_authority_poisoned());
        assert!(runner.list_tasks().await.is_empty());
        assert!(runner.run_once(&task.id).await.is_err());
        runner
            .tick_at(Utc::now() + chrono::Duration::minutes(2))
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        backend.fault.store(0, Ordering::SeqCst);
        assert_eq!(runner.reload().await?, 1);
        assert!(!store.is_authority_poisoned());
        let recovered = runner.list_tasks().await;
        assert_eq!(
            recovered.first().map(|current| current.status),
            Some(CronTaskStatus::Disabled)
        );
        assert!(runner.run_once(&task.id).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_control_caller_does_not_abandon_committed_cache_projection()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let backend = Arc::new(ReloadFailureStore {
            inner: echo_state::memory::InMemoryStore::new(),
            fault: AtomicUsize::new(0),
            committed: Notify::new(),
            release: Notify::new(),
        });
        let store = CronTaskStore::with_backend_path_for_test(
            backend.clone(),
            temp.path().join("tasks.json"),
        );
        let fire_fn: FireFn = Arc::new(|_| Box::pin(async { Ok("unexpected".into()) }));
        let runner =
            Arc::new(SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?);
        let task = CronTask::new("cancelled control", "* * * * *", "run");
        runner.add_task(task.clone()).await?;
        backend.fault.store(6, Ordering::SeqCst);
        let committed = backend.committed.notified();
        let update = tokio::spawn({
            let runner = Arc::clone(&runner);
            let id = task.id.clone();
            async move { runner.set_status(&id, CronTaskStatus::Disabled).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), committed)
            .await
            .map_err(|_| ledger_error("control", "backend did not physically commit"))?;
        update.abort();
        assert!(update.await.is_err_and(|error| error.is_cancelled()));
        backend.release.notify_one();
        let cache = tokio::time::timeout(std::time::Duration::from_secs(2), runner.list_tasks())
            .await
            .map_err(|_| ledger_error("control", "detached cache projection did not settle"))?;
        assert_eq!(
            cache.first().map(|task| task.status),
            Some(CronTaskStatus::Disabled)
        );
        assert_eq!(cache, runner.store.load_all().await?);
        assert!(runner.run_once(&task.id).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_replay_does_not_construct_callback() -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let schedule_store = memory_schedule_store();
        let constructed = Arc::new(AtomicUsize::new(0));
        let constructed_for_fn = Arc::clone(&constructed);
        let fire_fn: FireFn = Arc::new(move |_task| {
            constructed_for_fn.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::pending())
        });
        let cancel = CancellationToken::new();
        let runner =
            SchedulerRunner::new_with_store(store, cancel.clone(), fire_fn, schedule_store.clone())
                .await?;
        let task = CronTask::new("cancelled", "* * * * *", "run");
        runner.add_task(task.clone()).await?;
        let task = current_task(&runner, &task.id).await?;
        let scheduled_at = Utc::now();
        let occurrence_id =
            scheduled_occurrence_id(&task.id, definition_identity(&task), scheduled_at);
        runner.occurrence_authority.enqueue_if_absent(
            &occurrence_id,
            scheduled_payload(&task, scheduled_at, SchedulerTrigger::Scheduled),
        )?;
        cancel.cancel();
        assert!(runner.drain_pending(None).await.is_err());
        assert_eq!(constructed.load(Ordering::SeqCst), 0);
        assert_eq!(
            stored_status(schedule_store.as_ref(), &occurrence_id),
            Some(ScheduleOccurrenceStatus::Pending),
            "a cancelled drain leaves the admitted occurrence pending, never claimed"
        );
        Ok(())
    }

    #[test]
    fn scheduled_occurrence_identity_is_stable_and_definition_scoped()
    -> echo_core::error::Result<()> {
        let task = CronTask::new("identity", "* * * * *", "run");
        let scheduled_at = Utc
            .with_ymd_and_hms(2026, 8, 13, 0, 1, 0)
            .single()
            .ok_or_else(|| echo_core::error::ReactError::Other("invalid test time".into()))?;
        let first = scheduled_occurrence_id(&task.id, definition_identity(&task), scheduled_at);
        assert_eq!(
            first,
            scheduled_occurrence_id(&task.id, definition_identity(&task), scheduled_at)
        );

        let mut replacement = task.clone();
        replacement.created_at = "2026-08-13T00:00:01Z".to_string();
        assert_ne!(
            first,
            scheduled_occurrence_id(
                &replacement.id,
                definition_identity(&replacement),
                scheduled_at
            )
        );
        let later = Utc
            .with_ymd_and_hms(2026, 8, 13, 0, 2, 0)
            .single()
            .ok_or_else(|| echo_core::error::ReactError::Other("invalid test time".into()))?;
        assert_ne!(
            first,
            scheduled_occurrence_id(&task.id, definition_identity(&task), later)
        );
        Ok(())
    }

    #[tokio::test]
    async fn queued_occurrence_is_fenced_by_durable_control_revision()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir().map_err(|error| {
            echo_core::error::ReactError::Other(format!("tempdir failed: {error}"))
        })?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let schedule_store = memory_schedule_store();
        let fired = Arc::new(StdMutex::new(Vec::<String>::new()));
        let fired_for_fn = Arc::clone(&fired);
        let fire_fn: OccurrenceFireFn = Arc::new(move |invocation| {
            let fired = Arc::clone(&fired_for_fn);
            Box::pin(async move {
                fired
                    .lock()
                    .map_err(|error| {
                        echo_core::error::ReactError::Other(format!(
                            "callback recorder lock poisoned: {error}"
                        ))
                    })?
                    .push(invocation.task.id);
                Ok("done".to_string())
            })
        });
        let runner = SchedulerRunner::new_with_schedule_store(
            store,
            CancellationToken::new(),
            fire_fn,
            schedule_store.clone(),
        )
        .await?;
        let front = CronTask::new("front", "* * * * *", "front");
        let stale = CronTask::new("stale", "* * * * *", "stale");
        let stale_id = stale.id.clone();
        runner.add_task(front.clone()).await?;
        runner.add_task(stale.clone()).await?;
        let front = current_task(&runner, &front.id).await?;
        let stale = current_task(&runner, &stale_id).await?;
        let scheduled_at = Utc
            .with_ymd_and_hms(2026, 8, 13, 0, 1, 0)
            .single()
            .ok_or_else(|| echo_core::error::ReactError::Other("invalid test time".into()))?;
        let front_occurrence_id =
            scheduled_occurrence_id(&front.id, definition_identity(&front), scheduled_at);
        let stale_occurrence_id =
            scheduled_occurrence_id(&stale.id, definition_identity(&stale), scheduled_at);
        for (occurrence_id, task) in [
            (front_occurrence_id.as_str(), front.clone()),
            (stale_occurrence_id.as_str(), stale.clone()),
        ] {
            runner.occurrence_authority.enqueue_if_absent(
                occurrence_id,
                scheduled_payload(&task, scheduled_at, SchedulerTrigger::Scheduled),
            )?;
        }
        // The queued stale occurrence captured the old control revision; disabling
        // and re-enabling the definition must withdraw it before admission.
        runner
            .set_status(&stale_id, CronTaskStatus::Disabled)
            .await?;
        runner
            .set_status(&stale_id, CronTaskStatus::Enabled)
            .await?;

        let _ = runner.drain_pending(None).await?;
        let callbacks = fired.lock().map_err(|error| {
            echo_core::error::ReactError::Other(format!("callback recorder lock poisoned: {error}"))
        })?;
        assert_eq!(callbacks.len(), 1);
        assert_eq!(
            callbacks.first().map(String::as_str),
            Some(front.id.as_str())
        );
        drop(callbacks);
        assert_eq!(
            stored_status(schedule_store.as_ref(), &stale_occurrence_id),
            Some(ScheduleOccurrenceStatus::Failed),
            "a withdrawn captured occurrence is terminally dropped"
        );
        Ok(())
    }

    #[tokio::test]
    async fn tick_fires_occurrence_in_previous_window() -> echo_core::error::Result<()> {
        let root = std::env::temp_dir().join(format!("echo-scheduler-{}", uuid::Uuid::new_v4()));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let fired = Arc::new(AtomicUsize::new(0));
        let fired_for_fn = Arc::clone(&fired);
        let fire_fn: FireFn = Arc::new(move |_task| {
            let fired = Arc::clone(&fired_for_fn);
            Box::pin(async move {
                fired.fetch_add(1, Ordering::SeqCst);
                Ok("done".to_string())
            })
        });
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?;
        runner
            .tasks
            .write()
            .await
            .push(CronTask::new("every minute", "* * * * *", "run"));
        let previous = Utc
            .with_ymd_and_hms(2026, 8, 13, 0, 0, 30)
            .single()
            .ok_or_else(|| echo_core::error::ReactError::Other("invalid test time".into()))?;
        *runner.last_tick_at.write().await = previous;
        let now = Utc
            .with_ymd_and_hms(2026, 8, 13, 0, 1, 5)
            .single()
            .ok_or_else(|| echo_core::error::ReactError::Other("invalid test time".into()))?;
        runner.tick_at(now).await;
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn occurrence_journal_has_one_live_runner_authority() -> echo_core::error::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "echo-scheduler-single-authority-{}",
            uuid::Uuid::new_v4()
        ));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let fire_fn: FireFn = Arc::new(|_task| Box::pin(async { Ok("done".to_string()) }));
        let runner = SchedulerRunner::new(
            store.clone(),
            CancellationToken::new(),
            Arc::clone(&fire_fn),
        )
        .await?;
        let duplicate = SchedulerRunner::new(
            store.clone(),
            CancellationToken::new(),
            Arc::clone(&fire_fn),
        )
        .await;
        assert!(duplicate.is_err());
        drop(runner);

        let reopened = SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?;
        drop(reopened);
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_waits_for_scheduler_and_cancels_in_flight_fire()
    -> echo_core::error::Result<()> {
        let root = std::env::temp_dir().join(format!("echo-scheduler-{}", uuid::Uuid::new_v4()));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let fire_started = Arc::new(tokio::sync::Notify::new());
        let fire_dropped = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let release_for_fn = release.clone();
        let started_for_fn = Arc::clone(&fire_started);
        let dropped_for_fn = Arc::clone(&fire_dropped);
        let fire_fn: FireFn = Arc::new(move |_task| {
            let started = Arc::clone(&started_for_fn);
            let dropped = Arc::clone(&dropped_for_fn);
            let release = release_for_fn.clone();
            Box::pin(async move {
                struct DropMarker(Arc<AtomicUsize>);
                impl Drop for DropMarker {
                    fn drop(&mut self) {
                        self.0.fetch_add(1, Ordering::SeqCst);
                    }
                }

                let _marker = DropMarker(dropped);
                started.notify_one();
                release.notified().await;
                Ok("original callback physically closed".to_string())
            })
        });
        let runner =
            Arc::new(SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?);
        runner
            .tasks
            .write()
            .await
            .push(CronTask::new("every minute", "* * * * *", "run"));
        let previous = Utc
            .with_ymd_and_hms(2026, 8, 13, 0, 0, 30)
            .single()
            .ok_or_else(|| echo_core::error::ReactError::Other("invalid test time".into()))?;
        *runner.last_tick_at.write().await = previous;
        let now = Utc
            .with_ymd_and_hms(2026, 8, 13, 0, 1, 5)
            .single()
            .ok_or_else(|| echo_core::error::ReactError::Other("invalid test time".into()))?;

        let mut handle = Arc::clone(&runner).spawn();
        let tick = tokio::spawn(async move { runner.tick_at(now).await });
        fire_started.notified().await;
        let observation =
            tokio::time::timeout(std::time::Duration::from_millis(20), handle.shutdown()).await;
        let early_is_observation = matches!(
            observation,
            Err(_)
                | Ok(Err(
                    echo_core::error::ReactError::ExecutionNotSettled { .. }
                ))
        );
        let held_drops = fire_dropped.load(Ordering::SeqCst);
        let held_tick = !tick.is_finished();
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), tick)
            .await
            .map_err(|_| {
                echo_core::error::ReactError::Other(
                    "in-flight scheduler task did not observe shutdown".into(),
                )
            })?
            .map_err(|error| {
                echo_core::error::ReactError::Other(format!("scheduler tick task failed: {error}"))
            })?;

        handle.shutdown().await?;
        assert!(early_is_observation && held_tick);
        assert_eq!(held_drops, 0);
        assert_eq!(fire_dropped.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn crash_after_callback_reuses_occurrence_id_with_a_new_attempt()
    -> echo_core::error::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "echo-scheduler-at-least-once-{}",
            uuid::Uuid::new_v4()
        ));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let schedule_store = memory_schedule_store();
        let invocations = Arc::new(StdMutex::new(Vec::<SchedulerInvocation>::new()));
        let scheduled_at = Utc
            .with_ymd_and_hms(2026, 8, 13, 0, 1, 0)
            .single()
            .ok_or_else(|| echo_core::error::ReactError::Other("invalid test time".into()))?;
        let task = CronTask::new("at-least-once", "* * * * *", "run");
        let task_id = task.id.clone();
        let (first_attempt_id, occurrence_id) = {
            let invocations_for_fn = Arc::clone(&invocations);
            let fire_fn: OccurrenceFireFn = Arc::new(move |invocation| {
                let invocations = Arc::clone(&invocations_for_fn);
                Box::pin(async move {
                    invocations
                        .lock()
                        .map_err(|error| {
                            echo_core::error::ReactError::Other(format!(
                                "invocation recorder lock poisoned: {error}"
                            ))
                        })?
                        .push(invocation);
                    Ok("effect completed".to_string())
                })
            });
            let first_runner = SchedulerRunner::new_with_schedule_store(
                store.clone(),
                CancellationToken::new(),
                fire_fn,
                schedule_store.clone(),
            )
            .await?;
            first_runner.add_task(task.clone()).await?;
            let task = current_task(&first_runner, &task_id).await?;
            let occurrence_id =
                scheduled_occurrence_id(&task.id, definition_identity(&task), scheduled_at);
            first_runner.occurrence_authority.enqueue_if_absent(
                &occurrence_id,
                scheduled_payload(&task, scheduled_at, SchedulerTrigger::Scheduled),
            )?;
            let (claim, recovered) =
                first_runner
                    .occurrence_authority
                    .claim_next()?
                    .ok_or_else(|| {
                        echo_core::error::ReactError::Other(
                            "first scheduler occurrence claim missing".into(),
                        )
                    })?;
            assert!(!recovered);
            first_runner
                .occurrence_authority
                .begin_effect(&claim)
                .map_err(|error| ledger_error("callback admission", error))?;
            let callback = (first_runner.fire_fn)(SchedulerInvocation {
                occurrence_id: occurrence_id.clone(),
                attempt_id: claim.attempt_id.clone(),
                attempt: claim.attempt,
                task: claim.payload.task.clone(),
                scheduled_at: claim.payload.scheduled_at,
                trigger: claim.payload.trigger,
                recovered_after_owner_loss: false,
                host_snapshot: claim.payload.host_snapshot.clone(),
            });
            assert_eq!(callback.await?, "effect completed");
            // The physical effect completed but the process died before
            // settlement: an unknown external effect stays unconfirmed.
            assert_eq!(
                stored_status(schedule_store.as_ref(), &occurrence_id),
                Some(ScheduleOccurrenceStatus::InProgress)
            );
            assert_eq!(
                schedule_store.in_flight_claims(8)?.len(),
                1,
                "the started effect is the recovered frontier"
            );
            (claim.attempt_id, occurrence_id)
        };

        let invocations_for_fn = Arc::clone(&invocations);
        let replay_fire_fn: OccurrenceFireFn = Arc::new(move |invocation| {
            let invocations = Arc::clone(&invocations_for_fn);
            Box::pin(async move {
                invocations
                    .lock()
                    .map_err(|error| {
                        echo_core::error::ReactError::Other(format!(
                            "invocation recorder lock poisoned: {error}"
                        ))
                    })?
                    .push(invocation);
                Ok("effect replayed".to_string())
            })
        });
        let replay_runner = SchedulerRunner::new_with_schedule_store(
            store,
            CancellationToken::new(),
            replay_fire_fn,
            schedule_store.clone(),
        )
        .await?;
        // The unknown effect is exposed, never re-run by recovery alone.
        let _ = replay_runner.drain_pending(None).await?;
        assert_eq!(
            invocations
                .lock()
                .map_err(|error| ledger_error("invocations", error))?
                .len(),
            1,
            "an unconfirmed external effect is not replayed automatically"
        );
        assert!(replay_runner.unsettled_occurrence().is_some());
        // An explicit owner-loss release replays the same occurrence with a new
        // attempt, which is the only way an unknown effect is retried.
        let in_flight = replay_runner.schedule_store().in_flight_claims(8)?;
        let unknown = in_flight
            .first()
            .ok_or_else(|| ledger_error("in-flight claim", "missing"))?;
        assert_eq!(unknown.occurrence_id(), occurrence_id);
        assert!(replay_runner.schedule_store().release_occurrence_claim(
            unknown,
            "callback owner lost",
            Utc::now()
        )?);
        let _ = replay_runner.drain_pending(None).await?;
        let recorded = invocations.lock().map_err(|error| {
            echo_core::error::ReactError::Other(format!(
                "invocation recorder lock poisoned: {error}"
            ))
        })?;
        assert_eq!(recorded.len(), 2);
        let first = recorded.first().ok_or_else(|| {
            echo_core::error::ReactError::Other("first invocation missing".into())
        })?;
        let second = recorded.get(1).ok_or_else(|| {
            echo_core::error::ReactError::Other("second invocation missing".into())
        })?;
        assert_eq!(first.occurrence_id, second.occurrence_id);
        assert_eq!(first.attempt, 1);
        assert_eq!(second.attempt, 2);
        assert_ne!(first.attempt_id, second.attempt_id);
        assert_eq!(first.attempt_id, first_attempt_id);
        assert!(second.recovered_after_owner_loss);
        drop(recorded);

        assert_eq!(
            stored_status(schedule_store.as_ref(), &occurrence_id),
            Some(ScheduleOccurrenceStatus::Settled),
            "the replay settled the same occurrence identity"
        );
        drop(replay_runner);
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn legacy_fire_fn_uses_the_canonical_occurrence_settlement()
    -> echo_core::error::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "echo-scheduler-legacy-adapter-{}",
            uuid::Uuid::new_v4()
        ));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let schedule_store = memory_schedule_store();
        let fire_fn: FireFn =
            Arc::new(|_task| Box::pin(async { Ok("legacy completed".to_string()) }));
        let runner = SchedulerRunner::new_with_store(
            store,
            CancellationToken::new(),
            fire_fn,
            schedule_store.clone(),
        )
        .await?;
        let task = CronTask::new("legacy", "* * * * *", "run");
        let task_id = task.id.clone();
        runner.add_task(task).await?;
        let generation = definition_identity(&current_task(&runner, &task_id).await?).to_string();

        assert_eq!(runner.run_once(&task_id).await?, "legacy completed");
        let occurrences = schedule_store.occurrence_history(0, 8)?;
        assert_eq!(occurrences.len(), 1);
        let occurrence = occurrences
            .first()
            .ok_or_else(|| echo_core::error::ReactError::Other("legacy occurrence missing".into()))?
            .occurrence
            .clone();
        assert_eq!(occurrence.status, ScheduleOccurrenceStatus::Settled);
        assert_eq!(occurrence.generation, generation);
        drop(runner);
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn handle_only_unknown_shutdown_retains_original_callback_resource_root()
    -> echo_core::error::Result<()> {
        struct CallbackResource {
            drops: Arc<AtomicUsize>,
            _permit: tokio::sync::OwnedSemaphorePermit,
        }
        impl Drop for CallbackResource {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }
        let directory = tempfile::tempdir()?;
        let effect = directory.path().join("handle-only-effect.txt");
        let capacity = Arc::new(tokio::sync::Semaphore::new(1));
        let drops = Arc::new(AtomicUsize::new(0));
        let resource = Arc::new(CallbackResource {
            drops: drops.clone(),
            _permit: capacity
                .clone()
                .acquire_owned()
                .await
                .map_err(|error| ledger_error("handle resource", error))?,
        });
        let resource_watch = Arc::downgrade(&resource);
        let release = Arc::new(tokio::sync::Notify::new());
        let observed = Arc::new(tokio::sync::Notify::new());
        let producer = Arc::new(StdMutex::new(None::<JoinHandle<std::io::Result<()>>>));
        let facts = {
            let fire_fn: OccurrenceFireFn = {
                let release = release.clone();
                let observed = observed.clone();
                let producer = producer.clone();
                let effect = effect.clone();
                Arc::new(move |invocation| {
                    let resource = resource.clone();
                    let release = release.clone();
                    let observed = observed.clone();
                    let producer = producer.clone();
                    let effect = effect.clone();
                    Box::pin(async move {
                        let _original_resource = resource;
                        let entered = Arc::new(tokio::sync::Notify::new());
                        let original_entered = entered.clone();
                        let physical = tokio::spawn(async move {
                            tokio::fs::write(&effect, b"handle-only-source-held").await?;
                            original_entered.notify_one();
                            release.notified().await;
                            tokio::fs::write(&effect, b"handle-only-source-closed").await
                        });
                        *producer.lock().unwrap_or_else(|error| error.into_inner()) =
                            Some(physical);
                        entered.notified().await;
                        observed.notify_one();
                        Err(echo_core::error::ReactError::ExecutionNotSettled {
                            run_id: invocation.occurrence_id,
                            execution_id: Some(invocation.attempt_id),
                        })
                    })
                })
            };
            let runner = SchedulerRunner::new_with_occurrence_context(
                CronTaskStore::new().with_path(directory.path().join("tasks.json")),
                CancellationToken::new(),
                fire_fn,
            )
            .await?;
            let task = CronTask::new("handle only", "* * * * *", "original callback owner");
            let id = task.id.clone();
            runner.add_task(task).await?;
            let task = current_task(&runner, &id).await?;
            runner
                .enqueue_scheduled(&ScheduledOccurrence {
                    task,
                    scheduled_at: Utc::now(),
                })
                .await?;
            // No caller-held Runner or FireFn remains after this spawn.
            let mut handle = Arc::new(runner).spawn();
            let entered =
                tokio::time::timeout(std::time::Duration::from_secs(2), observed.notified()).await;
            let mut borrowed = Box::pin(handle.join());
            assert!(futures::poll!(borrowed.as_mut()).is_pending());
            drop(borrowed);
            assert!(
                handle.join.is_some(),
                "cancelled borrowed wait keeps original join"
            );
            let shutdown = handle.shutdown().await;
            let repeated = handle.join().await;
            assert!(matches!((&shutdown, &repeated),
                (Err(echo_core::error::ReactError::ExecutionNotSettled { run_id:a, execution_id:b }),
                 Err(echo_core::error::ReactError::ExecutionNotSettled { run_id:c, execution_id:d })) if a==c && b==d));
            let held = (
                drops.load(Ordering::SeqCst),
                capacity.available_permits(),
                resource_watch.strong_count(),
            );
            let held_effect = tokio::fs::read(&effect).await;
            release.notify_one();
            let physical = producer
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
                .ok_or_else(|| ledger_error("handle counter", "original physical join missing"))?;
            tokio::time::timeout(std::time::Duration::from_secs(2), physical)
                .await
                .map_err(|_| {
                    ledger_error("handle counter", "released original backend did not close")
                })?
                .map_err(|error| ledger_error("handle counter", error))??;
            (entered, shutdown, held, held_effect)
            // With the borrowed API, scope exit explicitly destroys this last
            // parent only after the same actual backend has closed and joined.
        };
        eprintln!(
            "SCHEDULER_HANDLE_ROOT {}",
            serde_json::json!({"shutdown":format!("{:?}",facts.1),
            "drops_while_backend_held":facts.2.0,"capacity_while_held":facts.2.1,"strong_root_while_held":facts.2.2,
            "same_backend_joined":true,"drops_after_parent_scope":drops.load(Ordering::SeqCst)})
        );
        assert!(facts.0.is_ok());
        assert_eq!(facts.3?, b"handle-only-source-held");
        assert_eq!(
            tokio::fs::read(&effect).await?,
            b"handle-only-source-closed"
        );
        assert!(matches!(
            facts.1,
            Err(echo_core::error::ReactError::ExecutionNotSettled { .. })
        ));
        assert_eq!(facts.2, (0, 0, 1));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(capacity.available_permits(), 1);
        assert_eq!(resource_watch.strong_count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn known_callback_failure_is_terminal_and_not_replayed() -> echo_core::error::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "echo-scheduler-known-failure-{}",
            uuid::Uuid::new_v4()
        ));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_for_fn = Arc::clone(&attempts);
        let fire_fn: FireFn = Arc::new(move |_task| {
            let attempts = Arc::clone(&attempts_for_fn);
            Box::pin(async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(echo_core::error::ReactError::Other(
                    "known callback failure".into(),
                ))
            })
        });
        let runner = SchedulerRunner::new(store.clone(), CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("failure", "* * * * *", "run");
        let task_id = task.id.clone();
        runner.add_task(task).await?;
        assert!(runner.run_once(&task_id).await.is_err());
        let failed = first_occurrence(&runner).ok_or_else(|| {
            echo_core::error::ReactError::Other("failed occurrence missing".into())
        })?;
        assert_eq!(failed.status, ScheduleOccurrenceStatus::Failed);
        drop(runner);

        let replayed = Arc::new(AtomicUsize::new(0));
        let replayed_for_fn = Arc::clone(&replayed);
        let replay_fn: FireFn = Arc::new(move |_task| {
            let replayed = Arc::clone(&replayed_for_fn);
            Box::pin(async move {
                replayed.fetch_add(1, Ordering::SeqCst);
                Ok("unexpected replay".to_string())
            })
        });
        let replay_runner =
            SchedulerRunner::new(store, CancellationToken::new(), replay_fn).await?;
        let _ = replay_runner.drain_pending(None).await?;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(replayed.load(Ordering::SeqCst), 0);

        drop(replay_runner);
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn completed_callback_is_not_replayed_when_last_run_projection_loses_definition()
    -> echo_core::error::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "echo-scheduler-projection-loss-{}",
            uuid::Uuid::new_v4()
        ));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let callback_started = Arc::new(tokio::sync::Notify::new());
        let callback_finish = Arc::new(tokio::sync::Notify::new());
        let started_for_fn = Arc::clone(&callback_started);
        let finish_for_fn = Arc::clone(&callback_finish);
        let fire_fn: FireFn = Arc::new(move |_task| {
            let started = Arc::clone(&started_for_fn);
            let finish = Arc::clone(&finish_for_fn);
            Box::pin(async move {
                started.notify_one();
                finish.notified().await;
                Ok("completed before projection".to_string())
            })
        });
        let runner =
            Arc::new(SchedulerRunner::new(store.clone(), CancellationToken::new(), fire_fn).await?);
        let task = CronTask::new("projection", "* * * * *", "run");
        let task_id = task.id.clone();
        let scheduled_at = Utc
            .with_ymd_and_hms(2026, 8, 13, 0, 1, 0)
            .single()
            .ok_or_else(|| echo_core::error::ReactError::Other("invalid test time".into()))?;
        runner.add_task(task.clone()).await?;
        let task = current_task(&runner, &task_id).await?;
        let occurrence_id =
            scheduled_occurrence_id(&task.id, definition_identity(&task), scheduled_at);
        let exact_replacement = task.clone();
        let original_definition_id = task.definition_id.clone();
        let runner_for_fire = Arc::clone(&runner);
        let fire = tokio::spawn(async move {
            runner_for_fire
                .fire_task(ScheduledOccurrence { task, scheduled_at })
                .await
        });
        callback_started.notified().await;
        assert!(runner.remove_task_exact(&task_id).await?);
        runner.add_task(exact_replacement).await?;
        let replacement = current_task(&runner, &task_id).await?;
        assert_ne!(replacement.definition_id, original_definition_id);
        callback_finish.notify_one();
        let fire_result = fire.await.map_err(|error| {
            echo_core::error::ReactError::Other(format!(
                "projection-loss scheduler fire failed to join: {error}"
            ))
        })?;
        // A replaced definition skips only its summary projection; the
        // completed original callback remains a successful terminal fact.
        fire_result?;
        let completed = runner
            .schedule_store()
            .load_occurrence(&occurrence_id)?
            .ok_or_else(|| {
                echo_core::error::ReactError::Other("completed occurrence missing".into())
            })?;
        assert_eq!(completed.status, ScheduleOccurrenceStatus::Settled);
        let replacement = current_task(&runner, &task_id).await?;
        assert_eq!(replacement.last_result, None);
        drop(runner);

        let replays = Arc::new(AtomicUsize::new(0));
        let replays_for_fn = Arc::clone(&replays);
        let replay_fn: FireFn = Arc::new(move |_task| {
            let replays = Arc::clone(&replays_for_fn);
            Box::pin(async move {
                replays.fetch_add(1, Ordering::SeqCst);
                Ok("unexpected replay".to_string())
            })
        });
        let replay_runner =
            SchedulerRunner::new(store, CancellationToken::new(), replay_fn).await?;
        let _ = replay_runner.drain_pending(None).await?;
        assert_eq!(replays.load(Ordering::SeqCst), 0);

        drop(replay_runner);
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn callback_success_refreshes_runner_cache_after_store_commit()
    -> echo_core::error::Result<()> {
        let root =
            std::env::temp_dir().join(format!("echo-scheduler-cache-{}", uuid::Uuid::new_v4()));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let fire_fn: FireFn = Arc::new(|_task| Box::pin(async { Ok("fresh result".to_string()) }));
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("cache", "*/5 * * * *", "run");
        let task_id = task.id.clone();
        runner.add_task(task).await?;

        assert_eq!(runner.run_once(&task_id).await?, "fresh result");
        let cached = runner
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == task_id)
            .ok_or_else(|| echo_core::error::ReactError::Other("cached task missing".into()))?;
        assert_eq!(cached.last_result.as_deref(), Some("fresh result"));
        assert!(cached.last_run_at.is_some());
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn add_and_last_run_update_cache_without_post_commit_reload()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let backend = Arc::new(ReloadFailureStore {
            inner: echo_state::memory::InMemoryStore::new(),
            fault: AtomicUsize::new(0),
            committed: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let store = CronTaskStore::with_backend_path_for_test(
            backend.clone(),
            temp.path().join("tasks.json"),
        );
        let fire_fn: FireFn = Arc::new(|_| Box::pin(async { Ok("fresh".to_string()) }));
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("cache", "*/5 * * * *", "run");
        let task_id = task.id.clone();

        backend.fault.store(1, Ordering::SeqCst);
        runner.add_task(task).await?;
        assert!(
            runner
                .list_tasks()
                .await
                .iter()
                .any(|task| task.id == task_id)
        );
        backend.fault.store(0, Ordering::SeqCst);

        backend.fault.store(1, Ordering::SeqCst);
        assert_eq!(runner.run_once(&task_id).await?, "fresh");
        let cached = runner
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == task_id)
            .ok_or_else(|| echo_core::error::ReactError::Other("cached task missing".into()))?;
        assert_eq!(cached.last_result.as_deref(), Some("fresh"));
        Ok(())
    }

    #[tokio::test]
    async fn manual_run_can_overlap_an_admitted_scheduled_callback() -> echo_core::error::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let scheduled_started = Arc::new(tokio::sync::Notify::new());
        let scheduled_release = Arc::new(tokio::sync::Notify::new());
        let fire_fn: OccurrenceFireFn = Arc::new({
            let scheduled_started = scheduled_started.clone();
            let scheduled_release = scheduled_release.clone();
            move |invocation| {
                let scheduled_started = scheduled_started.clone();
                let scheduled_release = scheduled_release.clone();
                Box::pin(async move {
                    if invocation.trigger == SchedulerTrigger::Scheduled {
                        scheduled_started.notify_one();
                        scheduled_release.notified().await;
                        Ok("scheduled".to_string())
                    } else {
                        Ok("manual".to_string())
                    }
                })
            }
        });
        let runner = Arc::new(
            SchedulerRunner::new_with_occurrence_context(store, CancellationToken::new(), fire_fn)
                .await?,
        );
        let task = CronTask::new("overlap", "*/5 * * * *", "run");
        let task_id = task.id.clone();
        runner.add_task(task).await?;
        let task = current_task(&runner, &task_id).await?;
        let scheduled = tokio::spawn({
            let runner = runner.clone();
            async move {
                runner
                    .fire_task(ScheduledOccurrence {
                        task,
                        scheduled_at: Utc::now(),
                    })
                    .await
            }
        });
        scheduled_started.notified().await;
        let manual =
            tokio::time::timeout(std::time::Duration::from_secs(1), runner.run_once(&task_id))
                .await
                .map_err(|_| {
                    ledger_error("manual run", "manual run waited for scheduled callback")
                })??;
        assert_eq!(manual, "manual");
        scheduled_release.notify_one();
        scheduled
            .await
            .map_err(|error| ledger_error("scheduled join", error))??;
        Ok(())
    }

    #[tokio::test]
    async fn control_committed_before_admission_suppresses_captured_occurrence()
    -> echo_core::error::Result<()> {
        let root =
            std::env::temp_dir().join(format!("echo-scheduler-control-{}", uuid::Uuid::new_v4()));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let fired = Arc::new(AtomicUsize::new(0));
        let fired_for_fn = Arc::clone(&fired);
        let fire_fn: FireFn = Arc::new(move |_task| {
            let fired = Arc::clone(&fired_for_fn);
            Box::pin(async move {
                fired.fetch_add(1, Ordering::SeqCst);
                Ok("should not fire".to_string())
            })
        });
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("controlled", "*/5 * * * *", "run");
        let scheduled_at = Utc
            .with_ymd_and_hms(2026, 8, 13, 0, 1, 0)
            .single()
            .ok_or_else(|| echo_core::error::ReactError::Other("invalid test time".into()))?;
        let task_id = task.id.clone();
        runner.add_task(task).await?;
        let task = current_task(&runner, &task_id).await?;
        let occurrence = ScheduledOccurrence { task, scheduled_at };
        runner
            .set_status(&occurrence.task.id, CronTaskStatus::Disabled)
            .await?;
        runner.fire_task(occurrence).await?;
        assert_eq!(fired.load(Ordering::SeqCst), 0);

        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn disable_then_reenable_does_not_admit_stale_occurrence() -> echo_core::error::Result<()>
    {
        let root =
            std::env::temp_dir().join(format!("echo-scheduler-reenable-{}", uuid::Uuid::new_v4()));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let fired = Arc::new(AtomicUsize::new(0));
        let fired_for_fn = Arc::clone(&fired);
        let fire_fn: FireFn = Arc::new(move |_task| {
            let fired = Arc::clone(&fired_for_fn);
            Box::pin(async move {
                fired.fetch_add(1, Ordering::SeqCst);
                Ok("stale".to_string())
            })
        });
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("reenable", "*/5 * * * *", "run");
        let task_id = task.id.clone();
        runner.add_task(task.clone()).await?;
        let task = current_task(&runner, &task_id).await?;
        let occurrence = ScheduledOccurrence {
            task,
            scheduled_at: Utc
                .with_ymd_and_hms(2026, 8, 13, 0, 1, 0)
                .single()
                .ok_or_else(|| echo_core::error::ReactError::Other("invalid test time".into()))?,
        };
        runner
            .set_status(&task_id, CronTaskStatus::Disabled)
            .await?;
        runner.set_status(&task_id, CronTaskStatus::Enabled).await?;
        runner.fire_task(occurrence).await?;
        assert_eq!(fired.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn remove_then_readd_does_not_admit_stale_occurrence() -> echo_core::error::Result<()> {
        let root =
            std::env::temp_dir().join(format!("echo-scheduler-readd-{}", uuid::Uuid::new_v4()));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let fired = Arc::new(AtomicUsize::new(0));
        let fired_for_fn = Arc::clone(&fired);
        let fire_fn: FireFn = Arc::new(move |_task| {
            let fired = Arc::clone(&fired_for_fn);
            Box::pin(async move {
                fired.fetch_add(1, Ordering::SeqCst);
                Ok("stale".to_string())
            })
        });
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("readd", "*/5 * * * *", "run");
        let task_id = task.id.clone();
        runner.add_task(task).await?;
        let task = current_task(&runner, &task_id).await?;
        let scheduled_at = Utc
            .with_ymd_and_hms(2026, 8, 13, 0, 1, 0)
            .single()
            .ok_or_else(|| echo_core::error::ReactError::Other("invalid test time".into()))?;
        let occurrence_id =
            scheduled_occurrence_id(&task.id, definition_identity(&task), scheduled_at);
        runner.occurrence_authority.enqueue_if_absent(
            &occurrence_id,
            scheduled_payload(&task, scheduled_at, SchedulerTrigger::Scheduled),
        )?;
        runner.remove_task_exact(&task_id).await?;
        runner.add_task(task).await?;
        let _ = runner.drain_pending(None).await?;
        assert_eq!(fired.load(Ordering::SeqCst), 0);
        let dropped = runner
            .schedule_store()
            .load_occurrence(&occurrence_id)?
            .ok_or_else(|| {
                echo_core::error::ReactError::Other("dropped occurrence missing".into())
            })?;
        assert_eq!(
            dropped.status,
            ScheduleOccurrenceStatus::Failed,
            "a withdrawn occurrence is terminally dropped"
        );
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn stale_callback_cannot_update_recreated_definition() -> echo_core::error::Result<()> {
        let root =
            std::env::temp_dir().join(format!("echo-scheduler-recreate-{}", uuid::Uuid::new_v4()));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let fire_fn: FireFn = Arc::new(|_task| Box::pin(async { Ok("unused".to_string()) }));
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?;
        let old = CronTask::new("old", "*/5 * * * *", "old");
        let old_id = old.id.clone();
        runner.add_task(old).await?;
        let old = current_task(&runner, &old_id).await?;
        runner.remove_task_exact(&old_id).await?;

        runner.add_task(old.clone()).await?;
        assert!(
            runner
                .store
                .update_last_run_for_task(&old, "stale", None)
                .await
                .is_err()
        );
        let cached = runner
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == old_id)
            .ok_or_else(|| echo_core::error::ReactError::Other("recreated task missing".into()))?;
        assert_eq!(cached.last_result, None);
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn live_runner_is_the_only_definition_mutation_owner() -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("tasks.json");
        let store = CronTaskStore::new().with_path(path.clone());
        let same_path = CronTaskStore::new().with_path(path);
        let fire_fn: FireFn = Arc::new(|_| Box::pin(async { Ok("done".into()) }));
        let runner = SchedulerRunner::new(store.clone(), CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("owned", "* * * * *", "run");
        runner.add_task(task.clone()).await?;

        assert!(
            store
                .set_status(&task.id, CronTaskStatus::Disabled)
                .await
                .is_err()
        );
        assert!(same_path.remove(&task.id).await.is_err());
        assert!(store.update_last_run(&task.id, "bypassed").await.is_err());
        assert!(
            same_path
                .add(CronTask::new("other", "* * * * *", "run"))
                .await
                .is_err()
        );
        assert_eq!(runner.list_tasks().await, store.load_all().await?);

        assert!(
            runner
                .set_status(&task.id, CronTaskStatus::Disabled)
                .await?
        );
        assert_eq!(runner.list_tasks().await, store.load_all().await?);
        drop(runner);
        assert!(store.remove(&task.id).await?);
        assert!(same_path.load_all().await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn runner_releases_definition_owner_before_reopen() -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let fire_fn: FireFn = Arc::new(|_| Box::pin(async { Ok("done".into()) }));
        let first = SchedulerRunner::new(
            store.clone(),
            CancellationToken::new(),
            Arc::clone(&fire_fn),
        )
        .await?;
        assert!(
            SchedulerRunner::new(
                store.clone(),
                CancellationToken::new(),
                Arc::clone(&fire_fn),
            )
            .await
            .is_err()
        );
        first.cancel.cancel();
        assert!(
            store
                .add(CronTask::new("blocked", "* * * * *", "run"))
                .await
                .is_err()
        );
        drop(first);
        let second = SchedulerRunner::new(store.clone(), CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("reopened", "* * * * *", "run");
        second.add_task(task.clone()).await?;
        assert_eq!(second.list_tasks().await, store.load_all().await?);
        drop(second);
        assert!(store.remove(&task.id).await?);
        Ok(())
    }

    #[tokio::test]
    async fn runner_claim_loads_a_committed_store_write_after_caller_cancellation()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let backend = Arc::new(ReloadFailureStore {
            inner: echo_state::memory::InMemoryStore::new(),
            fault: AtomicUsize::new(6),
            committed: Notify::new(),
            release: Notify::new(),
        });
        let store = CronTaskStore::with_backend_path_for_test(
            backend.clone(),
            temp.path().join("tasks.json"),
        );
        let task = CronTask::new("committed", "* * * * *", "run");
        let writer = tokio::spawn({
            let store = store.clone();
            let task = task.clone();
            async move { store.add(task).await }
        });
        backend.committed.notified().await;
        let fire_fn: FireFn = Arc::new(|_| Box::pin(async { Ok("done".into()) }));
        let mut constructor = tokio::spawn({
            let store = store.clone();
            async move { SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await }
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut constructor)
                .await
                .is_err()
        );
        writer.abort();
        assert!(writer.await.is_err());
        let runner = constructor
            .await
            .map_err(|error| ledger_error("runner claim", error))??;
        assert_eq!(runner.list_tasks().await, store.load_all().await?);
        assert_eq!(runner.list_tasks().await.len(), 1);
        assert!(
            store
                .set_status(&task.id, CronTaskStatus::Disabled)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn unanchored_store_clone_cannot_bypass_runner_owner() -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let backend = Arc::new(echo_state::memory::InMemoryStore::new());
        let seeded = CronTaskStore::with_backend_path_for_test(
            backend.clone(),
            temp.path().join("tasks.json"),
        );
        let task = CronTask::new("owned", "* * * * *", "run");
        seeded.add(task.clone()).await?;
        let unanchored = CronTaskStore::with_store(backend.clone()).await?;
        let anchored = unanchored.clone().with_path(temp.path().join("tasks.json"));
        let fire_fn: FireFn = Arc::new(|_| Box::pin(async { Ok("done".into()) }));
        let runner = SchedulerRunner::new(anchored, CancellationToken::new(), fire_fn).await?;

        assert!(
            unanchored
                .set_status(&task.id, CronTaskStatus::Disabled)
                .await
                .is_err()
        );
        assert!(CronTaskStore::with_store(backend).await.is_err());
        assert_eq!(runner.list_tasks().await, unanchored.load_all().await?);
        Ok(())
    }

    #[tokio::test]
    async fn reanchored_store_clone_cannot_bypass_runner_owner() -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let backend = Arc::new(echo_state::memory::InMemoryStore::new());
        let store = CronTaskStore::with_backend_path_for_test(
            backend,
            temp.path().join("first/tasks.json"),
        );
        let reanchored = store
            .clone()
            .with_path(temp.path().join("second/tasks.json"));
        let fire_fn: FireFn = Arc::new(|_| Box::pin(async { Ok("done".into()) }));
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("owned", "* * * * *", "run");
        runner.add_task(task.clone()).await?;

        assert!(reanchored.remove(&task.id).await.is_err());
        assert_eq!(runner.list_tasks().await, reanchored.load_all().await?);
        Ok(())
    }

    #[tokio::test]
    async fn migration_cannot_remove_a_live_runner_definition_file() -> echo_core::error::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let legacy_path = temp.path().join(".echo-agent/scheduler/tasks.json");
        let legacy = CronTaskStore::new().with_path(legacy_path.clone());
        let task = CronTask::new("owned", "* * * * *", "run");
        legacy.add(task).await?;
        let fire_fn: FireFn = Arc::new(|_| Box::pin(async { Ok("done".into()) }));
        let runner = SchedulerRunner::new(legacy, CancellationToken::new(), fire_fn).await?;
        let backend = Arc::new(echo_state::memory::InMemoryStore::new());
        let destination = CronTaskStore::with_backend_path_for_test(
            backend,
            temp.path().join("destination/tasks.json"),
        );

        assert!(destination.migrate_from_path(&legacy_path).await.is_err());
        assert!(legacy_path.exists());
        assert_eq!(runner.list_tasks().await.len(), 1);
        assert!(destination.load_all().await?.is_empty());

        destination
            .add(CronTask::new("existing target", "* * * * *", "run"))
            .await?;
        destination.migrate_from_path(&legacy_path).await?;
        assert!(legacy_path.exists());
        assert_eq!(destination.load_all().await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn run_once_does_not_bypass_disabled_status() -> echo_core::error::Result<()> {
        let root =
            std::env::temp_dir().join(format!("echo-scheduler-run-once-{}", uuid::Uuid::new_v4()));
        let store = CronTaskStore::new().with_path(root.join("tasks.json"));
        let fired = Arc::new(AtomicUsize::new(0));
        let fired_for_fn = Arc::clone(&fired);
        let fire_fn: FireFn = Arc::new(move |_task| {
            let fired = Arc::clone(&fired_for_fn);
            Box::pin(async move {
                fired.fetch_add(1, Ordering::SeqCst);
                Ok("should not fire".to_string())
            })
        });
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("disabled", "*/5 * * * *", "run");
        let task_id = task.id.clone();
        runner.add_task(task).await?;
        runner
            .set_status(&task_id, CronTaskStatus::Disabled)
            .await?;
        assert!(runner.run_once(&task_id).await.is_err());
        assert_eq!(fired.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_manual_runs_admit_and_return_their_own_results()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let entered = Arc::new(tokio::sync::Barrier::new(3));
        let fire_fn: OccurrenceFireFn = Arc::new({
            let entered = Arc::clone(&entered);
            move |invocation| {
                let entered = Arc::clone(&entered);
                Box::pin(async move {
                    entered.wait().await;
                    Ok(invocation.task.name)
                })
            }
        });
        let runner = Arc::new(
            SchedulerRunner::new_with_occurrence_context(store, CancellationToken::new(), fire_fn)
                .await?,
        );
        let first = CronTask::new("first result", "* * * * *", "first");
        let second = CronTask::new("second result", "* * * * *", "second");
        runner.add_task(first.clone()).await?;
        runner.add_task(second.clone()).await?;
        let first_id = first.id;
        let second_id = second.id;
        let first_run = tokio::spawn({
            let runner = Arc::clone(&runner);
            async move { runner.run_once(&first_id).await }
        });
        let second_run = tokio::spawn({
            let runner = Arc::clone(&runner);
            async move { runner.run_once(&second_id).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.wait())
            .await
            .map_err(|_| ledger_error("manual run", "callbacks did not overlap"))?;
        assert_eq!(
            first_run
                .await
                .map_err(|error| ledger_error("first", error))??,
            "first result"
        );
        assert_eq!(
            second_run
                .await
                .map_err(|error| ledger_error("second", error))??,
            "second result"
        );
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_manual_run_before_admission_leaves_no_manual_occurrence()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let fire_fn: FireFn = Arc::new({
            let started = Arc::clone(&started);
            let release = release.clone();
            move |_| {
                let started = Arc::clone(&started);
                let release = release.clone();
                Box::pin(async move {
                    started.notify_one();
                    release.notified().await;
                    Ok("older original callback closed".into())
                })
            }
        });
        let runner =
            Arc::new(SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?);
        let task = CronTask::new("manual", "* * * * *", "run");
        runner.add_task(task.clone()).await?;
        let task = current_task(&runner, &task.id).await?;
        runner.occurrence_authority.enqueue_if_absent(
            "older",
            scheduled_payload(&task, Utc::now(), SchedulerTrigger::Scheduled),
        )?;
        let started_wait = started.notified();
        let manual = tokio::spawn({
            let runner = Arc::clone(&runner);
            async move { runner.run_once(&task.id).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), started_wait)
            .await
            .map_err(|_| ledger_error("manual cancellation", "older callback did not start"))?;
        manual.abort();
        assert!(manual.await.is_err_and(|error| error.is_cancelled()));
        // A cancelled caller must leave no manual occurrence behind.
        let persisted_manual = runner
            .schedule_store()
            .load_occurrence("older")
            .ok()
            .flatten()
            .is_some_and(|_| {
                runner
                    .schedule_store()
                    .occurrence_history(0, 64)
                    .map(|records| {
                        records.iter().any(|record| {
                            record.occurrence.occurrence_id.starts_with("cron-manual:")
                        })
                    })
                    .unwrap_or(false)
            });
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if runner
                    .schedule_store()
                    .load_occurrence("older")
                    .ok()
                    .flatten()
                    .is_some_and(|occurrence| occurrence.status.is_terminal())
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| ledger_error("older original callback", "not physically settled"))?;
        assert!(!persisted_manual);
        Ok(())
    }

    #[tokio::test]
    async fn terminal_commit_error_returns_to_manual_caller_without_replay()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let calls = Arc::new(AtomicUsize::new(0));
        let fire_fn: OccurrenceFireFn = Arc::new({
            let calls = Arc::clone(&calls);
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok("settled".into()) })
            }
        });
        let runner =
            SchedulerRunner::new_with_occurrence_context(store, CancellationToken::new(), fire_fn)
                .await?;
        let task = CronTask::new("manual", "* * * * *", "run");
        runner.add_task(task.clone()).await?;
        runner
            .occurrence_authority
            .settle_after_commit_fault
            .store(true, Ordering::Release);
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(2), runner.run_once(&task.id))
                .await
                .map_err(|_| ledger_error("manual terminal", "caller waited forever"))?;
        assert!(result.is_err());
        runner.drain_pending(None).await?;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn generated_manual_ids_remain_unique_across_restart_without_cold_scan()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let ids = Arc::new(StdMutex::new(Vec::<String>::new()));
        let fire_fn: OccurrenceFireFn = Arc::new({
            let ids = Arc::clone(&ids);
            move |invocation| {
                ids.lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(invocation.occurrence_id);
                Box::pin(async { Ok("done".into()) })
            }
        });
        let schedule_store = memory_schedule_store();
        let runner = SchedulerRunner::new_with_schedule_store(
            store.clone(),
            CancellationToken::new(),
            Arc::clone(&fire_fn),
            schedule_store.clone(),
        )
        .await?;
        let task = CronTask::new("manual identity", "* * * * *", "run");
        runner.add_task(task.clone()).await?;
        let occurrence_count = |runner: &SchedulerRunner| {
            runner
                .schedule_store()
                .history_snapshot()
                .unwrap_or(u64::MAX)
        };
        assert_eq!(runner.run_once(&task.id).await?, "done");
        assert_eq!(runner.run_once(&task.id).await?, "done");
        let before_restart = occurrence_count(&runner);
        assert_eq!(before_restart, 2);
        drop(runner);
        let reopened = SchedulerRunner::new_with_schedule_store(
            store,
            CancellationToken::new(),
            fire_fn,
            schedule_store.clone(),
        )
        .await?;
        assert_eq!(reopened.run_once(&task.id).await?, "done");
        assert_eq!(
            occurrence_count(&reopened),
            3,
            "manual admissions stay unique across a restart"
        );
        let ids = ids.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(ids.len(), 3);
        assert!(
            ids.iter().all(|id| id.starts_with("cron-manual:")),
            "generated manual identities are explicit: {ids:?}"
        );
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "manual identities never repeat");
        Ok(())
    }

    #[tokio::test]
    async fn tick_persists_every_due_occurrence_before_waiting_on_callbacks()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let fire_fn: OccurrenceFireFn = Arc::new({
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            move |invocation| {
                let started = Arc::clone(&started);
                let release = Arc::clone(&release);
                Box::pin(async move {
                    if invocation.task.name == "slow" {
                        started.notify_one();
                        release.notified().await;
                    }
                    Ok(invocation.task.name)
                })
            }
        });
        let runner = Arc::new(
            SchedulerRunner::new_with_occurrence_context(store, CancellationToken::new(), fire_fn)
                .await?,
        );
        let slow = CronTask::new("slow", "* * * * *", "run");
        let fast = CronTask::new("fast", "* * * * *", "run");
        runner.add_task(slow.clone()).await?;
        runner.add_task(fast.clone()).await?;
        let slow = current_task(&runner, &slow.id).await?;
        let fast = current_task(&runner, &fast.id).await?;
        let previous = Utc::now() - chrono::Duration::seconds(95);
        let now = Utc::now();
        *runner.last_tick_at.write().await = previous;
        let fast_at = fast
            .next_run_after(&previous)
            .ok_or_else(|| ledger_error("tick", "fast task has no due scheduled timestamp"))?;
        let slow_at = slow
            .next_run_after(&previous)
            .ok_or_else(|| ledger_error("tick", "slow task has no due scheduled timestamp"))?;
        let started_wait = started.notified();
        let tick = tokio::spawn({
            let runner = Arc::clone(&runner);
            async move { runner.tick_at(now).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), started_wait)
            .await
            .map_err(|_| ledger_error("tick", "slow callback did not start"))?;
        for id in [
            scheduled_occurrence_id(&slow.id, definition_identity(&slow), slow_at),
            scheduled_occurrence_id(&fast.id, definition_identity(&fast), fast_at),
        ] {
            assert!(
                runner.schedule_store().load_occurrence(&id)?.is_some(),
                "every due occurrence is durably admitted before any callback await"
            );
        }
        release.notify_one();
        tick.await
            .map_err(|error| ledger_error("tick join", error))?;
        Ok(())
    }

    #[tokio::test]
    async fn evicted_terminal_occurrence_cannot_repeat_after_tick_or_restart()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let calls = Arc::new(AtomicUsize::new(0));
        let fire_fn: FireFn = Arc::new({
            let calls = Arc::clone(&calls);
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err(echo_core::error::ReactError::Other("known failure".into())) })
            }
        });
        let schedule_store = memory_schedule_store();
        let runner = SchedulerRunner::new_with_store(
            store.clone(),
            CancellationToken::new(),
            Arc::clone(&fire_fn),
            schedule_store.clone(),
        )
        .await?;
        let task = CronTask::new("oversized", "* * * * *", &"x".repeat(300_000));
        runner.add_task(task.clone()).await?;
        let task = current_task(&runner, &task.id).await?;
        let now = Utc::now();
        let previous = now - chrono::Duration::seconds(95);
        let scheduled_at = task
            .next_run_after(&previous)
            .ok_or_else(|| ledger_error("oversized terminal", "task has no due occurrence"))?;
        let occurrence = ScheduledOccurrence {
            task: task.clone(),
            scheduled_at,
        };
        let occurrence_id = scheduled_occurrence_id(
            &task.id,
            definition_identity(&task),
            occurrence.scheduled_at,
        );
        assert!(runner.fire_task(occurrence.clone()).await.is_err());
        assert_eq!(
            stored_status(runner.schedule_store().as_ref(), &occurrence_id),
            Some(ScheduleOccurrenceStatus::Failed),
            "a known terminal failure is stored, not evicted"
        );
        // The same slot never runs again, whatever the retention window is.
        runner.fire_task(occurrence.clone()).await?;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        *runner.last_tick_at.write().await = previous;
        runner.tick_at(now).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(runner);

        let reopened = SchedulerRunner::new_with_store(
            store,
            CancellationToken::new(),
            fire_fn,
            schedule_store.clone(),
        )
        .await?;
        *reopened.last_tick_at.write().await = previous;
        reopened.tick_at(now).await;
        reopened.fire_task(occurrence).await?;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn readded_definition_is_not_suppressed_by_prior_tick_reservation()
    -> echo_core::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(temp.path().join("tasks.json"));
        let fired = Arc::new(AtomicUsize::new(0));
        let fire_fn: FireFn = Arc::new({
            let fired = Arc::clone(&fired);
            move |_task| {
                let fired = Arc::clone(&fired);
                Box::pin(async move {
                    fired.fetch_add(1, Ordering::SeqCst);
                    Ok("done".into())
                })
            }
        });
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire_fn).await?;
        let task = CronTask::new("readd", "* * * * *", "run");
        runner.add_task(task.clone()).await?;
        let previous = Utc::now() - chrono::Duration::seconds(95);
        let now = Utc::now();
        *runner.last_tick_at.write().await = previous;
        runner.tick_at(now).await;
        assert_eq!(fired.load(Ordering::SeqCst), 1);

        runner.remove_task_exact(&task.id).await?;
        runner.add_task(task).await?;
        *runner.last_tick_at.write().await = previous;
        runner.tick_at(now).await;
        assert_eq!(fired.load(Ordering::SeqCst), 2);
        Ok(())
    }
}

#[cfg(test)]
mod management_receipt_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    async fn snapshot(runner: &SchedulerRunner) -> Result<CronTask, Box<dyn std::error::Error>> {
        runner
            .list_tasks()
            .await
            .into_iter()
            .next()
            .ok_or_else(|| std::io::Error::other("task missing").into())
    }

    #[tokio::test]
    async fn replacement_after_started_callback_keeps_original_success() -> TestResult {
        // Uses only the original public API, so the same case can establish
        // the old projection-error failure without depending on new edit types.
        let root = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(root.path().join("tasks.json"));
        let task = store
            .add(CronTask::new("original", "*/5 * * * *", "old"))
            .await?;
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let enter = started.clone();
        let finish = release.clone();
        let fire: FireFn = Arc::new(move |_| {
            let enter = enter.clone();
            let finish = finish.clone();
            Box::pin(async move {
                enter.notify_one();
                finish.notified().await;
                Ok("original callback completed".into())
            })
        });
        let runner = Arc::new(SchedulerRunner::new(store, CancellationToken::new(), fire).await?);
        let owner = runner.clone();
        let id = task.id.clone();
        let observer = tokio::spawn(async move { owner.run_once(&id).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified()).await?;
        runner.remove_task_exact(&task.id).await?;
        runner.add_task(task.clone()).await?;
        release.notify_one();
        assert_eq!(observer.await??, "original callback completed");
        assert_eq!(snapshot(&runner).await?.last_result, None);
        Ok(())
    }

    #[tokio::test]
    async fn edit_after_effect_start_keeps_original_receipt_without_stale_summary() -> TestResult {
        let root = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(root.path().join("tasks.json"));
        let stored = store
            .add(CronTask::new("old", "*/5 * * * *", "old prompt"))
            .await?;
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let started_callback = started.clone();
        let release_callback = release.clone();
        let fire: OccurrenceFireFn = Arc::new(move |invocation| {
            let started = started_callback.clone();
            let release = release_callback.clone();
            Box::pin(async move {
                let captured_old_prompt = invocation.task.prompt == "old prompt";
                started.notify_one();
                release.notified().await;
                if !captured_old_prompt {
                    return Err(ledger_error(
                        "captured callback",
                        "definition snapshot changed",
                    ));
                }
                Ok("old result 中文 👋".into())
            })
        });
        let runner = Arc::new(
            SchedulerRunner::new_with_occurrence_context(
                store.clone(),
                CancellationToken::new(),
                fire,
            )
            .await?,
        );
        let owner = runner.clone();
        let id = stored.id.clone();
        let manual = tokio::spawn(async move { owner.run_once_with_receipt(&id).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified()).await?;
        assert!(matches!(
            store
                .edit(
                    &stored,
                    CronTaskEdit {
                        name: "bypass".into(),
                        cron_expr: "*/5 * * * *".into(),
                        prompt: "bypass".into(),
                        timezone: None,
                        metadata: None,
                    }
                )
                .await,
            Err(SchedulerEditError::AuthorityUnavailable(_))
        ));
        let updated = runner
            .edit_task(
                stored.clone(),
                CronTaskEdit {
                    name: "new".into(),
                    cron_expr: "*/10 * * * *".into(),
                    prompt: "new prompt".into(),
                    timezone: None,
                    metadata: None,
                },
            )
            .await?;
        release.notify_one();
        let receipt = manual.await??;
        assert_eq!(receipt.result, "old result 中文 👋");
        assert_eq!(receipt.occurrence.definition_id, stored.definition_id);
        assert_ne!(receipt.occurrence.definition_id, updated.definition_id);
        assert_eq!(snapshot(&runner).await?.last_result, None);
        assert_eq!(snapshot(&runner).await?.prompt, "new prompt");
        Ok(())
    }

    #[tokio::test]
    async fn manual_identity_and_legacy_wrapper_use_one_original_callback_each() -> TestResult {
        let root = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(root.path().join("tasks.json"));
        let task = store
            .add(CronTask::new("manual", "*/5 * * * *", "prompt"))
            .await?;
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let fire: FireFn = Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("raw callback; no run-id parsing".into()) })
        });
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire).await?;
        let first = runner.run_once_with_receipt(&task.id).await?;
        let second = runner.run_once_with_receipt(&task.id).await?;
        assert_ne!(
            first.occurrence.occurrence_id,
            second.occurrence.occurrence_id
        );
        assert_ne!(first.attempt_id, second.attempt_id);
        assert_eq!(first.attempt, 1);
        assert_eq!(first.occurrence.trigger, SchedulerTrigger::Manual);
        assert_eq!(
            runner.run_once(&task.id).await?,
            "raw callback; no run-id parsing"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[tokio::test]
    async fn callback_failure_and_unsettled_observation_keep_identity_distinct() -> TestResult {
        for unsettled in [false, true] {
            let root = tempfile::tempdir()?;
            let store = CronTaskStore::new().with_path(root.path().join("tasks.json"));
            let task = store
                .add(CronTask::new("failed", "*/5 * * * *", "prompt"))
                .await?;
            let fire: FireFn = Arc::new(move |_| {
                Box::pin(async move {
                    if unsettled {
                        Err(echo_core::error::ReactError::ExecutionNotSettled {
                            run_id: "original callback".into(),
                            execution_id: None,
                        })
                    } else {
                        Err(ledger_error(
                            "callback",
                            "preparation failed before an application run exists",
                        ))
                    }
                })
            });
            let runner = SchedulerRunner::new(store, CancellationToken::new(), fire).await?;
            let Err(error) = runner.run_once_with_receipt(&task.id).await else {
                return Err(std::io::Error::other("failure returned successful receipt").into());
            };
            assert_eq!(
                error.occurrence.as_ref().map(|r| r.task_id.as_str()),
                Some(task.id.as_str())
            );
            assert!(error.attempt_id.is_some());
            if unsettled {
                assert!(matches!(
                    error.cause.as_ref(),
                    SchedulerManualCause::PhysicalSettlement(_)
                ));
                assert!(error.terminal_receipt.is_none());
            } else {
                assert!(matches!(
                    error.cause.as_ref(),
                    SchedulerManualCause::Callback(_)
                ));
                assert!(error.terminal_receipt.is_some());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn committed_terminal_error_does_not_erase_callback_success() -> TestResult {
        let root = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(root.path().join("tasks.json"));
        let task = store
            .add(CronTask::new("commit", "*/5 * * * *", "prompt"))
            .await?;
        let fire: FireFn = Arc::new(|_| Box::pin(async { Ok("real callback result".into()) }));
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire).await?;
        runner
            .occurrence_authority
            .settle_after_commit_fault
            .store(true, Ordering::Release);
        let Err(error) = runner.run_once_with_receipt(&task.id).await else {
            return Err(std::io::Error::other("post-commit error became success").into());
        };
        assert_eq!(
            error.callback_result.as_deref(),
            Some("real callback result")
        );
        let SchedulerManualCause::Store(failure) = *error.cause else {
            return Err(std::io::Error::other("terminal error lost typed store cause").into());
        };
        assert_eq!(failure.outcome, SchedulerCommitOutcome::Committed);
        assert!(!failure.retry_safe);
        // The terminal settlement really committed even though observation failed.
        let occurrence = first_occurrence(&runner)
            .ok_or_else(|| std::io::Error::other("settled occurrence missing"))?;
        assert_eq!(occurrence.status, ScheduleOccurrenceStatus::Settled);
        Ok(())
    }

    #[tokio::test]
    async fn edited_definition_rejects_unstarted_old_claim_and_allows_new_manual() -> TestResult {
        let root = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(root.path().join("tasks.json"));
        let task = store
            .add(CronTask::new("old", "*/5 * * * *", "old"))
            .await?;
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let fire: FireFn = Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("new definition result".into()) })
        });
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire).await?;
        let scheduled_at = Utc::now();
        let occurrence_id =
            scheduled_occurrence_id(&task.id, definition_identity(&task), scheduled_at);
        runner.occurrence_authority.enqueue_if_absent(
            &occurrence_id,
            scheduled_payload(&task, scheduled_at, SchedulerTrigger::Scheduled),
        )?;
        let updated = runner
            .edit_task(
                task.clone(),
                CronTaskEdit {
                    name: "new".into(),
                    cron_expr: "*/10 * * * *".into(),
                    prompt: "new".into(),
                    timezone: None,
                    metadata: None,
                },
            )
            .await?;
        runner.drain_pending(None).await?;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let outcome = runner
            .schedule_store()
            .load_occurrence(&occurrence_id)?
            .map(|occurrence| occurrence.status);
        assert_eq!(outcome, Some(ScheduleOccurrenceStatus::Failed));
        let receipt = runner.run_once_with_receipt(&task.id).await?;
        assert_eq!(receipt.occurrence.definition_id, updated.definition_id);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn real_projection_error_is_not_superseded_or_callback_failure() -> TestResult {
        let root = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(root.path().join("tasks.json"));
        let task = store
            .add(CronTask::new("projection", "*/5 * * * *", "prompt"))
            .await?;
        let fire: FireFn = Arc::new(|_| Box::pin(async { Ok("callback really completed".into()) }));
        let runner = SchedulerRunner::new(store.clone(), CancellationToken::new(), fire).await?;
        store.inject_file_after_replace_reconcile_read_fault();
        let Err(error) = runner.run_once_with_receipt(&task.id).await else {
            return Err(std::io::Error::other("real projection failure was swallowed").into());
        };
        assert!(matches!(
            error.cause.as_ref(),
            SchedulerManualCause::Projection(_)
        ));
        assert_eq!(
            error.callback_result.as_deref(),
            Some("callback really completed")
        );
        assert!(error.terminal_receipt.is_some());
        assert!(store.is_authority_poisoned());
        let stored = first_occurrence(&runner)
            .ok_or_else(|| std::io::Error::other("completed occurrence missing"))?;
        assert_eq!(stored.status, ScheduleOccurrenceStatus::Settled);
        Ok(())
    }

    #[tokio::test]
    async fn committed_claim_failure_keeps_original_attempt_and_receipt() -> TestResult {
        for legacy_recovery in [false, true] {
            let root = tempfile::tempdir()?;
            let store = CronTaskStore::new().with_path(root.path().join("tasks.json"));
            let task = store
                .add(CronTask::new("claim observation", "*/5 * * * *", "prompt"))
                .await?;
            let calls = Arc::new(AtomicUsize::new(0));
            let observed = calls.clone();
            let fire: FireFn = Arc::new(move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok("must not start".into()) })
            });
            let runner = SchedulerRunner::new(store, CancellationToken::new(), fire).await?;
            let legacy_id = "old unprotected occurrence";
            if legacy_recovery {
                // Encode genuine old flat history through the original ledger.
                // This is not permission to replay current protected effects.
                runner.occurrence_authority.enqueue_if_absent(
                    legacy_id,
                    scheduled_payload(&task, Utc::now(), SchedulerTrigger::Scheduled),
                )?;
            }
            // The original claim really commits. Only its observation fails;
            // this does not simulate a physical filesystem sync failure.
            runner
                .occurrence_authority
                .claim_after_commit_fault
                .store(true, Ordering::Release);
            let error = if legacy_recovery {
                let Err(error) = runner
                    .drain_pending_with_admitted(Some(legacy_id), None)
                    .await
                else {
                    return Err(std::io::Error::other("recovery observation error missing").into());
                };
                error
            } else {
                let Err(error) = runner.run_once_with_receipt(&task.id).await else {
                    return Err(std::io::Error::other("manual observation error missing").into());
                };
                error
            };
            let occurrence = error
                .occurrence
                .as_ref()
                .ok_or_else(|| std::io::Error::other("committed occurrence identity lost"))?;
            assert_eq!(occurrence.task_id, task.id);
            assert_eq!(occurrence.definition_id, task.definition_id);
            if legacy_recovery {
                assert_eq!(occurrence.occurrence_id, legacy_id);
            }
            // The claim really committed: the occurrence is in progress with the
            // exact attempt the caller was told about.
            assert_eq!(
                stored_status(runner.schedule_store().as_ref(), &occurrence.occurrence_id),
                Some(ScheduleOccurrenceStatus::InProgress),
                "the committed claim is durably in progress"
            );
            assert!(error.attempt_id.is_some());
            let SchedulerManualCause::Store(failure) = error.cause.as_ref() else {
                return Err(std::io::Error::other("original store cause lost").into());
            };
            assert_eq!(failure.outcome, SchedulerCommitOutcome::Committed);
            assert!(!failure.retry_safe);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn history_is_bounded_snapshot_and_has_no_delivery_side_effects() -> TestResult {
        let root = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(root.path().join("tasks.json"));
        let task = store
            .add(CronTask::new("pages", "*/5 * * * *", "prompt"))
            .await?;
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let fire: FireFn = Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("done".into()) })
        });
        let runner = SchedulerRunner::new(store, CancellationToken::new(), fire).await?;
        runner.run_once_with_receipt(&task.id).await?;
        runner.run_once_with_receipt(&task.id).await?;
        let end = runner.schedule_store().history_snapshot()?;
        assert_eq!(end, 2);
        let first = runner.read_occurrence_history(None, Some(1))?;
        assert_eq!(first.events.len(), 1);
        assert_eq!(first.snapshot_end_sequence, end);
        let cursor = first
            .next_cursor
            .ok_or_else(|| std::io::Error::other("continuation missing"))?;
        let second = runner.read_occurrence_history(Some(cursor.clone()), Some(1))?;
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.snapshot_end_sequence, end);
        assert!(second.events.iter().all(|event| event.sequence <= end));
        assert!(second.next_cursor.is_none());
        // Reading history never claims, settles or replays an occurrence.
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(runner.schedule_store().history_snapshot()?, end);
        runner.run_once_with_receipt(&task.id).await?;
        let refresh = runner.read_occurrence_history(None, None)?;
        assert!(refresh.snapshot_end_sequence > end);
        assert!(matches!(
            runner.read_occurrence_history(None, Some(0)),
            Err(SchedulerHistoryReadError::InvalidLimit { .. })
        ));
        assert!(matches!(
            runner.read_occurrence_history(None, Some(513)),
            Err(SchedulerHistoryReadError::InvalidLimit { .. })
        ));
        let mut bad = cursor.clone();
        bad.retained_floor = 1;
        assert!(matches!(
            runner.read_occurrence_history(Some(bad), None),
            Err(SchedulerHistoryReadError::InvalidCursor)
        ));
        let mut bad = cursor.clone();
        bad.store_identity = "schedule-store:another".to_string();
        assert!(matches!(
            runner.read_occurrence_history(Some(bad), None),
            Err(SchedulerHistoryReadError::StoreMismatch { .. })
        ));
        let mut bad = cursor;
        bad.after_sequence = bad.snapshot_end_sequence.saturating_add(1);
        assert!(matches!(
            runner.read_occurrence_history(Some(bad), None),
            Err(SchedulerHistoryReadError::InvalidCursor)
        ));
        Ok(())
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod sqlite_definition_mode_tests {
    use super::*;
    use crate::scheduler::open_schedule_store;
    use echo_state::sqlite::{DatabaseKind, SqliteDatabase};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn database() -> Result<SqliteDatabase, Box<dyn std::error::Error>> {
        Ok(SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "runner-definition-mode-test",
            Some("workspace"),
        )?)
    }

    fn task(id: &str) -> CronTask {
        let mut task = CronTask::new("daily report", "0 9 * * *", "run the report");
        task.id = id.to_string();
        task.status = CronTaskStatus::Disabled;
        task
    }

    fn edit(prompt: &str) -> CronTaskEdit {
        CronTaskEdit {
            name: "daily report".into(),
            cron_expr: "0 9 * * *".into(),
            prompt: prompt.into(),
            timezone: None,
            metadata: None,
        }
    }

    fn fire_fn() -> OccurrenceFireFn {
        Arc::new(|_invocation| Box::pin(async { Ok("ok".to_string()) }))
    }

    #[tokio::test]
    async fn sqlite_definition_mode_applies_updates_cache_and_rejects_legacy_writes() -> TestResult
    {
        let database = database()?;
        let store = open_schedule_store(&database, "workspace")?;
        let runner = SchedulerRunner::new_with_sqlite_definitions(
            store,
            CancellationToken::new(),
            fire_fn(),
            None,
        )
        .await?;
        let cancel = CancellationToken::new();
        let created = runner
            .compare_and_apply(DefinitionChange::Create(task("task-a")), cancel.clone(), {
                |_transaction, _scope, before, proposed| {
                    assert!(before.is_none());
                    assert_eq!(proposed.map(|task| task.id.as_str()), Some("task-a"));
                    Ok((HostChange::Unchanged, ()))
                }
            })
            .await?
            .current
            .ok_or_else(|| std::io::Error::other("create returned no current task"))?;
        assert_eq!(runner.list_tasks().await.len(), 1);
        assert_eq!(
            runner.list_tasks().await[0].definition_id,
            created.definition_id
        );

        let edited = runner
            .compare_and_apply(
                DefinitionChange::Update {
                    expected: ExpectedDefinition::from_task(&created),
                    edit: Some(edit("edited prompt")),
                    status: Some(CronTaskStatus::Enabled),
                },
                cancel.clone(),
                |_transaction, _scope, before, proposed| {
                    assert_eq!(
                        before.map(|task| task.prompt.as_str()),
                        Some("run the report")
                    );
                    assert_eq!(
                        proposed.map(|task| task.prompt.as_str()),
                        Some("edited prompt")
                    );
                    Ok((HostChange::Unchanged, ()))
                },
            )
            .await?
            .current
            .ok_or_else(|| std::io::Error::other("update returned no current task"))?;
        assert_eq!(edited.control_revision, 1);
        let cached = runner.list_tasks().await;
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].prompt, "edited prompt");
        assert_eq!(cached[0].status, CronTaskStatus::Enabled);

        // The legacy aggregate write entry points reject in this mode so no
        // caller can bypass the versioned transaction.
        assert!(runner.add_task(task("task-b")).await.is_err());
        assert!(
            runner
                .set_status("task-a", CronTaskStatus::Disabled)
                .await
                .is_err()
        );
        assert!(
            runner
                .edit_task(edited.clone(), edit("bypass"))
                .await
                .is_err()
        );
        assert!(runner.remove_task_exact("task-a").await.is_err());
        assert_eq!(runner.list_tasks().await[0].prompt, "edited prompt");

        let retired = runner
            .compare_and_apply(
                DefinitionChange::Retire(ExpectedDefinition::from_task(&edited)),
                cancel,
                |_transaction, _scope, before, proposed| {
                    assert!(before.is_some());
                    assert!(proposed.is_none());
                    Ok((HostChange::Unchanged, ()))
                },
            )
            .await?;
        assert!(retired.current.is_none());
        assert!(runner.list_tasks().await.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn run_once_if_current_rejects_stale_definition_and_host_snapshot_reaches_callback()
    -> TestResult {
        struct Host;
        impl ScheduleAdmissionHost for Host {
            fn snapshot(
                &self,
                _transaction: &echo_state::sqlite::rusqlite::Transaction<'_>,
                _scope: &str,
                draft: &ScheduleOccurrenceDraft,
            ) -> Result<Option<serde_json::Value>, DefinitionError> {
                Ok(Some(serde_json::json!({
                    "binding_revision": 8,
                    "task": draft.schedule_id,
                })))
            }
        }

        let database = database()?;
        let store = open_schedule_store(&database, "workspace")?;
        let seen: Arc<StdMutex<Option<serde_json::Value>>> = Arc::new(StdMutex::new(None));
        let seen_for_fire = Arc::clone(&seen);
        let fire: OccurrenceFireFn = Arc::new(move |invocation| {
            let snapshot = invocation.host_snapshot().cloned();
            let seen = Arc::clone(&seen_for_fire);
            Box::pin(async move {
                if let Ok(mut guard) = seen.lock() {
                    *guard = snapshot;
                }
                Ok("done".to_string())
            })
        });
        let runner = SchedulerRunner::new_with_sqlite_definitions(
            store,
            CancellationToken::new(),
            fire,
            Some(Arc::new(Host)),
        )
        .await?;
        let cancel = CancellationToken::new();
        let mut enabled = task("task-a");
        enabled.status = CronTaskStatus::Enabled;
        let created = runner
            .compare_and_apply(
                DefinitionChange::Create(enabled),
                cancel,
                |_tx, _scope, _, _| Ok((HostChange::Unchanged, ())),
            )
            .await?
            .current
            .ok_or_else(|| std::io::Error::other("create returned no current task"))?;

        let receipt = runner
            .run_once_if_current(ExpectedDefinition::from_task(&created))
            .await?;
        assert_eq!(receipt.result, "done");
        assert_eq!(
            seen.lock().ok().and_then(|guard| guard.clone()),
            Some(serde_json::json!({"binding_revision": 8, "task": "task-a"}))
        );

        let mut stale = ExpectedDefinition::from_task(&created);
        stale.control_revision = created.control_revision + 1;
        let error = runner
            .run_once_if_current(stale)
            .await
            .err()
            .ok_or_else(|| std::io::Error::other("stale definition was accepted"))?;
        assert!(matches!(
            error.cause.as_ref(),
            SchedulerManualCause::DefinitionConflict
        ));
        Ok(())
    }
}
