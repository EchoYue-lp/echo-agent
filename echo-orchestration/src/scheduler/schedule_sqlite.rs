//! SQLite backend for the scheduler business contract ([`ScheduleStore`]).
//!
//! The DDL below defines the two scheduler-owned tables,
//! `echo_agent_schedule` and `echo_agent_schedule_occurrence`. The neighbouring
//! `echo_agent_content_blob` (shared SQLite foundation) and
//! `echo_agent_delivery` / `echo_agent_delivery_attempt` (delivery lane) tables
//! are owned elsewhere and are referenced, never redefined here:
//!
//! - every occurrence payload is immutable content referenced by
//!   `payload_content_id`, so editing a definition never rewrites history;
//! - every occurrence also owns one internal delivery record in the **same**
//!   database (`delivery_id`), and that record is the authority for the physical
//!   attempt. The physical attempt of a scheduler claim *is* the delivery
//!   attempt (`echo_agent_delivery.current_attempt_id` /
//!   `echo_agent_delivery_attempt.attempt`), so the scheduler never keeps a
//!   second, parallel attempt counter.
//!
//! # Claim and settlement
//!
//! - [`ScheduleStore::claim_occurrence`] delegates to the delivery lane's
//!   `DeliveryStore::claim_next`, which assigns a fresh attempt with one
//!   conditional update; a started, unreleased effect at the head of the queue
//!   blocks new claims, exactly like the original scheduler frontier.
//! - [`ScheduleStore::settle_occurrence_claim`] settles the exact delivery
//!   attempt and occurrence status in one transaction; a superseded attempt
//!   is refused as `StaleClaim` without changing either domain.
//! - [`ScheduleStore::release_occurrence_claim`] records an unknown external
//!   effect (retryable, outcome `outcome_unknown`) without replaying it; the next
//!   claim of the same occurrence gets a new attempt and reports owner-loss
//!   recovery.
//!
//! Admission, claim and settlement share the database owner's transaction with
//! the delivery current row and its attempt. A failed statement or COMMIT does
//! not publish either half, and recovery only reads current business rows.

use super::cron_task::{CronTask, CronTaskStatus};
use super::definition_sqlite::{ScheduleAdmissionHost, payload_with_host_snapshot};
use super::schedule_store::{
    ScheduleAdmission, ScheduleClaim, ScheduleConfig, ScheduleOccurrence, ScheduleOccurrenceDraft,
    ScheduleOccurrenceRecord, ScheduleOccurrenceStatus, ScheduleSettlement, ScheduleStore,
    ScheduleStoreError,
};
use chrono::{DateTime, SecondsFormat, Utc};
use echo_core::error::{ReactError, Result as EchoResult};
use echo_state::delivery::{
    DeliveryClaim, DeliveryEnvelope, DeliveryLedgerConfig, DeliveryOutcome, DeliveryPhase,
    DeliverySettlement, DeliveryStore, DeliveryStoreError, DeliveryTransition, SqliteDeliveryStore,
    SqliteDeliveryTables,
};
use echo_state::sqlite::rusqlite::{Connection, OptionalExtension, Row, params};
use echo_state::sqlite::{
    CODEC_JSON, SqliteDatabase, decode_sequence, encode_sequence, get_content, put_json,
};
use std::sync::Arc;

/// Stable delivery route of the scheduler's internal deliveries.
const SCHEDULER_DELIVERY_ROUTE: &str = "cron-scheduler";

/// Delivery target of one occurrence.
///
/// Each occurrence owns exactly one delivery record in its own target, so the
/// delivery lane's per-target `claim_next` addresses that occurrence alone. That
/// is what reproduces the original scheduler frontier rule: the earliest
/// **unstarted** occurrence is claimed, while an in-flight occurrence is skipped
/// instead of blocking later work.
fn delivery_target(occurrence_id: &str) -> String {
    format!("cron-scheduler\u{1f}{occurrence_id}")
}

/// The two scheduler business tables and their indexes.
///
/// Column order, types, checks, primary keys, unique key and foreign keys are
/// fixed for the current format; only `IF NOT EXISTS` is added so the entry
/// point is idempotent as required by the shared business-schema rules.
pub const SCHEDULE_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_agent_schedule (
    scope_id TEXT NOT NULL,
    schedule_id TEXT NOT NULL,
    generation TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    retired INTEGER NOT NULL DEFAULT 0 CHECK (retired IN (0, 1)),
    next_due_at TEXT,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (scope_id, schedule_id)
);
CREATE INDEX IF NOT EXISTS idx_schedule_due ON echo_agent_schedule(scope_id, enabled, next_due_at, schedule_id);
CREATE INDEX IF NOT EXISTS idx_schedule_current ON echo_agent_schedule(scope_id, retired, schedule_id);

CREATE TABLE IF NOT EXISTS echo_agent_schedule_occurrence (
    scope_id TEXT NOT NULL,
    occurrence_id TEXT NOT NULL,
    schedule_id TEXT NOT NULL,
    schedule_generation TEXT NOT NULL,
    scheduled_at TEXT NOT NULL,
    status TEXT NOT NULL,
    delivery_id TEXT,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (scope_id, occurrence_id),
    UNIQUE (scope_id, schedule_id, schedule_generation, scheduled_at),
    FOREIGN KEY (scope_id, schedule_id) REFERENCES echo_agent_schedule(scope_id, schedule_id),
    FOREIGN KEY (scope_id, delivery_id) REFERENCES echo_agent_delivery(scope_id, delivery_id)
);
CREATE INDEX IF NOT EXISTS idx_occurrence_pending ON echo_agent_schedule_occurrence(scope_id, status, scheduled_at, occurrence_id);
"#;

use echo_state::sqlite::SqliteTableName;

/// 定义、触发实例及其原投递账本的不可变绑定。表名不取自请求。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SqliteScheduleTables {
    pub definition: SqliteTableName,
    pub occurrence: SqliteTableName,
    pub delivery: SqliteDeliveryTables,
}

impl SqliteScheduleTables {
    pub const DEFAULT: Self = Self::new(
        "echo_agent_schedule",
        "echo_agent_schedule_occurrence",
        SqliteDeliveryTables::DEFAULT,
    );

    pub const fn new(
        definition: &'static str,
        occurrence: &'static str,
        delivery: SqliteDeliveryTables,
    ) -> Self {
        Self {
            definition: SqliteTableName::new(definition),
            occurrence: SqliteTableName::new(occurrence),
            delivery,
        }
    }

    fn bind(self, query: &'static str) -> String {
        SqliteTableName::bind(
            query,
            &[
                ("echo_agent_schedule", self.definition),
                ("echo_agent_schedule_occurrence", self.occurrence),
                ("echo_agent_delivery", self.delivery.obligation),
            ],
        )
    }

    pub fn ddl(self) -> String {
        self.bind(SCHEDULE_DDL)
    }

    pub fn ensure(self, database: &SqliteDatabase) -> EchoResult<()> {
        database.transaction_blocking(None, |connection| {
            connection.execute_batch(&self.ddl()).map_err(|error| {
                ReactError::Other(format!("create scheduler business tables: {error}"))
            })
        })
    }
}

/// Create the scheduler business tables in `database`.
///
/// Idempotent: one transaction, `CREATE ... IF NOT EXISTS` only, no read of any
/// other authority. The integration owner registers this next to the other
/// `ensure_*_schema` entry points; [`open_schedule_store`] also calls it so an
/// explicit store opener is self-sufficient.
pub fn ensure_schedule_schema(database: &SqliteDatabase) -> EchoResult<()> {
    SqliteScheduleTables::DEFAULT.ensure(database)
}

/// SQLite implementation of [`ScheduleStore`] bound to one business scope.
///
/// `scope_id` is injected by the caller so this type never guesses the
/// workspace/user partition.
#[derive(Clone)]
pub struct SqliteScheduleStore {
    pub(super) tables: SqliteScheduleTables,
    database: SqliteDatabase,
    scope_id: String,
    definitions_are_authoritative: bool,
    admission_host: Option<Arc<dyn ScheduleAdmissionHost>>,
}

/// Open a schedule store for an explicit business scope.
///
/// Creates the scheduler tables and the delivery tables the occurrence rows
/// reference when they are missing. Both stores share `database`, which is what
/// makes an occurrence and its attempt visible to the same claim.
pub fn open_schedule_store(
    database: &SqliteDatabase,
    scope_id: impl Into<String>,
) -> EchoResult<SqliteScheduleStore> {
    SqliteScheduleStore::open(database, scope_id, SqliteScheduleTables::DEFAULT)
}

impl SqliteScheduleStore {
    /// 使用同一表绑定初始化定义、触发实例、投递和回执。
    pub fn open(
        database: &SqliteDatabase,
        scope_id: impl Into<String>,
        tables: SqliteScheduleTables,
    ) -> EchoResult<Self> {
        let scope_id = scope_id.into();
        if scope_id.is_empty() {
            return Err(ReactError::Other(
                "scheduler business scope must not be empty".into(),
            ));
        }
        tables.delivery.ensure(database)?;
        tables.ensure(database)?;
        Ok(SqliteScheduleStore {
            tables,
            database: database.clone(),
            scope_id,
            definitions_are_authoritative: false,
            admission_host: None,
        })
    }
}

fn delivery_phase_is_in_flight(phase: DeliveryPhase) -> bool {
    matches!(
        phase,
        DeliveryPhase::EffectStarted | DeliveryPhase::MailboxAccepted | DeliveryPhase::Drained
    )
}

fn delivery_error(error: DeliveryStoreError) -> ScheduleStoreError {
    match error {
        DeliveryStoreError::StaleClaim {
            message_id,
            attempt_id,
        } => ScheduleStoreError::Invalid(format!(
            "occurrence '{message_id}' attempt '{attempt_id}' is no longer current"
        )),
        other => ScheduleStoreError::backend(other),
    }
}

/// Due-index recovery read: `(scope_id, enabled, next_due_at, schedule_id)`.
///
/// The test asserting the query plan uses this same string, so the evidence
/// covers the statement the store really runs.
const DUE_SCHEDULES_QUERY: &str =
    "SELECT schedule_id, generation, revision, enabled, next_due_at, payload_content_id
   FROM echo_agent_schedule
  WHERE scope_id = ?1 AND retired = 0 AND enabled = 1 AND next_due_at IS NOT NULL AND next_due_at <= ?2
  ORDER BY next_due_at, schedule_id
  LIMIT ?3";

/// Unsettled-occurrence recovery read: `(scope_id, status, scheduled_at,
/// occurrence_id)`.
const UNSETTLED_OCCURRENCES_QUERY: &str = "SELECT occurrence_id
   FROM echo_agent_schedule_occurrence
  WHERE scope_id = ?1 AND status IN (?2, ?3)
  ORDER BY scheduled_at, occurrence_id
  LIMIT ?4";

/// Bounded history read: occurrence insertion order, strictly after a cursor.
const OCCURRENCE_HISTORY_QUERY: &str = "
   SELECT occurrence_id, schedule_id, schedule_generation, scheduled_at, status, delivery_id,
          payload_content_id, rowid
     FROM echo_agent_schedule_occurrence
    WHERE scope_id = ?1 AND rowid > ?2
    ORDER BY rowid
    LIMIT ?3";

impl SqliteScheduleStore {
    /// Use the definition rows as the authority rather than mirroring cached definitions.
    /// The runner may update a due time only for the exact current incarnation.
    pub fn with_authoritative_definitions(mut self) -> Self {
        self.definitions_are_authoritative = true;
        self
    }

    /// Attach the optional same-transaction admission host extension.
    ///
    /// The host is called once for every newly admitted occurrence, inside the
    /// admission transaction, and its returned snapshot is stored under the
    /// reserved [`super::definition_sqlite::HOST_SNAPSHOT_FIELD`] payload key
    /// in both the occurrence and its internal delivery record. Existing
    /// occurrences and stores without a host keep their original payload bytes.
    pub fn with_admission_host(mut self, host: Arc<dyn ScheduleAdmissionHost>) -> Self {
        self.admission_host = Some(host);
        self
    }

    /// Delivery attempt authority of one occurrence.
    fn delivery(&self, occurrence_id: &str) -> SqliteDeliveryStore<String, serde_json::Value> {
        SqliteDeliveryStore::new(
            self.database.clone(),
            self.scope_id.clone(),
            SCHEDULER_DELIVERY_ROUTE.to_string(),
            delivery_target(occurrence_id),
        )
        .with_tables(self.tables.delivery)
        // Each target owns exactly one occurrence. Its delivery row remains a
        // referenced attempt receipt until the occurrence owner retires it.
        .with_retention(DeliveryLedgerConfig {
            terminal_retention: 1,
            terminal_retention_bytes: usize::MAX,
        })
    }

    /// Business scope of every row this store writes.
    pub fn scope_id(&self) -> &str {
        &self.scope_id
    }

    /// The database owner this store shares with the rest of the business rows.
    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    /// Admit one trigger instance.
    ///
    /// Order: idempotent slot read, identity-collision read, delivery admission,
    /// occurrence insert. The delivery identity equals the occurrence identity, so
    /// a repeated admission cannot create a second delivery record either.
    fn admit(
        &self,
        draft: &ScheduleOccurrenceDraft,
    ) -> Result<ScheduleAdmission, ScheduleStoreError> {
        let scheduled_at = encode_time(draft.scheduled_at);
        let occurrence_id = draft.canonical_occurrence_id();
        self.database.transaction_blocking(None, |transaction| {
            if let Some(existing) = select_occurrence_by_slot(self.tables, transaction, &self.scope_id,
                &draft.schedule_id, &draft.generation, &scheduled_at)? {
                return Ok(ScheduleAdmission::Existing(existing));
            }
            if select_occurrence(self.tables, transaction, &self.scope_id, &occurrence_id)?.is_some() {
                return Err(ScheduleStoreError::Invalid(format!("occurrence identity '{occurrence_id}' belongs to another slot")).into());
            }
            let definition = select_schedule(self.tables, transaction, &self.scope_id, &draft.schedule_id)?
                .ok_or_else(|| ScheduleStoreError::NotFound { schedule_id: draft.schedule_id.clone() })?;
            if !definition.enabled || definition.generation != draft.generation {
                return Err(ScheduleStoreError::Invalid("occurrence belongs to a retired, disabled or superseded definition".to_string()).into());
            }
            if self.definitions_are_authoritative {
                let expected_revision = draft.payload.get("task").and_then(|task| task.get("control_revision")).and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| ScheduleStoreError::Invalid("occurrence is missing its captured definition revision".to_string()))?;
                if expected_revision != definition.revision {
                    return Err(ScheduleStoreError::RevisionConflict { schedule_id: draft.schedule_id.clone(), expected: expected_revision, actual: Some(definition.revision) }.into());
                }
            }
            // The host extension runs in this same transaction, after the
            // definition checks and before either occurrence-owned row exists.
            // A refusal (Err) rolls the whole admission back.
            let host_configured = self.admission_host.is_some();
            let snapshot = match self.admission_host.as_deref() {
                Some(host) => host
                    .snapshot(transaction, &self.scope_id, draft)
                    .map_err(|error| ScheduleStoreError::Host(error.to_string()))?,
                None => None,
            };
            let payload =
                payload_with_host_snapshot(&draft.payload, snapshot.as_ref(), host_configured);
            self.delivery(&occurrence_id).enqueue_in_transaction(transaction,
                DeliveryEnvelope::new(occurrence_id.clone(), SCHEDULER_DELIVERY_ROUTE.to_string(), payload.clone()),
                draft.scheduled_at).map_err(delivery_error)?;
            let payload_content_id = put_json(transaction, CODEC_JSON, &payload)?;
            transaction.execute(&format!("INSERT INTO {}
                (scope_id, occurrence_id, schedule_id, schedule_generation, scheduled_at, status, delivery_id, payload_content_id)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?2, ?7)", self.tables.occurrence),
                params![self.scope_id, occurrence_id, draft.schedule_id, draft.generation, scheduled_at,
                    ScheduleOccurrenceStatus::Pending.as_str(), payload_content_id]).map_err(store_error)?;
            let stored = select_occurrence(self.tables, transaction, &self.scope_id, &occurrence_id)?
                .ok_or_else(|| ScheduleStoreError::Backend("occurrence disappeared inside admission transaction".into()))?;
            Ok(ScheduleAdmission::Enqueued(stored))
        }).map_err(store_error)
    }

    fn eligible_occurrences(
        &self,
        in_flight: bool,
        at: Option<DateTime<Utc>>,
        limit: usize,
    ) -> Result<Vec<ScheduleOccurrence>, ScheduleStoreError> {
        self.database.read_blocking(None, |connection| {
            let filter = if in_flight { "d.status IN ('effect_started','mailbox_accepted','drained')" }
                else { "d.status IN ('persisted','deferred','claimed') AND (d.next_attempt_at IS NULL OR d.next_attempt_at <= ?2)" };
            let sql = format!("SELECT o.occurrence_id FROM {} o
                JOIN {} d ON d.scope_id=o.scope_id AND d.delivery_id=o.delivery_id
                WHERE o.scope_id=?1 AND o.status IN ('pending','in_progress') AND {filter}
                ORDER BY o.scheduled_at,o.occurrence_id LIMIT ?3", self.tables.occurrence, self.tables.delivery.obligation);
            let mut statement = connection.prepare(&sql).map_err(store_error)?;
            let mut rows = statement.query(params![self.scope_id, at.map(encode_time), i64::try_from(limit).unwrap_or(i64::MAX)]).map_err(store_error)?;
            let mut result=Vec::new();
            while let Some(row)=rows.next().map_err(store_error)? {
                let id:String=row.get(0).map_err(store_error)?;
                if let Some(occurrence)=select_occurrence(self.tables, connection,&self.scope_id,&id)? { result.push(occurrence); }
            }
            Ok(result)
        }).map_err(store_error)
    }

    /// Build the delivery claim that names the scheduler claim's exact attempt.
    fn delivery_claim(
        &self,
        claim: &ScheduleClaim,
    ) -> Result<DeliveryClaim<String, serde_json::Value>, ScheduleStoreError> {
        Ok(DeliveryClaim {
            message_id: claim.occurrence.occurrence_id.clone(),
            route: SCHEDULER_DELIVERY_ROUTE.to_string(),
            payload: claim.occurrence.payload.clone(),
            attempt_id: claim.attempt_id.clone(),
            attempt: claim.attempt,
            claimed_at: claim.claimed_at,
        })
    }

    fn occurrence(
        &self,
        occurrence_id: &str,
    ) -> Result<Option<ScheduleOccurrence>, ScheduleStoreError> {
        self.database
            .read_blocking(None, |connection| {
                select_occurrence(self.tables, connection, &self.scope_id, occurrence_id)
                    .map_err(Into::into)
            })
            .map_err(store_error)
    }
}

impl ScheduleStore for SqliteScheduleStore {
    fn load_schedule(
        &self,
        schedule_id: &str,
    ) -> Result<Option<ScheduleConfig>, ScheduleStoreError> {
        self.database
            .read_blocking(None, |connection| {
                select_schedule(self.tables, connection, &self.scope_id, schedule_id)
                    .map_err(Into::into)
            })
            .map_err(store_error)
    }

    fn store_schedule(&self, config: &ScheduleConfig) -> Result<(), ScheduleStoreError> {
        self.database
            .transaction_blocking(None, |transaction| {
                if self.definitions_are_authoritative {
                    let current = select_schedule(self.tables, transaction, &self.scope_id, &config.schedule_id)?
                        .ok_or_else(|| ScheduleStoreError::NotFound { schedule_id: config.schedule_id.clone() })?;
                    if current.generation != config.generation || current.revision != config.revision {
                        return Err(ScheduleStoreError::RevisionConflict { schedule_id: config.schedule_id.clone(), expected: config.revision, actual: Some(current.revision) }.into());
                    }
                    // A cache may lag a callback's summary update. It must never
                    // overwrite the definition payload or a newer due time.
                    if current.payload != config.payload || current.enabled != config.enabled {
                        return Ok(());
                    }
                    if let Some(next_due_at) = config.next_due_at {
                        transaction.execute(&format!("UPDATE {} SET next_due_at=?1 WHERE scope_id=?2 AND schedule_id=?3 AND retired=0", self.tables.definition), params![encode_time(next_due_at), self.scope_id, config.schedule_id]).map_err(store_error)?;
                    }
                    return Ok(());
                }
                let payload_content_id =
                    put_json(transaction, CODEC_JSON, &config.payload).map_err(store_error)?;
                transaction
                    .execute(
                        &format!("INSERT INTO {}
                            (scope_id, schedule_id, generation, revision, enabled, next_due_at, payload_content_id)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(scope_id, schedule_id) DO UPDATE SET
                            generation = excluded.generation,
                            revision = excluded.revision,
                            enabled = excluded.enabled,
                            next_due_at = excluded.next_due_at,
                            payload_content_id = excluded.payload_content_id,
                            retired = 0", self.tables.definition),
                        params![
                            self.scope_id,
                            config.schedule_id,
                            config.generation,
                            encode_sequence(config.revision).as_slice(),
                            config.enabled,
                            config.next_due_at.map(encode_time),
                            payload_content_id,
                        ],
                    )
                    .map_err(store_error)?;
                Ok(())
            })
            .map_err(store_error)
    }

    fn update_schedule_control(
        &self,
        schedule_id: &str,
        expected_revision: u64,
        enabled: bool,
        next_due_at: Option<DateTime<Utc>>,
    ) -> Result<u64, ScheduleStoreError> {
        let revision = expected_revision.checked_add(1).ok_or_else(|| {
            ScheduleStoreError::RevisionExhausted {
                schedule_id: schedule_id.to_string(),
            }
        })?;
        // The closure returns the typed control outcome; a database failure
        // still travels as `Err` so the transaction rolls back. A revision
        // mismatch writes nothing, so committing an empty transaction is safe.
        let outcome: Result<u64, ScheduleStoreError> = self
            .database
            .transaction_blocking(None, |transaction| {
                let updated = transaction
                    .execute(
                        &format!(
                            "UPDATE {}
                            SET revision = ?1, enabled = ?2, next_due_at = ?3
                          WHERE scope_id = ?4 AND schedule_id = ?5 AND revision = ?6 AND retired=0",
                            self.tables.definition
                        ),
                        params![
                            encode_sequence(revision).as_slice(),
                            enabled,
                            next_due_at.map(encode_time),
                            self.scope_id,
                            schedule_id,
                            encode_sequence(expected_revision).as_slice(),
                        ],
                    )
                    .map_err(store_error)?;
                if updated > 0 {
                    return Ok(Ok(revision));
                }
                let actual: Option<Vec<u8>> = transaction
                    .query_row(
                        &format!(
                            "SELECT revision FROM {} WHERE scope_id = ?1 AND schedule_id = ?2",
                            self.tables.definition
                        ),
                        params![self.scope_id, schedule_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(store_error)?;
                Ok(match actual {
                    None => Err(ScheduleStoreError::NotFound {
                        schedule_id: schedule_id.to_string(),
                    }),
                    Some(bytes) => Err(ScheduleStoreError::RevisionConflict {
                        schedule_id: schedule_id.to_string(),
                        expected: expected_revision,
                        actual: Some(decode_sequence(&bytes).map_err(store_error)?),
                    }),
                })
            })
            .map_err(store_error)?;
        outcome
    }

    fn due_schedules(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<ScheduleConfig>, ScheduleStoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.database
            .read_blocking(None, |connection| {
                let mut statement = connection
                    .prepare(&self.tables.bind(DUE_SCHEDULES_QUERY))
                    .map_err(store_error)?;
                let mut rows = statement
                    .query(params![self.scope_id, encode_time(now), limit])
                    .map_err(store_error)?;
                let mut due = Vec::new();
                while let Some(row) = rows.next().map_err(store_error)? {
                    due.push(schedule_from_row(connection, row).map_err(store_error)?);
                }
                Ok(due)
            })
            .map_err(store_error)
    }

    fn admit_occurrence(
        &self,
        draft: &ScheduleOccurrenceDraft,
    ) -> Result<ScheduleAdmission, ScheduleStoreError> {
        self.admit(draft)
    }

    fn load_occurrence(
        &self,
        occurrence_id: &str,
    ) -> Result<Option<ScheduleOccurrence>, ScheduleStoreError> {
        self.occurrence(occurrence_id)
    }

    fn unsettled_occurrences(
        &self,
        limit: usize,
    ) -> Result<Vec<ScheduleOccurrence>, ScheduleStoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.database
            .read_blocking(None, |connection| {
                let mut statement = connection
                    .prepare(&self.tables.bind(UNSETTLED_OCCURRENCES_QUERY))
                    .map_err(store_error)?;
                let mut rows = statement
                    .query(params![
                        self.scope_id,
                        ScheduleOccurrenceStatus::Pending.as_str(),
                        ScheduleOccurrenceStatus::InProgress.as_str(),
                        limit,
                    ])
                    .map_err(store_error)?;
                let mut unsettled = Vec::new();
                while let Some(row) = rows.next().map_err(store_error)? {
                    let occurrence_id: String = row.get(0).map_err(store_error)?;
                    if let Some(occurrence) =
                        select_occurrence(self.tables, connection, &self.scope_id, &occurrence_id)
                            .map_err(store_error)?
                    {
                        unsettled.push(occurrence);
                    }
                }
                Ok(unsettled)
            })
            .map_err(store_error)
    }

    fn settle_occurrence(
        &self,
        occurrence_id: &str,
        expected_status: ScheduleOccurrenceStatus,
        status: ScheduleOccurrenceStatus,
        delivery_id: Option<&str>,
    ) -> Result<bool, ScheduleStoreError> {
        self.database
            .transaction_blocking(None, |transaction| {
                let updated = transaction
                    .execute(
                        &format!(
                            "UPDATE {}
                            SET status = ?1, delivery_id = COALESCE(?2, delivery_id)
                          WHERE scope_id = ?3 AND occurrence_id = ?4 AND status = ?5",
                            self.tables.occurrence
                        ),
                        params![
                            status.as_str(),
                            delivery_id,
                            self.scope_id,
                            occurrence_id,
                            expected_status.as_str(),
                        ],
                    )
                    .map_err(store_error)?;
                Ok(updated > 0)
            })
            .map_err(store_error)
    }

    fn claim_occurrence(
        &self,
        at: DateTime<Utc>,
    ) -> Result<Option<ScheduleClaim>, ScheduleStoreError> {
        // Filter before limiting: old in-flight items cannot hide ready work.
        for occurrence in self.eligible_occurrences(false, Some(at), 64)? {
            let claimed = self
                .database
                .transaction_blocking(None, |transaction| {
                    let Some(current) = select_occurrence(
                        self.tables,
                        transaction,
                        &self.scope_id,
                        &occurrence.occurrence_id,
                    )?
                    else {
                        return Ok(None);
                    };
                    if current.status.is_terminal() {
                        return Ok(None);
                    }
                    let delivery = self.delivery(&current.occurrence_id);
                    let recovered_after_owner_loss = delivery
                        .record_in_transaction(transaction, &current.occurrence_id)
                        .map_err(delivery_error)?
                        .is_some_and(|record| {
                            record.outcome == Some(DeliveryOutcome::OutcomeUnknown)
                        });
                    let Some(claim) = delivery
                        .claim_next_in_transaction(transaction, at)
                        .map_err(delivery_error)?
                    else {
                        return Ok(None);
                    };
                    transaction
                        .execute(
                            &format!(
                                "UPDATE {} SET status='in_progress'
                    WHERE scope_id=?1 AND occurrence_id=?2",
                                self.tables.occurrence
                            ),
                            params![self.scope_id, current.occurrence_id],
                        )
                        .map_err(store_error)?;
                    Ok(Some(ScheduleClaim {
                        occurrence: ScheduleOccurrence {
                            status: ScheduleOccurrenceStatus::InProgress,
                            ..current
                        },
                        attempt_id: claim.attempt_id,
                        attempt: claim.attempt,
                        claimed_at: claim.claimed_at,
                        recovered_after_owner_loss,
                    }))
                })
                .map_err(store_error)?;
            if claimed.is_some() {
                return Ok(claimed);
            }
        }
        Ok(None)
    }

    fn begin_occurrence_effect(
        &self,
        claim: &ScheduleClaim,
        at: DateTime<Utc>,
    ) -> Result<(), ScheduleStoreError> {
        let delivery_claim = self.delivery_claim(claim)?;
        self.delivery(&claim.occurrence.occurrence_id)
            .transition(
                &delivery_claim,
                DeliveryTransition::effect_started(claim.attempt_id.clone()),
                at,
            )
            .map_err(delivery_error)?;
        Ok(())
    }

    fn in_flight_claims(&self, limit: usize) -> Result<Vec<ScheduleClaim>, ScheduleStoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut claims = Vec::new();
        for occurrence in self.eligible_occurrences(true, None, limit)? {
            let delivery = self.delivery(&occurrence.occurrence_id);
            let Some(record) = delivery
                .record(&occurrence.occurrence_id)
                .map_err(delivery_error)?
            else {
                continue;
            };
            if record.terminal || !delivery_phase_is_in_flight(record.phase) {
                continue;
            }
            let (Some(attempt_id), Some(claimed_at)) =
                (record.attempt_id.clone(), record.claimed_at)
            else {
                continue;
            };
            claims.push(ScheduleClaim {
                occurrence,
                attempt_id,
                attempt: record.attempt,
                claimed_at,
                recovered_after_owner_loss: false,
            });
            if claims.len() >= limit {
                break;
            }
        }
        Ok(claims)
    }

    fn in_flight_occurrence(&self, occurrence_id: &str) -> Result<bool, ScheduleStoreError> {
        let Some(record) = self
            .delivery(occurrence_id)
            .record(occurrence_id)
            .map_err(delivery_error)?
        else {
            return Ok(false);
        };
        if record.terminal || !delivery_phase_is_in_flight(record.phase) {
            return Ok(false);
        }
        Ok(self
            .occurrence(occurrence_id)?
            .is_some_and(|occurrence| !occurrence.status.is_terminal()))
    }

    fn release_occurrence_claim(
        &self,
        claim: &ScheduleClaim,
        reason: &str,
        at: DateTime<Utc>,
    ) -> Result<bool, ScheduleStoreError> {
        let delivery_claim = self.delivery_claim(claim)?;
        let settlement = DeliverySettlement::retry(
            None,
            DeliveryOutcome::OutcomeUnknown,
            None,
            Some(reason.to_string()),
            at,
        );
        match self.delivery(&claim.occurrence.occurrence_id).transition(
            &delivery_claim,
            DeliveryTransition::settled(settlement),
            at,
        ) {
            Ok(_) => Ok(true),
            Err(DeliveryStoreError::StaleClaim { .. }) => Ok(false),
            Err(error) => Err(delivery_error(error)),
        }
    }

    fn settle_occurrence_claim(
        &self,
        claim: &ScheduleClaim,
        settlement: &ScheduleSettlement,
        at: DateTime<Utc>,
    ) -> Result<bool, ScheduleStoreError> {
        if !settlement.status.is_terminal() {
            return Err(ScheduleStoreError::Invalid(
                "occurrence settlement must be terminal".into(),
            ));
        }
        let outcome = if settlement.status == ScheduleOccurrenceStatus::Settled {
            DeliveryOutcome::Completed
        } else {
            DeliveryOutcome::Failed
        };
        let delivery_claim = self.delivery_claim(claim)?;
        self.database
            .transaction_blocking(None, |transaction| {
                let Some(current) = select_occurrence(
                    self.tables,
                    transaction,
                    &self.scope_id,
                    &claim.occurrence.occurrence_id,
                )?
                else {
                    return Ok(false);
                };
                if current.status != ScheduleOccurrenceStatus::InProgress {
                    return Ok(false);
                }
                let terminal = DeliverySettlement::terminal(
                    None,
                    outcome,
                    None,
                    settlement.reason.clone(),
                    None,
                );
                match self
                    .delivery(&claim.occurrence.occurrence_id)
                    .transition_in_transaction(
                        transaction,
                        &delivery_claim,
                        DeliveryTransition::settled(terminal),
                        at,
                    ) {
                    Ok(_) => {}
                    Err(DeliveryStoreError::StaleClaim { .. }) => return Ok(false),
                    Err(error) => return Err(delivery_error(error).into()),
                }
                transaction
                    .execute(
                        &format!(
                            "UPDATE {} SET status=?1
                WHERE scope_id=?2 AND occurrence_id=?3 AND status='in_progress'",
                            self.tables.occurrence
                        ),
                        params![
                            settlement.status.as_str(),
                            self.scope_id,
                            claim.occurrence.occurrence_id
                        ],
                    )
                    .map_err(store_error)?;
                Ok(true)
            })
            .map_err(store_error)
    }

    fn store_identity(&self) -> String {
        format!("schedule-store:{}", self.scope_id)
    }

    fn history_snapshot(&self) -> Result<u64, ScheduleStoreError> {
        self.database
            .read_blocking(None, |connection| {
                let rowid: i64 = connection
                    .query_row(
                        &format!(
                            "SELECT COALESCE(MAX(rowid), 0) FROM {} WHERE scope_id = ?1",
                            self.tables.occurrence
                        ),
                        params![self.scope_id],
                        |row| row.get(0),
                    )
                    .map_err(store_error)?;
                Ok(u64::try_from(rowid).unwrap_or(0))
            })
            .map_err(store_error)
    }

    fn occurrence_history(
        &self,
        after_sequence: u64,
        limit: usize,
    ) -> Result<Vec<ScheduleOccurrenceRecord>, ScheduleStoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let after = i64::try_from(after_sequence).unwrap_or(i64::MAX);
        self.database
            .read_blocking(None, |connection| {
                let mut statement = connection
                    .prepare(&self.tables.bind(OCCURRENCE_HISTORY_QUERY))
                    .map_err(store_error)?;
                let mut rows = statement
                    .query(params![self.scope_id, after, limit])
                    .map_err(store_error)?;
                let mut records = Vec::new();
                while let Some(row) = rows.next().map_err(store_error)? {
                    let rowid: i64 = row.get(7).map_err(store_error)?;
                    records.push(ScheduleOccurrenceRecord {
                        sequence: u64::try_from(rowid).unwrap_or(0),
                        occurrence: occurrence_from_row(connection, row).map_err(store_error)?,
                    });
                }
                Ok(records)
            })
            .map_err(store_error)
    }
}

fn store_error(error: impl std::fmt::Display) -> ScheduleStoreError {
    let message = error.to_string();
    let message = message
        .strip_prefix("schedule store backend failed: ")
        .unwrap_or(message.as_str());
    ScheduleStoreError::Backend(message.to_string())
}

fn encode_time(value: DateTime<Utc>) -> String {
    // Fixed-width UTC text keeps the due/pending indexes ordered by time.
    value.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn decode_time(value: &str) -> Result<DateTime<Utc>, ScheduleStoreError> {
    DateTime::parse_from_rfc3339(value)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|error| {
            ScheduleStoreError::Backend(format!(
                "scheduler timestamp '{value}' is not RFC 3339: {error}"
            ))
        })
}

fn read_payload(
    connection: &Connection,
    content_id: &str,
) -> Result<serde_json::Value, ScheduleStoreError> {
    let (codec, bytes) = get_content(connection, content_id)
        .map_err(store_error)?
        .ok_or_else(|| {
            ScheduleStoreError::Backend(format!(
                "scheduler payload content '{content_id}' is missing"
            ))
        })?;
    if codec != CODEC_JSON {
        return Err(ScheduleStoreError::Backend(format!(
            "scheduler payload content '{content_id}' has codec '{codec}' instead of '{CODEC_JSON}'"
        )));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        ScheduleStoreError::Backend(format!(
            "scheduler payload content '{content_id}' is not valid JSON: {error}"
        ))
    })
}

fn schedule_from_row(
    connection: &Connection,
    row: &Row<'_>,
) -> Result<ScheduleConfig, ScheduleStoreError> {
    let schedule_id: String = row.get(0).map_err(store_error)?;
    let generation: String = row.get(1).map_err(store_error)?;
    let revision: Vec<u8> = row.get(2).map_err(store_error)?;
    let enabled: i64 = row.get(3).map_err(store_error)?;
    let next_due_at: Option<String> = row.get(4).map_err(store_error)?;
    let payload_content_id: String = row.get(5).map_err(store_error)?;
    let revision = decode_sequence(&revision).map_err(store_error)?;
    let mut payload = read_payload(connection, &payload_content_id)?;
    if let Ok(mut task) = serde_json::from_value::<CronTask>(payload.clone()) {
        task.control_revision = revision;
        task.status = if enabled != 0 {
            CronTaskStatus::Enabled
        } else {
            CronTaskStatus::Disabled
        };
        payload = serde_json::to_value(task).map_err(store_error)?;
    }
    Ok(ScheduleConfig {
        schedule_id,
        generation,
        revision,
        enabled: enabled != 0,
        next_due_at: next_due_at.as_deref().map(decode_time).transpose()?,
        payload,
    })
}

fn select_schedule(
    tables: SqliteScheduleTables,
    connection: &Connection,
    scope_id: &str,
    schedule_id: &str,
) -> Result<Option<ScheduleConfig>, ScheduleStoreError> {
    connection
        .query_row(
            &format!(
                "SELECT schedule_id, generation, revision, enabled, next_due_at, payload_content_id
               FROM {}
              WHERE scope_id = ?1 AND schedule_id = ?2 AND retired=0",
                tables.definition
            ),
            params![scope_id, schedule_id],
            |row| Ok(schedule_from_row(connection, row)),
        )
        .optional()
        .map_err(store_error)?
        .transpose()
}

fn occurrence_from_row(
    connection: &Connection,
    row: &Row<'_>,
) -> Result<ScheduleOccurrence, ScheduleStoreError> {
    let occurrence_id: String = row.get(0).map_err(store_error)?;
    let schedule_id: String = row.get(1).map_err(store_error)?;
    let generation: String = row.get(2).map_err(store_error)?;
    let scheduled_at: String = row.get(3).map_err(store_error)?;
    let status: String = row.get(4).map_err(store_error)?;
    let delivery_id: Option<String> = row.get(5).map_err(store_error)?;
    let payload_content_id: String = row.get(6).map_err(store_error)?;
    Ok(ScheduleOccurrence {
        occurrence_id,
        schedule_id,
        generation,
        scheduled_at: decode_time(&scheduled_at)?,
        status: ScheduleOccurrenceStatus::parse(&status)?,
        delivery_id,
        payload: read_payload(connection, &payload_content_id)?,
    })
}

const OCCURRENCE_COLUMNS: &str = "occurrence_id, schedule_id, schedule_generation, scheduled_at, status, delivery_id, payload_content_id";

fn select_occurrence(
    tables: SqliteScheduleTables,
    connection: &Connection,
    scope_id: &str,
    occurrence_id: &str,
) -> Result<Option<ScheduleOccurrence>, ScheduleStoreError> {
    connection
        .query_row(
            &format!(
                "SELECT {OCCURRENCE_COLUMNS} FROM {} WHERE scope_id = ?1 AND occurrence_id = ?2",
                tables.occurrence
            ),
            params![scope_id, occurrence_id],
            |row| Ok(occurrence_from_row(connection, row)),
        )
        .optional()
        .map_err(store_error)?
        .transpose()
}

fn select_occurrence_by_slot(
    tables: SqliteScheduleTables,
    connection: &Connection,
    scope_id: &str,
    schedule_id: &str,
    generation: &str,
    scheduled_at: &str,
) -> Result<Option<ScheduleOccurrence>, ScheduleStoreError> {
    connection
        .query_row(
            &format!(
                "SELECT {OCCURRENCE_COLUMNS} FROM {}
                  WHERE scope_id = ?1 AND schedule_id = ?2 AND schedule_generation = ?3 AND scheduled_at = ?4", tables.occurrence
            ),
            params![scope_id, schedule_id, generation, scheduled_at],
            |row| Ok(occurrence_from_row(connection, row)),
        )
        .optional()
        .map_err(store_error)?
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::{CronTask, definition_generation, scheduled_occurrence_id};
    use chrono::TimeZone;
    use echo_state::sqlite::DatabaseKind;

    type TestResult = Result<(), Box<dyn std::error::Error>>;
    type TestOutput<T> = Result<T, Box<dyn std::error::Error>>;

    fn at(hour: u32, minute: u32) -> TestOutput<DateTime<Utc>> {
        Ok(Utc
            .with_ymd_and_hms(2026, 11, 14, hour, minute, 0)
            .single()
            .ok_or_else(|| {
                std::io::Error::other(format!("test timestamp {hour}:{minute} is invalid"))
            })?)
    }

    fn task(definition_id: &str) -> CronTask {
        let mut task = CronTask::new("daily report", "0 9 * * *", "write the report");
        task.definition_id = definition_id.to_string();
        task
    }

    fn database() -> TestOutput<SqliteDatabase> {
        Ok(SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "scheduler-test",
            Some("workspace"),
        )?)
    }

    fn store_at(
        database: &SqliteDatabase,
        definition: &CronTask,
        next_due_at: DateTime<Utc>,
    ) -> TestOutput<SqliteScheduleStore> {
        let store = open_schedule_store(database, "workspace")?;
        store.store_schedule(&ScheduleConfig::for_task(definition, 0, Some(next_due_at))?)?;
        Ok(store)
    }

    fn draft(definition: &CronTask, scheduled_at: DateTime<Utc>) -> ScheduleOccurrenceDraft {
        ScheduleOccurrenceDraft {
            schedule_id: definition.id.clone(),
            generation: definition_generation(definition),
            scheduled_at,
            occurrence_id: None,
            payload: serde_json::json!({"task": definition, "scheduled_at": scheduled_at}),
        }
    }

    #[test]
    fn saved_schedule_is_recovered_from_the_due_index_after_reopen() -> TestResult {
        let database = database()?;
        let definition = task("gen-1");
        {
            let store = store_at(&database, &definition, at(9, 0)?)?;
            assert_eq!(store.due_schedules(at(10, 0)?, 8)?.len(), 1);
        }
        // Reopen through the same database identity; recovery reads the due index.
        let reopened = open_schedule_store(&database, "workspace")?;
        let due = reopened.due_schedules(at(10, 0)?, 8)?;
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].schedule_id, definition.id);
        assert_eq!(due[0].generation, definition_generation(&definition));
        assert!(due[0].is_due(at(10, 0)?));
        assert!(reopened.due_schedules(at(8, 59)?, 8)?.is_empty());
        Ok(())
    }

    #[test]
    fn repeated_trigger_identity_returns_the_existing_occurrence() -> TestResult {
        let database = database()?;
        let definition = task("gen-1");
        let store = store_at(&database, &definition, at(9, 0)?)?;
        let first = store.admit_occurrence(&draft(&definition, at(9, 0)?))?;
        assert!(first.was_enqueued());
        let second = store.admit_occurrence(&draft(&definition, at(9, 0)?))?;
        assert!(!second.was_enqueued());
        assert_eq!(
            first.occurrence().occurrence_id,
            second.occurrence().occurrence_id
        );
        assert_eq!(store.unsettled_occurrences(8)?.len(), 1);

        // The unique key is the durable guarantee, not an in-memory check.
        let direct = database.transaction_blocking(None, |transaction| {
            let existing = first.occurrence();
            let payload_content_id: String = transaction
                .query_row(
                    "SELECT payload_content_id FROM echo_agent_schedule_occurrence WHERE scope_id = ?1 AND occurrence_id = ?2",
                    params!["workspace", existing.occurrence_id],
                    |row| row.get(0),
                )
                .map_err(store_error)?;
            let result = transaction.execute(
                "INSERT INTO echo_agent_schedule_occurrence
                    (scope_id, occurrence_id, schedule_id, schedule_generation, scheduled_at, status, delivery_id, payload_content_id)
                 VALUES (?1, 'another-id', ?2, ?3, ?4, 'pending', NULL, ?5)",
                params![
                    "workspace",
                    existing.schedule_id,
                    existing.generation,
                    encode_time(existing.scheduled_at),
                    payload_content_id,
                ],
            );
            Ok(result.is_err())
        })?;
        assert!(
            direct,
            "UNIQUE(schedule, generation, scheduled_at) must refuse a duplicate slot"
        );
        Ok(())
    }

    #[test]
    fn new_generation_is_not_blocked_by_the_previous_generation() -> TestResult {
        let database = database()?;
        let store = open_schedule_store(&database, "workspace")?;
        let old = task("gen-1");
        store.store_schedule(&ScheduleConfig::for_task(&old, 0, Some(at(9, 0)?))?)?;
        assert!(
            store
                .admit_occurrence(&draft(&old, at(9, 0)?))?
                .was_enqueued()
        );
        let new = task("gen-2");
        store.store_schedule(&ScheduleConfig::for_task(&new, 0, Some(at(9, 0)?))?)?;
        let admitted = store.admit_occurrence(&draft(&new, at(9, 0)?))?;
        assert!(admitted.was_enqueued(), "a new generation owns a new slot");
        assert_eq!(admitted.occurrence().generation, "gen-2");
        assert_eq!(store.unsettled_occurrences(8)?.len(), 2);
        Ok(())
    }

    #[test]
    fn unsettled_occurrence_is_recovered_after_restart_and_settled_is_not() -> TestResult {
        let database = database()?;
        let definition = task("gen-1");
        let store = store_at(&database, &definition, at(9, 0)?)?;
        let unsettled = store
            .admit_occurrence(&draft(&definition, at(9, 0)?))?
            .occurrence()
            .clone();
        let settled = store
            .admit_occurrence(&draft(&definition, at(9, 5)?))?
            .occurrence()
            .clone();
        assert!(store.settle_occurrence(
            &settled.occurrence_id,
            ScheduleOccurrenceStatus::Pending,
            ScheduleOccurrenceStatus::Settled,
            None,
        )?);

        let reopened = open_schedule_store(&database, "workspace")?;
        let recovered = reopened.unsettled_occurrences(8)?;
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].occurrence_id, unsettled.occurrence_id);
        assert_eq!(
            reopened
                .load_occurrence(&settled.occurrence_id)?
                .map(|occurrence| occurrence.status),
            Some(ScheduleOccurrenceStatus::Settled)
        );
        Ok(())
    }

    #[test]
    fn disabled_schedule_produces_no_new_trigger() -> TestResult {
        let database = database()?;
        let definition = task("gen-1");
        let store = store_at(&database, &definition, at(9, 0)?)?;
        assert_eq!(store.due_schedules(at(10, 0)?, 8)?.len(), 1);
        let revision = store.update_schedule_control(&definition.id, 0, false, None)?;
        assert_eq!(revision, 1);
        assert!(
            store.due_schedules(at(10, 0)?, 8)?.is_empty(),
            "a disabled configuration produces no new trigger"
        );
        let stale = store.update_schedule_control(&definition.id, 0, true, Some(at(9, 0)?));
        assert!(matches!(
            stale,
            Err(ScheduleStoreError::RevisionConflict {
                actual: Some(1),
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn claim_carries_the_delivery_attempt_and_settlement_binds_it() -> TestResult {
        let database = database()?;
        let definition = task("gen-1");
        let store = store_at(&database, &definition, at(9, 0)?)?;
        let admitted = store
            .admit_occurrence(&draft(&definition, at(9, 0)?))?
            .occurrence()
            .clone();
        assert_eq!(
            admitted.delivery_id.as_deref(),
            Some(admitted.occurrence_id.as_str()),
            "the occurrence owns its delivery record in the same database"
        );
        let first = store
            .claim_occurrence(at(9, 0)?)?
            .ok_or_else(|| std::io::Error::other("first claim missing"))?;
        assert_eq!(first.attempt, 1);
        assert!(!first.recovered_after_owner_loss);
        // The delivery attempt is the exact same fact.
        let delivery_attempt: String = database.read_blocking(None, |connection| {
            Ok(connection
                .query_row(
                    "SELECT current_attempt_id FROM echo_agent_delivery WHERE scope_id = ?1 AND delivery_id = ?2",
                    params!["workspace", admitted.occurrence_id],
                    |row| row.get(0),
                )
                .map_err(store_error)?)
        })?;
        assert_eq!(delivery_attempt, first.attempt_id);

        // A claimed-but-unstarted attempt may be re-claimed with a newer attempt.
        let second = store
            .claim_occurrence(at(9, 0)?)?
            .ok_or_else(|| std::io::Error::other("second claim missing"))?;
        assert_eq!(second.attempt, 2);
        assert_ne!(second.attempt_id, first.attempt_id);
        assert!(
            !store.settle_occurrence_claim(
                &first,
                &ScheduleSettlement::settled(Some("late first attempt".into())),
                at(9, 0)?,
            )?,
            "a superseded attempt must not settle the occurrence"
        );
        assert!(store.settle_occurrence_claim(
            &second,
            &ScheduleSettlement::settled(Some("current attempt".into())),
            at(9, 0)?,
        )?);
        assert_eq!(
            store
                .load_occurrence(&admitted.occurrence_id)?
                .map(|occurrence| occurrence.status),
            Some(ScheduleOccurrenceStatus::Settled)
        );
        assert!(store.unsettled_occurrences(8)?.is_empty());
        Ok(())
    }

    #[test]
    fn started_effect_is_skipped_until_released_for_owner_loss() -> TestResult {
        let database = database()?;
        let definition = task("gen-1");
        let store = store_at(&database, &definition, at(9, 0)?)?;
        let admitted = store
            .admit_occurrence(&draft(&definition, at(9, 0)?))?
            .occurrence()
            .clone();
        store.admit_occurrence(&draft(&definition, at(9, 5)?))?;
        let claim = store
            .claim_occurrence(at(9, 0)?)?
            .ok_or_else(|| std::io::Error::other("claim missing"))?;
        store.begin_occurrence_effect(&claim, at(9, 0)?)?;
        assert_eq!(store.in_flight_claims(8)?.len(), 1);
        assert!(store.in_flight_occurrence(&claim.occurrence.occurrence_id)?);
        // The original frontier rule skips an in-flight effect, so the later
        // occurrence is still admitted instead of being blocked.
        let later = store
            .claim_occurrence(at(9, 5)?)?
            .ok_or_else(|| std::io::Error::other("later occurrence claim missing"))?;
        assert_ne!(later.occurrence_id(), claim.occurrence_id());
        assert_eq!(later.attempt, 1);
        store.begin_occurrence_effect(&later, at(9, 5)?)?;
        assert!(
            store.claim_occurrence(at(9, 5)?)?.is_none(),
            "every remaining occurrence owns a started effect"
        );

        assert!(store.release_occurrence_claim(&claim, "callback owner disappeared", at(9, 5)?,)?);
        assert_eq!(store.in_flight_claims(8)?.len(), 1);
        let recovery = store
            .claim_occurrence(at(9, 5)?)?
            .ok_or_else(|| std::io::Error::other("recovery claim missing"))?;
        assert_eq!(recovery.occurrence_id(), admitted.occurrence_id);
        assert_eq!(recovery.attempt, 2);
        assert!(recovery.recovered_after_owner_loss);
        // The unknown external effect stays visible until the recovery settles.
        assert!(store.settle_occurrence_claim(
            &recovery,
            &ScheduleSettlement::failed(Some("known terminal failure".into())),
            at(9, 5)?,
        )?);
        assert_eq!(
            store
                .load_occurrence(&admitted.occurrence_id)?
                .map(|occurrence| occurrence.status),
            Some(ScheduleOccurrenceStatus::Failed)
        );
        Ok(())
    }

    #[test]
    fn history_is_a_bounded_snapshot_in_insertion_order() -> TestResult {
        let database = database()?;
        let definition = task("gen-1");
        let store = store_at(&database, &definition, at(9, 0)?)?;
        for minute in [0, 5, 10] {
            store.admit_occurrence(&draft(&definition, at(9, minute)?))?;
        }
        let snapshot = store.history_snapshot()?;
        assert_eq!(snapshot, 3);
        let first = store.occurrence_history(0, 2)?;
        assert_eq!(first.len(), 2);
        assert!(first[0].sequence < first[1].sequence);
        let next = store.occurrence_history(first[1].sequence, 2)?;
        assert_eq!(next.len(), 1);
        assert!(next[0].sequence > first[1].sequence);
        assert!(store.occurrence_history(snapshot, 2)?.is_empty());
        assert_eq!(store.store_identity(), "schedule-store:workspace");
        // Reading history never claims or settles anything.
        assert_eq!(store.unsettled_occurrences(8)?.len(), 3);
        Ok(())
    }

    #[test]
    fn recovery_reads_use_the_due_and_pending_indexes() -> TestResult {
        let database = database()?;
        let store = store_at(&database, &task("gen-1"), at(9, 0)?)?;
        let due_cutoff = encode_time(at(10, 0)?);
        let plans: Vec<String> = database.read_blocking(None, |connection| {
            let mut plans = Vec::new();
            let mut statement = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {DUE_SCHEDULES_QUERY}"))
                .map_err(store_error)?;
            let mut rows = statement
                .query(params!["workspace", due_cutoff, 8_i64])
                .map_err(store_error)?;
            while let Some(row) = rows.next().map_err(store_error)? {
                plans.push(row.get::<_, String>(3).map_err(store_error)?);
            }
            let mut statement = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {UNSETTLED_OCCURRENCES_QUERY}"))
                .map_err(store_error)?;
            let mut rows = statement
                .query(params!["workspace", "pending", "in_progress", 8_i64])
                .map_err(store_error)?;
            while let Some(row) = rows.next().map_err(store_error)? {
                plans.push(row.get::<_, String>(3).map_err(store_error)?);
            }
            Ok(plans)
        })?;
        assert!(
            plans.iter().any(|plan| plan.contains("idx_schedule_due")),
            "due read must use the due index: {plans:?}"
        );
        assert!(
            plans
                .iter()
                .any(|plan| plan.contains("idx_occurrence_pending")),
            "pending read must use the pending index: {plans:?}"
        );
        assert_eq!(store.due_schedules(at(10, 0)?, 8)?.len(), 1);
        Ok(())
    }

    #[test]
    fn ensure_schema_is_idempotent_and_table_names_are_prefixed() -> TestResult {
        let database = database()?;
        ensure_schedule_schema(&database)?;
        ensure_schedule_schema(&database)?;
        let names: Vec<String> = database.read_blocking(None, |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'echo_agent_%' ORDER BY name",
                )
                .map_err(store_error)?;
            let mut rows = statement.query([]).map_err(store_error)?;
            let mut names = Vec::new();
            while let Some(row) = rows.next().map_err(store_error)? {
                names.push(row.get::<_, String>(0).map_err(store_error)?);
            }
            Ok(names)
        })?;
        assert!(names.iter().any(|name| name == "echo_agent_schedule"));
        assert!(
            names
                .iter()
                .any(|name| name == "echo_agent_schedule_occurrence")
        );
        assert!(
            names.iter().all(|name| name.starts_with("echo_agent_")),
            "every scheduler table is prefixed: {names:?}"
        );
        Ok(())
    }

    #[test]
    fn definition_generation_matches_the_definition_identity_rule() {
        let mut task = CronTask::new("generation", "0 9 * * *", "run");
        task.created_at = "2026-11-14T00:00:00Z".to_string();
        assert_eq!(definition_generation(&task), task.created_at);
        task.definition_id = "definition-1".to_string();
        assert_eq!(definition_generation(&task), "definition-1");
        let first = scheduled_occurrence_id(
            &task.id,
            "definition-1",
            at(9, 0).unwrap_or_else(|_| Utc::now()),
        );
        let later = scheduled_occurrence_id(
            &task.id,
            "definition-1",
            at(10, 0).unwrap_or_else(|_| Utc::now()),
        );
        assert_ne!(first, later);
    }

    #[test]
    fn failed_occurrence_insert_rolls_back_delivery_and_content() -> TestResult {
        let database = database()?;
        let definition = task("atomic-admission");
        let store = store_at(&database, &definition, at(9, 0)?)?;
        let before: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row("SELECT count(*) FROM echo_agent_content_blob", [], |row| {
                    row.get(0)
                })
                .map_err(|error| ReactError::Other(error.to_string()))
        })?;
        database.transaction_blocking(None, |transaction| {
            transaction.execute_batch("CREATE TRIGGER fail_occurrence BEFORE INSERT ON echo_agent_schedule_occurrence BEGIN SELECT RAISE(ABORT, 'injected occurrence insert'); END;").map_err(|error| ReactError::Other(error.to_string()))
        })?;
        assert!(
            store
                .admit_occurrence(&draft(&definition, at(9, 0)?))
                .is_err()
        );
        let (deliveries, contents): (i64, i64) = database.read_blocking(None, |connection| {
            connection.query_row("SELECT (SELECT count(*) FROM echo_agent_delivery), (SELECT count(*) FROM echo_agent_content_blob)", [], |row| Ok((row.get(0)?, row.get(1)?))).map_err(|error| ReactError::Other(error.to_string()))
        })?;
        assert_eq!(deliveries, 0);
        assert_eq!(contents, before);
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute_batch("DROP TRIGGER fail_occurrence")
                .map_err(|error| ReactError::Other(error.to_string()))
        })?;
        assert!(
            store
                .admit_occurrence(&draft(&definition, at(9, 0)?))?
                .was_enqueued()
        );
        assert!(
            !store
                .admit_occurrence(&draft(&definition, at(9, 0)?))?
                .was_enqueued()
        );
        Ok(())
    }

    #[test]
    fn failed_occurrence_settlement_keeps_original_attempt_retryable() -> TestResult {
        let database = database()?;
        let definition = task("atomic-settlement");
        let store = store_at(&database, &definition, at(9, 0)?)?;
        store.admit_occurrence(&draft(&definition, at(9, 0)?))?;
        let claim = store
            .claim_occurrence(at(9, 0)?)?
            .ok_or_else(|| std::io::Error::other("missing claim"))?;
        store.begin_occurrence_effect(&claim, at(9, 0)?)?;
        database.transaction_blocking(None, |transaction| transaction.execute_batch("CREATE TRIGGER fail_settlement BEFORE UPDATE OF status ON echo_agent_schedule_occurrence WHEN NEW.status='settled' BEGIN SELECT RAISE(ABORT, 'injected settlement'); END;").map_err(|error| ReactError::Other(error.to_string())))?;
        assert!(
            store
                .settle_occurrence_claim(&claim, &ScheduleSettlement::settled(None), at(9, 1)?)
                .is_err()
        );
        assert_eq!(
            store
                .load_occurrence(claim.occurrence_id())?
                .map(|row| row.status),
            Some(ScheduleOccurrenceStatus::InProgress)
        );
        let delivery = store
            .delivery(claim.occurrence_id())
            .record(claim.occurrence_id())?
            .ok_or_else(|| std::io::Error::other("missing delivery"))?;
        assert_eq!(delivery.phase, DeliveryPhase::EffectStarted);
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute_batch("DROP TRIGGER fail_settlement")
                .map_err(|error| ReactError::Other(error.to_string()))
        })?;
        assert!(store.settle_occurrence_claim(
            &claim,
            &ScheduleSettlement::settled(None),
            at(9, 1)?
        )?);
        assert!(store.in_flight_claims(1)?.is_empty());
        Ok(())
    }

    #[test]
    fn sixty_four_in_flight_occurrences_do_not_hide_later_work() -> TestResult {
        let database = database()?;
        let definition = task("bounded-frontier");
        let start = at(9, 0)?;
        let store = store_at(&database, &definition, start)?;
        for offset in 0..65 {
            let when = start + chrono::Duration::seconds(offset);
            store.admit_occurrence(&draft(&definition, when))?;
            let claim = store
                .claim_occurrence(when)?
                .ok_or_else(|| std::io::Error::other(format!("claim {offset} hidden")))?;
            store.begin_occurrence_effect(&claim, when)?;
        }
        assert_eq!(store.in_flight_claims(100)?.len(), 65);
        assert_eq!(store.in_flight_claims(1)?.len(), 1);
        assert!(
            store
                .claim_occurrence(start + chrono::Duration::hours(1))?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn large_payload_settlement_preserves_the_occurrence_delivery_reference() -> TestResult {
        let database = database()?;
        let definition = task("large-payload");
        let store = store_at(&database, &definition, at(9, 0)?)?;
        let mut occurrence = draft(&definition, at(9, 0)?);
        occurrence.payload = serde_json::json!({"prompt": "大".repeat(100_000)});
        store.admit_occurrence(&occurrence)?;
        let claim = store
            .claim_occurrence(at(9, 0)?)?
            .ok_or_else(|| std::io::Error::other("missing claim"))?;
        store.begin_occurrence_effect(&claim, at(9, 0)?)?;
        assert!(store.settle_occurrence_claim(
            &claim,
            &ScheduleSettlement::settled(None),
            at(9, 1)?
        )?);
        let reopened = open_schedule_store(&database, "workspace")?;
        assert_eq!(
            reopened
                .load_occurrence(claim.occurrence_id())?
                .map(|row| row.status),
            Some(ScheduleOccurrenceStatus::Settled)
        );
        assert!(
            reopened
                .delivery(claim.occurrence_id())
                .record(claim.occurrence_id())?
                .is_some()
        );
        Ok(())
    }
    #[test]
    fn delivery_transaction_rejects_a_backup_with_the_same_logical_identity() -> TestResult {
        let database = database()?;
        let definition = task("owner-boundary");
        let store = store_at(&database, &definition, at(9, 0)?)?;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("copy.sqlite");
        database.backup_to(&path)?;
        let backup = SqliteDatabase::open_workspace_core(
            path,
            database.product_data_generation(),
            database
                .workspace_id()
                .ok_or_else(|| std::io::Error::other("missing scope"))?,
        )?;
        assert_eq!(backup.database_id(), database.database_id());
        let delivery = store.delivery("foreign-write");
        let rejected = backup.transaction_blocking(None, |transaction| {
            assert!(!database.owns_transaction(transaction));
            delivery
                .enqueue_in_transaction(
                    transaction,
                    DeliveryEnvelope::new(
                        "foreign-write".to_string(),
                        SCHEDULER_DELIVERY_ROUTE.to_string(),
                        serde_json::json!({}),
                    ),
                    at(9, 0).map_err(|error| ReactError::Other(error.to_string()))?,
                )
                .map_err(|error| ReactError::Other(error.to_string()))
        });
        assert!(rejected.is_err());
        assert!(delivery.record("foreign-write")?.is_none());
        Ok(())
    }

    #[test]
    fn authoritative_definitions_fence_occurrences_and_stale_due_updates() -> TestResult {
        let database = database()?;
        let mut definition = task("gen-authoritative");
        definition.control_revision = 0;
        let seed = open_schedule_store(&database, "workspace")?;
        seed.store_schedule(&ScheduleConfig::for_task(&definition, 0, Some(at(9, 0)?))?)?;
        let authoritative =
            open_schedule_store(&database, "workspace")?.with_authoritative_definitions();

        // A matching payload/revision may only advance the indexed due time.
        let advanced = ScheduleConfig::for_task(&definition, 0, Some(at(10, 0)?))?;
        authoritative.store_schedule(&advanced)?;
        assert_eq!(
            authoritative
                .load_schedule(&definition.id)?
                .and_then(|row| row.next_due_at),
            Some(at(10, 0)?)
        );

        // A stale cached payload must not overwrite the authoritative definition
        // row or its due time.
        let mut stale_definition = definition.clone();
        stale_definition.name = "stale cache".to_string();
        let stale_config = ScheduleConfig::for_task(&stale_definition, 0, Some(at(8, 0)?))?;
        authoritative.store_schedule(&stale_config)?;
        let current = authoritative
            .load_schedule(&definition.id)?
            .ok_or_else(|| std::io::Error::other("missing schedule row"))?;
        assert_eq!(current.payload, serde_json::to_value(&definition)?);
        assert_eq!(current.next_due_at, Some(at(10, 0)?));

        // Admission must carry the captured definition revision.
        let mut stale_task = definition.clone();
        stale_task.control_revision = 1;
        let stale_draft = ScheduleOccurrenceDraft {
            schedule_id: definition.id.clone(),
            generation: definition_generation(&definition),
            scheduled_at: at(10, 0)?,
            occurrence_id: None,
            payload: serde_json::json!({"task": stale_task, "scheduled_at": at(10, 0)?}),
        };
        assert!(authoritative.admit_occurrence(&stale_draft).is_err());
        assert!(authoritative.unsettled_occurrences(8)?.is_empty());

        let valid_draft = ScheduleOccurrenceDraft {
            schedule_id: definition.id.clone(),
            generation: definition_generation(&definition),
            scheduled_at: at(10, 0)?,
            occurrence_id: None,
            payload: serde_json::json!({"task": definition, "scheduled_at": at(10, 0)?}),
        };
        assert!(authoritative.admit_occurrence(&valid_draft)?.was_enqueued());
        assert_eq!(authoritative.unsettled_occurrences(8)?.len(), 1);
        Ok(())
    }
}
