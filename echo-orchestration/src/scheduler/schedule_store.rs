//! Business storage contract for cron schedules and their occurrences.
//!
//! Authoritative design: `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与
//! 输出去重/design.md` §「业务表权威与状态恢复 / Agent 投递与 cron」 and
//! `chapters/01-数据库表设计.md` §「投递与定时触发」.
//!
//! # Layer split
//!
//! This file is the framework contract only. It names no path, journal,
//! SQL string, transaction handle or SQLite type: a host may implement it with
//! the Echo SQLite business tables, an in-memory map (tests, embeddings) or a
//! remote service it owns. The scheduler's stored facts are:
//!
//! - **configuration** — `schedule_id`, `generation`, `revision`, `enabled`,
//!   `next_due_at` plus an opaque definition payload. `next_due_at` with
//!   `enabled` forms the startup/due index, so recovery never replays a file
//!   journal or scans a JSONL log;
//! - **occurrence** — one trigger instance bound to
//!   `(schedule_id, generation, scheduled_at)`. That triple is the original
//!   trigger identity and must be unique; the store also keeps its status and
//!   the id of the internal delivery record admitted with it.
//!
//! # Semantics the backend must keep
//!
//! 1. A repeated trigger for the same schedule identity, generation and
//!    scheduled time is either refused by a unique constraint or reported as
//!    the already existing occurrence ([`ScheduleAdmission::Existing`]); it must
//!    never enqueue a second occurrence.
//! 2. A new generation for the same schedule does not collide with the old
//!    generation's occurrences at the same scheduled time.
//! 3. Settled or terminally failed occurrences are not delivered again after a
//!    restart; unsettled ones are still returned by
//!    [`ScheduleStore::unsettled_occurrences`].
//! 4. Control changes go through [`ScheduleStore::update_schedule_control`] and
//!    compare the expected revision, so a stale writer cannot resurrect a
//!    disabled schedule.
//! 5. A claim owns one physical attempt ([`ScheduleClaim`]). Settlement compares
//!    both the occurrence status and that exact attempt, so a late result cannot
//!    overwrite a newer attempt. A callback owner that disappears after its
//!    effect started is released by
//!    [`ScheduleStore::release_occurrence_claim`]; the next claim of the *same*
//!    occurrence gets a new attempt and reports
//!    `recovered_after_owner_loss`, which is the original at-least-once
//!    protection for an effect whose external result is unknown.
//! 5. Reads are bounded (`limit`) and answers are taken from current rows; no
//!    call may require replaying history.
//!
//! The contract is deliberately synchronous. Backends that block (SQLite,
//! HTTP) own their own admission/deadline handling and the caller keeps the
//! same short-operation discipline as the rest of the scheduler.

use super::cron_task::CronTask;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

/// Codec version for the occurrence identity, so the encoding can only change
/// together with an explicit generation change.
const OCCURRENCE_ID_VERSION: u8 = 1;

/// Durable status of one trigger instance.
///
/// The vocabulary is intentionally small: the physical attempt/owner-loss
/// detail belongs to the internal delivery record (`delivery_id`), not to the
/// occurrence row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ScheduleOccurrenceStatus {
    /// Admitted and not yet claimed by a callback owner.
    Pending,
    /// A callback owner claimed the occurrence and has not settled it.
    InProgress,
    /// The callback settled; it is never delivered again.
    Settled,
    /// The callback reported a known failure; it is never retried.
    Failed,
}

impl ScheduleOccurrenceStatus {
    /// Stable text stored in the business tables.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Settled => "settled",
            Self::Failed => "failed",
        }
    }

    /// Parse the stored text. Unknown values fail closed instead of being
    /// treated as `Pending`, which could redeliver a settled occurrence.
    pub fn parse(value: &str) -> Result<Self, ScheduleStoreError> {
        match value {
            "pending" => Ok(Self::Pending),
            "in_progress" => Ok(Self::InProgress),
            "settled" => Ok(Self::Settled),
            "failed" => Ok(Self::Failed),
            other => Err(ScheduleStoreError::Backend(format!(
                "unknown schedule occurrence status '{other}'"
            ))),
        }
    }

    /// Whether the occurrence still needs a delivery owner after a restart.
    pub fn is_unsettled(self) -> bool {
        matches!(self, Self::Pending | Self::InProgress)
    }

    /// Whether the occurrence must never be delivered again.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Settled | Self::Failed)
    }

    /// The statuses [`ScheduleStore::unsettled_occurrences`] returns.
    pub const UNSETTLED: [Self; 2] = [Self::Pending, Self::InProgress];
}

/// One schedule configuration row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleConfig {
    /// Stable scheduler task identity (`CronTask::id` for Echo).
    pub schedule_id: String,
    /// Immutable identity of this definition generation. Occurrences bind to
    /// it, so remove/re-add cannot resurrect the prior definition.
    pub generation: String,
    /// Monotonic control revision. Every control write increments it and stale
    /// writers are refused by the expected-revision check.
    pub revision: u64,
    /// Whether the schedule currently produces new occurrences.
    pub enabled: bool,
    /// Next planned trigger time, or `None` while disabled/unscheduled. The
    /// startup recovery reads this field through the due index.
    pub next_due_at: Option<DateTime<Utc>>,
    /// Opaque definition payload owned by the caller (Echo stores the
    /// `CronTask` plus its policy there).
    pub payload: serde_json::Value,
}

impl ScheduleConfig {
    /// Build the configuration row for one `CronTask`.
    ///
    /// The generation reuses the scheduler's existing definition identity
    /// (`definition_id`, falling back to `created_at`), so an occurrence's
    /// uniqueness dimensions stay exactly the original ones.
    pub fn for_task(
        task: &CronTask,
        revision: u64,
        next_due_at: Option<DateTime<Utc>>,
    ) -> Result<Self, ScheduleStoreError> {
        let payload = serde_json::to_value(task).map_err(|error| {
            ScheduleStoreError::Invalid(format!("encode schedule definition: {error}"))
        })?;
        Ok(Self {
            schedule_id: task.id.clone(),
            generation: definition_generation(task),
            revision,
            enabled: task.status == super::cron_task::CronTaskStatus::Enabled,
            next_due_at,
            payload,
        })
    }

    /// Whether the due index should treat this row as due at `now`.
    ///
    /// This mirrors the scheduler's original tick policy: only enabled
    /// configurations with a planned time at or before `now` produce work.
    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        self.enabled && self.next_due_at.is_some_and(|due| due <= now)
    }
}

/// Definition generation of a cron task, matching the runner's identity rule.
pub fn definition_generation(task: &CronTask) -> String {
    if task.definition_id.is_empty() {
        task.created_at.clone()
    } else {
        task.definition_id.clone()
    }
}

/// Stable occurrence identity for one trigger slot.
///
/// Only the schedule identity, the generation and the scheduled time take part:
/// a retried tick, a restarted process or a duplicated admission all address
/// the same occurrence.
pub fn scheduled_occurrence_id(
    schedule_id: &str,
    generation: &str,
    scheduled_at: DateTime<Utc>,
) -> String {
    let identity =
        serde_json::to_vec(&(OCCURRENCE_ID_VERSION, schedule_id, generation, scheduled_at))
            .unwrap_or_default();
    let digest = Sha256::digest(identity);
    format!("cron-scheduled:{digest:x}")
}

/// A request to admit one trigger instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleOccurrenceDraft {
    pub schedule_id: String,
    pub generation: String,
    pub scheduled_at: DateTime<Utc>,
    /// Occurrence identity. Callers normally leave this `None` and let the
    /// store derive [`scheduled_occurrence_id`], which keeps the identity
    /// canonical across restarts.
    pub occurrence_id: Option<String>,
    /// Definition snapshot captured at admission, not the mutable current one.
    pub payload: serde_json::Value,
}

impl ScheduleOccurrenceDraft {
    /// Draft for one scheduled trigger of a cron task.
    pub fn for_task(
        task: &CronTask,
        scheduled_at: DateTime<Utc>,
    ) -> Result<Self, ScheduleStoreError> {
        let payload = serde_json::to_value(task).map_err(|error| {
            ScheduleStoreError::Invalid(format!("encode occurrence definition: {error}"))
        })?;
        Ok(Self {
            schedule_id: task.id.clone(),
            generation: definition_generation(task),
            scheduled_at,
            occurrence_id: None,
            payload,
        })
    }

    /// Canonical identity of this draft.
    pub fn canonical_occurrence_id(&self) -> String {
        self.occurrence_id.clone().unwrap_or_else(|| {
            scheduled_occurrence_id(&self.schedule_id, &self.generation, self.scheduled_at)
        })
    }
}

/// One stored trigger instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleOccurrence {
    pub occurrence_id: String,
    pub schedule_id: String,
    pub generation: String,
    pub scheduled_at: DateTime<Utc>,
    pub status: ScheduleOccurrenceStatus,
    /// Internal delivery record committed with this occurrence, when the
    /// scheduler admitted one.
    pub delivery_id: Option<String>,
    /// Definition snapshot captured at admission.
    pub payload: serde_json::Value,
}

/// Result of [`ScheduleStore::admit_occurrence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleAdmission {
    /// The trigger identity was unused and has just been persisted.
    Enqueued(ScheduleOccurrence),
    /// The trigger identity already existed; this is the stored occurrence and
    /// nothing was written.
    Existing(ScheduleOccurrence),
}

impl ScheduleAdmission {
    /// The occurrence addressed by the admission, new or existing.
    pub fn occurrence(&self) -> &ScheduleOccurrence {
        match self {
            Self::Enqueued(occurrence) | Self::Existing(occurrence) => occurrence,
        }
    }

    /// True only for the admission that actually created the row.
    pub fn was_enqueued(&self) -> bool {
        matches!(self, Self::Enqueued(_))
    }
}

/// One claimed trigger instance and the physical attempt the store assigned.
///
/// The attempt identity is the same fact the internal delivery record keeps for
/// this occurrence (`echo_agent_delivery` / `echo_agent_delivery_attempt` in the
/// Echo schema), so a scheduler attempt, its delivery attempt and any later
/// settlement all name one execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleClaim {
    /// Stored trigger instance being delivered.
    pub occurrence: ScheduleOccurrence,
    /// Opaque identity of this physical attempt; changes on every claim.
    pub attempt_id: String,
    /// Monotonic attempt number within the occurrence, starting at `1`.
    pub attempt: u32,
    /// Claim instant recorded by the backend.
    pub claimed_at: DateTime<Utc>,
    /// True when a previous attempt for this occurrence started its effect and
    /// was released after its owner disappeared. The callback replays a
    /// possibly-applied effect under the original at-least-once protection.
    pub recovered_after_owner_loss: bool,
}

impl ScheduleClaim {
    pub fn occurrence_id(&self) -> &str {
        &self.occurrence.occurrence_id
    }
}

/// Terminal settlement of one exact claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleSettlement {
    /// `Settled` (callback completed) or `Failed` (known terminal failure).
    pub status: ScheduleOccurrenceStatus,
    /// Human-readable terminal reason retained with the occurrence.
    pub reason: Option<String>,
}

impl ScheduleSettlement {
    pub fn settled(reason: Option<String>) -> Self {
        Self {
            status: ScheduleOccurrenceStatus::Settled,
            reason,
        }
    }

    pub fn failed(reason: Option<String>) -> Self {
        Self {
            status: ScheduleOccurrenceStatus::Failed,
            reason,
        }
    }
}

/// One stored occurrence plus the backend's monotonic history order.
///
/// `sequence` is an opaque, backend-owned ordering value (SQLite uses the
/// occurrence row's insertion order). It is the bounded-history cursor, not a
/// second occurrence identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleOccurrenceRecord {
    pub sequence: u64,
    pub occurrence: ScheduleOccurrence,
}

/// Typed contract failure. Backends keep their real cause in `Backend`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScheduleStoreError {
    /// No configuration row for this schedule identity.
    NotFound { schedule_id: String },
    /// A control write compared its expected revision and lost.
    RevisionConflict {
        schedule_id: String,
        expected: u64,
        actual: Option<u64>,
    },
    /// The control revision cannot be incremented without wrapping.
    RevisionExhausted { schedule_id: String },
    /// The caller supplied data the contract cannot represent.
    Invalid(String),
    /// The admission-time host extension rejected the snapshot or failed.
    Host(String),
    /// The backend failed. The real cause is retained in the message.
    Backend(String),
}

impl ScheduleStoreError {
    /// Wrap any backend error while keeping its text.
    pub fn backend(error: impl std::fmt::Display) -> Self {
        Self::Backend(error.to_string())
    }

    /// Whether a control writer lost the revision race.
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::RevisionConflict { .. })
    }
}

impl std::fmt::Display for ScheduleStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound { schedule_id } => {
                write!(formatter, "schedule '{schedule_id}' does not exist")
            }
            Self::RevisionConflict {
                schedule_id,
                expected,
                actual,
            } => write!(
                formatter,
                "schedule '{schedule_id}' revision conflict: expected {expected}, actual {actual:?}"
            ),
            Self::RevisionExhausted { schedule_id } => write!(
                formatter,
                "schedule '{schedule_id}' control revision is exhausted"
            ),
            Self::Invalid(message) => write!(formatter, "invalid schedule data: {message}"),
            Self::Host(message) => write!(formatter, "schedule admission host failed: {message}"),
            Self::Backend(message) => write!(formatter, "schedule store backend failed: {message}"),
        }
    }
}

impl std::error::Error for ScheduleStoreError {}

impl From<ScheduleStoreError> for echo_core::error::ReactError {
    fn from(error: ScheduleStoreError) -> Self {
        match error {
            ScheduleStoreError::NotFound { schedule_id } => {
                Self::Other(format!("scheduler schedule '{schedule_id}' does not exist"))
            }
            other => Self::Other(other.to_string()),
        }
    }
}

/// Business storage for schedule configurations and trigger instances.
///
/// Implementations must be safe to share between the runner's async tasks and
/// must make each method atomic: one call either commits its whole effect or
/// leaves the stored state unchanged.
pub trait ScheduleStore: Send + Sync {
    /// Read one configuration row.
    fn load_schedule(
        &self,
        schedule_id: &str,
    ) -> Result<Option<ScheduleConfig>, ScheduleStoreError>;

    /// Insert or replace a configuration row.
    ///
    /// Used when a definition is added or replaced (a new generation). Control
    /// changes of an existing generation go through
    /// [`Self::update_schedule_control`] so they can compare the revision.
    fn store_schedule(&self, config: &ScheduleConfig) -> Result<(), ScheduleStoreError>;

    /// Apply one control change if the stored revision still matches
    /// `expected_revision`, and return the new revision.
    ///
    /// A mismatch is reported as [`ScheduleStoreError::RevisionConflict`] and
    /// writes nothing, so disable followed by enable cannot admit work that was
    /// selected before either write.
    fn update_schedule_control(
        &self,
        schedule_id: &str,
        expected_revision: u64,
        enabled: bool,
        next_due_at: Option<DateTime<Utc>>,
    ) -> Result<u64, ScheduleStoreError>;

    /// Configurations due at `now`, ordered by `next_due_at` then
    /// `schedule_id`.
    ///
    /// This is the startup/recovery read and must be answered from the
    /// `(enabled, next_due_at)` index; implementing it by scanning a historical
    /// log is not allowed.
    fn due_schedules(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<ScheduleConfig>, ScheduleStoreError>;

    /// Admit one trigger instance.
    ///
    /// Must be idempotent for `(schedule_id, generation, scheduled_at)`:
    /// returns [`ScheduleAdmission::Existing`] instead of writing a duplicate.
    fn admit_occurrence(
        &self,
        draft: &ScheduleOccurrenceDraft,
    ) -> Result<ScheduleAdmission, ScheduleStoreError>;

    /// Read one occurrence by its identity.
    fn load_occurrence(
        &self,
        occurrence_id: &str,
    ) -> Result<Option<ScheduleOccurrence>, ScheduleStoreError>;

    /// Unsettled occurrences, ordered by `scheduled_at` then `occurrence_id`.
    ///
    /// This is the restart recovery read: it returns work that still needs a
    /// delivery owner and never the settled/terminally failed rows.
    fn unsettled_occurrences(
        &self,
        limit: usize,
    ) -> Result<Vec<ScheduleOccurrence>, ScheduleStoreError>;

    /// Compare-and-set one occurrence status.
    ///
    /// Returns `false` when the stored status no longer equals
    /// `expected_status` (a late settlement lost the race and writes nothing).
    /// This is the status-only form used by direct store clients; the runner
    /// settles through [`Self::settle_occurrence_claim`], which also compares the
    /// attempt.
    fn settle_occurrence(
        &self,
        occurrence_id: &str,
        expected_status: ScheduleOccurrenceStatus,
        status: ScheduleOccurrenceStatus,
        delivery_id: Option<&str>,
    ) -> Result<bool, ScheduleStoreError>;

    /// Claim the oldest claimable occurrence and assign a fresh attempt.
    ///
    /// An occurrence is claimable while it is `pending`, or `in_progress` with no
    /// started effect (its owner disappeared before starting, or it was released
    /// by [`Self::release_occurrence_claim`]). An occurrence that already owns a
    /// started, unreleased effect is skipped, so a manual run or a later due
    /// occurrence is not blocked behind an in-flight callback; the original
    /// scheduler frontier selected the same first *unstarted* record.
    fn claim_occurrence(
        &self,
        at: DateTime<Utc>,
    ) -> Result<Option<ScheduleClaim>, ScheduleStoreError>;

    /// Record that this exact attempt started its external effect.
    ///
    /// After this call a restart cannot treat the occurrence as new work: it is
    /// returned by [`Self::in_flight_claims`] until it is settled or released.
    fn begin_occurrence_effect(
        &self,
        claim: &ScheduleClaim,
        at: DateTime<Utc>,
    ) -> Result<(), ScheduleStoreError>;

    /// Claims whose started effect has neither settled nor been released.
    fn in_flight_claims(&self, limit: usize) -> Result<Vec<ScheduleClaim>, ScheduleStoreError>;

    /// Whether one exact occurrence owns an unreleased started effect.
    ///
    /// This is the per-occurrence form of [`Self::in_flight_claims`]; it never
    /// depends on a bounded scan.
    fn in_flight_occurrence(&self, occurrence_id: &str) -> Result<bool, ScheduleStoreError>;

    /// Release a claim whose callback owner disappeared.
    ///
    /// The occurrence stays unsettled, the attempt is recorded as an unknown
    /// external effect, and the next claim of the same occurrence reports
    /// `recovered_after_owner_loss`. Returns `false` when the attempt is no
    /// longer current.
    fn release_occurrence_claim(
        &self,
        claim: &ScheduleClaim,
        reason: &str,
        at: DateTime<Utc>,
    ) -> Result<bool, ScheduleStoreError>;

    /// Settle one exact claim.
    ///
    /// Returns `false` when the stored occurrence is no longer in progress or
    /// the attempt is no longer current; nothing is written in that case.
    fn settle_occurrence_claim(
        &self,
        claim: &ScheduleClaim,
        settlement: &ScheduleSettlement,
        at: DateTime<Utc>,
    ) -> Result<bool, ScheduleStoreError>;

    /// Stable identity of this store, used to bind history cursors.
    fn store_identity(&self) -> String;

    /// Latest history order value, frozen as the snapshot end of a history page.
    fn history_snapshot(&self) -> Result<u64, ScheduleStoreError>;

    /// Occurrences after `after_sequence`, in history order, bounded by `limit`.
    ///
    /// This is the bounded read model the GUI pages through; it reads current
    /// occurrence rows and never replays a change history.
    fn occurrence_history(
        &self,
        after_sequence: u64,
        limit: usize,
    ) -> Result<Vec<ScheduleOccurrenceRecord>, ScheduleStoreError>;
}

/// One in-memory attempt of an occurrence.
#[derive(Debug, Clone)]
struct InMemoryAttempt {
    attempt_id: String,
    attempt: u32,
    claimed_at: DateTime<Utc>,
    /// The exact attempt started its external effect.
    effect_started: bool,
    /// A started effect was released after its owner disappeared; the next claim
    /// replays it and reports `recovered_after_owner_loss`.
    released: bool,
}

/// Backend-neutral in-memory implementation of [`ScheduleStore`].
///
/// It is a real store (not a test stub): embeddings without a database and
/// framework tests can run the scheduler contract with it, and the SQLite
/// backend can be checked against the same observable rules. The store owns
/// process-local durability only: a host that needs restart recovery injects its
/// database-backed implementation instead.
#[derive(Debug)]
pub struct InMemoryScheduleStore {
    identity: String,
    schedules: Mutex<BTreeMap<String, ScheduleConfig>>,
    occurrences: Mutex<BTreeMap<String, ScheduleOccurrence>>,
    /// `(schedule_id, generation, scheduled_at)` -> occurrence id.
    occurrence_keys: Mutex<HashMap<(String, String, String), String>>,
    /// Attempt fact of the current claim, by occurrence id.
    attempts: Mutex<HashMap<String, InMemoryAttempt>>,
    /// History order of every admitted occurrence.
    sequences: Mutex<BTreeMap<String, u64>>,
    next_sequence: Mutex<u64>,
}

impl Default for InMemoryScheduleStore {
    fn default() -> Self {
        Self {
            identity: format!("in-memory-schedule-store:{}", uuid::Uuid::new_v4()),
            schedules: Mutex::new(BTreeMap::new()),
            occurrences: Mutex::new(BTreeMap::new()),
            occurrence_keys: Mutex::new(HashMap::new()),
            attempts: Mutex::new(HashMap::new()),
            sequences: Mutex::new(BTreeMap::new()),
            next_sequence: Mutex::new(0),
        }
    }
}

impl InMemoryScheduleStore {
    /// Empty store.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock<'a, T>(
        mutex: &'a Mutex<T>,
        name: &str,
    ) -> Result<std::sync::MutexGuard<'a, T>, ScheduleStoreError> {
        mutex
            .lock()
            .map_err(|error| ScheduleStoreError::Backend(format!("{name} lock poisoned: {error}")))
    }

    fn key(
        schedule_id: &str,
        generation: &str,
        scheduled_at: DateTime<Utc>,
    ) -> (String, String, String) {
        (
            schedule_id.to_string(),
            generation.to_string(),
            scheduled_at.to_rfc3339(),
        )
    }
}

impl ScheduleStore for InMemoryScheduleStore {
    fn load_schedule(
        &self,
        schedule_id: &str,
    ) -> Result<Option<ScheduleConfig>, ScheduleStoreError> {
        Ok(Self::lock(&self.schedules, "schedule configuration")?
            .get(schedule_id)
            .cloned())
    }

    fn store_schedule(&self, config: &ScheduleConfig) -> Result<(), ScheduleStoreError> {
        Self::lock(&self.schedules, "schedule configuration")?
            .insert(config.schedule_id.clone(), config.clone());
        Ok(())
    }

    fn update_schedule_control(
        &self,
        schedule_id: &str,
        expected_revision: u64,
        enabled: bool,
        next_due_at: Option<DateTime<Utc>>,
    ) -> Result<u64, ScheduleStoreError> {
        let mut schedules = Self::lock(&self.schedules, "schedule configuration")?;
        let current =
            schedules
                .get(schedule_id)
                .cloned()
                .ok_or_else(|| ScheduleStoreError::NotFound {
                    schedule_id: schedule_id.to_string(),
                })?;
        if current.revision != expected_revision {
            return Err(ScheduleStoreError::RevisionConflict {
                schedule_id: schedule_id.to_string(),
                expected: expected_revision,
                actual: Some(current.revision),
            });
        }
        let revision = current.revision.checked_add(1).ok_or_else(|| {
            ScheduleStoreError::RevisionExhausted {
                schedule_id: schedule_id.to_string(),
            }
        })?;
        schedules.insert(
            schedule_id.to_string(),
            ScheduleConfig {
                revision,
                enabled,
                next_due_at,
                ..current
            },
        );
        Ok(revision)
    }

    fn due_schedules(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<ScheduleConfig>, ScheduleStoreError> {
        let schedules = Self::lock(&self.schedules, "schedule configuration")?;
        let mut due: Vec<ScheduleConfig> = schedules
            .values()
            .filter(|config| config.is_due(now))
            .cloned()
            .collect();
        due.sort_by(|left, right| {
            left.next_due_at
                .cmp(&right.next_due_at)
                .then_with(|| left.schedule_id.cmp(&right.schedule_id))
        });
        due.truncate(limit);
        Ok(due)
    }

    fn admit_occurrence(
        &self,
        draft: &ScheduleOccurrenceDraft,
    ) -> Result<ScheduleAdmission, ScheduleStoreError> {
        let occurrence_id = draft.canonical_occurrence_id();
        let key = Self::key(&draft.schedule_id, &draft.generation, draft.scheduled_at);
        let mut keys = Self::lock(&self.occurrence_keys, "occurrence identity")?;
        let mut occurrences = Self::lock(&self.occurrences, "schedule occurrence")?;
        if let Some(existing) = keys
            .get(&key)
            .and_then(|existing_id| occurrences.get(existing_id))
        {
            return Ok(ScheduleAdmission::Existing(existing.clone()));
        }
        if occurrences.contains_key(&occurrence_id) {
            return Err(ScheduleStoreError::Invalid(format!(
                "occurrence identity '{occurrence_id}' already belongs to another trigger slot"
            )));
        }
        let occurrence = ScheduleOccurrence {
            occurrence_id,
            schedule_id: draft.schedule_id.clone(),
            generation: draft.generation.clone(),
            scheduled_at: draft.scheduled_at,
            status: ScheduleOccurrenceStatus::Pending,
            delivery_id: None,
            payload: draft.payload.clone(),
        };
        keys.insert(key, occurrence.occurrence_id.clone());
        occurrences.insert(occurrence.occurrence_id.clone(), occurrence.clone());
        // History order is the admission order; the sequence is frozen with the
        // row so a page cursor never depends on a later read.
        let mut next_sequence = Self::lock(&self.next_sequence, "occurrence history")?;
        let sequence = next_sequence
            .checked_add(1)
            .ok_or_else(|| ScheduleStoreError::Backend("occurrence history is exhausted".into()))?;
        *next_sequence = sequence;
        Self::lock(&self.sequences, "occurrence history")?
            .insert(occurrence.occurrence_id.clone(), sequence);
        Ok(ScheduleAdmission::Enqueued(occurrence))
    }

    fn load_occurrence(
        &self,
        occurrence_id: &str,
    ) -> Result<Option<ScheduleOccurrence>, ScheduleStoreError> {
        Ok(Self::lock(&self.occurrences, "schedule occurrence")?
            .get(occurrence_id)
            .cloned())
    }

    fn unsettled_occurrences(
        &self,
        limit: usize,
    ) -> Result<Vec<ScheduleOccurrence>, ScheduleStoreError> {
        let occurrences = Self::lock(&self.occurrences, "schedule occurrence")?;
        let mut unsettled: Vec<ScheduleOccurrence> = occurrences
            .values()
            .filter(|occurrence| occurrence.status.is_unsettled())
            .cloned()
            .collect();
        unsettled.sort_by(|left, right| {
            left.scheduled_at
                .cmp(&right.scheduled_at)
                .then_with(|| left.occurrence_id.cmp(&right.occurrence_id))
        });
        unsettled.truncate(limit);
        Ok(unsettled)
    }

    fn settle_occurrence(
        &self,
        occurrence_id: &str,
        expected_status: ScheduleOccurrenceStatus,
        status: ScheduleOccurrenceStatus,
        delivery_id: Option<&str>,
    ) -> Result<bool, ScheduleStoreError> {
        let mut occurrences = Self::lock(&self.occurrences, "schedule occurrence")?;
        let Some(occurrence) = occurrences.get_mut(occurrence_id) else {
            return Ok(false);
        };
        if occurrence.status != expected_status {
            return Ok(false);
        }
        occurrence.status = status;
        if delivery_id.is_some() {
            occurrence.delivery_id = delivery_id.map(str::to_string);
        }
        Ok(true)
    }

    fn claim_occurrence(
        &self,
        at: DateTime<Utc>,
    ) -> Result<Option<ScheduleClaim>, ScheduleStoreError> {
        let mut occurrences = Self::lock(&self.occurrences, "schedule occurrence")?;
        let mut attempts = Self::lock(&self.attempts, "occurrence attempt")?;
        let mut claimable: Vec<(DateTime<Utc>, String)> = occurrences
            .values()
            .filter(|occurrence| occurrence.status.is_unsettled())
            .map(|occurrence| (occurrence.scheduled_at, occurrence.occurrence_id.clone()))
            .collect();
        claimable.sort();
        for (_, occurrence_id) in claimable {
            let previous = attempts.get(&occurrence_id).cloned();
            // Only the earliest *unstarted* occurrence can be admitted: an
            // in-flight effect is skipped, exactly like the original
            // `claim_next_available` frontier selection.
            if previous
                .as_ref()
                .is_some_and(|attempt| attempt.effect_started && !attempt.released)
            {
                continue;
            }
            let attempt_number = previous
                .as_ref()
                .map(|attempt| attempt.attempt)
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| {
                    ScheduleStoreError::Backend(format!(
                        "occurrence '{occurrence_id}' attempt number is exhausted"
                    ))
                })?;
            let recovered_after_owner_loss =
                previous.as_ref().is_some_and(|attempt| attempt.released);
            let claimed = InMemoryAttempt {
                attempt_id: uuid::Uuid::new_v4().to_string(),
                attempt: attempt_number,
                claimed_at: at,
                effect_started: false,
                released: false,
            };
            let Some(occurrence) = occurrences.get_mut(&occurrence_id) else {
                continue;
            };
            occurrence.status = ScheduleOccurrenceStatus::InProgress;
            let claim = ScheduleClaim {
                occurrence: occurrence.clone(),
                attempt_id: claimed.attempt_id.clone(),
                attempt: claimed.attempt,
                claimed_at: claimed.claimed_at,
                recovered_after_owner_loss,
            };
            attempts.insert(occurrence_id, claimed);
            return Ok(Some(claim));
        }
        Ok(None)
    }

    fn begin_occurrence_effect(
        &self,
        claim: &ScheduleClaim,
        _at: DateTime<Utc>,
    ) -> Result<(), ScheduleStoreError> {
        let mut attempts = Self::lock(&self.attempts, "occurrence attempt")?;
        match attempts
            .get_mut(claim.occurrence_id())
            .filter(|attempt| attempt.attempt_id == claim.attempt_id)
        {
            Some(attempt) => {
                attempt.effect_started = true;
                attempt.released = false;
                Ok(())
            }
            None => Err(ScheduleStoreError::Invalid(format!(
                "occurrence '{}' attempt '{}' is no longer current",
                claim.occurrence_id(),
                claim.attempt_id
            ))),
        }
    }

    fn in_flight_claims(&self, limit: usize) -> Result<Vec<ScheduleClaim>, ScheduleStoreError> {
        let occurrences = Self::lock(&self.occurrences, "schedule occurrence")?;
        let attempts = Self::lock(&self.attempts, "occurrence attempt")?;
        let mut in_flight = Vec::new();
        for (occurrence_id, attempt) in attempts.iter() {
            if !attempt.effect_started || attempt.released {
                continue;
            }
            let Some(occurrence) = occurrences.get(occurrence_id) else {
                continue;
            };
            if occurrence.status.is_terminal() {
                continue;
            }
            in_flight.push(ScheduleClaim {
                occurrence: occurrence.clone(),
                attempt_id: attempt.attempt_id.clone(),
                attempt: attempt.attempt,
                claimed_at: attempt.claimed_at,
                recovered_after_owner_loss: false,
            });
        }
        in_flight.sort_by(|left, right| {
            left.occurrence
                .scheduled_at
                .cmp(&right.occurrence.scheduled_at)
                .then_with(|| left.occurrence_id().cmp(right.occurrence_id()))
        });
        in_flight.truncate(limit);
        Ok(in_flight)
    }

    fn in_flight_occurrence(&self, occurrence_id: &str) -> Result<bool, ScheduleStoreError> {
        let occurrences = Self::lock(&self.occurrences, "schedule occurrence")?;
        let attempts = Self::lock(&self.attempts, "occurrence attempt")?;
        let Some(occurrence) = occurrences.get(occurrence_id) else {
            return Ok(false);
        };
        if occurrence.status.is_terminal() {
            return Ok(false);
        }
        Ok(attempts
            .get(occurrence_id)
            .is_some_and(|attempt| attempt.effect_started && !attempt.released))
    }

    fn release_occurrence_claim(
        &self,
        claim: &ScheduleClaim,
        _reason: &str,
        _at: DateTime<Utc>,
    ) -> Result<bool, ScheduleStoreError> {
        let mut attempts = Self::lock(&self.attempts, "occurrence attempt")?;
        let Some(attempt) = attempts
            .get_mut(claim.occurrence_id())
            .filter(|attempt| attempt.attempt_id == claim.attempt_id)
        else {
            return Ok(false);
        };
        if !attempt.effect_started || attempt.released {
            return Ok(false);
        }
        // Keep the occurrence in progress: it is still unsettled work. Clearing
        // the started flag lets the next claim assign a new attempt, and the
        // released flag makes that claim report owner-loss recovery.
        attempt.effect_started = false;
        attempt.released = true;
        Ok(true)
    }

    fn settle_occurrence_claim(
        &self,
        claim: &ScheduleClaim,
        settlement: &ScheduleSettlement,
        _at: DateTime<Utc>,
    ) -> Result<bool, ScheduleStoreError> {
        let mut occurrences = Self::lock(&self.occurrences, "schedule occurrence")?;
        let mut attempts = Self::lock(&self.attempts, "occurrence attempt")?;
        let current = attempts
            .get(claim.occurrence_id())
            .is_some_and(|attempt| attempt.attempt_id == claim.attempt_id);
        if !current {
            return Ok(false);
        }
        let Some(occurrence) = occurrences.get_mut(claim.occurrence_id()) else {
            return Ok(false);
        };
        if occurrence.status != ScheduleOccurrenceStatus::InProgress {
            return Ok(false);
        }
        occurrence.status = settlement.status;
        attempts.remove(claim.occurrence_id());
        Ok(true)
    }

    fn store_identity(&self) -> String {
        self.identity.clone()
    }

    fn history_snapshot(&self) -> Result<u64, ScheduleStoreError> {
        Ok(*Self::lock(&self.next_sequence, "occurrence history")?)
    }

    fn occurrence_history(
        &self,
        after_sequence: u64,
        limit: usize,
    ) -> Result<Vec<ScheduleOccurrenceRecord>, ScheduleStoreError> {
        let occurrences = Self::lock(&self.occurrences, "schedule occurrence")?;
        let sequences = Self::lock(&self.sequences, "occurrence history")?;
        let mut ordered: Vec<(u64, String)> = sequences
            .iter()
            .map(|(occurrence_id, sequence)| (*sequence, occurrence_id.clone()))
            .filter(|(sequence, _)| *sequence > after_sequence)
            .collect();
        ordered.sort();
        let mut records = Vec::new();
        for (sequence, occurrence_id) in ordered.into_iter().take(limit) {
            let Some(occurrence) = occurrences.get(&occurrence_id) else {
                continue;
            };
            records.push(ScheduleOccurrenceRecord {
                sequence,
                occurrence: occurrence.clone(),
            });
        }
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn task_at(definition_id: &str) -> CronTask {
        let mut task = CronTask::new("report", "0 9 * * *", "write the report");
        task.definition_id = definition_id.to_string();
        task
    }

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 14, hour, 0, 0)
            .single()
            .unwrap_or_else(Utc::now)
    }

    #[test]
    fn occurrence_identity_depends_on_schedule_generation_and_slot() {
        let first = scheduled_occurrence_id("report", "gen-1", at(9));
        let same = scheduled_occurrence_id("report", "gen-1", at(9));
        let other_slot = scheduled_occurrence_id("report", "gen-1", at(10));
        let other_generation = scheduled_occurrence_id("report", "gen-2", at(9));
        assert_eq!(first, same, "one trigger slot keeps one identity");
        assert_ne!(first, other_slot, "different scheduled times are distinct");
        assert_ne!(
            first, other_generation,
            "a new generation is a new trigger identity"
        );
    }

    #[test]
    fn duplicate_admission_returns_the_stored_occurrence_without_writing() -> TestResult {
        let store = InMemoryScheduleStore::new();
        let task = task_at("gen-1");
        let draft = ScheduleOccurrenceDraft::for_task(&task, at(9))?;
        let first = store.admit_occurrence(&draft)?;
        assert!(first.was_enqueued());
        let second = store.admit_occurrence(&draft)?;
        assert!(!second.was_enqueued());
        assert_eq!(
            first.occurrence().occurrence_id,
            second.occurrence().occurrence_id
        );
        assert_eq!(store.unsettled_occurrences(10)?.len(), 1);
        Ok(())
    }

    #[test]
    fn new_generation_is_not_blocked_by_the_previous_generation() -> TestResult {
        let store = InMemoryScheduleStore::new();
        let first = ScheduleOccurrenceDraft::for_task(&task_at("gen-1"), at(9))?;
        assert!(store.admit_occurrence(&first)?.was_enqueued());
        let second = ScheduleOccurrenceDraft::for_task(&task_at("gen-2"), at(9))?;
        let admitted = store.admit_occurrence(&second)?;
        assert!(admitted.was_enqueued(), "a new generation owns a new slot");
        assert_eq!(admitted.occurrence().generation, "gen-2");
        Ok(())
    }

    #[test]
    fn settled_occurrence_is_not_recovered_and_stale_settlement_is_refused() -> TestResult {
        let store = InMemoryScheduleStore::new();
        let draft = ScheduleOccurrenceDraft::for_task(&task_at("gen-1"), at(9))?;
        let occurrence = store.admit_occurrence(&draft)?.occurrence().clone();
        assert!(store.settle_occurrence(
            &occurrence.occurrence_id,
            ScheduleOccurrenceStatus::Pending,
            ScheduleOccurrenceStatus::Settled,
            Some("delivery-1"),
        )?);
        assert!(
            !store.settle_occurrence(
                &occurrence.occurrence_id,
                ScheduleOccurrenceStatus::Pending,
                ScheduleOccurrenceStatus::Failed,
                None,
            )?,
            "a late settlement must not overwrite the settled row"
        );
        assert!(store.unsettled_occurrences(10)?.is_empty());
        let stored = store
            .load_occurrence(&occurrence.occurrence_id)?
            .ok_or_else(|| std::io::Error::other("stored occurrence missing"))?;
        assert_eq!(stored.status, ScheduleOccurrenceStatus::Settled);
        assert_eq!(stored.delivery_id.as_deref(), Some("delivery-1"));
        Ok(())
    }

    #[test]
    fn control_update_uses_expected_revision_and_gates_due_work() -> TestResult {
        let store = InMemoryScheduleStore::new();
        let config = ScheduleConfig::for_task(&task_at("gen-1"), 0, Some(at(9)))?;
        store.store_schedule(&config)?;
        assert_eq!(store.due_schedules(at(10), 10)?.len(), 1);

        let schedule_id = config.schedule_id.clone();
        let revision = store.update_schedule_control(&schedule_id, 0, false, None)?;
        assert_eq!(revision, 1);
        assert!(
            store.due_schedules(at(10), 10)?.is_empty(),
            "a disabled configuration produces no new trigger"
        );
        let conflict = store.update_schedule_control(&schedule_id, 0, true, Some(at(9)));
        assert!(matches!(
            conflict,
            Err(ScheduleStoreError::RevisionConflict {
                actual: Some(1),
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn missing_configuration_is_reported_as_not_found() {
        let store = InMemoryScheduleStore::new();
        assert!(matches!(
            store.update_schedule_control("absent", 0, true, None),
            Err(ScheduleStoreError::NotFound { .. })
        ));
        assert!(
            store
                .load_schedule("absent")
                .is_ok_and(|config| config.is_none())
        );
    }

    #[test]
    fn claim_assigns_a_fresh_attempt_and_settles_only_that_attempt() -> TestResult {
        let store = InMemoryScheduleStore::new();
        let draft = ScheduleOccurrenceDraft::for_task(&task_at("gen-1"), at(9))?;
        store.admit_occurrence(&draft)?;
        let first = store
            .claim_occurrence(at(9))?
            .ok_or_else(|| std::io::Error::other("first claim missing"))?;
        assert_eq!(first.attempt, 1);
        assert!(!first.recovered_after_owner_loss);
        assert_eq!(
            first.occurrence.status,
            ScheduleOccurrenceStatus::InProgress
        );

        // A claimed attempt whose effect never started may be re-claimed with a
        // newer attempt; its result is not a recovery of an unknown effect.
        let second = store
            .claim_occurrence(at(9))?
            .ok_or_else(|| std::io::Error::other("second claim missing"))?;
        assert_eq!(second.attempt, 2);
        assert_ne!(second.attempt_id, first.attempt_id);
        assert!(!second.recovered_after_owner_loss);

        let late = store.settle_occurrence_claim(
            &first,
            &ScheduleSettlement::settled(Some("late first attempt".into())),
            at(9),
        )?;
        assert!(!late, "a superseded attempt must not settle the occurrence");
        assert!(store.settle_occurrence_claim(
            &second,
            &ScheduleSettlement::settled(Some("current attempt".into())),
            at(9),
        )?);
        let stored = store
            .load_occurrence(first.occurrence_id())?
            .ok_or_else(|| std::io::Error::other("stored occurrence missing"))?;
        assert_eq!(stored.status, ScheduleOccurrenceStatus::Settled);
        assert!(store.claim_occurrence(at(9))?.is_none());
        Ok(())
    }

    #[test]
    fn started_effect_is_skipped_until_its_owner_releases_it() -> TestResult {
        let store = InMemoryScheduleStore::new();
        let first = ScheduleOccurrenceDraft::for_task(&task_at("gen-1"), at(9))?;
        let second = ScheduleOccurrenceDraft::for_task(&task_at("gen-2"), at(10))?;
        store.admit_occurrence(&first)?;
        let second_admission = store.admit_occurrence(&second)?;
        let claim = store
            .claim_occurrence(at(9))?
            .ok_or_else(|| std::io::Error::other("claim missing"))?;
        store.begin_occurrence_effect(&claim, at(9))?;
        let in_flight = store.in_flight_claims(10)?;
        assert_eq!(in_flight.len(), 1);
        assert_eq!(in_flight[0].attempt_id, claim.attempt_id);
        // The original frontier rule: an in-flight effect is skipped, so later
        // unstarted work is still admitted instead of being blocked.
        let next = store
            .claim_occurrence(at(10))?
            .ok_or_else(|| std::io::Error::other("second claim missing"))?;
        assert_eq!(
            next.occurrence_id(),
            second_admission.occurrence().occurrence_id
        );
        assert_eq!(next.attempt, 1);
        // A claimed-but-unstarted attempt may be re-claimed with a newer attempt;
        // once it starts, both occurrences are in flight and nothing is claimable.
        let reclaimed = store
            .claim_occurrence(at(10))?
            .ok_or_else(|| std::io::Error::other("reclaim missing"))?;
        assert_eq!(reclaimed.occurrence_id(), next.occurrence_id());
        assert_eq!(reclaimed.attempt, 2);
        store.begin_occurrence_effect(&reclaimed, at(10))?;
        assert!(
            store.claim_occurrence(at(10))?.is_none(),
            "both occurrences own started effects"
        );

        assert!(store.release_occurrence_claim(&claim, "callback owner disappeared", at(10))?);
        let still_in_flight = store.in_flight_claims(10)?;
        assert_eq!(still_in_flight.len(), 1);
        assert_eq!(still_in_flight[0].occurrence_id(), next.occurrence_id());
        let recovery = store
            .claim_occurrence(at(10))?
            .ok_or_else(|| std::io::Error::other("recovery claim missing"))?;
        assert_eq!(recovery.occurrence_id(), claim.occurrence_id());
        assert_eq!(recovery.attempt, 2);
        assert!(recovery.recovered_after_owner_loss);
        Ok(())
    }

    #[test]
    fn history_is_a_bounded_ordered_read_of_current_rows() -> TestResult {
        let store = InMemoryScheduleStore::new();
        for hour in [10, 9, 11] {
            store.admit_occurrence(&ScheduleOccurrenceDraft::for_task(
                &task_at("gen-1"),
                at(hour),
            )?)?;
        }
        assert_eq!(store.history_snapshot()?, 3);
        let first = store.occurrence_history(0, 2)?;
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].sequence, 1);
        assert_eq!(first[1].sequence, 2);
        let next = store.occurrence_history(first[1].sequence, 2)?;
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].sequence, 3);
        assert!(store.occurrence_history(3, 2)?.is_empty());
        assert!(
            store
                .store_identity()
                .starts_with("in-memory-schedule-store:")
        );
        Ok(())
    }

    #[test]
    fn settling_an_already_settled_occurrence_writes_nothing() -> TestResult {
        let store = InMemoryScheduleStore::new();
        let draft = ScheduleOccurrenceDraft::for_task(&task_at("gen-1"), at(9))?;
        let occurrence = store.admit_occurrence(&draft)?.occurrence().clone();
        let claim = store
            .claim_occurrence(at(9))?
            .ok_or_else(|| std::io::Error::other("claim missing"))?;
        assert!(store.settle_occurrence_claim(
            &claim,
            &ScheduleSettlement::failed(Some("known failure".into())),
            at(9),
        )?);
        assert!(!store.settle_occurrence_claim(
            &claim,
            &ScheduleSettlement::settled(None),
            at(9),
        )?);
        let stored = store
            .load_occurrence(&occurrence.occurrence_id)?
            .ok_or_else(|| std::io::Error::other("stored occurrence missing"))?;
        assert_eq!(stored.status, ScheduleOccurrenceStatus::Failed);
        Ok(())
    }
}
