//! Row-level SQLite definition authority for the scheduler.
//!
//! The legacy definition authority is `CronTaskStore`, whose `Store` adapter
//! reads and writes the whole definition list at once. This module adds the
//! optional row-level path: a single definition change reads, validates and
//! rewrites only the addressed `echo_agent_schedule` row, inside one
//! `BEGIN IMMEDIATE` transaction, and may invoke a host callback in that same
//! transaction so a product table (binding, recipient version, …) commits or
//! rolls back together with the definition.
//!
//! The same DB/DDL/row format is shared with [`super::schedule_sqlite`]; no
//! new table, column or format version is introduced. The reserved
//! `host_snapshot` key lives only inside the opaque occurrence/delivery
//! payload JSON, never in a column.
//!
//! Old callers keep using `CronTaskStore` and `SchedulerRunner`'s original
//! constructors. `SqliteDefinitionStore` also implements
//! `echo_core::memory::Store` for read/reload compatibility, while its
//! aggregate `put` is explicitly unsupported: the only write path is
//! [`SqliteDefinitionStore::compare_and_apply`].

use super::cron_task::{
    CronTask, CronTaskEdit, CronTaskStatus, LastRunUpdate, STORE_KEY, STORE_NAMESPACE,
};
use super::schedule_sqlite::SqliteScheduleTables;
use super::schedule_store::{ScheduleOccurrenceDraft, definition_generation};
use chrono::{DateTime, SecondsFormat, Utc};
use echo_core::error::{MemoryError, ReactError, Result as EchoResult};
use echo_core::memory::{Store, StoreItem};
use echo_state::sqlite::rusqlite::{Connection, OptionalExtension, Transaction, params};
use echo_state::sqlite::{
    CODEC_JSON, SqliteDatabase, decode_sequence, encode_sequence, get_content, put_json,
};
use futures::future::BoxFuture;
use serde_json::Value;
use std::sync::{Arc, Mutex as StdMutex};
use tokio_util::sync::CancellationToken;

/// Reserved payload key carrying the host's admission-time snapshot.
///
/// The framework owns this key; a caller-supplied value in a draft's payload is
/// always removed before the host snapshot (if any) is written.
pub const HOST_SNAPSHOT_FIELD: &str = "host_snapshot";

/// The exact definition generation/control revision a caller observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedDefinition {
    pub id: String,
    pub generation: String,
    pub control_revision: u64,
}

impl ExpectedDefinition {
    /// Capture the identity of a currently observed task.
    pub fn from_task(task: &CronTask) -> Self {
        Self {
            id: task.id.clone(),
            generation: definition_generation(task),
            control_revision: task.control_revision,
        }
    }
}

/// One versioned definition change applied in a single transaction.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum DefinitionChange {
    /// Create a fresh definition incarnation. `definition_id` is assigned by
    /// the framework; re-creating a retired task id continues its revision
    /// sequence so old ticks cannot be mistaken for the new incarnation.
    Create(CronTask),
    /// Apply an optional definition edit and/or control status under the
    /// caller's observed identity. No-op changes write nothing.
    Update {
        expected: ExpectedDefinition,
        edit: Option<CronTaskEdit>,
        status: Option<CronTaskStatus>,
    },
    /// Retire the definition row (keeps the row and its occurrence FKs).
    Retire(ExpectedDefinition),
}

/// Whether the host callback changed any product state inside the transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostChange {
    Unchanged,
    Changed,
}

/// Committed result of one [`DefinitionChange`].
#[derive(Debug)]
pub struct DefinitionReceipt<T> {
    /// Definition before the change (`None` for a create).
    pub previous: Option<CronTask>,
    /// Definition after the change (`None` for a retire).
    pub current: Option<CronTask>,
    /// `false` only when both definition and host were unchanged (zero writes).
    pub changed: bool,
    /// Host callback receipt (for example a binding/recipient version).
    pub host: T,
}

/// Typed failure of one row-level definition change.
#[derive(Debug)]
#[non_exhaustive]
pub enum DefinitionError {
    InvalidCron,
    InvalidTimezone,
    Invalid(String),
    NotFound {
        schedule_id: String,
    },
    AlreadyExists {
        schedule_id: String,
        generation: String,
        revision: u64,
    },
    Conflict {
        expected: ExpectedDefinition,
        actual_generation: Option<String>,
        actual_revision: Option<u64>,
    },
    RevisionExhausted {
        schedule_id: String,
    },
    /// The host callback rejected the change; the whole transaction rolled back.
    HostRejected(String),
    /// Cancellation was observed before the commit; the transaction rolled back.
    Closed,
    /// This definition mode/entry point is not available for this runner/store.
    Unsupported,
    Backend(String),
    /// The commit outcome could not be observed; re-read the original key and
    /// never retry blindly.
    CommitOutcomeUnknown(String),
}

impl std::fmt::Display for DefinitionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidCron => formatter.write_str("invalid_cron: cron expression is invalid"),
            Self::InvalidTimezone => {
                formatter.write_str("invalid_timezone: task timezone is invalid")
            }
            Self::Invalid(message) => write!(formatter, "invalid: {message}"),
            Self::NotFound { schedule_id } => {
                write!(
                    formatter,
                    "not_found: schedule '{schedule_id}' does not exist"
                )
            }
            Self::AlreadyExists {
                schedule_id,
                generation,
                revision,
            } => write!(
                formatter,
                "already_exists: schedule '{schedule_id}' already has definition {generation} at revision {revision}"
            ),
            Self::Conflict {
                expected,
                actual_generation,
                actual_revision,
            } => write!(
                formatter,
                "definition_conflict: expected {} at revision {}, actual {:?} at revision {:?}",
                expected.generation, expected.control_revision, actual_generation, actual_revision
            ),
            Self::RevisionExhausted { schedule_id } => write!(
                formatter,
                "revision_exhausted: schedule '{schedule_id}' control revision is exhausted"
            ),
            Self::HostRejected(reason) => write!(formatter, "host_rejected: {reason}"),
            Self::Closed => {
                formatter.write_str("closed: definition change cancelled before commit")
            }
            Self::Unsupported => {
                formatter.write_str("unsupported: row-level definition change is not enabled")
            }
            Self::Backend(message) => write!(formatter, "backend: {message}"),
            Self::CommitOutcomeUnknown(message) => write!(
                formatter,
                "commit_outcome_unknown: definition change commit was not observed: {message}; re-read the original task and do not retry blindly"
            ),
        }
    }
}

impl std::error::Error for DefinitionError {}

impl From<DefinitionError> for ReactError {
    fn from(error: DefinitionError) -> Self {
        ReactError::Other(error.to_string())
    }
}

/// Same-transaction admission extension point for host-owned bindings.
///
/// Called only for a newly admitted occurrence, after the definition row has
/// been validated and before the delivery/occurrence rows are written. The
/// callback must stay synchronous and use only the borrowed transaction: no
/// `await`, no second database, no runner call, no network, no HITL.
///
/// `Ok(None)` means "no snapshot for this admission" (the reserved field is
/// absent). A host that needs to record an explicit "no destination" fact must
/// encode that inside a `Some(Value)` (for example `{"kind":"none"}`), so that
/// an old record without the field stays distinguishable.
pub trait ScheduleAdmissionHost: Send + Sync {
    fn snapshot(
        &self,
        tx: &Transaction<'_>,
        scope: &str,
        draft: &ScheduleOccurrenceDraft,
    ) -> Result<Option<Value>, DefinitionError>;
}

fn backend(error: impl std::fmt::Display) -> DefinitionError {
    DefinitionError::Backend(error.to_string())
}

fn ensure_not_cancelled(cancel: &CancellationToken) -> Result<(), DefinitionError> {
    if cancel.is_cancelled() {
        Err(DefinitionError::Closed)
    } else {
        Ok(())
    }
}

fn encode_time(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn due_for(task: &CronTask, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if task.status == CronTaskStatus::Enabled {
        task.next_run_after(&now)
    } else {
        None
    }
}

struct DefinitionRow {
    schedule_id: String,
    generation: String,
    revision: u64,
    enabled: bool,
    retired: bool,
    payload_content_id: String,
}

fn select_definition_row(
    tables: SqliteScheduleTables,
    connection: &Connection,
    scope: &str,
    schedule_id: &str,
) -> Result<Option<DefinitionRow>, DefinitionError> {
    let raw = connection
        .query_row(
            &format!(
                "SELECT schedule_id, generation, revision, enabled, retired, payload_content_id
               FROM {}
              WHERE scope_id = ?1 AND schedule_id = ?2",
                tables.definition
            ),
            params![scope, schedule_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                ))
            },
        )
        .optional()
        .map_err(backend)?;
    let Some((schedule_id, generation, revision, enabled, retired, payload_content_id)) = raw
    else {
        return Ok(None);
    };
    Ok(Some(DefinitionRow {
        schedule_id,
        generation,
        revision: decode_sequence(&revision).map_err(backend)?,
        enabled: enabled != 0,
        retired: retired != 0,
        payload_content_id,
    }))
}

fn decode_definition_task(
    connection: &Connection,
    row: &DefinitionRow,
) -> Result<CronTask, DefinitionError> {
    let (codec, bytes) = get_content(connection, &row.payload_content_id)
        .map_err(backend)?
        .ok_or_else(|| {
            DefinitionError::Backend(format!(
                "definition content '{}' for '{}' is missing",
                row.payload_content_id, row.schedule_id
            ))
        })?;
    if codec != CODEC_JSON {
        return Err(DefinitionError::Backend(format!(
            "definition content '{}' for '{}' has codec '{codec}' instead of '{CODEC_JSON}'",
            row.payload_content_id, row.schedule_id
        )));
    }
    let mut task: CronTask = serde_json::from_slice(&bytes).map_err(|error| {
        DefinitionError::Backend(format!(
            "definition payload for '{}' is not valid CronTask JSON: {error}",
            row.schedule_id
        ))
    })?;
    if task.id != row.schedule_id || definition_generation(&task) != row.generation {
        return Err(DefinitionError::Backend(format!(
            "definition payload for '{}' belongs to another identity",
            row.schedule_id
        )));
    }
    // Indexed control columns are the authority, including writes performed
    // through the compare-and-set entry points.
    task.control_revision = row.revision;
    task.status = if row.enabled {
        CronTaskStatus::Enabled
    } else {
        CronTaskStatus::Disabled
    };
    Ok(task)
}

fn write_definition_row(
    tables: SqliteScheduleTables,
    connection: &Connection,
    scope: &str,
    task: &CronTask,
    revision: u64,
    retired: bool,
    next_due_at: Option<DateTime<Utc>>,
) -> Result<(), DefinitionError> {
    let payload_content_id = put_json(connection, CODEC_JSON, task).map_err(backend)?;
    let generation = definition_generation(task);
    let enabled = task.status == CronTaskStatus::Enabled && !retired;
    let due = if enabled {
        next_due_at.map(encode_time)
    } else {
        None
    };
    connection
        .execute(
            &format!("INSERT INTO {}
                (scope_id, schedule_id, generation, revision, enabled, retired, next_due_at, payload_content_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(scope_id, schedule_id) DO UPDATE SET
                generation = excluded.generation,
                revision = excluded.revision,
                enabled = excluded.enabled,
                retired = excluded.retired,
                next_due_at = excluded.next_due_at,
                payload_content_id = excluded.payload_content_id", tables.definition),
            params![
                scope,
                task.id,
                generation,
                encode_sequence(revision).as_slice(),
                enabled,
                retired,
                due,
                payload_content_id,
            ],
        )
        .map_err(backend)?;
    Ok(())
}

fn load_definition(
    tables: SqliteScheduleTables,
    connection: &Connection,
    scope: &str,
    schedule_id: &str,
) -> Result<Option<CronTask>, DefinitionError> {
    let row = select_definition_row(tables, connection, scope, schedule_id)?;
    row.filter(|row| !row.retired)
        .map(|row| decode_definition_task(connection, &row))
        .transpose()
}

fn list_definitions(
    tables: SqliteScheduleTables,
    connection: &Connection,
    scope: &str,
) -> Result<Vec<CronTask>, DefinitionError> {
    let mut statement = connection
        .prepare(&format!(
            "SELECT schedule_id, generation, revision, enabled, retired, payload_content_id
               FROM {}
              WHERE scope_id = ?1 AND retired = 0
              ORDER BY schedule_id",
            tables.definition
        ))
        .map_err(backend)?;
    let mut rows = statement.query(params![scope]).map_err(backend)?;
    let mut tasks = Vec::new();
    while let Some(row) = rows.next().map_err(backend)? {
        let definition = DefinitionRow {
            schedule_id: row.get(0).map_err(backend)?,
            generation: row.get(1).map_err(backend)?,
            revision: decode_sequence(&row.get::<_, Vec<u8>>(2).map_err(backend)?)
                .map_err(backend)?,
            enabled: row.get::<_, i64>(3).map_err(backend)? != 0,
            retired: false,
            payload_content_id: row.get(5).map_err(backend)?,
        };
        tasks.push(decode_definition_task(connection, &definition)?);
    }
    Ok(tasks)
}

fn run_definition_change<T, H>(
    tables: SqliteScheduleTables,
    tx: &Transaction<'_>,
    scope: &str,
    change: DefinitionChange,
    cancel: &CancellationToken,
    apply: H,
    now: DateTime<Utc>,
) -> Result<DefinitionReceipt<T>, DefinitionError>
where
    H: FnOnce(
        &Transaction<'_>,
        &str,
        Option<&CronTask>,
        Option<&CronTask>,
    ) -> Result<(HostChange, T), DefinitionError>,
{
    ensure_not_cancelled(cancel)?;
    match change {
        DefinitionChange::Create(mut task) => {
            if task.id.trim().is_empty() || task.id.trim() != task.id {
                return Err(DefinitionError::Invalid(
                    "schedule id must be a non-empty trimmed string".into(),
                ));
            }
            if !task.validate_cron() {
                return Err(DefinitionError::InvalidCron);
            }
            if !task.validate_timezone() {
                return Err(DefinitionError::InvalidTimezone);
            }
            let existing = select_definition_row(tables, tx, scope, &task.id)?;
            if let Some(row) = existing.as_ref().filter(|row| !row.retired) {
                return Err(DefinitionError::AlreadyExists {
                    schedule_id: task.id.clone(),
                    generation: row.generation.clone(),
                    revision: row.revision,
                });
            }
            let revision = match &existing {
                Some(row) => row.revision.checked_add(1).ok_or_else(|| {
                    DefinitionError::RevisionExhausted {
                        schedule_id: task.id.clone(),
                    }
                })?,
                None => 0,
            };
            task.definition_id = uuid::Uuid::new_v4().to_string();
            task.control_revision = revision;
            let next_due = due_for(&task, now);
            // The candidate row is written before the host callback so a host
            // foreign key to the definition row is satisfiable in this same
            // transaction; everything still rolls back together.
            write_definition_row(tables, tx, scope, &task, revision, false, next_due)?;
            ensure_not_cancelled(cancel)?;
            let (_host_change, host) = apply(tx, scope, None, Some(&task))?;
            ensure_not_cancelled(cancel)?;
            Ok(DefinitionReceipt {
                previous: None,
                current: Some(task),
                changed: true,
                host,
            })
        }
        DefinitionChange::Update {
            expected,
            edit,
            status,
        } => {
            if expected.id.trim().is_empty() {
                return Err(DefinitionError::Invalid(
                    "expected definition id must not be empty".into(),
                ));
            }
            let row =
                select_definition_row(tables, tx, scope, &expected.id)?.filter(|row| !row.retired);
            let Some(row) = row else {
                return Err(DefinitionError::NotFound {
                    schedule_id: expected.id.clone(),
                });
            };
            if row.generation != expected.generation || row.revision != expected.control_revision {
                return Err(DefinitionError::Conflict {
                    expected,
                    actual_generation: Some(row.generation),
                    actual_revision: Some(row.revision),
                });
            }
            let before = decode_definition_task(tx, &row)?;
            let mut proposed = before.clone();
            if let Some(edit) = edit {
                proposed.name = edit.name;
                proposed.cron_expr = edit.cron_expr;
                proposed.prompt = edit.prompt;
                if let Some(timezone) = edit.timezone {
                    proposed.timezone = timezone;
                }
                if let Some(metadata) = edit.metadata {
                    proposed.metadata = Some(metadata);
                }
                if !proposed.validate_cron() {
                    return Err(DefinitionError::InvalidCron);
                }
                if !proposed.validate_timezone() {
                    return Err(DefinitionError::InvalidTimezone);
                }
            }
            let definition_changed = proposed.name != before.name
                || proposed.cron_expr != before.cron_expr
                || proposed.prompt != before.prompt
                || proposed.timezone != before.timezone
                || proposed.metadata != before.metadata;
            let status_changed = status.is_some_and(|status| status != before.status);
            if let Some(status) = status {
                proposed.status = status;
            }
            let needs_change = definition_changed || status_changed;
            if definition_changed {
                proposed.definition_id = uuid::Uuid::new_v4().to_string();
                proposed.last_run_at = None;
                proposed.last_result = None;
            }
            if needs_change {
                let next_revision = row.revision.checked_add(1).ok_or_else(|| {
                    DefinitionError::RevisionExhausted {
                        schedule_id: expected.id.clone(),
                    }
                })?;
                proposed.control_revision = next_revision;
                let next_due = due_for(&proposed, now);
                write_definition_row(tables, tx, scope, &proposed, next_revision, false, next_due)?;
                ensure_not_cancelled(cancel)?;
                let (_host_change, host) = apply(tx, scope, Some(&before), Some(&proposed))?;
                ensure_not_cancelled(cancel)?;
                // A host change and a definition change are one combined
                // commit: the control revision advances exactly once.
                return Ok(DefinitionReceipt {
                    previous: Some(before),
                    current: Some(proposed),
                    changed: true,
                    host,
                });
            }
            // Neither the definition nor the status changed. The host may still
            // change a binding inside the same transaction.
            ensure_not_cancelled(cancel)?;
            let (host_change, host) = apply(tx, scope, Some(&before), Some(&before))?;
            ensure_not_cancelled(cancel)?;
            if host_change == HostChange::Unchanged {
                return Ok(DefinitionReceipt {
                    previous: Some(before.clone()),
                    current: Some(before),
                    changed: false,
                    host,
                });
            }
            let next_revision =
                row.revision
                    .checked_add(1)
                    .ok_or_else(|| DefinitionError::RevisionExhausted {
                        schedule_id: expected.id.clone(),
                    })?;
            let previous = before.clone();
            let mut current = before;
            current.control_revision = next_revision;
            let next_due = due_for(&current, now);
            write_definition_row(tables, tx, scope, &current, next_revision, false, next_due)?;
            Ok(DefinitionReceipt {
                previous: Some(previous),
                current: Some(current),
                changed: true,
                host,
            })
        }
        DefinitionChange::Retire(expected) => {
            if expected.id.trim().is_empty() {
                return Err(DefinitionError::Invalid(
                    "expected definition id must not be empty".into(),
                ));
            }
            let row =
                select_definition_row(tables, tx, scope, &expected.id)?.filter(|row| !row.retired);
            let Some(row) = row else {
                return Err(DefinitionError::NotFound {
                    schedule_id: expected.id.clone(),
                });
            };
            if row.generation != expected.generation || row.revision != expected.control_revision {
                return Err(DefinitionError::Conflict {
                    expected,
                    actual_generation: Some(row.generation),
                    actual_revision: Some(row.revision),
                });
            }
            let before = decode_definition_task(tx, &row)?;
            ensure_not_cancelled(cancel)?;
            let (_host_change, host) = apply(tx, scope, Some(&before), None)?;
            ensure_not_cancelled(cancel)?;
            let next_revision =
                row.revision
                    .checked_add(1)
                    .ok_or_else(|| DefinitionError::RevisionExhausted {
                        schedule_id: expected.id.clone(),
                    })?;
            let mut retired = before.clone();
            retired.control_revision = next_revision;
            retired.status = CronTaskStatus::Disabled;
            // Keep the row (and its occurrence foreign keys); only retirement
            // facts change. The generation stays the same for history lookup.
            write_definition_row(tables, tx, scope, &retired, next_revision, true, None)?;
            Ok(DefinitionReceipt {
                previous: Some(before),
                current: None,
                changed: true,
                host,
            })
        }
    }
}

fn update_last_run_in_tx(
    tables: SqliteScheduleTables,
    tx: &Transaction<'_>,
    scope: &str,
    expected: &CronTask,
    result: &str,
) -> Result<LastRunUpdate, DefinitionError> {
    let Some(row) =
        select_definition_row(tables, tx, scope, &expected.id)?.filter(|row| !row.retired)
    else {
        return Ok(LastRunUpdate::Superseded);
    };
    if row.generation != definition_generation(expected) {
        return Ok(LastRunUpdate::Superseded);
    }
    let mut task = decode_definition_task(tx, &row)?;
    task.last_run_at = Some(echo_core::utils::time::now_local().to_rfc3339());
    task.last_result = Some(result.chars().take(500).collect());
    let payload_content_id = put_json(tx, CODEC_JSON, &task).map_err(backend)?;
    tx.execute(
        &format!(
            "UPDATE {}
            SET payload_content_id = ?1
          WHERE scope_id = ?2 AND schedule_id = ?3 AND retired = 0",
            tables.definition
        ),
        params![payload_content_id, scope, expected.id],
    )
    .map_err(backend)?;
    Ok(LastRunUpdate::Applied(Box::new(task)))
}

/// Row-level SQLite definition store bound to one scheduler business scope.
///
/// It is `Clone` and shares only the `SqliteDatabase` owner + scope id; it
/// holds no in-memory definition cache (the runner owns its cache). Every
/// method decodes only the addressed row, except [`Self::list`] which is the
/// explicit full-read entry point used for startup/reload.
#[derive(Clone)]
pub struct SqliteDefinitionStore {
    tables: SqliteScheduleTables,
    database: SqliteDatabase,
    scope_id: String,
}

impl SqliteDefinitionStore {
    /// Open the row-level definition store for one explicit business scope.
    pub fn open(database: &SqliteDatabase, scope_id: impl Into<String>) -> EchoResult<Self> {
        Self::open_with_tables(database, scope_id, SqliteScheduleTables::DEFAULT)
    }

    /// 与触发实例在同一组表上执行定义变更和 CAS。
    pub fn open_with_tables(
        database: &SqliteDatabase,
        scope_id: impl Into<String>,
        tables: SqliteScheduleTables,
    ) -> EchoResult<Self> {
        let scope_id = scope_id.into();
        if scope_id.is_empty() {
            return Err(ReactError::Other(
                "scheduler definition scope must not be empty".into(),
            ));
        }
        tables.ensure(database)?;
        Ok(Self {
            tables,
            database: database.clone(),
            scope_id,
        })
    }

    /// Business scope of every row this store reads or writes.
    pub fn scope_id(&self) -> &str {
        &self.scope_id
    }

    /// Database owner shared with the occurrence/delivery rows.
    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    /// Read one current (non-retired) definition row.
    pub fn load(&self, schedule_id: &str) -> Result<Option<CronTask>, DefinitionError> {
        let outcome = self.database.read_blocking(None, |connection| {
            Ok::<_, ReactError>(load_definition(
                self.tables,
                connection,
                &self.scope_id,
                schedule_id,
            ))
        });
        match outcome {
            Ok(inner) => inner,
            Err(error) => Err(backend(error)),
        }
    }

    /// Read every current (non-retired) definition. Startup and reload only.
    pub fn list(&self) -> Result<Vec<CronTask>, DefinitionError> {
        let outcome = self.database.read_blocking(None, |connection| {
            Ok::<_, ReactError>(list_definitions(self.tables, connection, &self.scope_id))
        });
        match outcome {
            Ok(inner) => inner,
            Err(error) => Err(backend(error)),
        }
    }

    /// Update only the last-run summary of the exact captured definition row.
    ///
    /// The generation must still match; the control revision is not advanced
    /// and no other definition row is decoded. Returns the scheduler's existing
    /// [`LastRunUpdate`] outcome (`Applied` or `Superseded`).
    pub fn update_last_run(
        &self,
        expected: &CronTask,
        result: &str,
    ) -> Result<LastRunUpdate, DefinitionError> {
        let typed_error: Arc<StdMutex<Option<DefinitionError>>> = Arc::new(StdMutex::new(None));
        let slot = Arc::clone(&typed_error);
        let scope = self.scope_id.clone();
        let expected = expected.clone();
        let result = result.to_string();
        let outcome = self.database.transaction_blocking(None, |transaction| {
            match update_last_run_in_tx(self.tables, transaction, &scope, &expected, &result) {
                Ok(update) => Ok(update),
                Err(error) => {
                    if let Ok(mut slot) = slot.lock() {
                        *slot = Some(error);
                    }
                    Err(ReactError::Other(
                        "scheduler last-run update rolled back".into(),
                    ))
                }
            }
        });
        match outcome {
            Ok(update) => Ok(update),
            Err(error) => match typed_error.lock().ok().and_then(|mut slot| slot.take()) {
                Some(typed) => Err(typed),
                None => Err(backend(error)),
            },
        }
    }

    /// 在原定义仓库的一次事务中按顺序应用多项 CAS。任一身份冲突、
    /// 取消或语句失败回滚全部内容。提交结果未知时调用者必须查询原始身份。
    pub fn compare_and_apply_batch(
        &self,
        changes: Vec<DefinitionChange>,
        cancel: &CancellationToken,
    ) -> Result<Vec<DefinitionReceipt<()>>, DefinitionError> {
        let now = Utc::now();
        self.definition_transaction(|transaction| {
            changes
                .into_iter()
                .map(|change| {
                    run_definition_change(
                        self.tables,
                        transaction,
                        &self.scope_id,
                        change,
                        cancel,
                        |_, _, _, _| Ok((HostChange::Unchanged, ())),
                        now,
                    )
                })
                .collect()
        })
    }

    /// Apply one versioned definition change in a single `BEGIN IMMEDIATE`
    /// transaction, invoking `apply` once inside it.
    ///
    /// See the module and [`DefinitionChange`] docs for the exact rules. A
    /// typed rejection from validation or the host callback rolls the whole
    /// transaction back (definition row, content and any host writes). An
    /// error observed only after the closure returned `Ok` is reported as
    /// [`DefinitionError::CommitOutcomeUnknown`]; callers must re-read the
    /// original key and must not retry blindly.
    pub fn compare_and_apply<T, H>(
        &self,
        change: DefinitionChange,
        cancel: &CancellationToken,
        apply: H,
    ) -> Result<DefinitionReceipt<T>, DefinitionError>
    where
        T: Send + 'static,
        H: FnOnce(
            &Transaction<'_>,
            &str,
            Option<&CronTask>,
            Option<&CronTask>,
        ) -> Result<(HostChange, T), DefinitionError>,
    {
        let now = Utc::now();
        self.definition_transaction(|transaction| {
            run_definition_change(
                self.tables,
                transaction,
                &self.scope_id,
                change,
                cancel,
                apply,
                now,
            )
        })
    }

    fn definition_transaction<T>(
        &self,
        operation: impl FnOnce(&Transaction<'_>) -> Result<T, DefinitionError>,
    ) -> Result<T, DefinitionError> {
        let mut rejected = None;
        let outcome =
            self.database
                .transaction_blocking(None, |transaction| match operation(transaction) {
                    Ok(receipt) => Ok(receipt),
                    Err(error) => {
                        rejected = Some(error);
                        Err(ReactError::Other(
                            "scheduler definition change rolled back".into(),
                        ))
                    }
                });
        match outcome {
            Ok(receipt) => Ok(receipt),
            Err(error) => match rejected {
                Some(typed) => Err(typed),
                None => Err(DefinitionError::CommitOutcomeUnknown(error.to_string())),
            },
        }
    }
}

fn unsupported_store_put() -> EchoResult<()> {
    Err(MemoryError::Unsupported(
        "scheduler definitions must change through SqliteDefinitionStore::compare_and_apply; aggregate put is disabled"
            .into(),
    )
    .into())
}

impl Store for SqliteDefinitionStore {
    fn put<'a>(
        &'a self,
        namespace: &'a [&'a str],
        key: &'a str,
        value: Value,
    ) -> BoxFuture<'a, EchoResult<()>> {
        let _ = (namespace, key, value);
        Box::pin(async move { unsupported_store_put() })
    }

    fn get<'a>(
        &'a self,
        namespace: &'a [&'a str],
        key: &'a str,
    ) -> BoxFuture<'a, EchoResult<Option<StoreItem>>> {
        Box::pin(async move {
            if namespace != STORE_NAMESPACE || key != STORE_KEY {
                return Ok(None);
            }
            let tasks = self.list()?;
            let value = serde_json::to_value(tasks)
                .map_err(|error| ReactError::Other(format!("encode cron definitions: {error}")))?;
            Ok(Some(StoreItem::new(
                STORE_NAMESPACE
                    .iter()
                    .map(|part| (*part).to_string())
                    .collect(),
                STORE_KEY.to_string(),
                value,
            )))
        })
    }

    fn search<'a>(
        &'a self,
        namespace: &'a [&'a str],
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, EchoResult<Vec<StoreItem>>> {
        Box::pin(async move {
            let item = self.get(namespace, STORE_KEY).await?;
            Ok(item
                .filter(|item| limit > 0 && item.value.to_string().contains(query))
                .into_iter()
                .collect())
        })
    }

    fn delete<'a>(
        &'a self,
        namespace: &'a [&'a str],
        key: &'a str,
    ) -> BoxFuture<'a, EchoResult<bool>> {
        let _ = (namespace, key);
        Box::pin(async move {
            Err(MemoryError::Unsupported(
                "scheduler definitions retire through compare_and_apply; aggregate delete is disabled"
                    .into(),
            )
            .into())
        })
    }

    fn list_namespaces<'a>(
        &'a self,
        prefix: Option<&'a [&'a str]>,
    ) -> BoxFuture<'a, EchoResult<Vec<Vec<String>>>> {
        Box::pin(async move {
            if prefix.is_some_and(|prefix| !STORE_NAMESPACE.starts_with(prefix)) {
                return Ok(Vec::new());
            }
            Ok(vec![
                STORE_NAMESPACE
                    .iter()
                    .map(|part| (*part).to_string())
                    .collect(),
            ])
        })
    }

    fn list<'a>(&'a self, namespace: &'a [&'a str]) -> BoxFuture<'a, EchoResult<Vec<StoreItem>>> {
        Box::pin(async move { Ok(self.get(namespace, STORE_KEY).await?.into_iter().collect()) })
    }
}

/// Encode the reserved host snapshot into an occurrence/delivery payload.
///
/// Returns the value unchanged when no host was configured; otherwise removes
/// any caller-supplied `host_snapshot` and sets the host's value (if any).
pub(super) fn payload_with_host_snapshot(
    payload: &Value,
    snapshot: Option<&Value>,
    host_configured: bool,
) -> Value {
    if !host_configured {
        return payload.clone();
    }
    let mut payload = payload.clone();
    if let Some(object) = payload.as_object_mut() {
        object.remove(HOST_SNAPSHOT_FIELD);
        if let Some(snapshot) = snapshot {
            object.insert(HOST_SNAPSHOT_FIELD.to_string(), snapshot.clone());
        }
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::ScheduleStore;
    use crate::scheduler::open_schedule_store;
    use chrono::TimeZone;
    use echo_state::sqlite::DatabaseKind;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;
    type TestOutput<T> = Result<T, Box<dyn std::error::Error>>;

    fn database() -> TestOutput<SqliteDatabase> {
        Ok(SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "definition-row-test",
            Some("workspace"),
        )?)
    }

    fn store(database: &SqliteDatabase) -> TestOutput<SqliteDefinitionStore> {
        Ok(SqliteDefinitionStore::open(database, "workspace")?)
    }

    fn new_task(id: &str, prompt: &str) -> CronTask {
        let mut task = CronTask::new("daily report", "0 9 * * *", prompt);
        task.id = id.to_string();
        task.status = CronTaskStatus::Disabled;
        task
    }

    fn create(store: &SqliteDefinitionStore, task: CronTask) -> TestOutput<CronTask> {
        let cancel = CancellationToken::new();
        let receipt = store.compare_and_apply(
            DefinitionChange::Create(task),
            &cancel,
            |_tx, _scope, before, proposed| {
                assert!(before.is_none());
                assert!(proposed.is_some());
                Ok((HostChange::Unchanged, ()))
            },
        )?;
        receipt
            .current
            .ok_or_else(|| std::io::Error::other("create returned no current task").into())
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

    #[test]
    fn create_update_retire_round_trip_assigns_generations_and_revisions() -> TestResult {
        let database = database()?;
        let store = store(&database)?;
        let created = create(&store, new_task("task-a", "first"))?;
        assert_eq!(created.control_revision, 0);
        assert!(!created.definition_id.is_empty());
        assert_eq!(store.load("task-a")?, Some(created.clone()));

        let cancel = CancellationToken::new();
        let expected = ExpectedDefinition::from_task(&created);
        let receipt = store.compare_and_apply(
            DefinitionChange::Update {
                expected: expected.clone(),
                edit: Some(edit("second")),
                status: Some(CronTaskStatus::Enabled),
            },
            &cancel,
            |_tx, _scope, before, proposed| {
                assert_eq!(before.map(|task| task.prompt.as_str()), Some("first"));
                assert_eq!(proposed.map(|task| task.prompt.as_str()), Some("second"));
                Ok((HostChange::Unchanged, 7u64))
            },
        )?;
        assert!(receipt.changed);
        assert_eq!(receipt.host, 7);
        let updated = receipt
            .current
            .ok_or_else(|| std::io::Error::other("update returned no current task"))?;
        assert_ne!(updated.definition_id, created.definition_id);
        assert_eq!(updated.control_revision, 1);
        assert_eq!(updated.status, CronTaskStatus::Enabled);
        assert_eq!(store.load("task-a")?, Some(updated.clone()));

        let receipt = store.compare_and_apply(
            DefinitionChange::Retire(ExpectedDefinition::from_task(&updated)),
            &cancel,
            |_tx, _scope, before, proposed| {
                assert!(before.is_some());
                assert!(proposed.is_none());
                Ok((HostChange::Unchanged, ()))
            },
        )?;
        assert!(receipt.changed);
        assert!(receipt.current.is_none());
        assert_eq!(store.load("task-a")?, None);
        assert!(store.list()?.is_empty());

        // Retiring keeps the row for occurrence foreign keys and the same id
        // can be created again as a fresh generation with a greater revision.
        let retired_rows: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT count(*) FROM echo_agent_schedule WHERE scope_id='workspace' AND schedule_id='task-a' AND retired=1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| ReactError::Other(error.to_string()))
        })?;
        assert_eq!(retired_rows, 1);
        let recreated = create(&store, new_task("task-a", "third"))?;
        assert_ne!(recreated.definition_id, updated.definition_id);
        assert_eq!(recreated.control_revision, 3);
        Ok(())
    }

    #[test]
    fn conflict_writes_nothing_and_keeps_the_stored_definition() -> TestResult {
        let database = database()?;
        let store = store(&database)?;
        let created = create(&store, new_task("task-a", "first"))?;
        let cancel = CancellationToken::new();

        let mut stale = ExpectedDefinition::from_task(&created);
        stale.control_revision = 9;
        let outcome = store.compare_and_apply::<(), _>(
            DefinitionChange::Update {
                expected: stale.clone(),
                edit: Some(edit("should not land")),
                status: Some(CronTaskStatus::Enabled),
            },
            &cancel,
            |_tx, _scope, _before, _proposed| {
                Err(DefinitionError::HostRejected("host must not run".into()))
            },
        );
        assert!(matches!(outcome, Err(DefinitionError::Conflict { .. })));
        assert_eq!(store.load("task-a")?, Some(created.clone()));

        let mut stale = ExpectedDefinition::from_task(&created);
        stale.generation = "another-generation".into();
        let outcome = store.compare_and_apply(
            DefinitionChange::Retire(stale),
            &cancel,
            |_tx, _scope, _before, _proposed| Ok((HostChange::Unchanged, ())),
        );
        assert!(matches!(outcome, Err(DefinitionError::Conflict { .. })));
        assert_eq!(store.load("task-a")?, Some(created));
        Ok(())
    }

    #[test]
    fn host_rejection_rolls_back_the_candidate_definition_row_and_content() -> TestResult {
        let database = database()?;
        let store = store(&database)?;
        let created = create(&store, new_task("task-a", "first"))?;
        let cancel = CancellationToken::new();
        let before_contents: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row("SELECT count(*) FROM echo_agent_content_blob", [], |row| {
                    row.get(0)
                })
                .map_err(|error| ReactError::Other(error.to_string()))
        })?;
        let outcome = store.compare_and_apply::<(), _>(
            DefinitionChange::Update {
                expected: ExpectedDefinition::from_task(&created),
                edit: Some(edit("rejected")),
                status: None,
            },
            &cancel,
            |_tx, _scope, _before, _proposed| {
                Err(DefinitionError::HostRejected("binding conflict".into()))
            },
        );
        assert!(matches!(
            outcome,
            Err(DefinitionError::HostRejected(message)) if message == "binding conflict"
        ));
        assert_eq!(store.load("task-a")?, Some(created));
        let after_contents: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row("SELECT count(*) FROM echo_agent_content_blob", [], |row| {
                    row.get(0)
                })
                .map_err(|error| ReactError::Other(error.to_string()))
        })?;
        assert_eq!(before_contents, after_contents);
        Ok(())
    }

    #[test]
    fn host_only_change_bumps_control_without_new_definition_generation() -> TestResult {
        let database = database()?;
        let store = store(&database)?;
        let created = create(&store, new_task("task-a", "first"))?;
        let cancel = CancellationToken::new();
        let receipt = store.compare_and_apply(
            DefinitionChange::Update {
                expected: ExpectedDefinition::from_task(&created),
                edit: None,
                status: None,
            },
            &cancel,
            |_tx, _scope, before, proposed| {
                assert_eq!(
                    before.map(|task| task.control_revision),
                    proposed.map(|task| task.control_revision)
                );
                Ok((HostChange::Changed, "binding-9"))
            },
        )?;
        assert!(receipt.changed);
        assert_eq!(receipt.host, "binding-9");
        let current = receipt
            .current
            .ok_or_else(|| std::io::Error::other("host update returned no current task"))?;
        assert_eq!(current.definition_id, created.definition_id);
        assert_eq!(current.control_revision, 1);
        assert_eq!(store.load("task-a")?, Some(current));
        Ok(())
    }

    #[test]
    fn unchanged_definition_and_host_write_nothing() -> TestResult {
        let database = database()?;
        let store = store(&database)?;
        let created = create(&store, new_task("task-a", "first"))?;
        let cancel = CancellationToken::new();
        let receipt = store.compare_and_apply(
            DefinitionChange::Update {
                expected: ExpectedDefinition::from_task(&created),
                edit: Some(edit("first")),
                status: Some(CronTaskStatus::Disabled),
            },
            &cancel,
            |_tx, _scope, _before, _proposed| Ok((HostChange::Unchanged, ())),
        )?;
        assert!(!receipt.changed);
        assert_eq!(receipt.current.as_ref(), Some(&created));
        assert_eq!(store.load("task-a")?, Some(created));
        Ok(())
    }

    #[test]
    fn single_row_update_does_not_decode_unrelated_definitions() -> TestResult {
        let database = database()?;
        let store = store(&database)?;
        let first = create(&store, new_task("task-a", "first"))?;
        let second = create(&store, new_task("task-b", "second"))?;
        // Corrupt the unrelated row's payload content: any full definition
        // decode would now fail, so a successful single-row update proves the
        // unrelated definition was not decoded.
        database.transaction_blocking(None, |transaction| {
            let corrupt = put_json(transaction, CODEC_JSON, &json!({"not": "a cron task"}))?;
            transaction
                .execute(
                    "UPDATE echo_agent_schedule SET payload_content_id = ?1
                  WHERE scope_id = 'workspace' AND schedule_id = 'task-b'",
                    params![corrupt],
                )
                .map_err(|error| ReactError::Other(error.to_string()))?;
            Ok::<_, ReactError>(())
        })?;
        assert!(store.load("task-b").is_err());
        assert!(store.list().is_err());

        let cancel = CancellationToken::new();
        let receipt = store.compare_and_apply(
            DefinitionChange::Update {
                expected: ExpectedDefinition::from_task(&first),
                edit: Some(edit("changed without reading task-b")),
                status: None,
            },
            &cancel,
            |_tx, _scope, _before, _proposed| Ok((HostChange::Unchanged, ())),
        )?;
        assert!(receipt.changed);
        let updated = receipt
            .current
            .ok_or_else(|| std::io::Error::other("update returned no current task"))?;
        assert_eq!(store.load("task-a")?, Some(updated));
        // The unrelated row is still exactly as corrupted.
        let _ = second;
        Ok(())
    }

    #[test]
    fn last_run_update_is_row_local_and_does_not_bump_revision() -> TestResult {
        let database = database()?;
        let store = store(&database)?;
        let created = create(&store, new_task("task-a", "first"))?;
        let cancel = CancellationToken::new();
        let updated = store.compare_and_apply(
            DefinitionChange::Update {
                expected: ExpectedDefinition::from_task(&created),
                edit: Some(edit("second")),
                status: Some(CronTaskStatus::Enabled),
            },
            &cancel,
            |_tx, _scope, _before, _proposed| Ok((HostChange::Unchanged, ())),
        )?;
        let updated = updated
            .current
            .ok_or_else(|| std::io::Error::other("update returned no current task"))?;
        let long = "x".repeat(600);
        let outcome = store.update_last_run(&updated, &long)?;
        let LastRunUpdate::Applied(projected) = outcome else {
            return Err(std::io::Error::other("last run update was superseded").into());
        };
        assert_eq!(projected.last_result.as_ref().map(String::len), Some(500));
        assert!(projected.last_run_at.is_some());
        assert_eq!(projected.control_revision, updated.control_revision);
        let loaded = store
            .load("task-a")?
            .ok_or_else(|| std::io::Error::other("task disappeared"))?;
        assert_eq!(loaded.last_result, projected.last_result);
        assert_eq!(loaded.control_revision, updated.control_revision);

        // A stale generation cannot write the summary of the new generation.
        let mut stale = updated.clone();
        stale.definition_id = "old-generation".into();
        assert!(matches!(
            store.update_last_run(&stale, "stale")?,
            LastRunUpdate::Superseded
        ));
        Ok(())
    }

    #[test]
    fn revision_above_js_safe_integer_round_trips_and_increments_once() -> TestResult {
        let database = database()?;
        let store = store(&database)?;
        let created = create(&store, new_task("task-a", "first"))?;
        const LARGE: u64 = 9_007_199_254_740_993;
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute(
                    "UPDATE echo_agent_schedule SET revision = ?1
                  WHERE scope_id = 'workspace' AND schedule_id = 'task-a'",
                    params![encode_sequence(LARGE).as_slice()],
                )
                .map_err(|error| ReactError::Other(error.to_string()))?;
            Ok::<_, ReactError>(())
        })?;
        let loaded = store
            .load("task-a")?
            .ok_or_else(|| std::io::Error::other("task disappeared"))?;
        assert_eq!(loaded.control_revision, LARGE);
        let cancel = CancellationToken::new();
        let receipt = store.compare_and_apply(
            DefinitionChange::Update {
                expected: ExpectedDefinition::from_task(&loaded),
                edit: Some(edit("after large revision")),
                status: None,
            },
            &cancel,
            |_tx, _scope, _before, _proposed| Ok((HostChange::Unchanged, ())),
        )?;
        let current = receipt
            .current
            .ok_or_else(|| std::io::Error::other("update returned no current task"))?;
        assert_eq!(current.control_revision, LARGE + 1);
        assert_eq!(
            store.load("task-a")?.map(|task| task.control_revision),
            Some(LARGE + 1)
        );
        let _ = created;
        Ok(())
    }

    #[test]
    fn create_rejects_an_existing_active_definition_and_invalid_values() -> TestResult {
        let database = database()?;
        let store = store(&database)?;
        let created = create(&store, new_task("task-a", "first"))?;
        let cancel = CancellationToken::new();
        let outcome = store.compare_and_apply(
            DefinitionChange::Create(new_task("task-a", "duplicate")),
            &cancel,
            |_tx, _scope, _before, _proposed| Ok((HostChange::Unchanged, ())),
        );
        assert!(matches!(
            outcome,
            Err(DefinitionError::AlreadyExists { .. })
        ));
        assert_eq!(store.load("task-a")?, Some(created));

        let mut invalid = new_task("task-b", "invalid");
        invalid.cron_expr = "not a cron".into();
        let outcome = store.compare_and_apply(
            DefinitionChange::Create(invalid),
            &cancel,
            |_tx, _scope, _before, _proposed| Ok((HostChange::Unchanged, ())),
        );
        assert!(matches!(outcome, Err(DefinitionError::InvalidCron)));
        assert!(store.load("task-b")?.is_none());

        let mut invalid = new_task("task-b", "invalid tz");
        invalid.timezone = "Asia/Shanghai".into();
        let outcome = store.compare_and_apply(
            DefinitionChange::Create(invalid),
            &cancel,
            |_tx, _scope, _before, _proposed| Ok((HostChange::Unchanged, ())),
        );
        assert!(matches!(outcome, Err(DefinitionError::InvalidTimezone)));
        Ok(())
    }

    #[test]
    fn cancelled_commit_rolls_back_and_writes_nothing() -> TestResult {
        let database = database()?;
        let store = store(&database)?;
        let created = create(&store, new_task("task-a", "first"))?;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = store.compare_and_apply(
            DefinitionChange::Update {
                expected: ExpectedDefinition::from_task(&created),
                edit: Some(edit("cancelled")),
                status: None,
            },
            &cancel,
            |_tx, _scope, _before, _proposed| Ok((HostChange::Unchanged, ())),
        );
        assert!(matches!(outcome, Err(DefinitionError::Closed)));
        assert_eq!(store.load("task-a")?, Some(created));
        Ok(())
    }

    #[test]
    fn host_can_write_a_foreign_key_row_in_the_same_transaction() -> TestResult {
        let database = database()?;
        let store = store(&database)?;
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute_batch(
                    "CREATE TABLE host_binding (
                    scope_id TEXT NOT NULL,
                    schedule_id TEXT NOT NULL,
                    binding_revision INTEGER NOT NULL,
                    PRIMARY KEY (scope_id, schedule_id)
                );",
                )
                .map_err(|error| ReactError::Other(error.to_string()))?;
            Ok::<_, ReactError>(())
        })?;
        let cancel = CancellationToken::new();
        let created = create(&store, new_task("task-a", "first"))?;
        let receipt = store.compare_and_apply(
            DefinitionChange::Update {
                expected: ExpectedDefinition::from_task(&created),
                edit: Some(edit("with binding")),
                status: None,
            },
            &cancel,
            |transaction, scope, _before, proposed| {
                let proposed = proposed.ok_or_else(|| {
                    DefinitionError::Invalid("update must propose a definition".into())
                })?;
                transaction
                    .execute(
                        "INSERT INTO host_binding (scope_id, schedule_id, binding_revision)
                         VALUES (?1, ?2, 1)
                         ON CONFLICT(scope_id, schedule_id) DO UPDATE SET binding_revision = excluded.binding_revision",
                        params![scope, proposed.id],
                    )
                    .map_err(|error| DefinitionError::Backend(error.to_string()))?;
                Ok((HostChange::Changed, 1u64))
            },
        )?;
        assert!(receipt.changed);
        assert_eq!(receipt.host, 1);
        let bindings: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row("SELECT count(*) FROM host_binding", [], |row| row.get(0))
                .map_err(|error| ReactError::Other(error.to_string()))
        })?;
        assert_eq!(bindings, 1);

        // A later host rejection must roll back its own write as well.
        let current = receipt
            .current
            .ok_or_else(|| std::io::Error::other("update returned no current task"))?;
        let outcome = store.compare_and_apply::<(), _>(
            DefinitionChange::Update {
                expected: ExpectedDefinition::from_task(&current),
                edit: Some(edit("rejected after host write")),
                status: None,
            },
            &cancel,
            |transaction, scope, _before, proposed| {
                let proposed = proposed.ok_or_else(|| {
                    DefinitionError::Invalid("update must propose a definition".into())
                })?;
                transaction
                    .execute(
                        "UPDATE host_binding SET binding_revision = 2 WHERE scope_id = ?1 AND schedule_id = ?2",
                        params![scope, proposed.id],
                    )
                    .map_err(|error| DefinitionError::Backend(error.to_string()))?;
                Err(DefinitionError::HostRejected("no permission".into()))
            },
        );
        assert!(matches!(outcome, Err(DefinitionError::HostRejected(_))));
        let binding_revision: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT binding_revision FROM host_binding WHERE schedule_id='task-a'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| ReactError::Other(error.to_string()))
        })?;
        assert_eq!(binding_revision, 1);
        assert_eq!(store.load("task-a")?, Some(current));
        Ok(())
    }

    #[test]
    fn admission_host_snapshot_round_trips_through_the_occurrence_store() -> TestResult {
        struct Host;
        impl ScheduleAdmissionHost for Host {
            fn snapshot(
                &self,
                _tx: &Transaction<'_>,
                _scope: &str,
                draft: &ScheduleOccurrenceDraft,
            ) -> Result<Option<Value>, DefinitionError> {
                Ok(Some(json!({
                    "binding_revision": 8,
                    "task": draft.schedule_id,
                })))
            }
        }

        let database = database()?;
        let store = store(&database)?;
        let created = create(&store, new_task("task-a", "first"))?;
        // Enable the task through the versioned path so admission accepts it.
        let cancel = CancellationToken::new();
        let receipt = store.compare_and_apply(
            DefinitionChange::Update {
                expected: ExpectedDefinition::from_task(&created),
                edit: None,
                status: Some(CronTaskStatus::Enabled),
            },
            &cancel,
            |_tx, _scope, _before, _proposed| Ok((HostChange::Unchanged, ())),
        )?;
        let enabled = receipt
            .current
            .ok_or_else(|| std::io::Error::other("enable returned no current task"))?;
        let occurrences = open_schedule_store(&database, "workspace")?
            .with_authoritative_definitions()
            .with_admission_host(Arc::new(Host));
        let scheduled_at = Utc
            .with_ymd_and_hms(2026, 12, 19, 9, 0, 0)
            .single()
            .ok_or_else(|| std::io::Error::other("invalid scheduled time"))?;
        let draft = ScheduleOccurrenceDraft {
            schedule_id: enabled.id.clone(),
            generation: definition_generation(&enabled),
            scheduled_at,
            occurrence_id: None,
            payload: json!({
                "task": enabled,
                "scheduled_at": scheduled_at,
                "trigger": "manual",
                "control_revision": enabled.control_revision,
                "host_snapshot": {"forged": true},
            }),
        };
        let admission = occurrences.admit_occurrence(&draft)?;
        let stored = admission.occurrence();
        assert_eq!(
            stored.payload.get(HOST_SNAPSHOT_FIELD),
            Some(&json!({"binding_revision": 8, "task": "task-a"}))
        );
        assert_ne!(
            stored.payload.get(HOST_SNAPSHOT_FIELD),
            Some(&json!({"forged": true}))
        );
        let again = occurrences.admit_occurrence(&draft)?;
        assert!(matches!(
            again,
            crate::scheduler::ScheduleAdmission::Existing(_)
        ));
        Ok(())
    }

    #[test]
    fn host_snapshot_helper_only_removes_the_reserved_field_when_a_host_is_configured() -> TestResult
    {
        let original = json!({"task": "x", "host_snapshot": "caller"});
        assert_eq!(
            payload_with_host_snapshot(&original, None, false),
            original,
            "no host keeps the payload byte-identical"
        );
        let cleaned = payload_with_host_snapshot(&original, None, true);
        assert!(cleaned.get(HOST_SNAPSHOT_FIELD).is_none());
        let replaced = payload_with_host_snapshot(&original, Some(&json!({"binding": 1})), true);
        assert_eq!(
            replaced.get(HOST_SNAPSHOT_FIELD),
            Some(&json!({"binding": 1}))
        );
        Ok(())
    }
}
