//! SQLite-backed change audit log and prepared/completed mutation records.
//!
//! This is the SQL form of [`super::audit::ChangeLog`] plus the
//! prepared/completed current-state operation rows that the mutation owners use
//! for recovery. Both tables are transcribed column-for-column from
//! `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/chapters/
//! 01-数据库表设计.md` § 记忆、技能与 review; the `echo_agent_` prefix keeps the
//! database acceptable to `echo_agent::sqlite::ensure_schema`.
//!
//! ## Semantics relative to [`super::audit::JsonlChangeLog`]
//!
//! - One row per stable `change_id`. Recording the identical entry again is
//!   idempotent (`AlreadyRecorded`); reusing the id for different content fails
//!   closed as an identity conflict, matching the JSONL append.
//! - `query` returns most-recent-first and applies the caller's filter *before*
//!   truncating to `limit`, exactly like the JSONL implementation. Only the
//!   equality/boundary work is pushed into SQL; `ChangeFilter::matches` remains
//!   the single semantic authority so the two implementations cannot drift.
//! - `created_at` is stored as a fixed-width UTC RFC3339 nanosecond string, so
//!   text comparison is chronological comparison and `before`/`after` bounds
//!   are exact.
//! - `durable_destination_identity` names the persisted database ID plus the
//!   business scope. A consistent backup retains that logical identity when its
//!   physical path changes; unrelated databases/scopes remain distinct.
//!
//! The change-entry payload stores the complete [`ChangeEntry`] in the shared
//! `echo_agent_content_blob` table, so identical history rows share one
//! immutable content id instead of embedding duplicate JSON in every row.
//!
//! ## Mutation operations as history, not only as crash residue
//!
//! `echo_agent_mutation_operation` is the single current-state authority for
//! prepared/completed evolution operations (skill lifecycle batches, skill
//! candidate projections and rule promotions). The owners that used to keep a
//! private JSONL journal derive all of their semantics from this table:
//!
//! - [`SqliteMutationOperations::history`] returns every row of one
//!   `mutation_kind` in **stable insert order** ([`MutationOperationRecord::sequence`],
//!   the row's `rowid`). Insert order is what the retired journals obtained from
//!   their append sequence, so a receipt `generation`, a rollback tip decision
//!   and a `target_generation` lineage keep the same meaning: only relative
//!   order matters, and it survives reopening the database.
//! - [`SqliteMutationOperations::claim`] adds target exclusivity (at most one
//!   `prepared`/`effects_applied` row per `(kind, target_key)`) inside one
//!   `BEGIN IMMEDIATE` transaction. That replaces the `promotion.lock` file used
//!   by the retired rule-promotion receipts.
//! - [`SqliteMutationOperations::advance_phase`] and
//!   [`SqliteMutationOperations::update_payload`] are compare-and-swap updates
//!   that keep `request_digest` (the immutable operation identity) untouched.
//!   Phase transitions are validated, so a crash residue can only move forward
//!   along the owner's real lifecycle.
//! - [`SqliteMutationOperations::latest_by_target`] answers "which generation
//!   currently owns this target" without replaying history.

use chrono::{DateTime, SecondsFormat, Utc};
use echo_core::error::{MemoryError, ReactError};
use echo_state::sqlite::{CODEC_JSON, SqliteDatabase, get_content, put_json};
use rusqlite::{OptionalExtension, params};

pub use super::operation_store::{ClaimOutcome, MutationOperationRecord, MutationPhase};
use super::operation_store::{MutationOperationStore, mutation_payload_digest};

use super::audit::{ChangeEntry, ChangeFilter, ChangeLog, ChangeRecordOutcome, EntityType};

type Result<T> = std::result::Result<T, ReactError>;

/// `echo_agent_mutation_operation` + its pending index, transcribed from the
/// design chapter.
pub const MUTATION_OPERATION_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_agent_mutation_operation (
    scope_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    mutation_kind TEXT NOT NULL,
    target_key TEXT NOT NULL,
    phase TEXT NOT NULL,
    request_digest BLOB NOT NULL CHECK (length(request_digest) = 32),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, operation_id)
);
CREATE INDEX IF NOT EXISTS idx_mutation_pending ON echo_agent_mutation_operation(scope_id, phase, updated_at, operation_id);
CREATE INDEX IF NOT EXISTS idx_mutation_kind_target ON echo_agent_mutation_operation(scope_id, mutation_kind, target_key);
"#;

/// `echo_agent_change_entry` + its target index, transcribed from the design
/// chapter.
pub const CHANGE_ENTRY_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_agent_change_entry (
    scope_id TEXT NOT NULL,
    change_id TEXT NOT NULL,
    operation_id TEXT,
    target_key TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, change_id),
    FOREIGN KEY (scope_id, operation_id) REFERENCES echo_agent_mutation_operation(scope_id, operation_id)
);
CREATE INDEX IF NOT EXISTS idx_change_target ON echo_agent_change_entry(scope_id, target_key, created_at, change_id);
"#;

const CHANGE_COLUMNS: &str = "change_id, target_key, payload_content_id, created_at";

/// Create the evolution audit/mutation tables in an already opened database.
///
/// Idempotent, and deliberately independent of the framework base schema:
/// callers register it from their own business-schema entry point. The mutation
/// table is created first because `echo_agent_change_entry.operation_id` has a
/// real foreign key to it — SQLite refuses the insert (not just the parent
/// lookup) when the referenced table does not exist, even for a `NULL` child
/// key.
pub fn ensure_evolution_schema(database: &SqliteDatabase) -> Result<()> {
    database.transaction_blocking(None, |transaction| {
        transaction
            .execute_batch(MUTATION_OPERATION_DDL)
            .map_err(|error| sql_error("create echo_agent_mutation_operation", error))?;
        transaction
            .execute_batch(CHANGE_ENTRY_DDL)
            .map_err(|error| sql_error("create echo_agent_change_entry", error))?;
        Ok(())
    })
}

fn sql_error(context: &str, error: rusqlite::Error) -> ReactError {
    MemoryError::IoError(format!("{context}: {error}")).into()
}

fn invalid_input(message: impl Into<String>) -> ReactError {
    MemoryError::SerializationError(message.into()).into()
}

/// Stable fail-closed class for "this identity already means something else".
fn identity_conflict(message: impl Into<String>) -> ReactError {
    ReactError::Other(format!("evolution identity conflict: {}", message.into()))
}

/// Fixed-width UTC timestamp used for ordering columns.
fn canonical_timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_timestamp(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|error| {
            invalid_input(format!(
                "invalid stored evolution timestamp {value:?}: {error}"
            ))
        })
}

fn decode_json<T: serde::de::DeserializeOwned>(bytes: &[u8], what: &str) -> Result<T> {
    serde_json::from_slice(bytes)
        .map_err(|error| invalid_input(format!("invalid stored {what} payload: {error}")))
}

/// ChangeLog backed by `echo_agent_change_entry` in a shared workspace/user
/// database.
pub struct SqliteChangeLog {
    database: SqliteDatabase,
    scope_id: String,
}

impl SqliteChangeLog {
    /// Bind the audit log to one database and business scope.
    ///
    /// The schema is created idempotently so a caller that already opened the
    /// database cannot observe a half-initialised audit table.
    pub fn new(database: SqliteDatabase, scope_id: impl Into<String>) -> Result<Self> {
        let scope_id = scope_id.into();
        if scope_id.is_empty() {
            return Err(invalid_input("SQLite ChangeLog scope must not be empty"));
        }
        ensure_evolution_schema(&database)?;
        Ok(Self { database, scope_id })
    }

    /// Bind to a database whose evolution schema was already created.
    ///
    /// Unlike [`Self::new`] this performs no schema write, so a long-lived owner
    /// can hand out cheap handles without re-running DDL per call. The caller
    /// must have run [`ensure_evolution_schema`] first.
    pub fn from_database(database: SqliteDatabase, scope_id: impl Into<String>) -> Result<Self> {
        let scope_id = scope_id.into();
        if scope_id.is_empty() {
            return Err(invalid_input("SQLite ChangeLog scope must not be empty"));
        }
        Ok(Self { database, scope_id })
    }

    /// Database owner this log writes through.
    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    /// Business scope key for every row of this log.
    pub fn scope_id(&self) -> &str {
        &self.scope_id
    }

    /// Link an already recorded change to the mutation operation that produced
    /// it.
    ///
    /// `None` clears the link. The change row and its content reference are not
    /// rewritten; only the nullable operation pointer changes, and only when the
    /// referenced operation exists in the same scope.
    pub fn link_operation(&self, change_id: &str, operation_id: Option<&str>) -> Result<()> {
        let scope_id = self.scope_id.clone();
        let change_id = change_id.to_string();
        let operation_id = operation_id.map(str::to_owned);
        self.database.transaction_blocking(None, |transaction| {
            if let Some(operation_id) = operation_id.as_deref() {
                let exists: bool = transaction
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM echo_agent_mutation_operation
                          WHERE scope_id = ?1 AND operation_id = ?2)",
                        params![scope_id, operation_id],
                        |row| row.get(0),
                    )
                    .map_err(|error| sql_error("read mutation operation identity", error))?;
                if !exists {
                    return Err(invalid_input(format!(
                        "change {change_id} cannot link unknown mutation operation {operation_id}"
                    )));
                }
            }
            let updated = transaction
                .execute(
                    "UPDATE echo_agent_change_entry SET operation_id = ?3
                      WHERE scope_id = ?1 AND change_id = ?2",
                    params![scope_id, change_id, operation_id],
                )
                .map_err(|error| sql_error("link change entry operation", error))?;
            if updated == 0 {
                return Err(invalid_input(format!(
                    "change {change_id} is not present in this SQLite audit scope"
                )));
            }
            Ok(())
        })
    }

    pub fn link_operation_in_transaction(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        change_id: &str,
        operation_id: &str,
    ) -> Result<()> {
        if !self.database.owns_transaction(transaction) {
            return Err(invalid_input(
                "audit linkage transaction belongs to another owner",
            ));
        }
        let updated = transaction.execute("UPDATE echo_agent_change_entry SET operation_id=?3 WHERE scope_id=?1 AND change_id=?2 AND (operation_id IS NULL OR operation_id=?3)", params![self.scope_id, change_id, operation_id]).map_err(|error| sql_error("link same-transaction memory audit", error))?;
        if updated != 1 {
            return Err(identity_conflict(
                "audit operation linkage is absent or belongs to another operation",
            ));
        }
        Ok(())
    }

    fn record_locked(&self, entry: &ChangeEntry) -> Result<ChangeRecordOutcome> {
        self.database.transaction_blocking(None, |transaction| {
            self.record_in_transaction(transaction, entry)
        })
    }

    /// Record using the caller's transaction on this same database owner.
    /// The SQL adapter must pass the original owner, never a nested connection.
    pub fn record_in_transaction(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        entry: &ChangeEntry,
    ) -> Result<ChangeRecordOutcome> {
        if !self.database.owns_transaction(transaction) {
            return Err(invalid_input(
                "change audit transaction belongs to another database owner",
            ));
        }
        if entry.change_id.is_empty() {
            return Err(invalid_input("audit change_id must not be empty"));
        }
        let scope_id = &self.scope_id;
        let existing = transaction
            .query_row(
                "SELECT payload_content_id FROM echo_agent_change_entry
                      WHERE scope_id = ?1 AND change_id = ?2",
                params![scope_id, entry.change_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| sql_error("read existing change entry", error))?;
        if let Some(content_id) = existing {
            let (codec, payload) = get_content(transaction, &content_id)?.ok_or_else(|| {
                invalid_input(format!(
                    "change {} references missing content {content_id}",
                    entry.change_id
                ))
            })?;
            if codec != CODEC_JSON {
                return Err(invalid_input(format!(
                    "change {} payload has unexpected codec {codec}",
                    entry.change_id
                )));
            }
            let stored: ChangeEntry = decode_json(&payload, "change entry")?;
            if &stored == entry {
                return Ok(ChangeRecordOutcome::AlreadyRecorded);
            }
            return Err(identity_conflict(format!(
                "audit change_id {:?} already identifies different content",
                entry.change_id
            )));
        }
        let content_id = put_json(transaction, CODEC_JSON, &entry)?;
        transaction
                .execute(
                    "INSERT INTO echo_agent_change_entry
                        (scope_id, change_id, operation_id, target_key, payload_content_id, created_at)
                     VALUES (?1, ?2, NULL, ?3, ?4, ?5)",
                    params![
                        scope_id,
                        entry.change_id,
                        entry.entity_key,
                        content_id,
                        canonical_timestamp(entry.timestamp)
                    ],
                )
                .map_err(|error| sql_error("append change entry", error))?;
        Ok(ChangeRecordOutcome::Appended)
    }

    fn read_entries(&self, filter: &ChangeFilter) -> Result<Vec<ChangeEntry>> {
        let scope_id = self.scope_id.clone();
        let after = filter.after.map(canonical_timestamp);
        let before = filter.before.map(canonical_timestamp);
        let prefix = filter.entity_key_prefix.clone();
        self.database.read_blocking(None, |connection| {
            let mut sql =
                format!("SELECT {CHANGE_COLUMNS} FROM echo_agent_change_entry WHERE scope_id = ?1");
            let mut values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            values.push(Box::new(scope_id));
            if let Some(prefix) = prefix.as_deref() {
                // `substr` keeps byte/character prefix semantics of
                // `str::starts_with`; `LIKE` would be ASCII-case-insensitive.
                sql.push_str(&format!(
                    " AND substr(target_key, 1, ?{}) = ?{}",
                    values.len() + 1,
                    values.len() + 2
                ));
                values.push(Box::new(i64::try_from(prefix.chars().count()).map_err(
                    |_| invalid_input("change entity key prefix is too long"),
                )?));
                values.push(Box::new(prefix.to_string()));
            }
            if let Some(after) = after {
                sql.push_str(&format!(" AND created_at >= ?{}", values.len() + 1));
                values.push(Box::new(after));
            }
            if let Some(before) = before {
                sql.push_str(&format!(" AND created_at <= ?{}", values.len() + 1));
                values.push(Box::new(before));
            }
            sql.push_str(" ORDER BY created_at DESC, change_id DESC");

            let mut statement = connection
                .prepare(&sql)
                .map_err(|error| sql_error("prepare change entry query", error))?;
            let parameters = values
                .iter()
                .map(|value| value.as_ref() as &dyn rusqlite::types::ToSql)
                .collect::<Vec<_>>();
            let mut rows = statement
                .query(parameters.as_slice())
                .map_err(|error| sql_error("query change entries", error))?;
            let mut entries = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|error| sql_error("read change entry row", error))?
            {
                let content_id: String = row
                    .get(2)
                    .map_err(|error| sql_error("read change content id", error))?;
                let stored_created_at: String = row
                    .get(3)
                    .map_err(|error| sql_error("read change timestamp", error))?;
                // The row timestamp is the ordering authority; the payload must
                // agree with it, otherwise this row was written by a different
                // format and is rejected rather than silently reordered.
                let (codec, payload) = get_content(connection, &content_id)?.ok_or_else(|| {
                    invalid_input(format!(
                        "change entry references missing content {content_id}"
                    ))
                })?;
                if codec != CODEC_JSON {
                    return Err(invalid_input(format!(
                        "change entry content {content_id} has unexpected codec {codec}"
                    )));
                }
                let entry: ChangeEntry = decode_json(&payload, "change entry")?;
                if canonical_timestamp(entry.timestamp) != stored_created_at {
                    return Err(invalid_input(format!(
                        "change {} timestamp disagrees with its row index",
                        entry.change_id
                    )));
                }
                entries.push(entry);
            }
            Ok(entries)
        })
    }
}

impl ChangeLog for SqliteChangeLog {
    fn durable_destination_identity(&self) -> Result<Option<String>> {
        Ok(Some(format!(
            "sqlite:{}#{}",
            self.database.database_id(),
            self.scope_id
        )))
    }

    fn record(&self, entry: ChangeEntry) -> Result<()> {
        self.record_locked(&entry)?;
        Ok(())
    }

    fn record_idempotent(&self, entry: ChangeEntry) -> Result<ChangeRecordOutcome> {
        self.record_locked(&entry)
    }

    fn query(&self, filter: &ChangeFilter) -> Result<Vec<ChangeEntry>> {
        let mut entries = self
            .read_entries(filter)?
            .into_iter()
            .filter(|entry| filter.matches(entry))
            .collect::<Vec<_>>();
        if let Some(limit) = filter.limit {
            entries.truncate(limit);
        }
        Ok(entries)
    }

    fn latest_for(&self, entity_type: EntityType, entity_key: &str) -> Result<Option<ChangeEntry>> {
        let scope_id = self.scope_id.clone();
        let entity_key = entity_key.to_string();
        self.database.read_blocking(None, |connection| {
            let mut statement = connection
                .prepare(&format!(
                    "SELECT {CHANGE_COLUMNS} FROM echo_agent_change_entry
                      WHERE scope_id = ?1 AND target_key = ?2
                      ORDER BY created_at DESC, change_id DESC"
                ))
                .map_err(|error| sql_error("prepare latest change query", error))?;
            let mut rows = statement
                .query(params![scope_id, entity_key])
                .map_err(|error| sql_error("query latest change", error))?;
            while let Some(row) = rows
                .next()
                .map_err(|error| sql_error("read latest change row", error))?
            {
                let content_id: String = row
                    .get(2)
                    .map_err(|error| sql_error("read latest change content", error))?;
                let (codec, payload) = get_content(connection, &content_id)?.ok_or_else(|| {
                    invalid_input(format!(
                        "change entry references missing content {content_id}"
                    ))
                })?;
                if codec != CODEC_JSON {
                    return Err(invalid_input(format!(
                        "change entry content {content_id} has unexpected codec {codec}"
                    )));
                }
                let entry: ChangeEntry = decode_json(&payload, "change entry")?;
                if entry.entity_type == entity_type {
                    return Ok(Some(entry));
                }
            }
            Ok(None)
        })
    }

    fn len(&self) -> usize {
        let scope_id = self.scope_id.clone();
        match self.database.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT COUNT(*) FROM echo_agent_change_entry WHERE scope_id = ?1",
                    params![scope_id],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|error| sql_error("count change entries", error))
        }) {
            // The trait cannot report an error from `len`; `query` remains the
            // authoritative read. Log instead of panicking on a damaged file.
            Ok(count) => usize::try_from(count).unwrap_or(0),
            Err(error) => {
                tracing::warn!(%error, "SQLite change log length is unavailable");
                0
            }
        }
    }
}

// ── Prepared/completed mutation operations ────────────────────────────────

const OPERATION_COLUMNS: &str = "rowid, operation_id, mutation_kind, target_key, phase, \
                                 request_digest, payload_content_id, updated_at";

/// SQLite current-state store for prepared/completed mutation operations.
///
/// The payload is opaque to this type: it is the original owner's own
/// before/after material (for skill files, the preparation record with its file
/// fingerprints). The store only guarantees one row per operation identity, a
/// 32-byte request digest, validated phase transitions, stable insert order and
/// durable retention.
pub struct SqliteMutationOperations {
    database: SqliteDatabase,
    scope_id: String,
}

impl SqliteMutationOperations {
    /// Bind the operation store to one database and business scope.
    pub fn new(database: SqliteDatabase, scope_id: impl Into<String>) -> Result<Self> {
        let scope_id = scope_id.into();
        if scope_id.is_empty() {
            return Err(invalid_input(
                "SQLite mutation operation scope must not be empty",
            ));
        }
        ensure_evolution_schema(&database)?;
        Ok(Self { database, scope_id })
    }

    pub fn scope_id(&self) -> &str {
        &self.scope_id
    }

    /// Database owner this store writes through.
    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    /// Durable identity of this operation owner.
    ///
    /// It names the physical database file, the persisted database identity and
    /// the business scope, so two handles over one owner (in one process or
    /// across restarts) produce the same value while an unrelated in-memory
    /// owner, another database or another scope does not. Owners use it to key
    /// their in-process serialisation.
    pub fn durable_destination_identity(&self) -> String {
        format!(
            "sqlite:{}#{}#{}",
            self.database.path().display(),
            self.database.database_id(),
            self.scope_id
        )
    }

    /// Bind to a database whose evolution schema was already created.
    ///
    /// See [`SqliteChangeLog::from_database`].
    pub fn from_database(database: SqliteDatabase, scope_id: impl Into<String>) -> Result<Self> {
        let scope_id = scope_id.into();
        if scope_id.is_empty() {
            return Err(invalid_input(
                "SQLite mutation operation scope must not be empty",
            ));
        }
        Ok(Self { database, scope_id })
    }

    /// SHA-256 of a payload's canonical JSON encoding.
    ///
    /// Every owner derives the table's 32-byte `request_digest` from this one
    /// rule, so "same digest" always means "same operation content" and no owner
    /// invents a second identity rule.
    pub fn payload_digest(payload: &serde_json::Value) -> Result<[u8; 32]> {
        mutation_payload_digest(payload)
    }

    /// Durably record a prepared operation.
    ///
    /// Repeating the same `operation_id` with the same kind, target, digest and
    /// payload is idempotent; any difference fails closed so a retry can never
    /// silently replace the original intent.
    pub fn prepare(
        &self,
        operation_id: &str,
        mutation_kind: &str,
        target_key: &str,
        request_digest: [u8; 32],
        payload: &serde_json::Value,
    ) -> Result<bool> {
        self.database.transaction_blocking(None, |transaction| {
            self.prepare_in_transaction(
                transaction,
                operation_id,
                mutation_kind,
                target_key,
                request_digest,
                payload,
            )
        })
    }

    /// Prepare using the caller's verified physical database transaction.
    pub fn prepare_in_transaction(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        operation_id: &str,
        mutation_kind: &str,
        target_key: &str,
        request_digest: [u8; 32],
        payload: &serde_json::Value,
    ) -> Result<bool> {
        if !self.database.owns_transaction(transaction) {
            return Err(invalid_input(
                "mutation preparation transaction belongs to another database owner",
            ));
        }
        if operation_id.is_empty() || mutation_kind.is_empty() || target_key.is_empty() {
            return Err(invalid_input(
                "mutation operation identity, kind and target are required",
            ));
        }
        let scope_id = &self.scope_id;
        let existing = transaction
            .query_row(
                "SELECT mutation_kind, target_key, request_digest, payload_content_id
                       FROM echo_agent_mutation_operation
                      WHERE scope_id = ?1 AND operation_id = ?2",
                params![&scope_id, &operation_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| sql_error("read prepared mutation operation", error))?;
        if let Some((stored_kind, stored_target, stored_digest, content_id)) = existing {
            let (codec, bytes) = get_content(transaction, &content_id)?.ok_or_else(|| {
                invalid_input(format!(
                    "mutation operation {operation_id} references missing content {content_id}"
                ))
            })?;
            if codec != CODEC_JSON {
                return Err(invalid_input(format!(
                    "mutation operation {operation_id} payload has unexpected codec {codec}"
                )));
            }
            let stored: serde_json::Value = decode_json(&bytes, "mutation operation")?;
            if stored_kind == mutation_kind
                && stored_target == target_key
                && stored_digest.as_slice() == request_digest.as_slice()
                && &stored == payload
            {
                return Ok(false);
            }
            return Err(identity_conflict(format!(
                "mutation operation {operation_id} already identifies different content"
            )));
        }
        insert_prepared(
            transaction,
            scope_id,
            operation_id,
            mutation_kind,
            target_key,
            request_digest,
            payload,
        )?;
        Ok(true)
    }

    /// Record a prepared operation that exclusively owns its target.
    ///
    /// Unlike [`Self::prepare`] this also refuses to start while another
    /// prepared/effects-applied operation already owns the same
    /// `(mutation_kind, target_key)`. The check and the insert run inside one
    /// `BEGIN IMMEDIATE` transaction, so two concurrent promotions of the same
    /// rule cannot both be accepted — this replaces the retired
    /// `promotion.lock` file.
    ///
    /// Replaying the same `operation_id` with the same kind, target and digest
    /// returns the original row as [`ClaimOutcome::AlreadyClaimed`]; the payload
    /// may have been advanced since (the digest, not the payload, is the
    /// identity), so a retry after a phase transition still resolves to its own
    /// durable state. Different content under the same identity fails closed.
    pub fn claim(
        &self,
        operation_id: &str,
        mutation_kind: &str,
        target_key: &str,
        request_digest: [u8; 32],
        payload: &serde_json::Value,
    ) -> Result<ClaimOutcome> {
        if operation_id.is_empty() || mutation_kind.is_empty() || target_key.is_empty() {
            return Err(invalid_input(
                "mutation operation identity, kind and target are required",
            ));
        }
        let scope_id = self.scope_id.clone();
        let operation_id = operation_id.to_string();
        let mutation_kind = mutation_kind.to_string();
        let target_key = target_key.to_string();
        let payload = payload.clone();
        self.database.transaction_blocking(None, |transaction| {
            let existing = transaction
                .query_row(
                    "SELECT mutation_kind, target_key, request_digest
                       FROM echo_agent_mutation_operation
                      WHERE scope_id = ?1 AND operation_id = ?2",
                    params![&scope_id, &operation_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Vec<u8>>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(|error| sql_error("read claimed mutation operation", error))?;
            if let Some((stored_kind, stored_target, stored_digest)) = existing {
                if stored_kind == mutation_kind
                    && stored_target == target_key
                    && stored_digest.as_slice() == request_digest.as_slice()
                {
                    let record = read_operation(transaction, &scope_id, &operation_id)?
                        .ok_or_else(|| {
                            invalid_input(format!(
                                "mutation operation {operation_id} disappeared during claim"
                            ))
                        })?;
                    return Ok(ClaimOutcome::AlreadyClaimed(record));
                }
                return Err(identity_conflict(format!(
                    "mutation operation {operation_id} already identifies different content"
                )));
            }
            let in_flight = transaction
                .query_row(
                    "SELECT operation_id, phase FROM echo_agent_mutation_operation
                      WHERE scope_id = ?1 AND mutation_kind = ?2 AND target_key = ?3
                        AND phase IN ('prepared', 'effects_applied')
                      ORDER BY rowid ASC LIMIT 1",
                    params![&scope_id, &mutation_kind, &target_key],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(|error| sql_error("read in-flight mutation operation", error))?;
            if let Some((blocking, phase)) = in_flight {
                return Err(invalid_input(format!(
                    "mutation kind {mutation_kind} target {target_key:?} already has in-flight \
                     operation {blocking} in phase {phase}"
                )));
            }
            insert_prepared(
                transaction,
                &scope_id,
                &operation_id,
                &mutation_kind,
                &target_key,
                request_digest,
                &payload,
            )?;
            let record =
                read_operation(transaction, &scope_id, &operation_id)?.ok_or_else(|| {
                    invalid_input(format!(
                        "mutation operation {operation_id} disappeared during claim"
                    ))
                })?;
            Ok(ClaimOutcome::Claimed(record))
        })
    }

    /// Mark a prepared operation settled.
    ///
    /// Returns `false` when the operation was already settled, so a retried
    /// completion is idempotent. An unknown operation fails closed.
    pub fn complete(&self, operation_id: &str) -> Result<bool> {
        self.advance_phase(
            operation_id,
            MutationPhase::Prepared,
            MutationPhase::Settled,
        )
    }

    /// Read one operation inside the caller's same-owner transaction.
    pub fn record_in_transaction(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        operation_id: &str,
    ) -> Result<Option<MutationOperationRecord>> {
        if !self.database.owns_transaction(transaction) {
            return Err(invalid_input(
                "mutation read transaction belongs to another database owner",
            ));
        }
        read_operation(transaction, &self.scope_id, operation_id)
    }

    /// Settle a prepared row in the caller's same-owner business transaction.
    pub fn complete_in_transaction(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        operation_id: &str,
    ) -> Result<bool> {
        if !self.database.owns_transaction(transaction) {
            return Err(invalid_input(
                "mutation settlement transaction belongs to another database owner",
            ));
        }
        let row = read_operation(transaction, &self.scope_id, operation_id)?
            .ok_or_else(|| invalid_input("unknown mutation operation"))?;
        if row.phase != MutationPhase::Prepared {
            return Ok(false);
        }
        let changed=transaction.execute("UPDATE echo_agent_mutation_operation SET phase='settled',updated_at=?1 WHERE scope_id=?2 AND operation_id=?3 AND phase='prepared'",params![canonical_timestamp(Utc::now()),self.scope_id,operation_id]).map_err(|e|sql_error("settle same-owner mutation operation",e))?;
        Ok(changed == 1)
    }

    /// Compare-and-swap phase advance.
    ///
    /// Returns `false` without writing when the row is no longer in
    /// `expected`; an unknown operation or an illegal transition
    /// ([`MutationPhase::can_advance_to`]) fails closed. `updated_at` records
    /// the write, `request_digest` and the operation identity never change.
    pub fn advance_phase(
        &self,
        operation_id: &str,
        expected: MutationPhase,
        next: MutationPhase,
    ) -> Result<bool> {
        if !expected.can_advance_to(next) {
            return Err(invalid_input(format!(
                "illegal mutation phase transition {} -> {}",
                expected.as_str(),
                next.as_str()
            )));
        }
        let scope_id = self.scope_id.clone();
        let operation_id = operation_id.to_string();
        self.database.transaction_blocking(None, |transaction| {
            let phase = read_phase(transaction, &scope_id, &operation_id)?.ok_or_else(|| {
                invalid_input(format!(
                    "mutation operation {operation_id} is not present in this scope"
                ))
            })?;
            if phase != expected {
                return Ok(false);
            }
            let updated = transaction
                .execute(
                    "UPDATE echo_agent_mutation_operation SET phase = ?3, updated_at = ?4
                      WHERE scope_id = ?1 AND operation_id = ?2 AND phase = ?5",
                    params![
                        &scope_id,
                        &operation_id,
                        next.as_str(),
                        canonical_timestamp(Utc::now()),
                        expected.as_str()
                    ],
                )
                .map_err(|error| sql_error("advance mutation operation phase", error))?;
            Ok(updated == 1)
        })
    }

    /// Compare-and-swap payload replacement.
    ///
    /// Returns `false` without writing when the row is no longer in
    /// `expected_phase`. Only the payload content reference and `updated_at`
    /// change: `request_digest` (the immutable operation identity) and the row's
    /// insert sequence are untouched, so a promoted owner can persist evolving
    /// material without minting a new operation.
    pub fn update_payload(
        &self,
        operation_id: &str,
        expected_phase: MutationPhase,
        payload: &serde_json::Value,
    ) -> Result<bool> {
        let scope_id = self.scope_id.clone();
        let operation_id = operation_id.to_string();
        let payload = payload.clone();
        self.database.transaction_blocking(None, |transaction| {
            let phase = read_phase(transaction, &scope_id, &operation_id)?.ok_or_else(|| {
                invalid_input(format!(
                    "mutation operation {operation_id} is not present in this scope"
                ))
            })?;
            if phase != expected_phase {
                return Ok(false);
            }
            let content_id = put_json(transaction, CODEC_JSON, &payload)?;
            let updated = transaction
                .execute(
                    "UPDATE echo_agent_mutation_operation
                        SET payload_content_id = ?3, updated_at = ?4
                      WHERE scope_id = ?1 AND operation_id = ?2 AND phase = ?5",
                    params![
                        &scope_id,
                        &operation_id,
                        content_id,
                        canonical_timestamp(Utc::now()),
                        expected_phase.as_str()
                    ],
                )
                .map_err(|error| sql_error("update mutation operation payload", error))?;
            Ok(updated == 1)
        })
    }

    #[cfg(feature = "sqlite")]
    pub(super) fn record_on_connection(
        &self,
        connection: &rusqlite::Connection,
        id: &str,
    ) -> Result<Option<MutationOperationRecord>> {
        read_operation(connection, &self.scope_id, id)
    }

    /// Read one operation by identity.
    pub fn record(&self, operation_id: &str) -> Result<Option<MutationOperationRecord>> {
        let scope_id = self.scope_id.clone();
        let operation_id = operation_id.to_string();
        self.database.read_blocking(None, |connection| {
            read_operation(connection, &scope_id, &operation_id)
        })
    }

    /// Every operation of one kind in stable insert order (oldest first).
    ///
    /// This is the retired JSONL journals' `history()`: the owner derives request
    /// idempotency, the approval single-use check, the rollback target/tip
    /// decision and the receipt generation from these rows instead of replaying
    /// an append log.
    pub fn history(&self, mutation_kind: &str) -> Result<Vec<MutationOperationRecord>> {
        if mutation_kind.is_empty() {
            return Err(invalid_input("mutation operation kind is required"));
        }
        self.database.read_blocking(None, |connection| {
            self.read_history(connection, mutation_kind)
        })
    }

    /// Read retained business history inside the original owner's transaction.
    /// Explicit operations such as Undo use this to recheck their tip before
    /// commit; startup recovery continues to query only incomplete rows.
    pub fn history_in_transaction(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        mutation_kind: &str,
    ) -> Result<Vec<MutationOperationRecord>> {
        if !self.database.owns_transaction(transaction) {
            return Err(invalid_input(
                "mutation history transaction belongs to another database owner",
            ));
        }
        self.read_history(transaction, mutation_kind)
    }

    fn read_history(
        &self,
        transaction: &rusqlite::Connection,
        mutation_kind: &str,
    ) -> Result<Vec<MutationOperationRecord>> {
        if mutation_kind.is_empty() {
            return Err(invalid_input("mutation operation kind is required"));
        }
        let mut statement = transaction
            .prepare(&format!(
                "SELECT {OPERATION_COLUMNS} FROM echo_agent_mutation_operation
                      WHERE scope_id = ?1 AND mutation_kind = ?2
                      ORDER BY rowid ASC"
            ))
            .map_err(|error| sql_error("prepare mutation history query", error))?;
        let mut rows = statement
            .query(params![&self.scope_id, mutation_kind])
            .map_err(|error| sql_error("query mutation history", error))?;
        let mut records = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|error| sql_error("read mutation history row", error))?
        {
            records.push(decode_operation_row(transaction, row)?);
        }
        Ok(records)
    }

    /// Every operation of one kind that has not reached a terminal phase, oldest
    /// first.
    ///
    /// Two-phase owners resume from [`Self::pending`] (prepared crash residue
    /// only). A three-phase owner (rule promotion) must also resume
    /// `effects_applied` rows, so it enumerates non-terminal rows through this
    /// method instead of inventing a second query.
    pub fn incomplete(&self, mutation_kind: &str) -> Result<Vec<MutationOperationRecord>> {
        if mutation_kind.is_empty() {
            return Err(invalid_input("mutation operation kind is required"));
        }
        let scope_id = self.scope_id.clone();
        let mutation_kind = mutation_kind.to_string();
        self.database.read_blocking(None, |connection| {
            let mut statement = connection
                .prepare(&format!(
                    "SELECT {OPERATION_COLUMNS} FROM echo_agent_mutation_operation
                      WHERE scope_id = ?1 AND mutation_kind = ?2
                        AND phase NOT IN ('committed', 'settled')
                      ORDER BY rowid ASC"
                ))
                .map_err(|error| sql_error("prepare incomplete mutation query", error))?;
            let mut rows = statement
                .query(params![&scope_id, &mutation_kind])
                .map_err(|error| sql_error("query incomplete mutation operations", error))?;
            let mut records = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|error| sql_error("read incomplete mutation row", error))?
            {
                records.push(decode_operation_row(connection, row)?);
            }
            Ok(records)
        })
    }

    /// Most recent operation of one kind for a target, in insert order.
    ///
    /// "Latest" is the highest stable sequence, never `updated_at`: a settled
    /// row must not be overtaken by the moment it was settled.
    pub fn latest_by_target(
        &self,
        mutation_kind: &str,
        target_key: &str,
    ) -> Result<Option<MutationOperationRecord>> {
        if mutation_kind.is_empty() || target_key.is_empty() {
            return Err(invalid_input(
                "mutation operation kind and target are required",
            ));
        }
        let scope_id = self.scope_id.clone();
        let mutation_kind = mutation_kind.to_string();
        let target_key = target_key.to_string();
        self.database.read_blocking(None, |connection| {
            let mut statement = connection
                .prepare(&format!(
                    "SELECT {OPERATION_COLUMNS} FROM echo_agent_mutation_operation
                      WHERE scope_id = ?1 AND mutation_kind = ?2 AND target_key = ?3
                      ORDER BY rowid DESC LIMIT 1"
                ))
                .map_err(|error| sql_error("prepare latest mutation target query", error))?;
            let mut rows = statement
                .query(params![&scope_id, &mutation_kind, &target_key])
                .map_err(|error| sql_error("query latest mutation target", error))?;
            match rows
                .next()
                .map_err(|error| sql_error("read latest mutation target row", error))?
            {
                Some(row) => decode_operation_row(connection, row).map(Some),
                None => Ok(None),
            }
        })
    }

    /// All operations still in `prepared`, oldest first.
    ///
    /// This is the crash-residue view: a process that exits between prepare and
    /// complete leaves its row here for the original owner to reconcile. This
    /// store never replays or finishes the effect itself.
    pub fn pending(&self, mutation_kind: Option<&str>) -> Result<Vec<MutationOperationRecord>> {
        let scope_id = self.scope_id.clone();
        let mutation_kind = mutation_kind.map(str::to_owned);
        self.database.read_blocking(None, |connection| {
            let sql = match mutation_kind.as_deref() {
                Some(_) => "SELECT rowid, operation_id, mutation_kind, target_key, phase,
                            request_digest, payload_content_id, updated_at
                       FROM echo_agent_mutation_operation
                      WHERE scope_id = ?1 AND phase = 'prepared' AND mutation_kind = ?2
                      ORDER BY updated_at ASC, operation_id ASC"
                    .to_string(),
                None => "SELECT rowid, operation_id, mutation_kind, target_key, phase,
                            request_digest, payload_content_id, updated_at
                       FROM echo_agent_mutation_operation
                      WHERE scope_id = ?1 AND phase = 'prepared'
                      ORDER BY updated_at ASC, operation_id ASC"
                    .to_string(),
            };
            let mut statement = connection
                .prepare(&sql)
                .map_err(|error| sql_error("prepare pending mutation query", error))?;
            let mut rows = match mutation_kind.as_deref() {
                Some(kind) => statement.query(params![&scope_id, kind]),
                None => statement.query(params![&scope_id]),
            }
            .map_err(|error| sql_error("query pending mutation operations", error))?;
            let mut records = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|error| sql_error("read pending mutation row", error))?
            {
                records.push(decode_operation_row(connection, row)?);
            }
            Ok(records)
        })
    }
}

fn insert_prepared(
    transaction: &rusqlite::Transaction<'_>,
    scope_id: &str,
    operation_id: &str,
    mutation_kind: &str,
    target_key: &str,
    request_digest: [u8; 32],
    payload: &serde_json::Value,
) -> Result<()> {
    let content_id = put_json(transaction, CODEC_JSON, payload)?;
    transaction
        .execute(
            "INSERT INTO echo_agent_mutation_operation
                (scope_id, operation_id, mutation_kind, target_key, phase,
                 request_digest, payload_content_id, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                scope_id,
                operation_id,
                mutation_kind,
                target_key,
                MutationPhase::Prepared.as_str(),
                &request_digest[..],
                content_id,
                canonical_timestamp(Utc::now())
            ],
        )
        .map_err(|error| sql_error("insert prepared mutation operation", error))?;
    Ok(())
}

fn read_phase(
    connection: &rusqlite::Connection,
    scope_id: &str,
    operation_id: &str,
) -> Result<Option<MutationPhase>> {
    let phase = connection
        .query_row(
            "SELECT phase FROM echo_agent_mutation_operation
              WHERE scope_id = ?1 AND operation_id = ?2",
            params![scope_id, operation_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| sql_error("read mutation operation phase", error))?;
    phase.map(|value| MutationPhase::parse(&value)).transpose()
}

fn read_operation(
    connection: &rusqlite::Connection,
    scope_id: &str,
    operation_id: &str,
) -> Result<Option<MutationOperationRecord>> {
    let mut statement = connection
        .prepare(&format!(
            "SELECT {OPERATION_COLUMNS} FROM echo_agent_mutation_operation
              WHERE scope_id = ?1 AND operation_id = ?2"
        ))
        .map_err(|error| sql_error("prepare mutation operation read", error))?;
    let mut rows = statement
        .query(params![scope_id, operation_id])
        .map_err(|error| sql_error("query mutation operation", error))?;
    match rows
        .next()
        .map_err(|error| sql_error("read mutation operation row", error))?
    {
        Some(row) => decode_operation_row(connection, row).map(Some),
        None => Ok(None),
    }
}

fn decode_operation_row(
    connection: &rusqlite::Connection,
    row: &rusqlite::Row<'_>,
) -> Result<MutationOperationRecord> {
    let sequence: i64 = row
        .get(0)
        .map_err(|error| sql_error("read mutation sequence", error))?;
    let operation_id: String = row
        .get(1)
        .map_err(|error| sql_error("read mutation operation id", error))?;
    let mutation_kind: String = row
        .get(2)
        .map_err(|error| sql_error("read mutation kind", error))?;
    let target_key: String = row
        .get(3)
        .map_err(|error| sql_error("read mutation target", error))?;
    let phase: String = row
        .get(4)
        .map_err(|error| sql_error("read mutation phase", error))?;
    let digest: Vec<u8> = row
        .get(5)
        .map_err(|error| sql_error("read mutation digest", error))?;
    let content_id: String = row
        .get(6)
        .map_err(|error| sql_error("read mutation payload", error))?;
    let updated_at: String = row
        .get(7)
        .map_err(|error| sql_error("read mutation timestamp", error))?;
    let request_digest: [u8; 32] = digest.as_slice().try_into().map_err(|_| {
        invalid_input(format!(
            "mutation operation {operation_id} request digest is not 32 bytes"
        ))
    })?;
    let (codec, bytes) = get_content(connection, &content_id)?.ok_or_else(|| {
        invalid_input(format!(
            "mutation operation {operation_id} references missing content {content_id}"
        ))
    })?;
    if codec != CODEC_JSON {
        return Err(invalid_input(format!(
            "mutation operation {operation_id} payload has unexpected codec {codec}"
        )));
    }
    Ok(MutationOperationRecord {
        operation_id,
        mutation_kind,
        target_key,
        phase: MutationPhase::parse(&phase)?,
        request_digest,
        payload: decode_json(&bytes, "mutation operation")?,
        updated_at: parse_timestamp(&updated_at)?,
        sequence: u64::try_from(sequence)
            .map_err(|_| invalid_input("mutation operation sequence is negative"))?,
    })
}

/// Test-only factory for the evolution owner used by sibling modules' unit tests.
///
/// One in-memory database, one change log and one operation store over the same
/// business scope, mirroring what `EvolutionStore` hands to production owners.
impl MutationOperationStore for SqliteMutationOperations {
    fn durable_destination_identity(&self) -> String {
        SqliteMutationOperations::durable_destination_identity(self)
    }
    fn prepare(
        &self,
        id: &str,
        kind: &str,
        target: &str,
        digest: [u8; 32],
        payload: &serde_json::Value,
    ) -> Result<bool> {
        SqliteMutationOperations::prepare(self, id, kind, target, digest, payload)
    }
    fn claim(
        &self,
        id: &str,
        kind: &str,
        target: &str,
        digest: [u8; 32],
        payload: &serde_json::Value,
    ) -> Result<ClaimOutcome> {
        SqliteMutationOperations::claim(self, id, kind, target, digest, payload)
    }
    fn record(&self, id: &str) -> Result<Option<MutationOperationRecord>> {
        SqliteMutationOperations::record(self, id)
    }
    fn history(&self, kind: &str) -> Result<Vec<MutationOperationRecord>> {
        SqliteMutationOperations::history(self, kind)
    }
    fn complete(&self, id: &str) -> Result<bool> {
        SqliteMutationOperations::complete(self, id)
    }
    fn advance_phase(
        &self,
        id: &str,
        expected: MutationPhase,
        next: MutationPhase,
    ) -> Result<bool> {
        SqliteMutationOperations::advance_phase(self, id, expected, next)
    }
    fn update_payload(
        &self,
        id: &str,
        expected: MutationPhase,
        payload: &serde_json::Value,
    ) -> Result<bool> {
        SqliteMutationOperations::update_payload(self, id, expected, payload)
    }
    fn pending(&self, kind: Option<&str>) -> Result<Vec<MutationOperationRecord>> {
        SqliteMutationOperations::pending(self, kind)
    }
    fn incomplete(&self, kind: &str) -> Result<Vec<MutationOperationRecord>> {
        SqliteMutationOperations::incomplete(self, kind)
    }
    fn latest_by_target(
        &self,
        kind: &str,
        target: &str,
    ) -> Result<Option<MutationOperationRecord>> {
        SqliteMutationOperations::latest_by_target(self, kind, target)
    }
}

#[cfg(test)]
pub(crate) fn in_memory_evolution_owner(
    scope_id: &str,
) -> Result<(SqliteChangeLog, std::sync::Arc<SqliteMutationOperations>)> {
    use echo_state::sqlite::DatabaseKind;
    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "test-generation",
        Some("workspace-test"),
    )?;
    let change_log = SqliteChangeLog::new(database.clone(), scope_id)?;
    let operations = std::sync::Arc::new(SqliteMutationOperations::new(database, scope_id)?);
    Ok((change_log, operations))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evolution::audit::{ChangeEntryBuilder, ChangeType, JsonlChangeLog};
    use echo_state::sqlite::DatabaseKind;
    use tempfile::tempdir;

    fn memory_database() -> Result<SqliteDatabase> {
        SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "test-generation",
            Some("workspace-test"),
        )
    }

    #[test]
    fn transaction_helpers_reject_foreign_physical_owner_before_io() -> Result<()> {
        let database = memory_database()?;
        let foreign = memory_database()?;
        let log = SqliteChangeLog::new(database.clone(), "workspace-test")?;
        let foreign_log = SqliteChangeLog::new(foreign.clone(), "workspace-test")?;
        let operations = SqliteMutationOperations::new(database.clone(), "workspace-test")?;
        let payload = serde_json::json!({"intent":"one owner"});
        operations.prepare(
            "operation",
            "memory_operation",
            "key",
            SqliteMutationOperations::payload_digest(&payload)?,
            &payload,
        )?;
        let change = entry("same-owner-change", "key", ChangeType::Create);
        foreign.transaction_blocking(None, |transaction| {
            assert!(log.record_in_transaction(transaction, &change).is_err());
            assert!(
                operations
                    .record_in_transaction(transaction, "operation")
                    .is_err()
            );
            assert!(
                operations
                    .complete_in_transaction(transaction, "operation")
                    .is_err()
            );
            Ok(())
        })?;
        assert!(foreign_log.query(&ChangeFilter::new())?.is_empty());
        assert_eq!(
            operations.record("operation")?.map(|row| row.phase),
            Some(MutationPhase::Prepared)
        );
        database.transaction_blocking(None, |transaction| {
            assert!(
                operations
                    .record_in_transaction(transaction, "operation")?
                    .is_some()
            );
            assert_eq!(
                log.record_in_transaction(transaction, &change)?,
                ChangeRecordOutcome::Appended
            );
            assert!(operations.complete_in_transaction(transaction, "operation")?);
            Ok(())
        })?;
        assert_eq!(log.query(&ChangeFilter::new())?.len(), 1);
        assert_eq!(
            operations.record("operation")?.map(|row| row.phase),
            Some(MutationPhase::Settled)
        );
        Ok(())
    }

    fn file_database(root: &std::path::Path) -> Result<SqliteDatabase> {
        SqliteDatabase::open_workspace(
            root.join("workspace.db"),
            "test-generation",
            "workspace-test",
        )
    }

    fn entry(change_id: &str, entity_key: &str, change_type: ChangeType) -> ChangeEntry {
        ChangeEntryBuilder::new(EntityType::Memory, entity_key, change_type)
            .reason("test reason")
            .trigger("test")
            .build_with(change_id, Utc::now())
    }

    #[test]
    fn record_query_and_reopen_preserve_change_entries() -> Result<()> {
        let temp = tempdir().map_err(|error| invalid_input(error.to_string()))?;
        let database = file_database(temp.path())?;
        let log = SqliteChangeLog::new(database.clone(), "workspace-test")?;
        let first = entry("chg-1", "mem/one", ChangeType::Create);
        let second = ChangeEntryBuilder::new(EntityType::Skill, "skill/one", ChangeType::Promote)
            .after(serde_json::json!({"layer": "active"}))
            .reason("promotion")
            .trigger("review")
            .build_with("chg-2", Utc::now());
        log.record(first.clone())?;
        log.record(second.clone())?;
        assert_eq!(log.len(), 2);
        drop(log);
        drop(database);

        let reopened = SqliteChangeLog::new(
            SqliteDatabase::open_workspace(
                temp.path().join("workspace.db"),
                "test-generation",
                "workspace-test",
            )?,
            "workspace-test",
        )?;
        assert_eq!(reopened.len(), 2);
        let all = reopened.query(&ChangeFilter::new())?;
        assert_eq!(all, vec![second, first]);
        assert_eq!(
            reopened.latest_for(EntityType::Skill, "skill/one")?,
            Some(entry_of(&all, "chg-2")?)
        );
        assert_eq!(
            reopened
                .query(&ChangeFilter::new().with_entity_type(EntityType::Memory))?
                .len(),
            1
        );
        assert_eq!(
            reopened
                .query(&ChangeFilter::new().with_key_prefix("skill/"))?
                .len(),
            1
        );
        assert_eq!(
            reopened
                .query(&ChangeFilter::new().with_change_type(ChangeType::Promote))?
                .len(),
            1
        );
        assert_eq!(reopened.query(&ChangeFilter::new().with_limit(1))?.len(), 1);
        Ok(())
    }

    fn entry_of(entries: &[ChangeEntry], change_id: &str) -> Result<ChangeEntry> {
        entries
            .iter()
            .find(|entry| entry.change_id == change_id)
            .cloned()
            .ok_or_else(|| invalid_input(format!("missing change {change_id}")))
    }

    #[test]
    fn identical_change_id_is_idempotent_and_different_content_fails_closed() -> Result<()> {
        let database = memory_database()?;
        let log = SqliteChangeLog::new(database, "workspace-test")?;
        let change = entry("stable-change", "mem/one", ChangeType::Create);
        assert_eq!(
            log.record_idempotent(change.clone())?,
            ChangeRecordOutcome::Appended
        );
        assert_eq!(
            log.record_idempotent(change.clone())?,
            ChangeRecordOutcome::AlreadyRecorded
        );
        assert_eq!(log.len(), 1);

        let mut conflicting = change;
        conflicting.reason = "different payload".to_string();
        assert!(log.record_idempotent(conflicting).is_err());
        assert_eq!(log.len(), 1);
        Ok(())
    }

    #[test]
    fn empty_change_id_is_rejected() -> Result<()> {
        let database = memory_database()?;
        let log = SqliteChangeLog::new(database, "workspace-test")?;
        let mut change = entry("", "mem/one", ChangeType::Create);
        change.change_id.clear();
        assert!(log.record(change).is_err());
        assert_eq!(log.len(), 0);
        Ok(())
    }

    #[test]
    fn sqlite_and_jsonl_change_logs_agree_on_query_semantics() -> Result<()> {
        let direct = memory_database()?;
        let sqlite_log = SqliteChangeLog::new(direct, "workspace-test")?;
        let temp = tempdir().map_err(|error| invalid_input(error.to_string()))?;
        let jsonl_log = JsonlChangeLog::new(temp.path().join("audit.jsonl"))?;
        for index in 0..5u32 {
            let change = ChangeEntryBuilder::new(
                if index % 2 == 0 {
                    EntityType::Memory
                } else {
                    EntityType::Rule
                },
                format!("mem/{index}"),
                ChangeType::Update,
            )
            .reason("same")
            .trigger("test")
            .build_with(format!("chg-{index}"), Utc::now());
            sqlite_log.record(change.clone())?;
            jsonl_log.record(change)?;
        }
        let filter = ChangeFilter::new()
            .with_entity_type(EntityType::Memory)
            .with_key_prefix("mem/")
            .with_limit(2);
        assert_eq!(
            sqlite_log.query(&filter)?.len(),
            jsonl_log.query(&filter)?.len()
        );
        assert_eq!(sqlite_log.len(), jsonl_log.len());
        assert_eq!(
            sqlite_log
                .latest_for(EntityType::Rule, "mem/3")?
                .map(|entry| entry.change_id),
            jsonl_log
                .latest_for(EntityType::Rule, "mem/3")?
                .map(|entry| entry.change_id)
        );
        Ok(())
    }

    #[test]
    fn destination_identity_is_stable_and_scope_bound() -> Result<()> {
        let database = memory_database()?;
        let first = SqliteChangeLog::new(database.clone(), "scope-a")?;
        let same = SqliteChangeLog::new(database.clone(), "scope-a")?;
        let different_scope = SqliteChangeLog::new(database, "scope-b")?;
        let different_database = SqliteChangeLog::new(memory_database()?, "scope-a")?;
        assert_eq!(
            first.durable_destination_identity()?,
            same.durable_destination_identity()?
        );
        assert_ne!(
            first.durable_destination_identity()?,
            different_scope.durable_destination_identity()?
        );
        assert_ne!(
            first.durable_destination_identity()?,
            different_database.durable_destination_identity()?
        );
        Ok(())
    }

    #[test]
    fn mutation_operation_prepare_complete_and_crash_residue() -> Result<()> {
        let temp = tempdir().map_err(|error| invalid_input(error.to_string()))?;
        let database = file_database(temp.path())?;
        let operations = SqliteMutationOperations::new(database.clone(), "workspace-test")?;
        let digest = [7u8; 32];
        let payload = serde_json::json!({
            "files": [{"path": "skills/a/SKILL.md", "before": "old", "after": "new"}]
        });
        assert!(operations.prepare(
            "operation-1",
            "skill",
            "skills/a/SKILL.md",
            digest,
            &payload
        )?);
        // Identical prepare is idempotent; different content fails closed.
        assert!(!operations.prepare(
            "operation-1",
            "skill",
            "skills/a/SKILL.md",
            digest,
            &payload
        )?);
        assert!(
            operations
                .prepare(
                    "operation-1",
                    "skill",
                    "skills/a/SKILL.md",
                    digest,
                    &serde_json::json!({"files": []})
                )
                .is_err()
        );
        assert!(operations.prepare(
            "operation-2",
            "skill",
            "skills/b/SKILL.md",
            [8u8; 32],
            &payload
        )?);
        assert!(operations.complete("operation-2")?);
        assert!(!operations.complete("operation-2")?);

        // Reopen: the unsettled operation is exactly the crash residue the
        // original owner must reconcile; completion is durable history.
        drop(operations);
        drop(database);
        let reopened = SqliteMutationOperations::new(
            SqliteDatabase::open_workspace(
                temp.path().join("workspace.db"),
                "test-generation",
                "workspace-test",
            )?,
            "workspace-test",
        )?;
        let pending = reopened.pending(Some("skill"))?;
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending.first().map(|record| record.operation_id.as_str()),
            Some("operation-1")
        );
        assert_eq!(
            pending.first().map(|record| record.phase),
            Some(MutationPhase::Prepared)
        );
        assert_eq!(
            pending.first().map(|record| record.request_digest),
            Some(digest)
        );
        assert_eq!(
            pending.first().map(|record| record.payload.clone()),
            Some(payload)
        );
        assert_eq!(
            reopened.record("operation-2")?.map(|record| record.phase),
            Some(MutationPhase::Settled)
        );
        assert!(reopened.pending(None)?.len() == 1);
        Ok(())
    }

    #[test]
    fn change_entry_can_link_a_prepared_mutation_operation() -> Result<()> {
        let database = memory_database()?;
        let log = SqliteChangeLog::new(database.clone(), "workspace-test")?;
        let operations = SqliteMutationOperations::new(database, "workspace-test")?;
        operations.prepare(
            "op-1",
            "skill",
            "skills/a",
            [9u8; 32],
            &serde_json::json!({}),
        )?;
        log.record(entry("chg-link", "skills/a", ChangeType::Update))?;
        log.link_operation("chg-link", Some("op-1"))?;
        assert!(log.link_operation("missing-change", Some("op-1")).is_err());
        assert!(
            log.link_operation("chg-link", Some("missing-operation"))
                .is_err()
        );
        log.link_operation("chg-link", None)?;
        Ok(())
    }

    #[test]
    fn mutation_history_keeps_stable_generation_across_phases_and_reopen() -> Result<()> {
        let temp = tempdir().map_err(|error| invalid_input(error.to_string()))?;
        let database = file_database(temp.path())?;
        let operations = SqliteMutationOperations::new(database.clone(), "workspace-test")?;
        let first_payload = serde_json::json!({"batch": 1});
        let second_payload = serde_json::json!({"batch": 2});
        operations.prepare(
            "op-a",
            "skill_mutation",
            "skill/a",
            [1u8; 32],
            &first_payload,
        )?;
        operations.prepare(
            "op-b",
            "skill_mutation",
            "skill/b",
            [2u8; 32],
            &second_payload,
        )?;
        // Unrelated kinds never appear in another owner's history.
        operations.prepare(
            "op-other",
            "rule_promotion",
            "skill/a",
            [3u8; 32],
            &first_payload,
        )?;
        let before = operations.history("skill_mutation")?;
        assert_eq!(before.len(), 2);
        let first = before
            .first()
            .ok_or_else(|| invalid_input("missing first skill operation"))?;
        let second = before
            .get(1)
            .ok_or_else(|| invalid_input("missing second skill operation"))?;
        assert_eq!(first.operation_id, "op-a");
        assert_eq!(second.operation_id, "op-b");
        assert!(first.sequence < second.sequence);

        // Settling rewrites `updated_at` but must not move the generation.
        assert!(operations.complete("op-a")?);
        let after = operations.history("skill_mutation")?;
        assert_eq!(
            after
                .iter()
                .map(|record| record.sequence)
                .collect::<Vec<_>>(),
            vec![first.sequence, second.sequence]
        );
        assert_eq!(
            after.first().map(|record| record.phase),
            Some(MutationPhase::Settled)
        );
        assert_eq!(
            after.get(1).map(|record| record.phase),
            Some(MutationPhase::Prepared)
        );
        drop(operations);
        drop(database);

        // Reopen: the history is read straight from the table, in insert order.
        let reopened = SqliteMutationOperations::new(
            SqliteDatabase::open_workspace(
                temp.path().join("workspace.db"),
                "test-generation",
                "workspace-test",
            )?,
            "workspace-test",
        )?;
        let reopened_history = reopened.history("skill_mutation")?;
        assert_eq!(
            reopened_history
                .iter()
                .map(|record| record.operation_id.clone())
                .collect::<Vec<_>>(),
            vec!["op-a".to_string(), "op-b".to_string()]
        );
        assert_eq!(
            reopened_history.first().map(|record| record.phase),
            Some(MutationPhase::Settled)
        );
        assert_eq!(
            reopened_history.get(1).map(|record| record.payload.clone()),
            Some(second_payload.clone())
        );
        assert_eq!(
            reopened_history.get(1).map(|record| record.request_digest),
            Some([2u8; 32])
        );
        assert_eq!(reopened.history("rule_promotion")?.len(), 1);

        // The digest is the identity: replaying the same id with another digest
        // fails closed and leaves history untouched.
        assert!(
            reopened
                .prepare(
                    "op-b",
                    "skill_mutation",
                    "skill/b",
                    [9u8; 32],
                    &second_payload
                )
                .is_err()
        );
        assert_eq!(reopened.history("skill_mutation")?.len(), 2);
        Ok(())
    }

    #[test]
    fn update_payload_and_advance_phase_are_compare_and_swap() -> Result<()> {
        let database = memory_database()?;
        let operations = SqliteMutationOperations::new(database, "workspace-test")?;
        let receipt = serde_json::json!({"phase": "prepared", "promotion_id": "promo-1"});
        let claimed = operations.claim(
            "promo-1",
            "rule_promotion",
            "learned-rules.md#build",
            [3u8; 32],
            &receipt,
        )?;
        assert!(claimed.is_claimed());
        let sequence = claimed.record().sequence;
        let effects = serde_json::json!({"phase": "effects_applied", "promotion_id": "promo-1"});
        assert!(operations.update_payload("promo-1", MutationPhase::Prepared, &effects)?);
        // Illegal transitions fail closed.
        assert!(
            operations
                .advance_phase("promo-1", MutationPhase::Prepared, MutationPhase::Committed)
                .is_err()
        );
        assert!(operations.advance_phase(
            "promo-1",
            MutationPhase::Prepared,
            MutationPhase::EffectsApplied
        )?);
        // CAS: once the phase moved, a late update with the old expectation is
        // refused instead of overwriting the newer payload.
        assert!(!operations.update_payload("promo-1", MutationPhase::Prepared, &receipt)?);
        assert!(!operations.advance_phase(
            "promo-1",
            MutationPhase::Prepared,
            MutationPhase::EffectsApplied
        )?);
        let record = operations
            .record("promo-1")?
            .ok_or_else(|| invalid_input("missing claimed promotion"))?;
        assert_eq!(record.payload, effects);
        assert_eq!(record.sequence, sequence);
        assert_eq!(record.request_digest, [3u8; 32]);
        assert_eq!(record.phase, MutationPhase::EffectsApplied);
        assert!(operations.update_payload("promo-1", MutationPhase::EffectsApplied, &effects)?);
        assert!(operations.advance_phase(
            "promo-1",
            MutationPhase::EffectsApplied,
            MutationPhase::Committed
        )?);
        assert!(
            operations
                .advance_phase("promo-1", MutationPhase::Committed, MutationPhase::Settled)
                .is_err()
        );
        assert!(
            operations
                .advance_phase("missing", MutationPhase::Prepared, MutationPhase::Settled)
                .is_err()
        );
        assert_eq!(
            operations
                .latest_by_target("rule_promotion", "learned-rules.md#build")?
                .map(|record| record.phase),
            Some(MutationPhase::Committed)
        );
        Ok(())
    }

    /// Requirement (c): two concurrent promotions of one rule admit exactly one
    /// claimant, an approval/identity cannot be consumed twice with different
    /// content, a failed attempt resumes along its own row, and the result is
    /// recorded as a change entry bound to the operation.
    #[test]
    fn concurrent_rule_promotion_admits_one_claimant_and_resumes_its_own_row() -> Result<()> {
        use std::sync::{Arc, Barrier};

        let temp = tempdir().map_err(|error| invalid_input(error.to_string()))?;
        let database = file_database(temp.path())?;
        let operations = Arc::new(SqliteMutationOperations::new(
            database.clone(),
            "workspace-test",
        )?);
        let target = "learned-rules.md#agent/typed_memories/build";
        let barrier = Arc::new(Barrier::new(3));
        let mut joins = Vec::new();
        for (index, digest) in [[4u8; 32], [5u8; 32]].into_iter().enumerate() {
            let operations = Arc::clone(&operations);
            let barrier = Arc::clone(&barrier);
            let target = target.to_string();
            joins.push(std::thread::spawn(move || {
                barrier.wait();
                let payload = serde_json::json!({ "promotion": index });
                operations
                    .claim(
                        &format!("promotion-{index}"),
                        "rule_promotion",
                        &target,
                        digest,
                        &payload,
                    )
                    .map(|outcome| outcome.is_claimed())
            }));
        }
        barrier.wait();
        let mut claimed = 0;
        let mut rejected = 0;
        for join in joins {
            match join
                .join()
                .map_err(|_| invalid_input("rule promotion claim thread panicked"))?
            {
                Ok(true) => claimed += 1,
                Ok(false) | Err(_) => rejected += 1,
            }
        }
        assert_eq!(
            claimed, 1,
            "exactly one concurrent promotion may claim a rule"
        );
        assert_eq!(rejected, 1, "the competing promotion must fail closed");
        let history = operations.history("rule_promotion")?;
        assert_eq!(history.len(), 1);
        let survivor = history
            .first()
            .ok_or_else(|| invalid_input("missing surviving promotion"))?
            .clone();
        assert_eq!(survivor.target_key, target);
        assert!(!survivor.phase.is_terminal());

        // The original promotion is resumable after a failed attempt: the same
        // identity and digest resolve to its own durable row.
        let replay = operations.claim(
            &survivor.operation_id,
            "rule_promotion",
            target,
            survivor.request_digest,
            &serde_json::json!({ "resumed": true }),
        )?;
        assert!(!replay.is_claimed());
        assert_eq!(replay.record().sequence, survivor.sequence);

        // Reusing the same operation identity with different approved content
        // (another digest) fails closed: the approval is consumed once.
        assert!(
            operations
                .claim(
                    &survivor.operation_id,
                    "rule_promotion",
                    target,
                    [7u8; 32],
                    &serde_json::json!({ "other": true }),
                )
                .is_err()
        );
        assert_eq!(operations.history("rule_promotion")?.len(), 1);

        // Resume the failed promotion forward to committed.
        assert_eq!(
            operations
                .incomplete("rule_promotion")?
                .first()
                .map(|record| record.phase),
            Some(MutationPhase::Prepared)
        );
        assert!(operations.advance_phase(
            &survivor.operation_id,
            MutationPhase::Prepared,
            MutationPhase::EffectsApplied
        )?);
        // A three-phase owner still sees its half-applied promotion as
        // incomplete, which `pending` (prepared-only crash residue) would hide.
        assert_eq!(
            operations
                .incomplete("rule_promotion")?
                .first()
                .map(|record| record.phase),
            Some(MutationPhase::EffectsApplied)
        );
        assert!(operations.pending(Some("rule_promotion"))?.is_empty());
        assert!(operations.update_payload(
            &survivor.operation_id,
            MutationPhase::EffectsApplied,
            &serde_json::json!({ "phase": "effects_applied" })
        )?);
        assert!(operations.advance_phase(
            &survivor.operation_id,
            MutationPhase::EffectsApplied,
            MutationPhase::Committed
        )?);
        let committed = operations
            .latest_by_target("rule_promotion", target)?
            .ok_or_else(|| invalid_input("missing committed promotion"))?;
        assert_eq!(committed.phase, MutationPhase::Committed);
        assert_eq!(committed.sequence, survivor.sequence);
        assert!(operations.incomplete("rule_promotion")?.is_empty());

        // The promotion outcome is a change entry for the same target, linked to
        // the operation that produced it.
        let log = SqliteChangeLog::new(database, "workspace-test")?;
        let change = ChangeEntryBuilder::new(EntityType::Rule, target, ChangeType::Promote)
            .after(serde_json::json!({
                "promotion_id": committed.operation_id,
                "rule_sha256": "b1d2",
            }))
            .reason("rule promotion committed")
            .trigger("rule_promotion")
            .build_with(format!("chg-{}", committed.operation_id), Utc::now());
        log.record(change.clone())?;
        log.link_operation(&change.change_id, Some(&committed.operation_id))?;
        let latest_change = log
            .latest_for(EntityType::Rule, target)?
            .ok_or_else(|| invalid_input("missing rule promotion change entry"))?;
        assert_eq!(latest_change.change_id, change.change_id);
        assert_eq!(latest_change.entity_key, target);

        // A settled target stays visible as lineage, and a new promotion of a
        // later generation is not blocked by the committed row.
        let next = operations.claim(
            "promotion-next",
            "rule_promotion",
            target,
            [8u8; 32],
            &serde_json::json!({ "generation": 2 }),
        )?;
        assert!(next.is_claimed());
        assert_eq!(operations.history("rule_promotion")?.len(), 2);
        assert_eq!(
            operations
                .latest_by_target("rule_promotion", target)?
                .map(|record| record.operation_id),
            Some("promotion-next".to_string())
        );
        Ok(())
    }
}
