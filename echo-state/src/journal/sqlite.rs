//! SQLite-backed [`EventJournal`] and [`CheckpointStore`].
//!
//! # Purpose
//!
//! The file backends make one batch frame physically atomic by appending a
//! single digest-protected line. A database has a different failure surface: the
//! batch row, the event payloads, the original receipt and the stream head are
//! separate rows, so the atomicity boundary must be one explicit SQLite
//! transaction. This module provides that boundary through the shared
//! [`SqliteDatabase`] owner of the SQLite persistence foundation and reuses the
//! framework's `EventJournal`/`CheckpointStore` contracts, digest helpers and
//! reducer. It adds no second persistence coordinator and no second state
//! machine.
//!
//! # Storage mapping
//!
//! | Journal concept | SQLite fact |
//! |---|---|
//! | journal generation | `echo_agent_journal_stream.journal_identity` |
//! | stream head | `echo_agent_journal_stream.last_sequence` (8-byte big-endian BLOB) |
//! | retained floor | `echo_agent_journal_stream.retained_floor` |
//! | batch identity, digest, range | `echo_agent_journal_batch` |
//! | original receipt | `echo_agent_journal_batch.receipt_content_id` |
//! | event payload | `echo_agent_journal_event.payload_content_id` → `echo_agent_content_blob` |
//! | checkpoint | `echo_agent_read_projection` (`projection_kind = "checkpoint"`) |
//! | retention pin | `echo_agent_retention_pin` |
//!
//! `echo_agent_journal_stream.binding_content_id` records the stream binding
//! (namespace, event payload type, event codec) created on first open. A stream
//! opened with a different recorded payload type fails closed instead of
//! silently sharing one generation and mis-decoding durable events; a payload
//! that no longer decodes also fails closed instead of being replayed. The
//! recorded type is `std::any::type_name::<E>()`, so it is a same-build guard
//! for a durable contract: upgrading the binary may change that string, and the
//! mismatch is reported instead of guessed. Bind one payload type per stream
//! (the application gives each event family its own stream/namespace anyway).
//!
//! A committed-identity conflict is fully determined by durable rows, so this
//! backend does not poison the handle for
//! [`JournalBatchAppendError::IdentityConflict`]. Callers that treat
//! [`JournalBatchAppendError::requires_reopen`] as mandatory may still reopen;
//! the operation is idempotent.
//!
//! # Atomicity
//!
//! [`SqliteEventJournal::append_batch`] commits one `BEGIN IMMEDIATE`
//! transaction that inserts the batch row, every event payload row and the
//! original receipt, then advances the stream head. There is no path that
//! publishes a committed prefix, and no path that reports a batch as committed
//! without rows a read-only lookup can find.
//!
//! [`SqliteEventJournal::append_batch_with_projection`] additionally stages a
//! reducer checkpoint in a `SAVEPOINT` inside that same transaction. A
//! savepoint failure keeps the committed facts and reports
//! [`CheckpointApplyStatus::Degraded`]; a failure before the savepoint aborts the
//! whole transaction. A [`CheckpointStore::save`] on
//! [`SqliteCheckpointStore`] is its own transaction and is deliberately *not* a
//! joint commit with the journal.
//!
//! # Failure classification
//!
//! - A new batch body fails before the outer commit:
//!   [`JournalBatchAppendError::NotCommitted`]. Rejection of a projection for
//!   an already committed batch preserves the original receipt and reports a
//!   degraded projection; it cannot make those facts uncommitted.
//! - The identity exists with a different payload or shape:
//!   [`JournalBatchAppendError::IdentityConflict`].
//! - The outer transaction cannot be settled: the authority is poisoned and
//!   [`JournalBatchAppendError::OutcomeUnknown`] is returned. The batch is then
//!   settled with a read-only [`EventJournal::lookup_batch`] after
//!   [`SqliteEventJournal::reopen`].
//! - When the owner reports an error after the body staged the frame, this
//!   module never guesses: it rolls back any unsettled connection transaction
//!   and performs one read-only reconciliation. An actually committed frame is
//!   returned with its original commit classification, a proven-absent frame
//!   as retry-safe, and only unreadable facts become `OutcomeUnknown`. A staged
//!   checkpoint is separately compared with its durable generation, range and
//!   content identity before it can be reported saved.
//!
//! # Sequences
//!
//! Sequences are `u64` and are stored as 8-byte big-endian BLOBs through
//! [`encode_sequence`], so SQLite's unsigned BLOB ordering equals numeric
//! ordering and no `i64`/`f64` conversion can damage a large sequence.
//! Contiguity is enforced by the allocating transaction (`head + 1`) and
//! re-verified on every replay and on every receipt reconstruction.

use super::{
    CheckpointApplyStatus, CheckpointFrame, CheckpointStore, EventJournal, JointAppendReceipt,
    JointCheckpointJournal, JournalBatchAppendError, JournalBatchAppendReceipt,
    JournalBatchAppendResult, JournalBatchCommitStatus, JournalBatchLookup,
    JournalDurabilityStatus, JournalEvent, JournalIdentity, JournalRecord, PreparedJournalBatch,
    ProjectionCheckpoint,
};
use crate::sqlite::transcript::read_checked_content;
use crate::sqlite::{SqliteDatabase, decode_sequence, encode_sequence, put_content, put_json};
use crate::util::memory_io_error;
use echo_core::error::{MemoryError, ReactError, Result};
use echo_core::memory::conversation::PersistenceCallContext;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::any::type_name;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::Mutex;

#[cfg(test)]
#[path = "sqlite_regression_tests.rs"]
mod regression_tests;

/// Codec for a journal stream binding record.
const BINDING_CODEC: &str = "json/journal-binding-v1";
/// Codec for one committed batch receipt.
const RECEIPT_CODEC: &str = "json/journal-batch-receipt-v1";
/// Codec for one event payload.
const EVENT_CODEC: &str = "json/journal-event-v1";
/// Codec for one reducer checkpoint state.
const CHECKPOINT_CODEC: &str = "json/journal-checkpoint-v1";
/// Codec for one retention-pin payload.
const PIN_PAYLOAD_CODEC: &str = "json/journal-retention-pin-v1";
/// Schema version of the private receipt/checkpoint encodings.
const JOURNAL_SQLITE_SCHEMA_VERSION: i64 = 1;
/// Projection kind used for reducer checkpoints in `echo_agent_read_projection`.
const CHECKPOINT_PROJECTION_KIND: &str = "checkpoint";
/// Default checkpoint owner key; the journal and checkpoint store must agree.
pub const DEFAULT_CHECKPOINT_OWNER_KEY: &str = "default";

/// Durable stream binding recorded once per journal generation.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalStreamBinding {
    schema_version: i64,
    stream_id: String,
    namespace: String,
    event_type: String,
    event_codec: String,
}

/// Durable original receipt for one committed batch.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalBatchReceipt {
    schema_version: i64,
    stream_id: String,
    batch_id: String,
    journal_identity: String,
    first_sequence: u64,
    last_sequence: u64,
    event_count: u64,
    payload_digest: String,
    frame_digest: String,
    events: Vec<JournalEventRef>,
}

/// Content reference for one event payload inside a batch receipt.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalEventRef {
    sequence: u64,
    content_id: String,
}

/// One durable retention pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteRetentionPin {
    /// Caller-chosen stable pin identity inside the stream.
    pub pin_id: String,
    /// Holder category (product meaning is not interpreted here).
    pub holder_kind: String,
    /// Stable holder identity.
    pub holder_id: String,
    /// Earliest sequence the holder requires to stay replayable.
    pub minimum_sequence: u64,
    /// Optional content row carrying the holder's own witness payload.
    pub payload_content_id: Option<String>,
}

/// Receipt for one logical retention transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlitePruneReceipt {
    /// Earliest sequence that remains replayable after this call.
    pub retained_floor: u64,
    /// Batch rows (and their original receipts) removed by this call.
    pub pruned_batches: u64,
    /// Event rows removed by this call.
    pub pruned_events: u64,
}

/// SQLite event journal authority for one stream.
///
/// A handle caches no sequence state: every operation reads the authoritative
/// stream row inside its own transaction, so two handles cannot fork the head
/// and a reopen never trusts stale memory. `next_sequence`, `last_sequence` and
/// `retained_floor` must return a plain `u64`; when the read itself fails they
/// report the conservative empty-stream values (`1`, `0`, `1`). Correctness does
/// not depend on those values: recovery always replays from the authoritative
/// journal, and a pruned prefix still fails closed.
pub struct SqliteEventJournal<E> {
    database: SqliteDatabase,
    stream_id: String,
    namespace: String,
    journal_identity: JournalIdentity,
    checkpoint_owner_key: String,
    call_context: Option<PersistenceCallContext>,
    poison: Mutex<Option<String>>,
    _event: PhantomData<fn() -> E>,
}

impl<E> std::fmt::Debug for SqliteEventJournal<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SqliteEventJournal")
            .field("stream_id", &self.stream_id)
            .field("namespace", &self.namespace)
            .field("journal_identity", &self.journal_identity)
            .finish_non_exhaustive()
    }
}

impl<E: JournalEvent> SqliteEventJournal<E> {
    /// Open (or create) the journal stream `stream_id` in `database`.
    ///
    /// The first open records a new [`JournalIdentity`], the stream binding and
    /// `next_sequence = 1`. Later opens verify the namespace and the recorded
    /// payload type and reuse the persisted generation. The database may be
    /// workspace or user scope; the journal tables are shared by both.
    pub fn open(
        database: SqliteDatabase,
        stream_id: impl Into<String>,
        namespace: impl Into<String>,
    ) -> Result<Self> {
        let stream_id = stream_id.into();
        let namespace = namespace.into();
        if stream_id.trim().is_empty() {
            return Err(MemoryError::Unsupported(
                "SQLite journal stream id must not be empty".into(),
            )
            .into());
        }
        if namespace.trim().is_empty() {
            return Err(MemoryError::Unsupported(
                "SQLite journal namespace must not be empty".into(),
            )
            .into());
        }
        let existing =
            database.read_blocking(None, |connection| read_stream_head(connection, &stream_id))?;
        let journal_identity = match existing {
            Some(stream) => {
                verify_namespace(&stream_id, &namespace, &stream)?;
                stream.verify_event_type::<E>()?;
                stream.journal_identity
            }
            None => {
                let identity = JournalIdentity::new();
                let binding = JournalStreamBinding {
                    schema_version: JOURNAL_SQLITE_SCHEMA_VERSION,
                    stream_id: stream_id.clone(),
                    namespace: namespace.clone(),
                    event_type: type_name::<E>().to_string(),
                    event_codec: EVENT_CODEC.to_string(),
                };
                database.transaction_blocking(None, |transaction| {
                    // Re-check inside the write transaction: a concurrent open on
                    // another owner must not create a second generation.
                    if read_stream_head(transaction, &stream_id)?.is_some() {
                        return Err(MemoryError::IoError(format!(
                            "SQLite journal stream {stream_id} was created concurrently; reopen it"
                        ))
                        .into());
                    }
                    let binding_content_id = put_json(transaction, BINDING_CODEC, &binding)?;
                    let head = encode_sequence(0);
                    let floor = encode_sequence(1);
                    transaction
                        .execute(
                            "INSERT INTO echo_agent_journal_stream
                                (stream_id, namespace, journal_identity, binding_content_id,
                                 last_sequence, retained_floor, created_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                            params![
                                &stream_id,
                                &namespace,
                                identity.as_str(),
                                binding_content_id,
                                &head[..],
                                &floor[..],
                                now_timestamp()
                            ],
                        )
                        .map_err(|error| {
                            memory_io_error("failed to create journal stream", error)
                        })?;
                    Ok(())
                })?;
                identity
            }
        };
        Ok(Self {
            database,
            stream_id,
            namespace,
            journal_identity,
            checkpoint_owner_key: DEFAULT_CHECKPOINT_OWNER_KEY.to_string(),
            call_context: None,
            poison: Mutex::new(None),
            _event: PhantomData,
        })
    }

    /// Override the `echo_agent_read_projection.owner_key` used for joint
    /// checkpoints.
    ///
    /// The paired [`SqliteCheckpointStore`] must use the same owner key;
    /// otherwise the joint write and the reducer recovery read different rows.
    #[must_use]
    pub fn with_checkpoint_owner_key(mut self, owner_key: impl Into<String>) -> Self {
        self.checkpoint_owner_key = owner_key.into();
        self
    }

    /// Bound lock waiting and running SQL with the caller's deadline.
    ///
    /// The deadline is still never re-applied after a commit: a committed batch
    /// reports its real result.
    #[must_use]
    pub fn with_call_context(mut self, context: PersistenceCallContext) -> Self {
        self.call_context = Some(context);
        self
    }

    /// Shared database owner this journal writes through.
    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    /// Stream identity this handle is bound to.
    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }

    /// Namespace recorded for this stream.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Projection owner key used for joint checkpoints.
    pub fn checkpoint_owner_key(&self) -> &str {
        &self.checkpoint_owner_key
    }

    /// Clear a poisoned handle after re-reading the authoritative stream.
    ///
    /// Reopening is an integrity boundary: the stream row must still exist, its
    /// generation must still be the one this handle was opened with, and the
    /// namespace must match. No cached state is reused, so a batch committed
    /// during an unknown outcome is observed by the next lookup.
    pub fn reopen(&self) -> Result<()> {
        self.database
            .read_blocking(self.call_context, |connection| {
                self.verified_stream(connection)
            })?;
        let mut poison = self
            .poison
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *poison = None;
        Ok(())
    }

    fn verify_identity(&self, stream: &StreamHead) -> Result<()> {
        if stream.journal_identity != self.journal_identity {
            return Err(MemoryError::Unsupported(format!(
                "SQLite journal stream {} now belongs to generation {}; this handle is bound to {} and must be reopened",
                self.stream_id, stream.journal_identity, self.journal_identity
            ))
            .into());
        }
        Ok(())
    }

    /// Reject further work when an outer commit outcome was never settled.
    fn poison_reason(&self) -> Option<String> {
        self.poison
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn poison_authority(&self, reason: impl Into<String>) {
        let mut poison = self
            .poison
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if poison.is_none() {
            *poison = Some(reason.into());
        }
    }

    fn load_head(&self) -> Result<StreamHead> {
        self.database
            .read_blocking(self.call_context, |connection| {
                read_stream_head(connection, &self.stream_id)
            })?
            .ok_or_else(|| {
                MemoryError::IoError(format!(
                    "SQLite journal stream {} is not created in this database",
                    self.stream_id
                ))
                .into()
            })
    }

    /// List durable retention pins for this stream, ordered by pin identity.
    pub fn retention_pins(&self) -> Result<Vec<SqliteRetentionPin>> {
        self.database
            .read_blocking(self.call_context, |connection| {
                retention_pins(connection, &self.stream_id)
            })
    }

    /// Record one durable retention pin.
    ///
    /// A pin never changes silently: reusing a live `pin_id` is rejected, so
    /// the caller removes the old pin first. A pin only protects sequences at
    /// or after `minimum_sequence`; it does not itself prune or advance the
    /// retained floor.
    pub fn put_retention_pin(
        &self,
        pin_id: impl Into<String>,
        holder_kind: impl Into<String>,
        holder_id: impl Into<String>,
        minimum_sequence: u64,
        payload: Option<&serde_json::Value>,
    ) -> Result<()> {
        let pin_id = pin_id.into();
        if pin_id.trim().is_empty() {
            return Err(MemoryError::Unsupported(
                "retention pin identity must not be empty".into(),
            )
            .into());
        }
        if minimum_sequence == 0 {
            return Err(MemoryError::Unsupported(
                "retention pin minimum sequence must be positive".into(),
            )
            .into());
        }
        let holder_kind = holder_kind.into();
        let holder_id = holder_id.into();
        let minimum = encode_sequence(minimum_sequence);
        self.database
            .transaction_blocking(self.call_context, |connection| {
                let stream = self.verified_stream(connection)?;
                if minimum_sequence > stream.last_sequence.saturating_add(1) {
                    return Err(MemoryError::Unsupported(format!(
                        "retention pin minimum {minimum_sequence} is ahead of stream head {}",
                        stream.last_sequence
                    ))
                    .into());
                }
                let payload_content_id = match payload {
                    Some(value) => Some(put_json(connection, PIN_PAYLOAD_CODEC, value)?),
                    None => None,
                };
                connection
                    .execute(
                        "INSERT INTO echo_agent_retention_pin
                            (stream_id, pin_id, holder_kind, holder_id, minimum_sequence,
                             payload_content_id)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            &self.stream_id,
                            pin_id,
                            holder_kind,
                            holder_id,
                            &minimum[..],
                            payload_content_id
                        ],
                    )
                    .map_err(|error| memory_io_error("failed to record retention pin", error))?;
                Ok(())
            })
    }

    /// Remove one retention pin, reporting whether it existed.
    pub fn remove_retention_pin(&self, pin_id: &str) -> Result<bool> {
        let removed = self
            .database
            .transaction_blocking(self.call_context, |connection| {
                self.verified_stream(connection)?;
                let removed = connection
                    .execute(
                        "DELETE FROM echo_agent_retention_pin
                         WHERE stream_id = ?1 AND pin_id = ?2",
                        params![&self.stream_id, pin_id],
                    )
                    .map_err(|error| memory_io_error("failed to remove retention pin", error))?;
                Ok(removed)
            })?;
        Ok(removed != 0)
    }

    /// Logically prune complete batches strictly before `keep_from_sequence`.
    ///
    /// Pruning is batch-granular: a batch disappears only when its last
    /// sequence is below the surviving boundary, so a batch receipt identity is
    /// never half-visible and a later retry of a pruned identity resolves as
    /// [`JournalBatchLookup::Absent`] and receives a fresh range. Event rows and
    /// their batch receipts disappear together. The retained floor becomes the
    /// first surviving sequence (or `head + 1` when every batch is pruned).
    ///
    /// The call refuses when a retention pin requires a sequence at or after the
    /// requested boundary, and it refuses a boundary beyond the stream head. It
    /// does not create a checkpoint; callers persist their projection through
    /// the new floor before relying on recovery, exactly as with the segmented
    /// file journal.
    pub fn prune_batches_before(&self, keep_from_sequence: u64) -> Result<SqlitePruneReceipt> {
        self.database
            .transaction_blocking(self.call_context, |connection| {
                let stream = self.verified_stream(connection)?;
                let pins = retention_pin_minimums(connection, &self.stream_id)?;
                if let Some(minimum) = pins
                    .iter()
                    .copied()
                    .filter(|minimum| *minimum < keep_from_sequence)
                    .min()
                {
                    return Err(MemoryError::Unsupported(format!(
                        "retention pin requires sequence {minimum} to stay replayable; refusing to prune before {keep_from_sequence}"
                    ))
                    .into());
                }
                if keep_from_sequence > stream.last_sequence.saturating_add(1) {
                    return Err(MemoryError::Unsupported(format!(
                        "cannot prune before {keep_from_sequence}: stream head is {}",
                        stream.last_sequence
                    ))
                    .into());
                }
                if keep_from_sequence <= stream.retained_floor {
                    return Ok(SqlitePruneReceipt {
                        retained_floor: stream.retained_floor,
                        pruned_batches: 0,
                        pruned_events: 0,
                    });
                }
                let boundary = first_batch_starting_at_or_after(
                    connection,
                    &self.stream_id,
                    keep_from_sequence,
                )?
                .unwrap_or(stream.last_sequence.saturating_add(1))
                .max(stream.retained_floor);
                if boundary <= stream.retained_floor {
                    return Ok(SqlitePruneReceipt {
                        retained_floor: stream.retained_floor,
                        pruned_batches: 0,
                        pruned_events: 0,
                    });
                }
                let boundary_bytes = encode_sequence(boundary);
                let pruned_events = connection
                    .execute(
                        "DELETE FROM echo_agent_journal_event
                         WHERE stream_id = ?1 AND sequence < ?2",
                        params![&self.stream_id, &boundary_bytes[..]],
                    )
                    .map_err(|error| memory_io_error("failed to prune journal events", error))?;
                let pruned_batches = connection
                    .execute(
                        "DELETE FROM echo_agent_journal_batch
                         WHERE stream_id = ?1 AND last_sequence < ?2",
                        params![&self.stream_id, &boundary_bytes[..]],
                    )
                    .map_err(|error| memory_io_error("failed to prune journal batches", error))?;
                let advanced = connection
                    .execute(
                        "UPDATE echo_agent_journal_stream SET retained_floor = ?2
                         WHERE stream_id = ?1 AND journal_identity = ?3",
                        params![
                            &self.stream_id,
                            &boundary_bytes[..],
                            self.journal_identity.as_str()
                        ],
                    )
                    .map_err(|error| memory_io_error("failed to advance retained floor", error))?;
                if advanced != 1 {
                    return Err(MemoryError::IoError(
                        "journal stream generation changed during prune".into(),
                    )
                    .into());
                }
                Ok(SqlitePruneReceipt {
                    retained_floor: boundary,
                    pruned_batches: u64::try_from(pruned_batches).unwrap_or(u64::MAX),
                    pruned_events: u64::try_from(pruned_events).unwrap_or(u64::MAX),
                })
            })
    }

    /// Load and verify the stream row inside an open transaction.
    fn verified_stream(&self, connection: &Connection) -> Result<StreamHead> {
        let stream = read_stream_head(connection, &self.stream_id)?.ok_or_else(|| {
            MemoryError::IoError(format!(
                "SQLite journal stream {} is not created in this database",
                self.stream_id
            ))
        })?;
        self.verify_identity(&stream)?;
        verify_namespace(&self.stream_id, &self.namespace, &stream)?;
        stream.verify_event_type::<E>()?;
        Ok(stream)
    }

    /// Commit one prepared batch and optionally its derived projection.
    fn commit_frame(
        &self,
        batch: PreparedJournalBatch<E>,
        projection: &mut dyn FnMut(
            &JournalBatchAppendReceipt<E>,
        ) -> Result<Option<ProjectionCheckpoint>>,
    ) -> std::result::Result<JointAppendReceipt<E>, JournalBatchAppendError<E>> {
        if let Err(error) = batch.validate_payload_integrity() {
            return Err(JournalBatchAppendError::prepared_mutation(
                batch,
                error.to_string(),
            ));
        }
        if let Some(reason) = self.poison_reason() {
            return Err(JournalBatchAppendError::authority_poisoned(
                batch,
                format!(
                    "SQLite journal {} refused the append: {reason}; reopen the journal to recover",
                    self.stream_id
                ),
            ));
        }
        // The retry copy keeps the stable identity and payload ownership when a
        // commit-stage failure must return the batch to the caller.
        let retry = batch.clone();
        let staged: Mutex<Option<ReceiptParts<E>>> = Mutex::new(None);
        let rejected: Mutex<Option<FrameFailure>> = Mutex::new(None);
        let outer = self
            .database
            .transaction_blocking(self.call_context, |connection| {
                match self.write_frame(connection, &batch, projection) {
                    Ok(parts) => {
                        *staged.lock().unwrap_or_else(|error| error.into_inner()) = Some(parts);
                        Ok(())
                    }
                    Err(failure) => {
                        let message = failure.message();
                        *rejected.lock().unwrap_or_else(|error| error.into_inner()) = Some(failure);
                        Err(ReactError::Other(message))
                    }
                }
            });
        let staged = staged
            .into_inner()
            .unwrap_or_else(|error| error.into_inner());
        let rejected = rejected
            .into_inner()
            .unwrap_or_else(|error| error.into_inner());
        match (outer, staged, rejected) {
            (Ok(()), Some(parts), _) => Ok(parts.into_joint()),
            (Ok(()), None, _) => {
                let reason = "SQLite journal commit completed without a staged frame".to_string();
                self.poison_authority(reason.clone());
                Err(JournalBatchAppendError::outcome_unknown(retry, reason))
            }
            (Err(outer_error), _, Some(failure)) => {
                self.classify_failure(retry, failure, &outer_error)
            }
            (Err(outer_error), Some(parts), None) => {
                // The owner reported a failure after the body staged the frame:
                // the only trustworthy answer is a read-only reconciliation.
                self.reconcile_after_owner_error(retry, parts, &outer_error)
            }
            (Err(outer_error), None, None) => Err(JournalBatchAppendError::not_committed(
                retry,
                outer_error.to_string(),
            )),
        }
    }

    fn classify_failure(
        &self,
        batch: PreparedJournalBatch<E>,
        failure: FrameFailure,
        outer_error: &ReactError,
    ) -> std::result::Result<JointAppendReceipt<E>, JournalBatchAppendError<E>> {
        match failure {
            FrameFailure::Conflict {
                existing_first_sequence,
                existing_record_count,
                error,
            } => Err(JournalBatchAppendError::identity_conflict(
                batch,
                existing_first_sequence,
                existing_record_count,
                error,
            )),
            FrameFailure::Rejected(error) => Err(JournalBatchAppendError::not_committed(
                batch,
                format!("{error} (owner reported {outer_error})"),
            )),
            FrameFailure::PreviouslyCommittedProjectionRejected(error) => {
                match self.lookup_batch(&batch) {
                    Ok(JournalBatchLookup::AlreadyCommitted(receipt)) => {
                        Ok(JointAppendReceipt::from_parts(
                            receipt,
                            CheckpointApplyStatus::Degraded { error },
                        ))
                    }
                    Ok(_) => self.unsettled(
                        batch,
                        format!("existing facts no longer matched after projection rejection ({error})"),
                    ),
                    Err(lookup_error) => self.unsettled(
                        batch,
                        format!("existing facts could not be reconciled after projection rejection ({error}): {lookup_error}"),
                    ),
                }
            }
            FrameFailure::Unknown(error) => {
                let reason = format!("{error} (owner reported {outer_error})");
                self.poison_authority(reason.clone());
                Err(JournalBatchAppendError::outcome_unknown(
                    batch,
                    format!(
                        "SQLite journal {} left the batch outcome unknown: {reason}; reopen and look up before retrying",
                        self.stream_id
                    ),
                ))
            }
        }
    }

    fn reconcile_after_owner_error(
        &self,
        batch: PreparedJournalBatch<E>,
        parts: ReceiptParts<E>,
        outer_error: &ReactError,
    ) -> std::result::Result<JointAppendReceipt<E>, JournalBatchAppendError<E>> {
        let reconciled = self
            .database
            .read_blocking(self.call_context, |connection| {
                // A failed COMMIT normally makes rusqlite roll back, but never
                // read our own uncommitted rows: force the connection back to
                // autocommit before deciding what is visible.
                if !connection.is_autocommit() {
                    connection.execute_batch("ROLLBACK").map_err(|error| {
                        memory_io_error("failed to discard unsettled transaction", error)
                    })?;
                }
                let transaction = connection.unchecked_transaction().map_err(|error| {
                    memory_io_error("failed to open reconciliation read snapshot", error)
                })?;
                let stream = self.verified_stream(&transaction)?;
                let committed = read_committed_batch::<E>(
                    &transaction,
                    &self.stream_id,
                    parts.receipt.batch_id(),
                )?;
                let checkpoint = if matches!(parts.checkpoint, CheckpointApplyStatus::Saved) {
                    match read_checkpoint_proof(
                        &transaction,
                        &self.stream_id,
                        &self.checkpoint_owner_key,
                    ) {
                        Ok(Some(actual)) if parts.checkpoint_proof.as_ref() == Some(&actual) => {
                            CheckpointApplyStatus::Saved
                        }
                        actual => CheckpointApplyStatus::Degraded {
                            error: format!("outer commit reported {outer_error}; staged checkpoint was not confirmed by its original generation, range and content: {actual:?}"),
                        },
                    }
                } else {
                    parts.checkpoint.clone()
                };
                Ok((committed, checkpoint, stream.retained_floor))
            });
        match reconciled {
            Ok((Some(committed), checkpoint, _)) => {
                let actual_digest = super::payload_digest(
                    batch.batch_id(),
                    &committed.records().iter().map(|record| record.event.clone()).collect::<Vec<_>>(),
                );
                if committed.journal_identity() != &self.journal_identity
                    || committed.batch_id() != batch.batch_id()
                    || committed.records().first().map(|record| record.sequence)
                        != parts.receipt.records().first().map(|record| record.sequence)
                    || committed.records().last().map(|record| record.sequence)
                        != parts.receipt.records().last().map(|record| record.sequence)
                    || !matches!(actual_digest, Ok(ref digest) if digest == batch.payload_digest())
                {
                    return self.unsettled(batch, "reconciliation did not match the original batch".into());
                }
                let receipt = JournalBatchAppendReceipt::from_parts(
                    committed.journal_identity().clone(),
                    committed.batch_id(),
                    committed.records().to_vec(),
                    JournalDurabilityStatus::Confirmed,
                    parts.receipt.commit_status(),
                );
                match receipt {
                    Ok(receipt) => Ok(JointAppendReceipt::from_parts(
                        receipt,
                        checkpoint,
                    )),
                    Err(error) => self.unsettled(
                        batch,
                        format!(
                            "reconciliation proved the batch committed but its receipt could not be rebuilt: {error}"
                        ),
                    ),
                }
            }
            Ok((None, _, retained_floor))
                if parts.receipt.commit_status() == JournalBatchCommitStatus::Committed
                    && parts.receipt.records().first()
                        .is_some_and(|record| record.sequence >= retained_floor) => Err(JournalBatchAppendError::not_committed(
                batch,
                format!(
                    "SQLite journal {} reported {outer_error} and a read-only reconciliation proved the batch absent; retry is safe",
                    self.stream_id
                ),
            )),
            Ok((None, _, retained_floor)) => self.unsettled(
                batch,
                format!("outer commit reported {outer_error}; the original {:?} batch is absent at retained floor {retained_floor}, which cannot prove it never committed",
                    parts.receipt.commit_status()),
            ),
            Err(reconcile_error) => self.unsettled(
                batch,
                format!(
                    "outer commit reported {outer_error} and reconciliation failed ({reconcile_error})"
                ),
            ),
        }
    }

    fn unsettled(
        &self,
        batch: PreparedJournalBatch<E>,
        reason: String,
    ) -> std::result::Result<JointAppendReceipt<E>, JournalBatchAppendError<E>> {
        self.poison_authority(reason.clone());
        Err(JournalBatchAppendError::outcome_unknown(
            batch,
            format!(
                "SQLite journal {} left the batch outcome unknown: {reason}; reopen and look up before retrying",
                self.stream_id
            ),
        ))
    }

    /// Stage facts (and the optional projection) inside the open transaction.
    fn write_frame(
        &self,
        connection: &Connection,
        batch: &PreparedJournalBatch<E>,
        projection: &mut dyn FnMut(
            &JournalBatchAppendReceipt<E>,
        ) -> Result<Option<ProjectionCheckpoint>>,
    ) -> std::result::Result<ReceiptParts<E>, FrameFailure> {
        let stream = self
            .verified_stream(connection)
            .map_err(|error| FrameFailure::Rejected(error.to_string()))?;
        if let Some(existing) = read_batch_row(connection, &self.stream_id, batch.batch_id())
            .map_err(|error| FrameFailure::Rejected(error.to_string()))?
        {
            if existing.payload_digest != batch.payload_digest()
                || existing.event_count != u64::try_from(batch.len()).unwrap_or(u64::MAX)
            {
                return Err(FrameFailure::Conflict {
                    existing_first_sequence: existing.first_sequence,
                    existing_record_count: existing.event_count,
                    error: format!(
                        "batch identity {} conflicts with an existing committed payload",
                        batch.batch_id()
                    ),
                });
            }
            let committed =
                read_committed_batch::<E>(connection, &self.stream_id, batch.batch_id())
                    .map_err(|error| FrameFailure::Unknown(error.to_string()))?
                    .ok_or_else(|| {
                        FrameFailure::Unknown(format!(
                            "committed batch {} disappeared inside its own transaction",
                            batch.batch_id()
                        ))
                    })?;
            if committed.journal_identity() != &self.journal_identity {
                return Err(FrameFailure::Unknown(format!(
                    "committed batch {} belongs to generation {} rather than {}",
                    batch.batch_id(),
                    committed.journal_identity(),
                    self.journal_identity
                )));
            }
            let checkpoint = self
                .stage_projection(connection, projection, &committed)
                .map_err(|error| {
                    FrameFailure::PreviouslyCommittedProjectionRejected(error.to_string())
                })?;
            let checkpoint_proof = if matches!(checkpoint, CheckpointApplyStatus::Saved) {
                read_checkpoint_proof(connection, &self.stream_id, &self.checkpoint_owner_key)
                    .map_err(|error| {
                        FrameFailure::PreviouslyCommittedProjectionRejected(error.to_string())
                    })?
            } else {
                None
            };
            let receipt = JournalBatchAppendReceipt::from_parts(
                committed.journal_identity().clone(),
                committed.batch_id(),
                committed.records().to_vec(),
                JournalDurabilityStatus::Confirmed,
                JournalBatchCommitStatus::AlreadyCommitted,
            )
            .map_err(FrameFailure::Rejected)?;
            return Ok(ReceiptParts {
                receipt,
                checkpoint,
                checkpoint_proof,
            });
        }
        let prepared =
            super::prepare_journal_frame(batch, &self.journal_identity, stream.next_sequence)
                .map_err(|error| FrameFailure::Rejected(error.to_string()))?;
        let timestamp = now_timestamp();
        let event_type = type_name::<E>().to_string();
        let mut events = Vec::with_capacity(prepared.records.len());
        let mut event_refs = Vec::with_capacity(prepared.records.len());
        for record in prepared.records.iter() {
            let payload = serde_json::to_vec(record.event.as_ref()).map_err(|error| {
                FrameFailure::Rejected(format!("failed to encode journal event payload: {error}"))
            })?;
            let content_id = put_content(connection, EVENT_CODEC, &payload)
                .map_err(|error| FrameFailure::Rejected(error.to_string()))?;
            event_refs.push(JournalEventRef {
                sequence: record.sequence,
                content_id: content_id.clone(),
            });
            events.push((record.sequence, content_id));
        }
        let last_sequence = prepared.next_sequence.saturating_sub(1);
        let receipt_record = JournalBatchReceipt {
            schema_version: JOURNAL_SQLITE_SCHEMA_VERSION,
            stream_id: self.stream_id.clone(),
            batch_id: batch.batch_id().to_string(),
            journal_identity: self.journal_identity.as_str().to_string(),
            first_sequence: prepared.identity.first_sequence,
            last_sequence,
            event_count: prepared.identity.record_count,
            payload_digest: prepared.identity.payload_digest.clone(),
            frame_digest: prepared.identity.frame_digest.clone(),
            events: event_refs,
        };
        let receipt_content_id = put_json(connection, RECEIPT_CODEC, &receipt_record)
            .map_err(|error| FrameFailure::Rejected(error.to_string()))?;
        let first_bytes = encode_sequence(prepared.identity.first_sequence);
        let last_bytes = encode_sequence(last_sequence);
        let event_count = i64::try_from(prepared.identity.record_count).map_err(|_| {
            FrameFailure::Rejected("journal batch event count exceeds SQLite range".to_string())
        })?;
        connection
            .execute(
                "INSERT INTO echo_agent_journal_batch
                    (stream_id, batch_id, payload_digest, first_sequence, last_sequence,
                     event_count, receipt_content_id, committed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    &self.stream_id,
                    &receipt_record.batch_id,
                    &receipt_record.payload_digest,
                    &first_bytes[..],
                    &last_bytes[..],
                    event_count,
                    receipt_content_id,
                    timestamp
                ],
            )
            .map_err(|error| {
                FrameFailure::Rejected(format!(
                    "failed to insert journal batch {}: {error}",
                    batch.batch_id()
                ))
            })?;
        for (sequence, content_id) in &events {
            let sequence = encode_sequence(*sequence);
            connection
                .execute(
                    "INSERT INTO echo_agent_journal_event
                        (stream_id, sequence, batch_id, event_type, payload_content_id, timestamp)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        &self.stream_id,
                        &sequence[..],
                        &receipt_record.batch_id,
                        &event_type,
                        content_id,
                        timestamp
                    ],
                )
                .map_err(|error| {
                    FrameFailure::Rejected(format!(
                        "failed to insert journal event at sequence {}: {error}",
                        decode_sequence(&sequence)
                            .map(|sequence| sequence.to_string())
                            .unwrap_or_else(|_| "unknown".to_string())
                    ))
                })?;
        }
        let advanced = connection
            .execute(
                "UPDATE echo_agent_journal_stream SET last_sequence = ?2
                 WHERE stream_id = ?1 AND journal_identity = ?3",
                params![
                    &self.stream_id,
                    &last_bytes[..],
                    self.journal_identity.as_str()
                ],
            )
            .map_err(|error| {
                FrameFailure::Rejected(format!("failed to advance journal stream head: {error}"))
            })?;
        if advanced != 1 {
            return Err(FrameFailure::Rejected(
                "journal stream generation changed while committing the batch".to_string(),
            ));
        }
        let staged_receipt = JournalBatchAppendReceipt::from_parts(
            self.journal_identity.clone(),
            batch.batch_id(),
            prepared.records.to_vec(),
            // Durability is not known until the outer COMMIT returns.
            JournalDurabilityStatus::Unconfirmed,
            JournalBatchCommitStatus::Committed,
        )
        .map_err(FrameFailure::Rejected)?;
        let checkpoint = self
            .stage_projection(connection, projection, &staged_receipt)
            .map_err(|error| FrameFailure::Rejected(error.to_string()))?;
        let checkpoint_proof = if matches!(checkpoint, CheckpointApplyStatus::Saved) {
            read_checkpoint_proof(connection, &self.stream_id, &self.checkpoint_owner_key)
                .map_err(|error| FrameFailure::Rejected(error.to_string()))?
        } else {
            None
        };
        let receipt = JournalBatchAppendReceipt::from_parts(
            self.journal_identity.clone(),
            batch.batch_id(),
            prepared.records.to_vec(),
            JournalDurabilityStatus::Confirmed,
            JournalBatchCommitStatus::Committed,
        )
        .map_err(FrameFailure::Rejected)?;
        Ok(ReceiptParts {
            receipt,
            checkpoint,
            checkpoint_proof,
        })
    }

    /// Persist a reducer checkpoint in a savepoint of the open transaction.
    fn stage_projection(
        &self,
        connection: &Connection,
        projection: &mut dyn FnMut(
            &JournalBatchAppendReceipt<E>,
        ) -> Result<Option<ProjectionCheckpoint>>,
        receipt: &JournalBatchAppendReceipt<E>,
    ) -> Result<CheckpointApplyStatus> {
        let Some(checkpoint) = projection(receipt)? else {
            return Ok(CheckpointApplyStatus::NotDue);
        };
        connection
            .execute_batch("SAVEPOINT echo_agent_journal_projection")
            .map_err(|error| memory_io_error("failed to open checkpoint savepoint", error))?;
        let written = save_checkpoint_connection(
            connection,
            &self.stream_id,
            &self.journal_identity,
            &self.checkpoint_owner_key,
            checkpoint.state(),
            checkpoint.through_sequence(),
        );
        match written {
            Ok(()) => {
                connection
                    .execute_batch("RELEASE echo_agent_journal_projection")
                    .map_err(|error| {
                        memory_io_error("failed to release checkpoint savepoint", error)
                    })?;
                Ok(CheckpointApplyStatus::Saved)
            }
            Err(error) => {
                let rollback = connection.execute_batch(
                    "ROLLBACK TO echo_agent_journal_projection; RELEASE echo_agent_journal_projection",
                );
                match rollback {
                    Ok(()) => Ok(CheckpointApplyStatus::Degraded {
                        error: error.to_string(),
                    }),
                    // The savepoint itself is unusable. Abandoning the whole
                    // transaction keeps the projection consistent with facts
                    // that were never committed.
                    Err(rollback_error) => Err(MemoryError::IoError(format!(
                        "checkpoint savepoint failed ({error}) and could not be rolled back ({rollback_error}); the outer transaction was abandoned"
                    ))
                    .into()),
                }
            }
        }
    }
}

impl<E: JournalEvent> EventJournal<E> for SqliteEventJournal<E> {
    fn journal_identity(&self) -> &JournalIdentity {
        &self.journal_identity
    }

    fn append_batch(&self, batch: PreparedJournalBatch<E>) -> JournalBatchAppendResult<E> {
        // A plain append never writes a checkpoint: two separate commits are
        // not a joint commit, so the derived projection stays the caller's
        // explicit responsibility here.
        self.commit_frame(batch, &mut |_| Ok(None))
            .map(|joint| joint.into_parts().0)
    }

    fn lookup_batch(&self, batch: &PreparedJournalBatch<E>) -> Result<JournalBatchLookup<E>> {
        if let Err(error) = batch.validate_payload_integrity() {
            return Ok(JournalBatchLookup::Conflict {
                error: error.to_string(),
            });
        }
        if let Some(reason) = self.poison_reason() {
            return Err(MemoryError::IoError(format!(
                "SQLite journal {} lookup refused: {reason}; reopen required",
                self.stream_id
            ))
            .into());
        }
        self.database
            .read_blocking(self.call_context, |connection| {
                let snapshot = connection.unchecked_transaction().map_err(|error| {
                    memory_io_error("failed to open batch lookup read snapshot", error)
                })?;
                let connection: &Connection = &snapshot;
                let stream = self.verified_stream(connection)?;
                let Some(row) = read_batch_row(connection, &self.stream_id, batch.batch_id())?
                else {
                    return Ok(JournalBatchLookup::Absent);
                };
                if row.payload_digest != batch.payload_digest()
                    || row.event_count != u64::try_from(batch.len()).unwrap_or(u64::MAX)
                {
                    return Ok(JournalBatchLookup::Conflict {
                        error: format!(
                            "batch identity {} conflicts with an existing committed payload",
                            batch.batch_id()
                        ),
                    });
                }
                if row.last_sequence > stream.last_sequence {
                    return Err(MemoryError::SerializationError(format!(
                        "journal batch {} claims sequence {} but the stream head is {}",
                        batch.batch_id(),
                        row.last_sequence,
                        stream.last_sequence
                    ))
                    .into());
                }
                let committed =
                    read_committed_batch::<E>(connection, &self.stream_id, batch.batch_id())?
                        .ok_or_else(|| {
                            MemoryError::SerializationError(format!(
                                "journal batch {} vanished during lookup",
                                batch.batch_id()
                            ))
                        })?;
                if committed.journal_identity() != &self.journal_identity {
                    return Err(MemoryError::SerializationError(format!(
                        "journal batch {} belongs to generation {} rather than {}",
                        batch.batch_id(),
                        committed.journal_identity(),
                        self.journal_identity
                    ))
                    .into());
                }
                Ok(JournalBatchLookup::AlreadyCommitted(committed))
            })
    }

    fn next_sequence(&self) -> u64 {
        self.load_head()
            .map(|stream| stream.next_sequence)
            .unwrap_or(1)
    }

    fn last_sequence(&self) -> u64 {
        self.load_head()
            .map(|stream| stream.last_sequence)
            .unwrap_or(0)
    }

    fn retained_floor(&self) -> u64 {
        self.load_head()
            .map(|stream| stream.retained_floor)
            .unwrap_or(1)
    }

    fn replay_after(&self, after_sequence: u64, limit: usize) -> Result<Vec<JournalRecord<E>>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if let Some(reason) = self.poison_reason() {
            return Err(MemoryError::IoError(format!(
                "SQLite journal {} replay refused: {reason}; reopen required",
                self.stream_id
            ))
            .into());
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.database
            .read_blocking(self.call_context, |connection| {
                let snapshot = connection.unchecked_transaction().map_err(|error| {
                    memory_io_error("failed to open replay read snapshot", error)
                })?;
                let connection: &Connection = &snapshot;
                let stream = self.verified_stream(connection)?;
                if after_sequence.saturating_add(1) < stream.retained_floor {
                    return Err(MemoryError::Unsupported(format!(
                        "journal sequence {} is below retained floor {}; the missing prefix cannot be replayed",
                        after_sequence.saturating_add(1),
                        stream.retained_floor
                    ))
                    .into());
                }
                if after_sequence >= stream.last_sequence {
                    return Ok(Vec::new());
                }
                let after = encode_sequence(after_sequence);
                let through = encode_sequence(stream.last_sequence);
                let mut statement = connection
                    .prepare(
                        "SELECT sequence, batch_id, payload_content_id
                         FROM echo_agent_journal_event
                         WHERE stream_id = ?1 AND sequence > ?2 AND sequence <= ?4
                         ORDER BY sequence ASC
                         LIMIT ?3",
                    )
                    .map_err(|error| memory_io_error("failed to prepare journal replay", error))?;
                let mut rows = statement
                    .query(params![&self.stream_id, &after[..], limit, &through[..]])
                    .map_err(|error| memory_io_error("failed to read journal replay page", error))?;
                let mut expected = after_sequence.saturating_add(1);
                let mut records = Vec::new();
                let mut batches = HashMap::new();
                while let Some(row) = rows
                    .next()
                    .map_err(|error| memory_io_error("failed to read journal replay row", error))?
                {
                    let sequence: Vec<u8> = row.get(0).map_err(|error| {
                        memory_io_error("failed to read journal sequence", error)
                    })?;
                    let sequence = decode_sequence(&sequence)?;
                    if sequence != expected {
                        return Err(MemoryError::SerializationError(format!(
                            "journal sequence gap: expected {expected} but found {sequence}"
                        ))
                        .into());
                    }
                    let batch_id: String = row.get(1).map_err(|error| {
                        memory_io_error("failed to read journal batch id", error)
                    })?;
                    if let std::collections::hash_map::Entry::Vacant(entry) = batches.entry(batch_id.clone()) {
                        let receipt = read_committed_batch::<E>(connection, &self.stream_id, &batch_id)?
                            .ok_or_else(|| MemoryError::SerializationError(format!(
                                "journal event {sequence} has no original batch {batch_id}"
                            )))?;
                        entry.insert(receipt);
                    }
                    let receipt = batches.get(&batch_id).ok_or_else(|| {
                        MemoryError::SerializationError("verified batch disappeared".into())
                    })?;
                    let first = receipt.records().first().ok_or_else(|| {
                        MemoryError::SerializationError("committed batch is empty".into())
                    })?.sequence;
                    let position = sequence.checked_sub(first)
                        .and_then(|n| usize::try_from(n).ok())
                        .ok_or_else(|| MemoryError::SerializationError("event is outside original batch range".into()))?;
                    let original = receipt.records().get(position)
                        .filter(|record| record.sequence == sequence)
                        .ok_or_else(|| MemoryError::SerializationError("event is outside original batch range".into()))?;
                    records.push(original.clone());
                    expected = expected.checked_add(1).ok_or_else(|| {
                        MemoryError::SerializationError("journal sequence exhausted".to_string())
                    })?;
                }
                let required = stream.last_sequence.saturating_sub(after_sequence)
                    .min(u64::try_from(limit).unwrap_or(u64::MAX));
                if u64::try_from(records.len()).ok() != Some(required) {
                    return Err(MemoryError::SerializationError(format!(
                        "journal replay ended before its frozen head: required {required} records, found {}",
                        records.len()
                    )).into());
                }
                Ok(records)
            })
    }
}

impl<E: JournalEvent> JointCheckpointJournal<E> for SqliteEventJournal<E> {
    fn append_batch_with_projection(
        &self,
        batch: PreparedJournalBatch<E>,
        projection: &mut dyn FnMut(
            &JournalBatchAppendReceipt<E>,
        ) -> Result<Option<ProjectionCheckpoint>>,
    ) -> std::result::Result<JointAppendReceipt<E>, JournalBatchAppendError<E>> {
        self.commit_frame(batch, projection)
    }
}

/// SQLite [`CheckpointStore`] for one journal stream.
///
/// `save` is one explicit transaction of its own. It shares the
/// `echo_agent_read_projection` row with the journal's joint commit, so a
/// reducer can mix both paths for the same stream, but only the joint path
/// makes the checkpoint atomic with the facts.
///
/// Each save writes a new immutable content row for the encoded state and
/// repoints the projection row at it. Superseded state rows are unreferenced
/// garbage; reclaiming them belongs to the controlled content GC of the
/// persistence foundation and is deliberately not a side effect of every save.
pub struct SqliteCheckpointStore<S> {
    database: SqliteDatabase,
    stream_id: String,
    owner_key: String,
    call_context: Option<PersistenceCallContext>,
    _state: PhantomData<fn() -> S>,
}

impl<S> std::fmt::Debug for SqliteCheckpointStore<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SqliteCheckpointStore")
            .field("stream_id", &self.stream_id)
            .field("owner_key", &self.owner_key)
            .finish_non_exhaustive()
    }
}

impl<S> SqliteCheckpointStore<S> {
    /// Open the checkpoint store for a journal stream that already exists.
    ///
    /// The stream row must be created first (`echo_agent_journal_stream` is the
    /// foreign-key parent), so open [`SqliteEventJournal`] before this store.
    pub fn open(database: SqliteDatabase, stream_id: impl Into<String>) -> Self {
        Self {
            database,
            stream_id: stream_id.into(),
            owner_key: DEFAULT_CHECKPOINT_OWNER_KEY.to_string(),
            call_context: None,
            _state: PhantomData,
        }
    }

    /// Override the `echo_agent_read_projection.owner_key`.
    #[must_use]
    pub fn with_owner_key(mut self, owner_key: impl Into<String>) -> Self {
        self.owner_key = owner_key.into();
        self
    }

    /// Bound lock waiting and running SQL with the caller's deadline.
    #[must_use]
    pub fn with_call_context(mut self, context: PersistenceCallContext) -> Self {
        self.call_context = Some(context);
        self
    }

    /// Shared database owner this store writes through.
    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }
}

impl<S: Serialize + serde::de::DeserializeOwned + Send + Sync + 'static> CheckpointStore<S>
    for SqliteCheckpointStore<S>
{
    fn save(
        &self,
        journal_identity: &JournalIdentity,
        state: &S,
        through_sequence: u64,
    ) -> Result<()> {
        let value = serde_json::to_value(state).map_err(|error| {
            MemoryError::SerializationError(format!("failed to encode checkpoint state: {error}"))
        })?;
        self.database
            .transaction_blocking(self.call_context, |connection| {
                let stream =
                    read_stream_head(connection, &self.stream_id)?.ok_or_else(|| {
                        MemoryError::IoError(format!(
                            "SQLite journal stream {} is not created in this database",
                            self.stream_id
                        ))
                    })?;
                if stream.journal_identity != *journal_identity {
                    return Err(MemoryError::Unsupported(format!(
                        "checkpoint generation {journal_identity} does not match stream {} generation {}",
                        self.stream_id, stream.journal_identity
                    ))
                    .into());
                }
                if through_sequence > stream.last_sequence {
                    return Err(MemoryError::Unsupported(format!(
                        "checkpoint sequence {through_sequence} is ahead of stream {} head {}",
                        self.stream_id, stream.last_sequence
                    ))
                    .into());
                }
                save_checkpoint_connection(
                    connection,
                    &self.stream_id,
                    journal_identity,
                    &self.owner_key,
                    &value,
                    through_sequence,
                )
            })
    }

    fn load(&self) -> Result<Option<CheckpointFrame<S>>> {
        self.database
            .read_blocking(self.call_context, |connection| {
                let row = connection
                    .query_row(
                        "SELECT journal_identity, through_sequence, state_content_id
                     FROM echo_agent_read_projection
                     WHERE stream_id = ?1 AND projection_kind = ?2 AND owner_key = ?3",
                        params![&self.stream_id, CHECKPOINT_PROJECTION_KIND, &self.owner_key],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Vec<u8>>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|error| memory_io_error("failed to read checkpoint row", error))?;
                let Some((journal_identity, through_sequence, state_content_id)) = row else {
                    return Ok(None);
                };
                let journal_identity = JournalIdentity::parse(&journal_identity)?;
                let through_sequence = decode_sequence(&through_sequence)?;
                let payload =
                    read_checked_content(connection, &state_content_id, CHECKPOINT_CODEC)?;
                let state: S = serde_json::from_slice(&payload).map_err(|error| {
                    MemoryError::SerializationError(format!("corrupt checkpoint state: {error}"))
                })?;
                Ok(Some(CheckpointFrame {
                    journal_identity,
                    sequence: through_sequence,
                    state,
                }))
            })
    }
}

// ── Internals ───────────────────────────────────────────────────────────────

/// Authoritative stream row as read inside one transaction.
#[derive(Debug, Clone)]
struct StreamHead {
    journal_identity: JournalIdentity,
    namespace: String,
    binding_event_type: String,
    last_sequence: u64,
    next_sequence: u64,
    retained_floor: u64,
}

impl StreamHead {
    /// Fail closed when the recorded binding names another payload type.
    fn verify_event_type<E>(&self) -> Result<()> {
        match self.binding_event_type.as_str() {
            recorded if recorded != type_name::<E>() => {
                Err(MemoryError::Unsupported(format!(
                    "SQLite journal generation {} is bound to event type {recorded} rather than {}; open a dedicated stream instead of sharing it",
                    self.journal_identity,
                    type_name::<E>()
                ))
                .into())
            }
            _ => Ok(()),
        }
    }
}

fn verify_namespace(stream_id: &str, expected: &str, stream: &StreamHead) -> Result<()> {
    if stream.namespace != expected {
        return Err(MemoryError::Unsupported(format!(
            "SQLite journal stream {stream_id} belongs to namespace {} rather than {expected}",
            stream.namespace
        ))
        .into());
    }
    Ok(())
}

/// Read the stream row, deriving `next_sequence` with overflow detection.
fn read_stream_head(connection: &Connection, stream_id: &str) -> Result<Option<StreamHead>> {
    let row = connection
        .query_row(
            "SELECT journal_identity, namespace, binding_content_id, last_sequence, retained_floor
             FROM echo_agent_journal_stream WHERE stream_id = ?1",
            params![stream_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                    row.get::<_, Vec<u8>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(|error| memory_io_error("failed to read journal stream", error))?;
    let Some((journal_identity, namespace, binding_content_id, last_sequence, retained_floor)) =
        row
    else {
        return Ok(None);
    };
    let last_sequence = decode_sequence(&last_sequence)?;
    let next_sequence = last_sequence.checked_add(1).ok_or_else(|| {
        MemoryError::SerializationError("journal sequence exhausted at the stream head".to_string())
    })?;
    let binding = read_stream_binding(connection, &binding_content_id)?;
    if binding.schema_version != JOURNAL_SQLITE_SCHEMA_VERSION
        || binding.stream_id != stream_id
        || binding.namespace != namespace
        || binding.event_codec != EVENT_CODEC
        || binding.event_type.is_empty()
    {
        return Err(MemoryError::SerializationError(format!(
            "SQLite journal stream {stream_id} has an invalid version, scope or event codec binding"
        ))
        .into());
    }
    let retained_floor = decode_sequence(&retained_floor)?;
    if retained_floor == 0 || retained_floor > next_sequence {
        return Err(MemoryError::SerializationError(format!(
            "SQLite journal stream {stream_id} has an invalid retained floor"
        ))
        .into());
    }
    Ok(Some(StreamHead {
        journal_identity: JournalIdentity::parse(&journal_identity)?,
        namespace,
        binding_event_type: binding.event_type,
        last_sequence,
        next_sequence,
        retained_floor,
    }))
}

/// The binding is part of the durable authority, never an optional diagnostic.
fn read_stream_binding(
    connection: &Connection,
    binding_content_id: &str,
) -> Result<JournalStreamBinding> {
    let payload = read_checked_content(connection, binding_content_id, BINDING_CODEC)?;
    serde_json::from_slice(&payload).map_err(|error| {
        MemoryError::SerializationError(format!("invalid journal stream binding: {error}")).into()
    })
}

/// Committed batch row as stored, before payload reconstruction.
#[derive(Debug, Clone)]
struct BatchRow {
    payload_digest: String,
    first_sequence: u64,
    last_sequence: u64,
    event_count: u64,
    receipt_content_id: String,
}

fn read_batch_row(
    connection: &Connection,
    stream_id: &str,
    batch_id: &str,
) -> Result<Option<BatchRow>> {
    let row = connection
        .query_row(
            "SELECT payload_digest, first_sequence, last_sequence, event_count, receipt_content_id
             FROM echo_agent_journal_batch WHERE stream_id = ?1 AND batch_id = ?2",
            params![stream_id, batch_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()
        .map_err(|error| memory_io_error("failed to read journal batch row", error))?;
    let Some((payload_digest, first_sequence, last_sequence, event_count, receipt_content_id)) =
        row
    else {
        return Ok(None);
    };
    let event_count = u64::try_from(event_count).map_err(|error| {
        MemoryError::SerializationError(format!("journal batch event count is invalid: {error}"))
    })?;
    Ok(Some(BatchRow {
        payload_digest,
        first_sequence: decode_sequence(&first_sequence)?,
        last_sequence: decode_sequence(&last_sequence)?,
        event_count,
        receipt_content_id,
    }))
}

/// Rebuild the original receipt for an already committed batch, verifying every
/// durable field against the stored receipt content and the event rows.
fn read_committed_batch<E: JournalEvent>(
    connection: &Connection,
    stream_id: &str,
    batch_id: &str,
) -> Result<Option<JournalBatchAppendReceipt<E>>> {
    let Some(row) = read_batch_row(connection, stream_id, batch_id)? else {
        return Ok(None);
    };
    let stream = read_stream_head(connection, stream_id)?.ok_or_else(|| {
        MemoryError::SerializationError(format!("journal batch {batch_id} has no stream"))
    })?;
    stream.verify_event_type::<E>()?;
    if row.first_sequence == 0
        || row.first_sequence < stream.retained_floor
        || row.last_sequence > stream.last_sequence
        || row
            .last_sequence
            .checked_sub(row.first_sequence)
            .and_then(|n| n.checked_add(1))
            != Some(row.event_count)
    {
        return Err(MemoryError::SerializationError(format!(
            "journal batch {batch_id} range does not close within its retained stream head"
        ))
        .into());
    }
    let payload = read_checked_content(connection, &row.receipt_content_id, RECEIPT_CODEC)?;
    let receipt: JournalBatchReceipt = serde_json::from_slice(&payload).map_err(|error| {
        MemoryError::SerializationError(format!(
            "corrupt journal batch receipt for {batch_id}: {error}"
        ))
    })?;
    if receipt.schema_version != JOURNAL_SQLITE_SCHEMA_VERSION
        || receipt.stream_id != stream_id
        || receipt.batch_id != batch_id
        || receipt.payload_digest != row.payload_digest
        || receipt.first_sequence != row.first_sequence
        || receipt.last_sequence != row.last_sequence
        || receipt.event_count != row.event_count
        || receipt.events.len() != usize::try_from(row.event_count).unwrap_or(usize::MAX)
    {
        return Err(MemoryError::SerializationError(format!(
            "journal batch {batch_id} receipt disagrees with its committed row"
        ))
        .into());
    }
    let journal_identity = JournalIdentity::parse(&receipt.journal_identity)?;
    if journal_identity != stream.journal_identity {
        return Err(MemoryError::SerializationError(format!(
            "journal batch {batch_id} belongs to generation {journal_identity} rather than stream generation {}",
            stream.journal_identity
        ))
        .into());
    }
    let mut records = Vec::with_capacity(receipt.events.len());
    let mut expected = receipt.first_sequence;
    for event_ref in &receipt.events {
        if event_ref.sequence != expected {
            return Err(MemoryError::SerializationError(format!(
                "journal batch {batch_id} receipt sequence gap: expected {expected} but found {}",
                event_ref.sequence
            ))
            .into());
        }
        let actual = connection
            .query_row(
                "SELECT batch_id, event_type, payload_content_id
             FROM echo_agent_journal_event WHERE stream_id = ?1 AND sequence = ?2",
                params![stream_id, &encode_sequence(expected)[..]],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| memory_io_error("failed to verify committed event row", error))?;
        if !actual.is_some_and(|(actual_batch, event_type, content_id)| {
            actual_batch == batch_id
                && event_type == type_name::<E>()
                && content_id == event_ref.content_id
        }) {
            return Err(MemoryError::SerializationError(format!(
                "journal batch {batch_id} receipt does not match fact row {expected}"
            ))
            .into());
        }
        let event =
            read_event_payload::<E>(connection, &event_ref.content_id, stream_id, expected)?;
        records.push(JournalRecord::from_parts(
            batch_id.to_string(),
            expected,
            event,
        ));
        expected = expected.checked_add(1).ok_or_else(|| {
            MemoryError::SerializationError("journal sequence exhausted in receipt".to_string())
        })?;
    }
    let events = records
        .iter()
        .map(|record| std::sync::Arc::clone(&record.event))
        .collect::<Vec<_>>();
    let actual_digest = super::payload_digest(batch_id, &events)?;
    if actual_digest != row.payload_digest {
        return Err(MemoryError::SerializationError(format!(
            "journal batch {batch_id} payload digest does not match its committed events"
        ))
        .into());
    }
    if super::batch_digest(
        &journal_identity,
        batch_id,
        receipt.first_sequence,
        &records,
    )? != receipt.frame_digest
    {
        return Err(MemoryError::SerializationError(format!(
            "journal batch {batch_id} frame digest does not match its original range"
        ))
        .into());
    }
    JournalBatchAppendReceipt::from_parts(
        journal_identity,
        batch_id,
        records,
        // A read-only reconstruction never executes a new durability barrier.
        JournalDurabilityStatus::Unconfirmed,
        JournalBatchCommitStatus::AlreadyCommitted,
    )
    .map(Some)
    .map_err(|error| MemoryError::SerializationError(error).into())
}

fn read_event_payload<E: JournalEvent>(
    connection: &Connection,
    content_id: &str,
    stream_id: &str,
    sequence: u64,
) -> Result<E> {
    let payload = read_checked_content(connection, content_id, EVENT_CODEC)?;
    serde_json::from_slice(&payload).map_err(|error| {
        MemoryError::SerializationError(format!(
            "journal event {stream_id}@{sequence} payload does not decode: {error}"
        ))
        .into()
    })
}

/// Write the checkpoint row for one stream/projection owner.
fn save_checkpoint_connection(
    connection: &Connection,
    stream_id: &str,
    journal_identity: &JournalIdentity,
    owner_key: &str,
    state: &serde_json::Value,
    through_sequence: u64,
) -> Result<()> {
    let stream = read_stream_head(connection, stream_id)?.ok_or_else(|| {
        MemoryError::SerializationError(format!("checkpoint stream {stream_id} is missing"))
    })?;
    if stream.journal_identity != *journal_identity || through_sequence > stream.last_sequence {
        return Err(MemoryError::Unsupported(format!(
            "checkpoint generation {journal_identity} or sequence {through_sequence} does not match stream {stream_id} generation {} head {}",
            stream.journal_identity, stream.last_sequence,
        )).into());
    }
    let state_content_id = put_json(connection, CHECKPOINT_CODEC, state)?;
    let through = encode_sequence(through_sequence);
    connection
        .execute(
            "INSERT INTO echo_agent_read_projection
                (stream_id, journal_identity, projection_kind, owner_key, schema_version,
                 through_sequence, state_content_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(stream_id, projection_kind, owner_key) DO UPDATE SET
                journal_identity = excluded.journal_identity,
                schema_version = excluded.schema_version,
                through_sequence = excluded.through_sequence,
                state_content_id = excluded.state_content_id",
            params![
                stream_id,
                journal_identity.as_str(),
                CHECKPOINT_PROJECTION_KIND,
                owner_key,
                JOURNAL_SQLITE_SCHEMA_VERSION,
                &through[..],
                state_content_id
            ],
        )
        .map_err(|error| memory_io_error("failed to write journal checkpoint", error))?;
    Ok(())
}

/// The exact derived row staged by this call; facts alone never prove it saved.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CheckpointProof {
    journal_identity: String,
    schema_version: i64,
    through_sequence: Vec<u8>,
    state_content_id: String,
}

fn read_checkpoint_proof(
    connection: &Connection,
    stream_id: &str,
    owner_key: &str,
) -> Result<Option<CheckpointProof>> {
    let proof = connection
        .query_row(
            "SELECT journal_identity, schema_version, through_sequence, state_content_id
         FROM echo_agent_read_projection
         WHERE stream_id = ?1 AND projection_kind = ?2 AND owner_key = ?3",
            params![stream_id, CHECKPOINT_PROJECTION_KIND, owner_key],
            |row| {
                Ok(CheckpointProof {
                    journal_identity: row.get(0)?,
                    schema_version: row.get(1)?,
                    through_sequence: row.get(2)?,
                    state_content_id: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(|error| memory_io_error("failed to verify committed checkpoint", error))?;
    if let Some(proof) = &proof {
        let stream = read_stream_head(connection, stream_id)?.ok_or_else(|| {
            MemoryError::SerializationError("checkpoint stream is missing".into())
        })?;
        if proof.journal_identity != stream.journal_identity.as_str()
            || proof.schema_version != JOURNAL_SQLITE_SCHEMA_VERSION
            || decode_sequence(&proof.through_sequence)? > stream.last_sequence
        {
            return Err(MemoryError::SerializationError(
                "checkpoint proof exceeds its stream generation/head".into(),
            )
            .into());
        }
        read_checked_content(connection, &proof.state_content_id, CHECKPOINT_CODEC)?;
    }
    Ok(proof)
}

fn retention_pins(connection: &Connection, stream_id: &str) -> Result<Vec<SqliteRetentionPin>> {
    let mut statement = connection
        .prepare(
            "SELECT pin_id, holder_kind, holder_id, minimum_sequence, payload_content_id
             FROM echo_agent_retention_pin
             WHERE stream_id = ?1
             ORDER BY pin_id",
        )
        .map_err(|error| memory_io_error("failed to prepare pin query", error))?;
    let mut rows = statement
        .query(params![stream_id])
        .map_err(|error| memory_io_error("failed to query retention pins", error))?;
    let mut pins = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| memory_io_error("failed to read retention pin", error))?
    {
        let minimum: Vec<u8> = row
            .get(3)
            .map_err(|error| memory_io_error("failed to read pin minimum", error))?;
        pins.push(SqliteRetentionPin {
            pin_id: row
                .get(0)
                .map_err(|error| memory_io_error("failed to read pin id", error))?,
            holder_kind: row
                .get(1)
                .map_err(|error| memory_io_error("failed to read pin holder kind", error))?,
            holder_id: row
                .get(2)
                .map_err(|error| memory_io_error("failed to read pin holder id", error))?,
            minimum_sequence: decode_sequence(&minimum)?,
            payload_content_id: row
                .get(4)
                .map_err(|error| memory_io_error("failed to read pin payload reference", error))?,
        });
    }
    Ok(pins)
}

/// Minimum sequences of every retention pin, used to reject unsafe pruning.
fn retention_pin_minimums(connection: &Connection, stream_id: &str) -> Result<Vec<u64>> {
    retention_pins(connection, stream_id)
        .map(|pins| pins.into_iter().map(|pin| pin.minimum_sequence).collect())
}

/// First sequence of the earliest batch that is not entirely below `boundary`.
fn first_batch_starting_at_or_after(
    connection: &Connection,
    stream_id: &str,
    boundary: u64,
) -> Result<Option<u64>> {
    let boundary = encode_sequence(boundary);
    let minimum: Option<Vec<u8>> = connection
        .query_row(
            "SELECT MIN(first_sequence) FROM echo_agent_journal_batch
             WHERE stream_id = ?1 AND last_sequence >= ?2",
            params![stream_id, &boundary[..]],
            |row| row.get(0),
        )
        .map_err(|error| memory_io_error("failed to read surviving batch boundary", error))?;
    match minimum {
        Some(bytes) => Ok(Some(decode_sequence(&bytes)?)),
        None => Ok(None),
    }
}

fn now_timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

/// Receipt and projection outcome staged by a frame, retained after an owner
/// error so the caller can reconcile without guessing.
#[derive(Debug, Clone)]
struct ReceiptParts<E> {
    receipt: JournalBatchAppendReceipt<E>,
    checkpoint: CheckpointApplyStatus,
    checkpoint_proof: Option<CheckpointProof>,
}

impl<E> ReceiptParts<E> {
    fn into_joint(self) -> JointAppendReceipt<E> {
        JointAppendReceipt::from_parts(self.receipt, self.checkpoint)
    }
}

/// Typed reason a frame could not be staged.
#[derive(Debug, Clone)]
enum FrameFailure {
    /// The identity is bound to a different payload or shape.
    Conflict {
        existing_first_sequence: u64,
        existing_record_count: u64,
        error: String,
    },
    /// The transaction must roll back; the batch is retry-safe.
    Rejected(String),
    /// The new projection attempt rolled back, but these facts already exist.
    PreviouslyCommittedProjectionRejected(String),
    /// The authority cannot prove the durable state; poison it.
    Unknown(String),
}

impl FrameFailure {
    fn message(&self) -> String {
        match self {
            Self::Conflict { error, .. }
            | Self::Rejected(error)
            | Self::Unknown(error)
            | Self::PreviouslyCommittedProjectionRejected(error) => error.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{
        CheckpointedReducer, EventReducer, JournalBatchCommitStatus, JournalDurabilityStatus,
        JournalIdentity, PreparedJournalBatch, TestContext, TestResult, test_failure,
    };
    use echo_core::error::MemoryError;
    use std::path::PathBuf;
    use std::sync::Arc;

    /// One isolated workspace database with a unique canonical root.
    struct Fixture {
        directory: PathBuf,
        database: SqliteDatabase,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let directory = std::env::temp_dir().join(format!(
                "echo-journal-sqlite-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&directory).test_context("create fixture directory")?;
            let database = SqliteDatabase::open_workspace(
                directory.join("state.sqlite"),
                "journal-test-generation",
                "workspace-a",
            )
            .test_context("open workspace database")?;
            Ok(Self {
                directory,
                database,
            })
        }

        fn journal<E: JournalEvent>(&self) -> TestResult<SqliteEventJournal<E>> {
            SqliteEventJournal::open(self.database.clone(), "stream-a", "namespace-a")
                .test_context("open sqlite journal")
        }

        fn journal_for<E: JournalEvent>(
            &self,
            stream_id: &str,
            namespace: &str,
        ) -> TestResult<SqliteEventJournal<E>> {
            SqliteEventJournal::open(self.database.clone(), stream_id, namespace)
                .test_context("open sqlite journal")
        }

        fn checkpoints<S>(&self) -> SqliteCheckpointStore<S> {
            SqliteCheckpointStore::open(self.database.clone(), "stream-a")
        }

        /// Run a statement that a test uses to observe or inject real SQL state.
        fn execute(&self, statement: &str) -> TestResult {
            self.database
                .transaction_blocking(None, |connection| {
                    connection
                        .execute_batch(statement)
                        .map_err(|error| memory_io_error("fixture statement failed", error))?;
                    Ok(())
                })
                .test_context("execute fixture statement")?;
            Ok(())
        }

        fn query_i64(&self, statement: &str) -> TestResult<i64> {
            self.database
                .read_blocking(None, |connection| {
                    let value = connection
                        .query_row(statement, [], |row| row.get::<_, i64>(0))
                        .map_err(|error| memory_io_error("fixture query failed", error))?;
                    Ok(value)
                })
                .test_context("query fixture state")
        }

        fn query_string(&self, statement: &str) -> TestResult<String> {
            self.database
                .read_blocking(None, |connection| {
                    let value = connection
                        .query_row(statement, [], |row| row.get::<_, String>(0))
                        .map_err(|error| memory_io_error("fixture query failed", error))?;
                    Ok(value)
                })
                .test_context("query fixture state")
        }

        fn head(&self, stream_id: &str) -> TestResult<u64> {
            let statement = format!(
                "SELECT last_sequence FROM echo_agent_journal_stream WHERE stream_id = '{stream_id}'"
            );
            self.database
                .read_blocking(None, |connection| {
                    let bytes: Vec<u8> = connection
                        .query_row(&statement, [], |row| row.get(0))
                        .map_err(|error| memory_io_error("fixture head query failed", error))?;
                    decode_sequence(&bytes)
                })
                .test_context("read stream head")
        }

        fn floor(&self, stream_id: &str) -> TestResult<u64> {
            let statement = format!(
                "SELECT retained_floor FROM echo_agent_journal_stream WHERE stream_id = '{stream_id}'"
            );
            self.database
                .read_blocking(None, |connection| {
                    let bytes: Vec<u8> = connection
                        .query_row(&statement, [], |row| row.get(0))
                        .map_err(|error| memory_io_error("fixture floor query failed", error))?;
                    decode_sequence(&bytes)
                })
                .test_context("read retained floor")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    #[derive(Default, Serialize, Deserialize, Debug, PartialEq, Eq)]
    struct SumReducer {
        total: u64,
        applied: u64,
    }

    impl EventReducer for SumReducer {
        type Event = u64;

        fn apply(&mut self, event: &u64) {
            self.total = self.total.saturating_add(*event);
            self.applied = self.applied.saturating_add(1);
        }
    }

    fn batch<E: JournalEvent>(events: Vec<E>) -> TestResult<PreparedJournalBatch<E>> {
        PreparedJournalBatch::new(events).test_context("prepare test batch")
    }

    fn facts(fixture: &Fixture, stream_id: &str) -> TestResult<(i64, i64)> {
        let events = fixture.query_i64(&format!(
            "SELECT COUNT(*) FROM echo_agent_journal_event WHERE stream_id = '{stream_id}'"
        ))?;
        let batches = fixture.query_i64(&format!(
            "SELECT COUNT(*) FROM echo_agent_journal_batch WHERE stream_id = '{stream_id}'"
        ))?;
        Ok((events, batches))
    }

    #[test]
    fn round_trips_batches_with_contiguous_sequences_and_resumes() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<String>()?;
        assert_eq!(journal.last_sequence(), 0);
        assert_eq!(journal.next_sequence(), 1);
        assert_eq!(journal.retained_floor(), 1);

        let first = journal
            .append("one".to_string())
            .test_context("append one")?;
        assert_eq!(first.record.sequence, 1);
        assert_eq!(first.durability, JournalDurabilityStatus::Confirmed);
        assert_eq!(first.commit, JournalBatchCommitStatus::Committed);
        assert_eq!(first.journal_identity(), journal.journal_identity());

        let receipt = journal
            .append_batch(batch(vec!["two".to_string(), "three".to_string()])?)
            .test_context("append batch")?;
        assert_eq!(receipt.records().len(), 2);
        assert_eq!(receipt.records().first().map(|r| r.sequence), Some(2));
        assert_eq!(receipt.records().last().map(|r| r.sequence), Some(3));
        assert_eq!(receipt.commit_status(), JournalBatchCommitStatus::Committed);
        assert_eq!(journal.next_sequence(), 4);

        let reopened = fixture.journal::<String>()?;
        assert_eq!(reopened.journal_identity(), journal.journal_identity());
        assert_eq!(reopened.last_sequence(), 3);
        let replayed = reopened
            .replay_after(0, usize::MAX)
            .test_context("replay")?;
        assert_eq!(replayed.len(), 3);
        assert_eq!(replayed.first().map(|r| r.sequence), Some(1));
        assert_eq!(replayed.get(1).map(|r| r.event.as_str()), Some("two"));
        assert_eq!(replayed.last().map(|r| r.event.as_str()), Some("three"));
        Ok(())
    }

    #[test]
    fn idempotent_retry_returns_original_range_and_conflict_is_typed() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<String>()?;
        let original = batch(vec!["alpha".to_string(), "beta".to_string()])?;
        let batch_id = original.batch_id().to_string();
        let committed = journal
            .append_batch(original.clone())
            .test_context("append original")?;
        let first_sequence = committed.records().first().map(|r| r.sequence);

        let retried = journal
            .append_batch(original.clone())
            .test_context("retry identical batch")?;
        assert_eq!(
            retried.commit_status(),
            JournalBatchCommitStatus::AlreadyCommitted
        );
        assert_eq!(
            retried.records().first().map(|r| r.sequence),
            first_sequence
        );
        assert_eq!(
            fixture.head("stream-a")?,
            2,
            "retry must not advance the head"
        );
        assert_eq!(facts(&fixture, "stream-a")?, (2, 1));

        let lookup = journal
            .lookup_batch(&original)
            .test_context("lookup committed batch")?;
        match lookup {
            JournalBatchLookup::AlreadyCommitted(receipt) => {
                assert_eq!(receipt.batch_id(), batch_id);
                assert_eq!(
                    receipt.records().first().map(|r| r.sequence),
                    first_sequence
                );
                assert_eq!(receipt.durability(), &JournalDurabilityStatus::Unconfirmed);
            }
            other => {
                return Err(test_failure(format!(
                    "expected committed lookup, got {other:?}"
                )));
            }
        }

        let conflicting =
            PreparedJournalBatch::with_identity(batch_id.clone(), vec!["different".to_string()])
                .test_context("prepare conflicting batch")?;
        match journal.append_batch(conflicting.clone()) {
            Err(JournalBatchAppendError::IdentityConflict {
                existing_first_sequence,
                existing_record_count,
                ..
            }) => {
                assert_eq!(existing_first_sequence, 1);
                assert_eq!(existing_record_count, 2);
            }
            other => {
                return Err(test_failure(format!(
                    "expected identity conflict, got {other:?}"
                )));
            }
        }
        assert_eq!(fixture.head("stream-a")?, 2);
        match journal
            .lookup_batch(&conflicting)
            .test_context("lookup conflicting batch")?
        {
            JournalBatchLookup::Conflict { .. } => {}
            other => {
                return Err(test_failure(format!(
                    "expected conflict lookup, got {other:?}"
                )));
            }
        }
        // A conflict is fully determined by committed rows, so this authority
        // stays usable instead of being poisoned like a file handle.
        journal
            .append("gamma".to_string())
            .test_context("append after conflict")?;
        assert_eq!(fixture.head("stream-a")?, 3);

        let absent = batch(vec!["never".to_string()])?;
        match journal
            .lookup_batch(&absent)
            .test_context("lookup absent")?
        {
            JournalBatchLookup::Absent => {}
            other => {
                return Err(test_failure(format!(
                    "expected absent lookup, got {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn batch_rows_events_receipt_and_head_are_one_transaction() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<String>()?;
        journal
            .append_batch(batch(vec!["a".to_string(), "b".to_string()])?)
            .test_context("seed batch")?;
        assert_eq!(fixture.head("stream-a")?, 2);

        // Injection one: a competing batch already owns the first sequence the
        // next commit would allocate. The batch insert fails, so no event may
        // appear and the head must not move.
        let receipt_content: String = fixture.query_string(
            "SELECT receipt_content_id FROM echo_agent_journal_batch WHERE batch_id = (
                SELECT batch_id FROM echo_agent_journal_batch WHERE stream_id = 'stream-a'
             )",
        )?;
        fixture.execute(&format!(
            "INSERT INTO echo_agent_journal_batch
                (stream_id, batch_id, payload_digest, first_sequence, last_sequence,
                 event_count, receipt_content_id, committed_at)
             VALUES ('stream-a', 'hostile-batch', 'digest', x'0000000000000003',
                     x'0000000000000003', 1, '{receipt_content}', 'now')"
        ))?;
        let blocked = batch(vec!["c".to_string()])?;
        match journal.append_batch(blocked.clone()) {
            Err(JournalBatchAppendError::NotCommitted { .. }) => {}
            other => {
                return Err(test_failure(format!(
                    "expected a retry-safe rejection, got {other:?}"
                )));
            }
        }
        assert_eq!(
            fixture.head("stream-a")?,
            2,
            "failed commit must not move the head"
        );
        assert_eq!(
            facts(&fixture, "stream-a")?.0,
            2,
            "the rejected commit must not add event rows"
        );
        match journal
            .lookup_batch(&blocked)
            .test_context("lookup rejected batch")?
        {
            JournalBatchLookup::Absent => {}
            other => {
                return Err(test_failure(format!(
                    "expected absent after rollback, got {other:?}"
                )));
            }
        }
        fixture.execute("DELETE FROM echo_agent_journal_batch WHERE batch_id = 'hostile-batch'")?;
        assert_eq!(facts(&fixture, "stream-a")?, (2, 1));

        // Injection two: the batch row insert succeeds but the event insert
        // collides. The already inserted batch row must disappear with the
        // transaction, proving there is no partially visible frame.
        let existing_batch: String = fixture.query_string(
            "SELECT batch_id FROM echo_agent_journal_batch WHERE stream_id = 'stream-a' LIMIT 1",
        )?;
        let payload: String = fixture.query_string(
            "SELECT payload_content_id FROM echo_agent_journal_event
             WHERE stream_id = 'stream-a' AND sequence = x'0000000000000001'",
        )?;
        fixture.execute(&format!(
            "INSERT INTO echo_agent_journal_event
                (stream_id, sequence, batch_id, event_type, payload_content_id, timestamp)
             VALUES ('stream-a', x'0000000000000003', '{existing_batch}',
                     'injected', '{payload}', 'now')"
        ))?;
        let blocked_again = batch(vec!["d".to_string()])?;
        match journal.append_batch(blocked_again) {
            Err(JournalBatchAppendError::NotCommitted { .. }) => {}
            other => {
                return Err(test_failure(format!(
                    "expected a retry-safe rejection, got {other:?}"
                )));
            }
        }
        assert_eq!(fixture.head("stream-a")?, 2);
        let batches_with_three: i64 = fixture.query_i64(
            "SELECT COUNT(*) FROM echo_agent_journal_batch
             WHERE stream_id = 'stream-a' AND last_sequence = x'0000000000000003'",
        )?;
        assert_eq!(
            batches_with_three, 0,
            "rolled back batch rows must be invisible"
        );
        fixture.execute(
            "DELETE FROM echo_agent_journal_event
             WHERE stream_id = 'stream-a' AND sequence = x'0000000000000003'",
        )?;

        // With both injections removed the same authority commits normally.
        let recovered = journal
            .append("e".to_string())
            .test_context("append after injected rollbacks")?;
        assert_eq!(recovered.record.sequence, 3);
        assert_eq!(fixture.head("stream-a")?, 3);
        Ok(())
    }

    #[test]
    fn outer_failure_after_staging_is_reconciled_read_only() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<String>()?;
        let prepared = batch(vec!["one".to_string(), "two".to_string()])?;

        // A rolled-back outer transaction leaves no committed batch; the
        // reconciliation must therefore report a retry-safe outcome. The owner
        // error is synthetic, the two visible states examined below are real.
        let mut staged_absent: Option<ReceiptParts<String>> = None;
        let outer: Result<()> = fixture.database.transaction_blocking(None, |connection| {
            let parts = journal
                .write_frame(connection, &prepared, &mut |_| Ok(None))
                .map_err(|failure| ReactError::Other(failure.message()))?;
            staged_absent = Some(parts);
            Err(ReactError::Other("injected owner failure".to_string()))
        });
        assert!(outer.is_err(), "the injected owner failure must roll back");
        let parts = staged_absent.ok_or_else(|| test_failure("no staged parts"))?;
        assert_eq!(fixture.head("stream-a")?, 0);
        match journal.reconcile_after_owner_error(
            prepared.clone(),
            parts,
            &ReactError::Other("injected owner failure".to_string()),
        ) {
            Err(JournalBatchAppendError::NotCommitted { .. }) => {}
            other => {
                return Err(test_failure(format!(
                    "expected reconciled not-committed, got {other:?}"
                )));
            }
        }
        assert!(
            journal.poison_reason().is_none(),
            "a proven rollback must not poison"
        );

        // The same reconciliation against a committed transaction returns the
        // real committed range instead of an unknown outcome.
        let mut staged_committed: Option<ReceiptParts<String>> = None;
        fixture
            .database
            .transaction_blocking(None, |connection| {
                let parts = journal
                    .write_frame(connection, &prepared, &mut |_| Ok(None))
                    .map_err(|failure| ReactError::Other(failure.message()))?;
                staged_committed = Some(parts);
                Ok(())
            })
            .test_context("commit staged frame")?;
        let parts = staged_committed.ok_or_else(|| test_failure("no committed parts"))?;
        let reconciled = journal
            .reconcile_after_owner_error(
                prepared.clone(),
                parts,
                &ReactError::Other("injected post-commit owner failure".to_string()),
            )
            .test_context("reconcile committed frame")?;
        assert_eq!(
            reconciled.receipt().commit_status(),
            JournalBatchCommitStatus::Committed
        );
        assert_eq!(
            reconciled.receipt().durability(),
            &JournalDurabilityStatus::Confirmed
        );
        assert_eq!(
            reconciled
                .receipt()
                .records()
                .last()
                .map(|record| record.sequence),
            Some(2)
        );
        assert_eq!(fixture.head("stream-a")?, 2);
        Ok(())
    }

    #[test]
    fn unreadable_reconciliation_poisons_until_reopen() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<String>()?;
        let prepared = batch(vec!["one".to_string()])?;
        let mut staged: Option<ReceiptParts<String>> = None;
        fixture
            .database
            .transaction_blocking(None, |connection| {
                let parts = journal
                    .write_frame(connection, &prepared, &mut |_| Ok(None))
                    .map_err(|failure| ReactError::Other(failure.message()))?;
                staged = Some(parts);
                Ok(())
            })
            .test_context("commit staged frame")?;
        let parts = staged.ok_or_else(|| test_failure("no staged parts"))?;

        // Corrupt the durable receipt payload so reconciliation cannot prove
        // the outcome. This is a real unreadable state, not a synthetic flag.
        fixture.execute(
            "UPDATE echo_agent_content_blob SET payload = x'00', byte_length = 1,
                    sha256 = zeroblob(32)
             WHERE content_id = (
                SELECT receipt_content_id FROM echo_agent_journal_batch
             )",
        )?;
        match journal.reconcile_after_owner_error(
            prepared,
            parts,
            &ReactError::Other("injected owner failure".to_string()),
        ) {
            Err(JournalBatchAppendError::OutcomeUnknown { .. }) => {}
            other => {
                return Err(test_failure(format!(
                    "expected an unknown outcome, got {other:?}"
                )));
            }
        }
        match journal.append_batch(batch(vec!["two".to_string()])?) {
            Err(JournalBatchAppendError::AuthorityPoisoned { .. }) => {}
            other => {
                return Err(test_failure(format!(
                    "expected poisoned authority, got {other:?}"
                )));
            }
        }
        journal.reopen().test_context("verified reopen")?;
        assert!(journal.poison_reason().is_none());
        Ok(())
    }

    #[test]
    fn projection_callback_rejection_commits_no_fact() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<String>()?;
        let prepared = batch(vec!["one".to_string(), "two".to_string()])?;
        let mut calls = 0_usize;
        let outcome = journal.append_batch_with_projection(prepared.clone(), &mut |_| {
            calls = calls.saturating_add(1);
            Err(ReactError::Other("invalid reducer input".to_string()))
        });
        assert_eq!(
            calls, 1,
            "the projection callback runs once inside the transaction"
        );
        match outcome {
            Err(JournalBatchAppendError::NotCommitted { .. }) => {}
            other => {
                return Err(test_failure(format!(
                    "expected a retry-safe rejection, got {other:?}"
                )));
            }
        }
        assert_eq!(fixture.head("stream-a")?, 0);
        assert_eq!(facts(&fixture, "stream-a")?, (0, 0));
        assert!(journal.poison_reason().is_none());
        Ok(())
    }

    #[test]
    fn joint_commit_saves_checkpoint_with_the_facts() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = Arc::new(fixture.journal::<u64>()?);
        let checkpoints = Arc::new(fixture.checkpoints::<SumReducer>());
        let reducer_checkpoints: Arc<dyn CheckpointStore<SumReducer>> =
            Arc::new(fixture.checkpoints());
        let reducer = CheckpointedReducer::new(Arc::clone(&journal), reducer_checkpoints, 2);

        let first = reducer
            .apply_batch_joint(batch(vec![1_u64, 2])?)
            .test_context("joint apply")?;
        assert_eq!(first.first_sequence, 1);
        assert_eq!(first.last_sequence, 2);
        assert_eq!(first.journal, JournalDurabilityStatus::Confirmed);
        assert_eq!(first.commit, JournalBatchCommitStatus::Committed);
        assert!(matches!(first.checkpoint, CheckpointApplyStatus::Saved));
        assert_eq!(reducer.last_applied_sequence(), 2);
        reducer.with_state(|state| {
            assert_eq!(
                state.total, 3,
                "the live projection folds the committed batch"
            );
            assert_eq!(state.applied, 2);
        });

        // The checkpoint row and the event rows are both visible to an
        // independent reader after one commit.
        let frame = checkpoints
            .load()
            .test_context("load checkpoint")?
            .ok_or_else(|| test_failure("joint commit did not persist a checkpoint"))?;
        assert_eq!(frame.sequence, 2);
        assert_eq!(frame.state.total, 3);
        assert_eq!(frame.journal_identity, *journal.journal_identity());
        assert_eq!(fixture.head("stream-a")?, 2);

        // A distinct reader recovers purely from the committed projection and
        // journal tail.
        let reopened = Arc::new(fixture.journal::<u64>()?);
        let recovered_checkpoints: Arc<dyn CheckpointStore<SumReducer>> =
            Arc::new(fixture.checkpoints());
        let recovered = CheckpointedReducer::new(Arc::clone(&reopened), recovered_checkpoints, 2);
        let receipt = recovered.recover().test_context("recover")?;
        assert_eq!(receipt.last_applied_sequence, 2);
        assert!(matches!(
            receipt.checkpoint,
            crate::journal::CheckpointRecoveryStatus::Loaded
        ));
        recovered.with_state(|state| assert_eq!(state.total, 3));
        Ok(())
    }

    #[test]
    fn plain_append_and_checkpoint_are_two_commits_and_joint_is_one() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = Arc::new(fixture.journal::<u64>()?);
        let checkpoints = Arc::new(fixture.checkpoints::<SumReducer>());
        let reducer_checkpoints: Arc<dyn CheckpointStore<SumReducer>> =
            Arc::new(fixture.checkpoints());
        // Compound cadence disabled: the ordinary path writes only the facts.
        let reducer = CheckpointedReducer::new(Arc::clone(&journal), reducer_checkpoints, 0);

        // The ordinary path appends facts and only saves the checkpoint as a
        // separate transaction. This test records that the projection row is
        // absent while the facts already exist, so the pair is never presented
        // as a joint commit unless the caller uses the joint entry point.
        reducer.apply(1_u64).test_context("ordinary apply")?;
        assert_eq!(fixture.head("stream-a")?, 1);
        assert!(
            checkpoints
                .load()
                .test_context("load checkpoint")?
                .is_none(),
            "the ordinary append path must not write a checkpoint row"
        );
        reducer.checkpoint().test_context("explicit checkpoint")?;
        assert_eq!(
            checkpoints
                .load()
                .test_context("load checkpoint")?
                .map(|frame| frame.sequence),
            Some(1)
        );

        // The joint path commits both in one transaction.
        let journal_joint = Arc::new(fixture.journal_for::<u64>("stream-b", "namespace-a")?);
        let checkpoints_joint = Arc::new(SqliteCheckpointStore::<SumReducer>::open(
            fixture.database.clone(),
            "stream-b",
        ));
        let joint_checkpoints: Arc<dyn CheckpointStore<SumReducer>> = Arc::new(
            SqliteCheckpointStore::<SumReducer>::open(fixture.database.clone(), "stream-b"),
        );
        let joint_reducer =
            CheckpointedReducer::new(Arc::clone(&journal_joint), joint_checkpoints, 1);
        let receipt = joint_reducer
            .apply_batch_joint(batch(vec![5_u64])?)
            .test_context("joint apply")?;
        assert!(matches!(receipt.checkpoint, CheckpointApplyStatus::Saved));
        assert_eq!(fixture.head("stream-b")?, 1);
        assert_eq!(
            checkpoints_joint
                .load()
                .test_context("load joint checkpoint")?
                .map(|frame| frame.sequence),
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn projection_write_failure_keeps_facts_and_reports_degraded() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = Arc::new(fixture.journal::<u64>()?);
        let checkpoints = Arc::new(fixture.checkpoints::<SumReducer>());
        let reducer_checkpoints: Arc<dyn CheckpointStore<SumReducer>> =
            Arc::new(fixture.checkpoints());
        let reducer = CheckpointedReducer::new(Arc::clone(&journal), reducer_checkpoints, 1);
        fixture.execute(
            "CREATE TRIGGER inject_projection_insert BEFORE INSERT ON echo_agent_read_projection
             BEGIN SELECT RAISE(ABORT, 'injected projection failure'); END;
             CREATE TRIGGER inject_projection_update BEFORE UPDATE ON echo_agent_read_projection
             BEGIN SELECT RAISE(ABORT, 'injected projection failure'); END;",
        )?;

        let receipt = reducer
            .apply_batch_joint(batch(vec![7_u64])?)
            .test_context("joint apply with failing projection")?;
        assert_eq!(receipt.first_sequence, 1);
        assert_eq!(receipt.journal, JournalDurabilityStatus::Confirmed);
        assert_eq!(receipt.commit, JournalBatchCommitStatus::Committed);
        match receipt.checkpoint {
            CheckpointApplyStatus::Degraded { ref error } => {
                assert!(error.contains("injected projection failure"), "{error}");
            }
            other => {
                return Err(test_failure(format!(
                    "expected degraded checkpoint, got {other:?}"
                )));
            }
        }
        assert_eq!(
            fixture.head("stream-a")?,
            1,
            "the committed facts must survive"
        );
        assert_eq!(facts(&fixture, "stream-a")?, (1, 1));
        assert!(
            checkpoints
                .load()
                .test_context("load checkpoint")?
                .is_none(),
            "the failed savepoint must not leave a checkpoint row"
        );
        assert_eq!(
            reducer.last_applied_sequence(),
            1,
            "facts folded after commit"
        );

        // Once the projection failure is gone, the next joint commit persists
        // the checkpoint because the projection still lags.
        fixture.execute(
            "DROP TRIGGER inject_projection_insert; DROP TRIGGER inject_projection_update;",
        )?;
        let receipt = reducer
            .apply_batch_joint(batch(vec![3_u64])?)
            .test_context("joint apply after projection repair")?;
        assert!(matches!(receipt.checkpoint, CheckpointApplyStatus::Saved));
        let frame = checkpoints
            .load()
            .test_context("load repaired checkpoint")?
            .ok_or_else(|| test_failure("checkpoint was not repaired"))?;
        assert_eq!(frame.sequence, 2);
        assert_eq!(frame.state.total, 10);
        Ok(())
    }

    #[test]
    fn outer_fact_failure_leaves_projection_untouched_and_retry_owns_the_batch() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = Arc::new(fixture.journal::<u64>()?);
        let checkpoints = Arc::new(fixture.checkpoints::<SumReducer>());
        let reducer_checkpoints: Arc<dyn CheckpointStore<SumReducer>> =
            Arc::new(fixture.checkpoints());
        let reducer = CheckpointedReducer::new(Arc::clone(&journal), reducer_checkpoints, 1);
        fixture.execute(
            "CREATE TRIGGER inject_head BEFORE UPDATE OF last_sequence ON echo_agent_journal_stream
             BEGIN SELECT RAISE(ABORT, 'injected head failure'); END;",
        )?;
        let prepared = batch(vec![4_u64, 6])?;
        let batch_id = prepared.batch_id().to_string();
        let error = reducer
            .apply_batch_joint(prepared)
            .expect_err("the injected head failure must reject the commit");
        assert_eq!(error.batch_id(), batch_id);
        assert_eq!(
            reducer.last_applied_sequence(),
            0,
            "no uncommitted fold may survive"
        );
        reducer.with_state(|state| assert_eq!(state.total, 0));
        assert_eq!(fixture.head("stream-a")?, 0);
        assert_eq!(facts(&fixture, "stream-a")?, (0, 0));
        assert!(
            checkpoints
                .load()
                .test_context("checkpoint read")?
                .is_none()
        );

        // The rejected commit returns the prepared value, so a retry keeps the
        // original identity instead of inventing a second batch.
        fixture.execute("DROP TRIGGER inject_head;")?;
        let retried = error
            .into_prepared()
            .ok_or_else(|| test_failure("rejected commit must return the prepared batch"))?;
        assert_eq!(retried.batch_id(), batch_id);
        let receipt = reducer
            .apply_batch_joint(retried)
            .test_context("retry joint apply")?;
        assert_eq!(receipt.batch_id, batch_id);
        assert_eq!(receipt.last_sequence, 2);
        reducer.with_state(|state| assert_eq!(state.total, 10));
        Ok(())
    }

    #[test]
    fn checkpoint_binds_generation_and_rejects_foreign_or_corrupt_state() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<String>()?;
        journal
            .append_batch(batch(vec!["one".to_string(), "two".to_string()])?)
            .test_context("seed events")?;
        let checkpoints = fixture.checkpoints::<SumReducer>();
        checkpoints
            .save(
                journal.journal_identity(),
                &SumReducer {
                    total: 3,
                    applied: 2,
                },
                2,
            )
            .test_context("save checkpoint")?;
        assert!(
            checkpoints
                .save(journal.journal_identity(), &SumReducer::default(), 3)
                .expect_err("a checkpoint cannot cover uncovered sequences")
                .to_string()
                .contains("ahead of stream"),
            "the store must reject a projection beyond the journal head"
        );
        let frame = checkpoints
            .load()
            .test_context("load checkpoint")?
            .ok_or_else(|| test_failure("checkpoint was not saved"))?;
        assert_eq!(frame.sequence, 2);
        assert_eq!(
            frame.state,
            SumReducer {
                total: 3,
                applied: 2
            }
        );
        assert_eq!(frame.journal_identity, *journal.journal_identity());

        let foreign = JournalIdentity::new();
        let error = checkpoints
            .save(&foreign, &SumReducer::default(), 3)
            .expect_err("a foreign generation must not overwrite this stream");
        assert!(
            error.to_string().contains("does not match stream"),
            "{error}"
        );
        assert_eq!(
            checkpoints
                .load()
                .test_context("load original checkpoint")?
                .map(|frame| frame.sequence),
            Some(2),
            "the rejected generation must not change the persisted row"
        );

        // A corrupt state payload is reported instead of decoded into a
        // plausible but wrong checkpoint.
        fixture.execute(
            "UPDATE echo_agent_content_blob SET payload = x'7b7d', byte_length = 2,
                    sha256 = zeroblob(32)
             WHERE content_id = (
                SELECT state_content_id FROM echo_agent_read_projection
                WHERE projection_kind = 'checkpoint'
             )",
        )?;
        assert!(
            checkpoints.load().is_err(),
            "a state payload with an unexpected shape must fail closed"
        );
        Ok(())
    }

    #[test]
    fn checkpoint_store_requires_an_opened_stream() -> TestResult {
        let fixture = Fixture::new()?;
        let checkpoints =
            SqliteCheckpointStore::<SumReducer>::open(fixture.database.clone(), "missing-stream");
        assert!(
            checkpoints
                .save(&JournalIdentity::new(), &SumReducer::default(), 1)
                .is_err(),
            "the journal stream row is the foreign-key parent of a checkpoint"
        );
        assert!(
            checkpoints
                .load()
                .test_context("load missing checkpoint")?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn replay_is_bounded_contiguous_and_floor_aware() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<u64>()?;
        journal
            .append_batch(batch((1_u64..=10).collect())?)
            .test_context("seed ten events")?;
        let first_page = journal.replay_after(0, 3).test_context("first page")?;
        assert_eq!(
            first_page
                .iter()
                .map(|record| record.sequence)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let second_page = journal.replay_after(3, 3).test_context("second page")?;
        assert_eq!(
            second_page
                .iter()
                .map(|record| record.sequence)
                .collect::<Vec<_>>(),
            vec![4, 5, 6]
        );
        let tail = journal.replay_after(9, 5).test_context("tail page")?;
        assert_eq!(tail.len(), 1);
        assert!(
            journal
                .replay_after(10, 5)
                .test_context("exhausted replay")?
                .is_empty()
        );
        assert!(
            journal
                .replay_after(0, 0)
                .test_context("zero limit")?
                .is_empty(),
            "a zero limit must not materialize records"
        );
        Ok(())
    }

    #[test]
    fn replay_uses_the_stream_sequence_primary_key() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<u64>()?;
        journal
            .append_batch(batch((1_u64..=4).collect())?)
            .test_context("seed events")?;
        let plan = fixture
            .database
            .read_blocking(None, |connection| {
                let mut statement = connection
                    .prepare(
                        "EXPLAIN QUERY PLAN SELECT sequence, batch_id, payload_content_id
                         FROM echo_agent_journal_event
                         WHERE stream_id = 'stream-a' AND sequence > x'0000000000000000'
                         ORDER BY sequence ASC LIMIT 512",
                    )
                    .map_err(|error| memory_io_error("prepare plan", error))?;
                let mut rows = statement
                    .query([])
                    .map_err(|error| memory_io_error("read plan", error))?;
                let mut detail = String::new();
                while let Some(row) = rows
                    .next()
                    .map_err(|error| memory_io_error("read plan row", error))?
                {
                    let text: String = row
                        .get(3)
                        .map_err(|error| memory_io_error("read plan detail", error))?;
                    detail.push_str(&text);
                    detail.push(' ');
                }
                Ok(detail)
            })
            .test_context("explain replay query")?;
        assert!(
            plan.contains("sqlite_autoindex_echo_agent_journal_event_1")
                || (plan.contains("USING INDEX") && plan.contains("echo_agent_journal_event")),
            "replay must seek the stream/sequence primary key, got: {plan}"
        );
        assert!(
            !plan.contains("SCAN echo_agent_journal_event"),
            "replay must not scan the whole event table, got: {plan}"
        );
        Ok(())
    }

    #[test]
    fn u64_sequences_survive_encoding_ordering_and_the_top_of_the_range() -> TestResult {
        let fixture = Fixture::new()?;
        for sequence in [
            0_u64,
            2,
            2_147_483_648,
            (1 << 53) + 1,
            i64::MAX as u64,
            (1 << 63),
            u64::MAX,
        ] {
            let encoded = encode_sequence(sequence);
            assert_eq!(
                decode_sequence(&encoded).test_context("decode sequence")?,
                sequence
            );
        }
        // BLOB ordering must equal unsigned numeric ordering at every boundary.
        let ordered = [
            0_u64,
            1,
            (1 << 53) + 1,
            i64::MAX as u64,
            (1 << 63),
            u64::MAX,
        ];
        for window in ordered.windows(2) {
            let (left, right) = match (window.first(), window.get(1)) {
                (Some(left), Some(right)) => (*left, *right),
                _ => return Err(test_failure("ordered window is incomplete")),
            };
            assert!(left < right, "numeric ordering precondition");
            assert!(
                encode_sequence(left) < encode_sequence(right),
                "blob ordering must preserve unsigned order for {left} < {right}"
            );
        }

        // A stream whose head is near u64::MAX must allocate exact sequences
        // without passing through i64 or f64.
        let journal = fixture.journal::<u64>()?;
        journal
            .append_batch(batch(vec![1_u64, 2])?)
            .test_context("seed batch")?;
        let top_head = u64::MAX - 2;
        let bytes = encode_sequence(top_head);
        fixture.database.transaction_blocking(None, |connection| {
            connection
                .execute(
                    "UPDATE echo_agent_journal_stream SET last_sequence = ?1 WHERE stream_id = 'stream-a'",
                    params![&bytes[..]],
                )
                .map_err(|error| memory_io_error("move head", error))?;
            Ok(())
        })?;
        let top = journal
            .append_batch(batch(vec![3_u64])?)
            .test_context("append at the top of the range")?;
        assert_eq!(
            top.records().first().map(|record| record.sequence),
            Some(u64::MAX - 1),
            "the top assignable sequence must be exact"
        );
        assert_eq!(fixture.head("stream-a")?, u64::MAX - 1);
        assert_eq!(journal.next_sequence(), u64::MAX);
        let records = journal
            .replay_after(top_head, 8)
            .test_context("replay near the top")?;
        assert_eq!(
            records
                .iter()
                .map(|record| record.sequence)
                .collect::<Vec<_>>(),
            vec![u64::MAX - 1]
        );
        // Exhaustion fails closed: the next append has no representable
        // following sequence and must not wrap the head.
        match journal.append_batch(batch(vec![5_u64])?) {
            Err(JournalBatchAppendError::NotCommitted { .. }) => {}
            other => {
                return Err(test_failure(format!(
                    "expected a retry-safe exhaustion failure, got {other:?}"
                )));
            }
        }
        assert_eq!(
            fixture.head("stream-a")?,
            u64::MAX - 1,
            "exhaustion must not wrap the head"
        );
        Ok(())
    }

    #[test]
    fn retention_pins_block_pruning_and_the_floor_bounds_replay_and_recovery() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<u64>()?;
        for index in 0..5_u64 {
            journal
                .append_batch(batch(vec![index])?)
                .test_context("append one batch")?;
        }
        assert_eq!(fixture.floor("stream-a")?, 1);
        assert_eq!(journal.retained_floor(), 1);
        assert!(
            journal
                .prune_batches_before(9)
                .expect_err("a boundary beyond the head must be refused")
                .to_string()
                .contains("stream head")
        );

        journal
            .put_retention_pin("pin-a", "task", "run-1", 4, None)
            .test_context("record pin")?;
        let pins = journal.retention_pins().test_context("list pins")?;
        assert_eq!(pins.len(), 1);
        assert_eq!(pins.first().map(|pin| pin.minimum_sequence), Some(4));

        assert!(
            journal
                .put_retention_pin("pin-a", "task", "run-1", 5, None)
                .is_err(),
            "re-pinning a live identity must not silently change its floor"
        );
        assert!(
            journal
                .put_retention_pin("pin-zero", "task", "run-2", 0, None)
                .is_err(),
            "a pin must start at a positive sequence"
        );
        assert!(
            journal
                .put_retention_pin("pin-ahead", "task", "run-3", 99, None)
                .is_err(),
            "a pin cannot reference a sequence ahead of the stream head"
        );
        assert!(
            journal.prune_batches_before(5).is_err(),
            "the pin block must hold"
        );
        assert_eq!(fixture.floor("stream-a")?, 1);

        let pruned = journal
            .prune_batches_before(4)
            .test_context("prune below the pin")?;
        assert_eq!(pruned.retained_floor, 4);
        assert_eq!(pruned.pruned_batches, 3);
        assert_eq!(pruned.pruned_events, 3);
        assert_eq!(fixture.floor("stream-a")?, 4);
        assert_eq!(journal.retained_floor(), 4);
        assert_eq!(
            fixture.floor("stream-a")?,
            4,
            "a refused prune must not move the floor"
        );

        // The removed prefix is not replayable, but the retained suffix is.
        assert!(journal.replay_after(0, 8).is_err());
        let retained = journal
            .replay_after(3, 8)
            .test_context("replay retained suffix")?;
        assert_eq!(
            retained
                .iter()
                .map(|record| record.sequence)
                .collect::<Vec<_>>(),
            vec![4, 5]
        );

        // Recovery without a checkpoint through the floor fails closed instead
        // of silently rebuilding a partial state.
        let closed_checkpoints: Arc<dyn CheckpointStore<SumReducer>> =
            Arc::new(fixture.checkpoints());
        let reducer =
            CheckpointedReducer::new(Arc::new(fixture.journal::<u64>()?), closed_checkpoints, 0);
        assert!(
            reducer.recover().is_err(),
            "a pruned prefix without a checkpoint must fail closed"
        );

        assert!(
            journal
                .remove_retention_pin("pin-a")
                .test_context("remove pin")?
        );
        assert!(
            !journal
                .remove_retention_pin("pin-a")
                .test_context("remove missing pin")?
        );
        let rest = journal
            .prune_batches_before(6)
            .test_context("prune the rest")?;
        assert_eq!(rest.retained_floor, 6);
        assert_eq!(rest.pruned_batches, 2);
        assert!(
            journal
                .replay_after(5, 8)
                .test_context("empty suffix")?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn recovery_requires_a_checkpoint_through_the_retained_floor() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = Arc::new(fixture.journal::<u64>()?);
        let checkpoint_store = Arc::new(fixture.checkpoints::<SumReducer>());
        let savepoints: Arc<dyn CheckpointStore<SumReducer>> = Arc::new(fixture.checkpoints());
        let reducer = CheckpointedReducer::new(Arc::clone(&journal), savepoints, 1);
        reducer
            .apply_batch_joint(batch(vec![1_u64, 2, 3, 4])?)
            .test_context("seed folded prefix")?;
        journal
            .append_batch(batch(vec![5_u64, 6])?)
            .test_context("append unfolded tail")?;
        let checkpoint = checkpoint_store
            .load()
            .test_context("load checkpoint")?
            .ok_or_else(|| test_failure("expected a checkpoint through sequence four"))?;
        assert_eq!(checkpoint.sequence, 4);

        // A checkpoint through the retained floor is sufficient: recovery
        // replays only the retained suffix.
        journal
            .prune_batches_before(5)
            .test_context("prune below the checkpoint")?;
        let recovered = CheckpointedReducer::new(
            Arc::clone(&journal),
            Arc::new(fixture.checkpoints::<SumReducer>()) as Arc<dyn CheckpointStore<SumReducer>>,
            1,
        )
        .recover()
        .test_context("recover over a retained suffix")?;
        assert_eq!(recovered.last_applied_sequence, 6);

        // Facts committed outside the projection leave it behind the floor.
        // Such a checkpoint cannot prove that it covers the pruned prefix, so
        // recovery fails closed instead of folding a partial history into a
        // plausible state.
        journal
            .append_batch(batch(vec![7_u64])?)
            .test_context("append fact seven outside the projection")?;
        journal
            .append_batch(batch(vec![8_u64])?)
            .test_context("append fact eight outside the projection")?;
        let checkpoint = checkpoint_store
            .load()
            .test_context("reload checkpoint")?
            .ok_or_else(|| test_failure("expected the recovered checkpoint"))?;
        assert_eq!(checkpoint.sequence, 6);
        journal
            .prune_batches_before(8)
            .test_context("prune beyond the checkpoint")?;
        assert_eq!(journal.retained_floor(), 8);
        let behind = CheckpointedReducer::new(
            Arc::clone(&journal),
            Arc::new(fixture.checkpoints::<SumReducer>()) as Arc<dyn CheckpointStore<SumReducer>>,
            1,
        );
        let error = behind
            .recover()
            .expect_err("a checkpoint behind the retained floor must fail closed");
        assert!(
            error.to_string().contains("behind retained journal floor"),
            "unexpected recovered error: {error}"
        );
        Ok(())
    }

    #[test]
    fn pruned_batch_identity_resolves_as_absent_for_a_fresh_range() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<u64>()?;
        let first = batch(vec![1_u64])?;
        let first_id = first.batch_id().to_string();
        journal
            .append_batch(first.clone())
            .test_context("append first")?;
        journal
            .append_batch(batch(vec![2_u64])?)
            .test_context("append second")?;
        journal
            .prune_batches_before(2)
            .test_context("prune first batch")?;
        match journal
            .lookup_batch(&first)
            .test_context("lookup pruned batch")?
        {
            JournalBatchLookup::Absent => {}
            other => {
                return Err(test_failure(format!(
                    "a pruned batch must resolve as absent, got {other:?}"
                )));
            }
        }
        let replayed_batch = PreparedJournalBatch::with_identity(first_id, vec![1_u64])
            .test_context("prepare reused identity")?;
        let receipt = journal
            .append_batch(replayed_batch)
            .test_context("recommit after prune")?;
        assert_eq!(
            receipt.records().first().map(|record| record.sequence),
            Some(3),
            "a pruned identity receives a fresh range"
        );
        Ok(())
    }

    #[test]
    fn rejected_stream_bindings_and_empty_identities_fail_closed() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<String>()?;
        journal.append("one".to_string()).test_context("append")?;
        assert!(
            SqliteEventJournal::<String>::open(
                fixture.database.clone(),
                "stream-a",
                "other-namespace"
            )
            .is_err(),
            "a stream must keep its namespace"
        );
        assert!(
            SqliteEventJournal::<u64>::open(fixture.database.clone(), "stream-a", "namespace-a")
                .is_err(),
            "a stream must not be shared across payload types"
        );
        assert!(
            SqliteEventJournal::<String>::open(fixture.database.clone(), "  ", "namespace-a")
                .is_err()
        );
        assert!(
            SqliteEventJournal::<String>::open(fixture.database.clone(), "stream-c", " ").is_err()
        );
        Ok(())
    }

    #[test]
    fn receipt_and_payload_tampering_fails_closed() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<String>()?;
        let prepared = batch(vec!["one".to_string()])?;
        journal
            .append_batch(prepared.clone())
            .test_context("append")?;

        // A digest that no longer matches the committed payload is an
        // identity conflict, not a silent re-commit.
        let original_digest: String = fixture.query_string(
            "SELECT payload_digest FROM echo_agent_journal_batch WHERE stream_id = 'stream-a'",
        )?;
        fixture.execute(
            "UPDATE echo_agent_journal_batch SET payload_digest = 'tampered'
             WHERE stream_id = 'stream-a'",
        )?;
        match journal
            .lookup_batch(&prepared)
            .test_context("lookup tampered")?
        {
            JournalBatchLookup::Conflict { .. } => {}
            other => {
                return Err(test_failure(format!(
                    "expected a conflict for a tampered digest, got {other:?}"
                )));
            }
        }
        fixture.execute(&format!(
            "UPDATE echo_agent_journal_batch SET payload_digest = '{original_digest}'
             WHERE stream_id = 'stream-a'"
        ))?;

        // A corrupt receipt body cannot be reported as committed.
        fixture.execute(
            "UPDATE echo_agent_content_blob SET payload = x'00', byte_length = 1,
                    sha256 = zeroblob(32)
             WHERE content_id = (SELECT receipt_content_id FROM echo_agent_journal_batch)",
        )?;
        assert!(
            journal.lookup_batch(&prepared).is_err(),
            "a corrupt receipt must fail closed"
        );
        Ok(())
    }

    #[test]
    fn externally_replaced_generation_fails_closed_until_reopened() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<String>()?;
        let prepared = batch(vec!["one".to_string()])?;
        journal
            .append_batch(prepared.clone())
            .test_context("append into the original generation")?;
        let original = journal.journal_identity().clone();

        // An operator-visible generation change must not be silently adopted by
        // a live handle, and the retained receipt must not be reported as
        // current facts of the new generation.
        let replacement = JournalIdentity::new();
        fixture.execute(&format!(
            "UPDATE echo_agent_journal_stream SET journal_identity = '{}'
             WHERE stream_id = 'stream-a'",
            replacement.as_str()
        ))?;
        match journal.append_batch(batch(vec!["two".to_string()])?) {
            Err(JournalBatchAppendError::NotCommitted { .. }) => {}
            other => {
                return Err(test_failure(format!(
                    "expected the stale handle to fail closed, got {other:?}"
                )));
            }
        }
        assert!(journal.lookup_batch(&prepared).is_err());
        assert!(journal.replay_after(0, 8).is_err());
        assert!(
            journal.reopen().is_err(),
            "reopen must not adopt a different generation"
        );

        let replaced = fixture.journal::<String>()?;
        assert_eq!(replaced.journal_identity(), &replacement);
        assert_ne!(replaced.journal_identity(), &original);
        let error = replaced
            .lookup_batch(&prepared)
            .expect_err("an old receipt must not look current");
        assert!(
            error.to_string().contains("belongs to generation"),
            "unexpected lookup error: {error}"
        );
        let appended = replaced
            .append("three".to_string())
            .test_context("append into the replacement generation")?;
        assert_eq!(appended.record.sequence, 2);
        assert_eq!(appended.journal_identity(), &replacement);
        Ok(())
    }

    #[test]
    fn two_handles_share_one_authoritative_head() -> TestResult {
        let fixture = Fixture::new()?;
        let first = Arc::new(fixture.journal::<u64>()?);
        let second = Arc::new(fixture.journal::<u64>()?);
        let mut append_threads = Vec::new();
        for journal in [Arc::clone(&first), Arc::clone(&second)] {
            append_threads.push(std::thread::spawn(move || {
                let mut sequences = Vec::new();
                for value in 0..8_u64 {
                    match journal.append(value) {
                        Ok(receipt) => sequences.push(receipt.record.sequence),
                        Err(error) => return Err(format!("append failed: {error}")),
                    }
                }
                Ok(sequences)
            }));
        }
        let mut committed = Vec::new();
        for append_thread in append_threads {
            let sequences = append_thread
                .join()
                .map_err(|_| test_failure("append thread panicked"))?
                .map_err(test_failure)?;
            committed.extend(sequences);
        }
        committed.sort_unstable();
        assert_eq!(committed, (1_u64..=16).collect::<Vec<_>>());
        let records = first.replay_after(0, 32).test_context("replay all")?;
        assert_eq!(records.len(), 16);
        assert_eq!(
            records
                .iter()
                .map(|record| record.sequence)
                .collect::<Vec<_>>(),
            (1_u64..=16).collect::<Vec<_>>()
        );
        assert_eq!(fixture.head("stream-a")?, 16);
        Ok(())
    }

    #[test]
    fn expired_deadline_rejects_before_durable_work() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture
            .journal::<String>()?
            .with_call_context(PersistenceCallContext {
                absolute_deadline_unix_ms: 1,
            });
        match journal.append_batch(batch(vec!["one".to_string()])?) {
            Err(JournalBatchAppendError::NotCommitted { .. }) => {}
            other => {
                return Err(test_failure(format!(
                    "expected a bounded rejection, got {other:?}"
                )));
            }
        }
        assert_eq!(fixture.head("stream-a")?, 0);
        assert_eq!(facts(&fixture, "stream-a")?, (0, 0));
        Ok(())
    }

    #[test]
    fn workspace_and_user_scope_both_host_journal_streams() -> TestResult {
        let directory = std::env::temp_dir().join(format!(
            "echo-journal-sqlite-user-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).test_context("create user fixture")?;
        let database =
            SqliteDatabase::open_user(directory.join("user.sqlite"), "journal-test-generation")
                .test_context("open user database")?;
        let journal = SqliteEventJournal::<String>::open(database, "chat-stream", "chat")
            .test_context("open chat journal")?;
        let receipt = journal
            .append("hello".to_string())
            .test_context("append chat event")?;
        assert_eq!(receipt.record.sequence, 1);
        let _ = std::fs::remove_dir_all(&directory);
        Ok(())
    }

    #[test]
    fn poisoned_handle_recovers_through_verified_reopen_and_lookup() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = fixture.journal::<String>()?;
        let prepared = batch(vec!["one".to_string(), "two".to_string()])?;
        let committed = journal
            .append_batch(prepared.clone())
            .test_context("append")?;
        let first_sequence = committed.records().first().map(|record| record.sequence);

        // The poison flag is the exact production seam used when an outer
        // commit outcome cannot be reconciled; setting it here exercises the
        // documented reopen/lookup workflow without corrupting real rows.
        journal.poison_authority("simulated unsettled outer commit");
        match journal.append_batch(batch(vec!["three".to_string()])?) {
            Err(JournalBatchAppendError::AuthorityPoisoned { .. }) => {}
            other => {
                return Err(test_failure(format!(
                    "expected a poisoned authority, got {other:?}"
                )));
            }
        }
        assert!(journal.lookup_batch(&prepared).is_err());
        assert!(journal.replay_after(0, 8).is_err());

        journal.reopen().test_context("verified reopen")?;
        assert!(journal.poison_reason().is_none());
        match journal
            .lookup_batch(&prepared)
            .test_context("settle by lookup")?
        {
            JournalBatchLookup::AlreadyCommitted(receipt) => {
                assert_eq!(
                    receipt.records().first().map(|record| record.sequence),
                    first_sequence
                );
                assert_eq!(receipt.batch_id(), prepared.batch_id());
            }
            other => {
                return Err(test_failure(format!(
                    "expected committed lookup, got {other:?}"
                )));
            }
        }
        // The settled identity is not re-appended and later facts continue at
        // the authoritative head.
        let retried = journal
            .append_batch(prepared)
            .test_context("retry after settlement")?;
        assert_eq!(
            retried.commit_status(),
            JournalBatchCommitStatus::AlreadyCommitted
        );
        let next = journal
            .append("three".to_string())
            .test_context("append after settlement")?;
        assert_eq!(next.record.sequence, 3);
        assert_eq!(fixture.head("stream-a")?, 3);
        Ok(())
    }

    #[test]
    fn joint_retry_of_a_committed_batch_writes_no_second_frame() -> TestResult {
        let fixture = Fixture::new()?;
        let journal = Arc::new(fixture.journal::<u64>()?);
        let checkpoints = Arc::new(fixture.checkpoints::<SumReducer>());
        let first_checkpoints: Arc<dyn CheckpointStore<SumReducer>> =
            Arc::new(fixture.checkpoints());
        let first = CheckpointedReducer::new(Arc::clone(&journal), first_checkpoints, 1);
        let prepared = batch(vec![2_u64, 5])?;
        first
            .apply_batch_joint(prepared.clone())
            .test_context("first joint apply")?;
        assert_eq!(fixture.head("stream-a")?, 2);
        assert_eq!(facts(&fixture, "stream-a")?, (2, 1));

        // A fresh projection that missed the commit folds the committed range
        // and catches its checkpoint up in the same transaction.
        let second_checkpoints: Arc<dyn CheckpointStore<SumReducer>> =
            Arc::new(fixture.checkpoints());
        let second = CheckpointedReducer::new(Arc::clone(&journal), second_checkpoints, 1);
        let retried = second
            .apply_batch_joint(prepared.clone())
            .test_context("idempotent joint retry")?;
        assert_eq!(retried.commit, JournalBatchCommitStatus::AlreadyCommitted);
        assert_eq!(retried.first_sequence, 1);
        assert_eq!(retried.last_sequence, 2);
        assert_eq!(retried.record_count, 2);
        assert!(matches!(retried.checkpoint, CheckpointApplyStatus::Saved));
        assert_eq!(
            fixture.head("stream-a")?,
            2,
            "no second frame may be written"
        );
        assert_eq!(facts(&fixture, "stream-a")?, (2, 1));
        assert_eq!(
            checkpoints
                .load()
                .test_context("load checkpoint")?
                .map(|frame| (frame.sequence, frame.state.total)),
            Some((2, 7))
        );

        // The owner that already folded the range does not checkpoint again.
        let again = first
            .apply_batch_joint(prepared)
            .test_context("owner retry")?;
        assert_eq!(again.commit, JournalBatchCommitStatus::AlreadyCommitted);
        assert!(matches!(again.checkpoint, CheckpointApplyStatus::NotDue));
        assert_eq!(fixture.head("stream-a")?, 2);
        Ok(())
    }

    #[test]
    fn memory_error_categories_are_preserved() -> TestResult {
        // A missing stream must surface as an IO error rather than a silent
        // default, so callers can distinguish "empty journal" from "broken
        // database".
        let fixture = Fixture::new()?;
        let checkpoints =
            SqliteCheckpointStore::<SumReducer>::open(fixture.database.clone(), "absent-stream");
        let error = checkpoints
            .save(&JournalIdentity::new(), &SumReducer::default(), 1)
            .expect_err("saving into an absent stream must fail");
        assert!(
            matches!(error, ReactError::Memory(ref inner) if matches!(inner.as_ref(), MemoryError::IoError(_))),
            "unexpected error category: {error:?}"
        );
        Ok(())
    }
}
