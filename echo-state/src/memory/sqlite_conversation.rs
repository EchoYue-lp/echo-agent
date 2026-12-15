//! SQLite conversation persistence implementation
//!
//! Production-grade conversation storage backed by SQLite, with cascading deletes and efficient queries.

use crate::sqlite::transcript::{insert_message, read_message};
use crate::sqlite::{DatabaseKind, SqliteDatabase};
use crate::util::memory_io_error;
use echo_core::error::{MemoryError, Result};
pub use echo_core::memory::conversation::{
    Conversation, ConversationFilter, ConversationMeta, ConversationProjectionAuthority,
    ConversationProjectionCapability, ConversationProjectionEpochReceipt,
    ConversationProjectionEpochStatus, ConversationProjectionLifecycle, ConversationStore,
    EnsureConversationProjectionRequest, ManagedConversationDelete,
    ManagedConversationDeleteReceipt, ManagedConversationDeleteStatus, ManagedConversationImport,
    ManagedConversationImportLocator, ManagedConversationMetadataUpdate,
    ManagedConversationMetadataUpdateReceipt, ManagedConversationMetadataUpdateStatus,
    NewConversation, PersistenceCallCapability, PersistenceCallContext, StoredMessage,
    TranscriptProjectionApplyReceipt, TranscriptProjectionApplyStatus, TranscriptProjectionBatch,
    TranscriptProjectionConflictKind,
};
use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::path::Path;

#[path = "sqlite_conversation_history.rs"]
mod history;

const MAX_PROJECTION_EPOCH: u64 = i64::MAX as u64;
const DELETE_RECEIPT_RETENTION: i64 = 32;

#[derive(Debug, Clone)]
struct SqliteProjectionState {
    epoch: u64,
    revision: u64,
    lifecycle: ConversationProjectionLifecycle,
    retention_floor_epoch: u64,
}

impl SqliteProjectionState {
    fn authority(&self, conversation_id: &str) -> ConversationProjectionAuthority {
        ConversationProjectionAuthority {
            conversation_id: conversation_id.to_string(),
            epoch: self.epoch,
            revision: self.revision,
            lifecycle: self.lifecycle,
            delete_receipt_retention_floor_epoch: self.retention_floor_epoch,
        }
    }

    fn next_revision(&self, conversation_id: &str) -> Result<u64> {
        self.revision.checked_add(1).ok_or_else(|| {
            MemoryError::Unsupported(format!(
                "conversation projection revision exhausted: {conversation_id}"
            ))
            .into()
        })
    }
}

// ── SqliteConversationStore ─────────────────────────────────────────────────

/// SQLite conversation persistence Store
pub struct SqliteConversationStore {
    database: SqliteDatabase,
    persistence_call_context: Option<PersistenceCallContext>,
}

type AppendTranscript = fn(
    &Transaction<'_>,
    TranscriptProjectionBatch,
    Option<PersistenceCallContext>,
) -> Result<TranscriptProjectionApplyReceipt>;
type LookupTranscript = fn(
    &Transaction<'_>,
    &TranscriptProjectionBatch,
) -> Result<Option<TranscriptProjectionApplyReceipt>>;

/// Operations for joining a transcript append to its original SQLite owner.
#[derive(Clone)]
pub struct SqliteConversationTransaction {
    database: SqliteDatabase,
    append: AppendTranscript,
    lookup: LookupTranscript,
}

impl SqliteConversationTransaction {
    pub fn new(
        database: SqliteDatabase,
        append: AppendTranscript,
        lookup: LookupTranscript,
    ) -> Self {
        Self {
            database,
            append,
            lookup,
        }
    }

    pub fn for_store(store: &dyn ConversationStore) -> Option<Self> {
        let participant = store.transaction_participant()?;
        if let Some(transaction) = participant.downcast_ref::<Self>() {
            return Some(transaction.clone());
        }
        let store = participant.downcast_ref::<SqliteConversationStore>()?;
        Some(Self::new(
            store.database().clone(),
            SqliteConversationStore::apply_transcript_projection_in_transaction,
            SqliteConversationStore::lookup_transcript_projection_in_transaction,
        ))
    }

    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    pub fn append(
        &self,
        transaction: &Transaction<'_>,
        batch: TranscriptProjectionBatch,
        context: Option<PersistenceCallContext>,
    ) -> Result<TranscriptProjectionApplyReceipt> {
        self.validate_owner(transaction)?;
        (self.append)(transaction, batch, context)
    }

    pub fn lookup(
        &self,
        transaction: &Transaction<'_>,
        batch: &TranscriptProjectionBatch,
    ) -> Result<Option<TranscriptProjectionApplyReceipt>> {
        self.validate_owner(transaction)?;
        (self.lookup)(transaction, batch)
    }

    fn validate_owner(&self, transaction: &Transaction<'_>) -> Result<()> {
        if self.database.owns_transaction(transaction) {
            return Ok(());
        }
        Err(MemoryError::Unsupported(
            "conversation transaction belongs to another SQLite owner".into(),
        )
        .into())
    }
}

impl SqliteConversationStore {
    /// Open or create the SQLite database, auto-creating tables
    pub fn new(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_database(SqliteDatabase::open_workspace(
            path,
            "standalone",
            "standalone",
        )?)
    }

    pub fn from_database(database: SqliteDatabase) -> Result<Self> {
        if database.kind() != DatabaseKind::Workspace {
            return Err(MemoryError::Unsupported(
                "conversation storage requires workspace SQLite scope".into(),
            )
            .into());
        }
        Ok(Self {
            database,
            persistence_call_context: None,
        })
    }

    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    fn with_persistence_call_context(&self, context: PersistenceCallContext) -> Self {
        Self {
            database: self.database.clone(),
            persistence_call_context: Some(context),
        }
    }

    async fn run_db<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    {
        self.database
            .transaction(self.persistence_call_context, operation)
            .await
    }

    async fn read_db<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        self.database
            .read(self.persistence_call_context, operation)
            .await
    }

    /// Execute the existing projection unit inside a caller-owned transaction.
    /// The coordinator must prove both adapters share the exact database owner.
    pub fn apply_transcript_projection_in_transaction(
        conn: &Transaction<'_>,
        batch: TranscriptProjectionBatch,
        context: Option<PersistenceCallContext>,
    ) -> Result<TranscriptProjectionApplyReceipt> {
        batch.validate()?;
        let tx = conn;
        if let Some(context) = context {
            context.ensure_not_expired()?;
        }
        let state = Self::projection_state(tx, &batch.conversation_id)?
            .ok_or_else(|| Self::managed_conversation_error(&batch.conversation_id))?;
        if let Some(mut receipt) =
            Self::lookup_projection_receipt::<TranscriptProjectionApplyReceipt>(
                tx,
                &batch.conversation_id,
                &batch.operation_id,
                &batch.payload_digest,
            )?
        {
            receipt.status = TranscriptProjectionApplyStatus::AlreadyApplied;
            return Ok(receipt);
        }
        let existing_operation = tx.query_row(
            "SELECT payload_digest FROM echo_agent_transcript_projection_receipt
             WHERE conversation_id = ?1 AND operation_id = ?2",
            params![batch.conversation_id, batch.operation_id],
            |row| row.get::<_, String>(0),
        );
        match existing_operation {
            Ok(existing_digest) => {
                return Ok(TranscriptProjectionApplyReceipt {
                    operation_id: batch.operation_id,
                    payload_digest: batch.payload_digest.clone(),
                    authority: state.authority(&batch.conversation_id),
                    status: if existing_digest == batch.payload_digest {
                        TranscriptProjectionApplyStatus::AlreadyApplied
                    } else {
                        TranscriptProjectionApplyStatus::Conflict {
                            current_epoch: state.epoch,
                            current_revision: state.revision,
                            kind: TranscriptProjectionConflictKind::OperationIdentity,
                        }
                    },
                });
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(error) => {
                return Err(memory_io_error(
                    "failed to query transcript projection receipt",
                    error,
                )
                .into());
            }
        }
        if state.epoch != batch.conversation_epoch
            || state.lifecycle != ConversationProjectionLifecycle::Live
        {
            return Ok(TranscriptProjectionApplyReceipt {
                operation_id: batch.operation_id,
                payload_digest: batch.payload_digest,
                authority: state.authority(&batch.conversation_id),
                status: TranscriptProjectionApplyStatus::Fenced {
                    current_epoch: state.epoch,
                    lifecycle: state.lifecycle,
                },
            });
        }

        // The last persisted row is the frontier for this generation. Its
        // primary key supports a reverse seek and the append transaction owns
        // both this check and all new ordinal rows.
        let last_ordinal: Option<i64> = tx
            .prepare_cached(
                "SELECT ordinal FROM echo_agent_transcript_projection_ordinal
                 WHERE conversation_id = ?1 AND generation_id = ?2
                 ORDER BY ordinal DESC LIMIT 1",
            )
            .and_then(|mut statement| {
                statement
                    .query_row(params![batch.conversation_id, batch.generation_id], |row| {
                        row.get(0)
                    })
                    .optional()
            })
            .map_err(|error| {
                memory_io_error("failed to seek transcript projection frontier", error)
            })?;
        let generation_frontier = match last_ordinal {
            None => 0,
            Some(last) => u64::try_from(last)
                .ok()
                .and_then(|ordinal| ordinal.checked_add(1))
                .ok_or_else(|| {
                    MemoryError::SerializationError("invalid transcript projection frontier".into())
                })?,
        };
        let batch_first_ordinal =
            batch
                .items
                .first()
                .map(|item| item.ordinal)
                .ok_or_else(|| {
                    MemoryError::SerializationError(
                        "transcript projection batch must not be empty".to_string(),
                    )
                })?;
        if batch_first_ordinal != generation_frontier {
            return Ok(TranscriptProjectionApplyReceipt {
                operation_id: batch.operation_id,
                payload_digest: batch.payload_digest,
                authority: state.authority(&batch.conversation_id),
                status: TranscriptProjectionApplyStatus::Conflict {
                    current_epoch: state.epoch,
                    current_revision: state.revision,
                    kind: TranscriptProjectionConflictKind::OrdinalDigest,
                },
            });
        }

        let canonical_tail = tx
            .query_row(
                "SELECT canonical_ordinal FROM echo_agent_message WHERE conversation_id=?1
                 ORDER BY canonical_ordinal DESC LIMIT 1",
                [&batch.conversation_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(|error| memory_io_error("failed to seek canonical transcript tail", error))?
            .unwrap_or(-1);
        for (offset, item) in batch.items.iter().enumerate() {
            let offset = Self::sqlite_u64(offset as u64, "canonical batch offset")?;
            let canonical_ordinal = canonical_tail
                .checked_add(offset)
                .and_then(|last| last.checked_add(1))
                .ok_or_else(|| {
                    MemoryError::SerializationError("canonical position exhausted".to_string())
                })?;
            let message_id = insert_message(tx, &item.message, canonical_ordinal)?;
            tx.execute(
                "INSERT INTO echo_agent_transcript_projection_ordinal
                 (conversation_id, generation_id, ordinal, digest, epoch, message_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    batch.conversation_id,
                    batch.generation_id,
                    Self::sqlite_u64(item.ordinal, "ordinal")?,
                    item.digest,
                    Self::sqlite_u64(batch.conversation_epoch, "epoch")?,
                    message_id,
                ],
            )
            .map_err(|error| {
                memory_io_error("failed to record transcript projection ordinal", error)
            })?;
        }

        let next_revision = state.next_revision(&batch.conversation_id)?;
        tx.execute(
            "UPDATE echo_agent_conversation_projection SET revision = ?2 WHERE conversation_id = ?1",
            params![
                batch.conversation_id,
                Self::sqlite_u64(next_revision, "revision")?
            ],
        )
        .map_err(|error| {
            memory_io_error("failed to advance transcript projection revision", error)
        })?;
        tx.execute(
            "UPDATE echo_agent_conversation SET updated_at = datetime('now', 'localtime')
             WHERE conversation_id = ?1",
            params![batch.conversation_id],
        )
        .map_err(|error| memory_io_error("failed to touch projected conversation", error))?;
        let receipt = TranscriptProjectionApplyReceipt {
            operation_id: batch.operation_id,
            payload_digest: batch.payload_digest,
            authority: SqliteProjectionState {
                revision: next_revision,
                ..state
            }
            .authority(&batch.conversation_id),
            status: TranscriptProjectionApplyStatus::Applied,
        };
        Self::record_projection_receipt(
            tx,
            &receipt.authority,
            &receipt.operation_id,
            &receipt.payload_digest,
            &receipt,
        )?;

        Ok(receipt)
    }

    /// Read the original operation witness without dispatching its effect.
    pub fn lookup_transcript_projection_in_transaction(
        connection: &Transaction<'_>,
        batch: &TranscriptProjectionBatch,
    ) -> Result<Option<TranscriptProjectionApplyReceipt>> {
        batch.validate()?;
        Self::lookup_projection_receipt(
            connection,
            &batch.conversation_id,
            &batch.operation_id,
            &batch.payload_digest,
        )
    }

    fn record_projection_receipt<T: serde::Serialize>(
        tx: &Connection,
        authority: &ConversationProjectionAuthority,
        operation: &str,
        digest: &str,
        receipt: &T,
    ) -> Result<()> {
        tx.execute("INSERT INTO echo_agent_transcript_projection_receipt(conversation_id,operation_id,payload_digest,epoch,receipt_json) VALUES(?1,?2,?3,?4,?5)",params![authority.conversation_id,operation,digest,Self::sqlite_u64(authority.epoch,"epoch")?,serde_json::to_string(receipt)?]).map_err(|e|memory_io_error("failed to record full projection receipt",e))?;
        Ok(())
    }

    fn lookup_projection_receipt<T: serde::de::DeserializeOwned>(
        connection: &Connection,
        conversation: &str,
        operation: &str,
        digest: &str,
    ) -> Result<Option<T>> {
        let stored:Option<(String,String)>=connection.query_row("SELECT payload_digest,receipt_json FROM echo_agent_transcript_projection_receipt WHERE conversation_id=?1 AND operation_id=?2",params![conversation,operation],|row|Ok((row.get(0)?,row.get(1)?))).optional().map_err(|e|memory_io_error("failed to read original projection receipt",e))?;
        match stored {
            Some((stored_digest, body)) if stored_digest == digest => {
                let body: serde_json::Value = serde_json::from_str(&body)?;
                if body.get("operation_id").and_then(|v| v.as_str()) != Some(operation)
                    || body.get("payload_digest").and_then(|v| v.as_str()) != Some(digest)
                    || body
                        .get("authority")
                        .and_then(|v| v.get("conversation_id"))
                        .and_then(|v| v.as_str())
                        != Some(conversation)
                {
                    return Err(MemoryError::SerializationError(
                        "projection receipt binding mismatch".into(),
                    )
                    .into());
                }
                Ok(Some(serde_json::from_value(body)?))
            }
            _ => Ok(None),
        }
    }

    fn projection_state(
        conn: &Connection,
        conversation_id: &str,
    ) -> Result<Option<SqliteProjectionState>> {
        let result = conn.query_row(
            "SELECT epoch, revision, lifecycle, retention_floor_epoch
             FROM echo_agent_conversation_projection WHERE conversation_id = ?1",
            params![conversation_id],
            |row| {
                let epoch = row.get::<_, i64>(0)?;
                let revision = row.get::<_, i64>(1)?;
                let lifecycle = row.get::<_, String>(2)?;
                let retention_floor_epoch = row.get::<_, i64>(3)?;
                Ok((epoch, revision, lifecycle, retention_floor_epoch))
            },
        );
        let (epoch, revision, lifecycle, retention_floor_epoch) = match result {
            Ok(value) => value,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(error) => {
                return Err(
                    memory_io_error("failed to query conversation projection", error).into(),
                );
            }
        };
        let lifecycle = match lifecycle.as_str() {
            "live" => ConversationProjectionLifecycle::Live,
            "deleted" => ConversationProjectionLifecycle::Deleted,
            other => {
                return Err(MemoryError::SerializationError(format!(
                    "invalid conversation projection lifecycle: {other}"
                ))
                .into());
            }
        };
        let state = SqliteProjectionState {
            epoch: u64::try_from(epoch).map_err(|_| {
                MemoryError::SerializationError(
                    "conversation projection epoch is negative".to_string(),
                )
            })?,
            revision: u64::try_from(revision).map_err(|_| {
                MemoryError::SerializationError(
                    "conversation projection revision is negative".to_string(),
                )
            })?,
            lifecycle,
            retention_floor_epoch: u64::try_from(retention_floor_epoch).map_err(|_| {
                MemoryError::SerializationError(
                    "conversation projection retention floor is negative".to_string(),
                )
            })?,
        };
        if state.epoch == 0
            || state.epoch > MAX_PROJECTION_EPOCH
            || state.revision == 0
            || state.retention_floor_epoch > state.epoch
        {
            return Err(MemoryError::SerializationError(
                "conversation projection authority is outside its valid range".to_string(),
            )
            .into());
        }
        Ok(Some(state))
    }

    fn import_locator(
        conn: &Connection,
        conversation_id: &str,
    ) -> Result<Option<ManagedConversationImportLocator>> {
        let raw = conn
            .query_row(
                "SELECT locator_json FROM echo_agent_managed_import_locator WHERE conversation_id = ?1",
                params![conversation_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| memory_io_error("failed to query managed import locator", error))?;
        raw.map(|raw| {
            let locator: ManagedConversationImportLocator = serde_json::from_str(&raw)?;
            if locator.conversation_id != conversation_id {
                return Err(MemoryError::SerializationError(
                    "managed import locator belongs to another conversation".to_string(),
                )
                .into());
            }
            Ok(locator)
        })
        .transpose()
    }

    fn sqlite_u64(value: u64, field: &str) -> Result<i64> {
        i64::try_from(value).map_err(|_| {
            MemoryError::Unsupported(format!(
                "conversation projection {field} exceeds SQLite range"
            ))
            .into()
        })
    }

    fn managed_conversation_error(conversation_id: &str) -> echo_core::error::ReactError {
        MemoryError::ManagedConversationRequiresProjection(conversation_id.to_string()).into()
    }

    fn replace_messages(
        tx: &Transaction<'_>,
        conversation_id: &str,
        messages: &[StoredMessage],
    ) -> Result<()> {
        tx.execute("UPDATE echo_agent_conversation SET history_generation=lower(hex(randomblob(16))) WHERE conversation_id=?1",params![conversation_id])
            .map_err(|error|memory_io_error("failed to replace history generation",error))?;
        tx.execute("UPDATE echo_agent_transcript_projection_ordinal SET message_id=NULL WHERE conversation_id=?1",params![conversation_id]).map_err(|e|memory_io_error("failed to detach retained ordinal mappings",e))?;
        tx.execute(
            "DELETE FROM echo_agent_message WHERE conversation_id=?1",
            params![conversation_id],
        )
        .map_err(|e| memory_io_error("failed to clear transcript", e))?;
        for (ordinal, message) in messages.iter().enumerate() {
            let mut rebound = message.clone();
            rebound.conversation_id = conversation_id.to_string();
            let ordinal = i64::try_from(ordinal).map_err(|_| {
                MemoryError::SerializationError("canonical position exhausted".to_string())
            })?;
            insert_message(tx, &rebound, ordinal)?;
        }
        Ok(())
    }
}

// ── Trait implementation ───────────────────────────────────────────────────

impl SqliteConversationStore {
    fn list_conversations_with_count<'a>(
        &'a self,
        filter: ConversationFilter,
        include_count: bool,
    ) -> BoxFuture<'a, Result<Vec<ConversationMeta>>> {
        Box::pin(async move {
            self.read_db(move |conn| {
            let count = if include_count {
                "(SELECT COUNT(*) FROM echo_agent_message m WHERE m.conversation_id = c.conversation_id)"
            } else {
                "0"
            };
            let mut sql = format!(
                "SELECT c.id, c.conversation_id, c.user_id, c.title, c.created_at, c.updated_at,
                        {count} AS msg_count
                 FROM echo_agent_conversation c
                 LEFT JOIN echo_agent_conversation_projection p ON p.conversation_id = c.conversation_id
                 WHERE (p.lifecycle IS NULL OR p.lifecycle = 'live')",
            );
            let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            let mut param_idx = 1;

            if let Some(user_id) = filter.user_id {
                sql.push_str(&format!(" AND c.user_id = ?{param_idx}"));
                param_values.push(Box::new(user_id));
                param_idx += 1;
            }
            if let Some(agent_type) = filter.agent_type {
                sql.push_str(&format!(" AND c.agent_type = ?{param_idx}"));
                param_values.push(Box::new(agent_type));
                param_idx += 1;
            }

            sql.push_str(" ORDER BY c.updated_at DESC");

            if let Some(limit) = filter.limit {
                sql.push_str(&format!(" LIMIT ?{param_idx}"));
                param_values.push(Box::new(i64::try_from(limit).map_err(|_| {
                    echo_core::error::MemoryError::SerializationError(
                        "conversation limit exceeds SQLite range".to_string(),
                    )
                })?));
                param_idx += 1;
            }
            if let Some(offset) = filter.offset {
                sql.push_str(&format!(" OFFSET ?{param_idx}"));
                param_values.push(Box::new(i64::try_from(offset).map_err(|_| {
                    echo_core::error::MemoryError::SerializationError(
                        "conversation offset exceeds SQLite range".to_string(),
                    )
                })?));
            }

            let params_refs: Vec<&dyn rusqlite::types::ToSql> =
                param_values.iter().map(|p| p.as_ref()).collect();

            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| memory_io_error("failed to prepare query", e))?;

            let rows = stmt
                .query_map(params_refs.as_slice(), |row| {
                    Ok(ConversationMeta {
                        id: row.get(0)?,
                        conversation_id: row.get(1)?,
                        user_id: row.get(2)?,
                        title: row.get(3)?,
                        created_at: row.get(4)?,
                        updated_at: row.get(5)?,
                        message_count: usize::try_from(row.get::<_, i64>(6)?)
                            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(6, i64::MIN))?,
                    })
                })
                .map_err(|e| memory_io_error("failed to query conversation list", e))?;

            let mut result = Vec::new();
            for row in rows {
                let meta = row.map_err(|e| memory_io_error("failed to read row", e))?;
                result.push(meta);
            }
            Ok(result)
            }).await
        })
    }
}

impl SqliteConversationStore {
    fn search_conversations_with_count<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
        include_count: bool,
    ) -> BoxFuture<'a, Result<Vec<ConversationMeta>>> {
        Box::pin(async move {
            let pattern = format!("%{}%", query);
            // Validate the public limit just as the SQL-backed path does. Apply
            // it after Parts matching so unmatched candidates cannot truncate
            // later true matches or a requested result prefix.
            i64::try_from(limit).map_err(|_| {
                MemoryError::SerializationError(
                    "conversation search limit exceeds SQLite range".to_string(),
                )
            })?;
            if limit == 0 {
                return Ok(Vec::new());
            }
            self.read_db(move |conn| {
                let count = if include_count {
                    "(SELECT COUNT(*) FROM echo_agent_message WHERE conversation_id = c.conversation_id)"
                } else {
                    "0"
                };
                let sql = format!(
                    "SELECT c.id, c.conversation_id, c.user_id, c.title, c.created_at, c.updated_at,
                       {count} AS msg_count,
                       (COALESCE(c.title LIKE ?1, 0) OR EXISTS (
                         SELECT 1 FROM echo_agent_message m
                         JOIN echo_agent_content_blob text_value ON text_value.content_id = m.content_id
                         WHERE m.conversation_id = c.conversation_id AND text_value.codec = ?2
                           AND CAST(text_value.payload AS TEXT) LIKE ?1
                       )) AS direct_match,
                       EXISTS (
                         SELECT 1 FROM echo_agent_message m
                         JOIN echo_agent_message_version v ON v.version_id = m.native_version_id AND v.content_id = m.content_id
                         JOIN echo_agent_content_blob parts ON parts.content_id = m.content_id
                         WHERE m.conversation_id = c.conversation_id AND parts.codec = ?3
                       ) AS has_parts
                     FROM echo_agent_conversation c
                     LEFT JOIN echo_agent_conversation_projection p ON p.conversation_id = c.conversation_id
                     WHERE (p.lifecycle IS NULL OR p.lifecycle = 'live') AND (direct_match OR has_parts)
                     ORDER BY c.updated_at DESC",
                );
                let mut stmt = conn.prepare(&sql).map_err(|error| memory_io_error("prepare current conversation search", error))?;
                let rows = stmt.query_map(
                    params![pattern, crate::sqlite::CODEC_TEXT, crate::sqlite::CODEC_MESSAGE_CONTENT],
                    |row| Ok((ConversationMeta {
                        id: row.get(0)?, conversation_id: row.get(1)?, user_id: row.get(2)?, title: row.get(3)?,
                        created_at: row.get(4)?, updated_at: row.get(5)?,
                        message_count: usize::try_from(row.get::<_, i64>(6)?)
                            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(6, i64::MIN))?,
                    }, row.get::<_, bool>(7)?)),
                ).map_err(|error| memory_io_error("read current conversation search candidates", error))?;
                let mut parts = conn.prepare(
                    "SELECT m.content_id FROM echo_agent_message m
                     JOIN echo_agent_message_version v ON v.version_id = m.native_version_id AND v.content_id = m.content_id
                     JOIN echo_agent_content_blob body ON body.content_id = m.content_id
                     WHERE m.conversation_id = ?1 AND body.codec = ?2 ORDER BY m.canonical_ordinal",
                ).map_err(|error| memory_io_error("prepare original Parts search text", error))?;
                let mut result = Vec::new();
                for row in rows {
                    let (conversation, direct_match) = row.map_err(|error| memory_io_error("decode conversation search candidate", error))?;
                    let mut matches = direct_match;
                    if !matches {
                        let ids = parts.query_map(
                            params![conversation.conversation_id, crate::sqlite::CODEC_MESSAGE_CONTENT],
                            |row| row.get::<_, String>(0),
                        ).map_err(|error| memory_io_error("read original Parts search references", error))?;
                        for id in ids {
                            let id = id.map_err(|error| memory_io_error("decode original Parts search reference", error))?;
                            if let Some(text) = crate::sqlite::transcript::message_parts_search_text(conn, &id)? {
                                matches = conn.query_row("SELECT ?1 LIKE ?2", params![text, pattern], |row| row.get::<_, bool>(0))
                                    .map_err(|error| memory_io_error("match concatenated original Parts text", error))?;
                                if matches { break; }
                            }
                        }
                    }
                    if matches {
                        result.push(conversation);
                        if result.len() == limit { break; }
                    }
                }
                Ok(result)
            }).await
        })
    }
}

impl ConversationStore for SqliteConversationStore {
    fn transaction_participant(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        Some(self)
    }

    fn get_history_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: echo_core::memory::StoreHistoryPageRequest,
    ) -> BoxFuture<'a, Result<echo_core::memory::StoreHistoryPage>> {
        self.history_page(context, request)
    }

    fn get_dialogue_history_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: echo_core::memory::StoreHistoryPageRequest,
        include_internal: bool,
    ) -> BoxFuture<'a, Result<echo_core::memory::StoreHistoryPage>> {
        self.dialogue_history_page(context, request, include_internal)
    }

    fn get_history_message<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: echo_core::memory::StoreHistoryPageRequest,
        message_id: i64,
    ) -> BoxFuture<'a, Result<echo_core::memory::StoreHistoryPage>> {
        self.history_message(context, request, message_id)
    }

    fn get_history_part_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: echo_core::memory::StoreHistoryPartPageRequest,
    ) -> BoxFuture<'a, Result<echo_core::memory::StoreHistoryPartPage>> {
        self.history_part_page(context, request)
    }
    fn get_history_tool_call_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: echo_core::memory::StoreHistoryToolCallPageRequest,
    ) -> BoxFuture<'a, Result<echo_core::memory::StoreHistoryToolCallPage>> {
        self.history_tool_call_page(context, request)
    }
    fn get_history_metadata_nodes<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: echo_core::memory::StoreHistoryMetadataNodesRequest,
    ) -> BoxFuture<'a, Result<echo_core::memory::StoreHistoryMetadataNodes>> {
        self.history_metadata_nodes(context, request)
    }
    fn get_history_metadata_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: echo_core::memory::StoreHistoryMetadataPageRequest,
    ) -> BoxFuture<'a, Result<echo_core::memory::StoreHistoryMetadataPage>> {
        self.history_metadata_page(context, request)
    }
    fn read_history_content<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: echo_core::memory::StoreHistoryContentRequest,
    ) -> BoxFuture<'a, Result<echo_core::memory::StoreHistoryContentChunk>> {
        self.history_content(context, request)
    }
    fn validate_history_snapshot<'a>(
        &'a self,
        context: PersistenceCallContext,
        conversation_id: &'a str,
        snapshot: &'a str,
    ) -> BoxFuture<'a, Result<echo_core::memory::StoreHistorySnapshot>> {
        self.history_validate(context, conversation_id, snapshot)
    }

    fn get_message_page<'a>(
        &'a self,
        conversation_id: &'a str,
        before_id: Option<i64>,
        limit: usize,
    ) -> BoxFuture<'a, Result<echo_core::memory::conversation::StoredMessagePage>> {
        let conversation = conversation_id.to_string();
        Box::pin(async move {
            if !(1..=100).contains(&limit) {
                return Err(MemoryError::SerializationError(
                    "message page limit must be between1 and100".into(),
                )
                .into());
            }
            self.read_db(move |connection| {
                let before_clause=if before_id.is_some(){"AND m.id<?2"}else{""};
                let sql=format!("SELECT m.id,m.conversation_id,m.role,m.content_id,m.attachments_content_id,m.tool_calls_content_id,m.tool_result_content_id,m.created_at,m.native_version_id,m.native_envelope_content_id FROM echo_agent_message m WHERE m.conversation_id=?1 {before_clause} AND EXISTS(SELECT 1 FROM echo_agent_conversation c LEFT JOIN echo_agent_conversation_projection p ON p.conversation_id=c.conversation_id WHERE c.conversation_id=m.conversation_id AND (p.lifecycle IS NULL OR p.lifecycle='live')) ORDER BY m.id DESC LIMIT ?3");
                let mut query=connection.prepare(&sql).map_err(|e|memory_io_error("failed to prepare bounded transcript page",e))?;
                let take=i64::try_from(limit.saturating_add(1)).map_err(|e|memory_io_error("invalid message page size",e))?;
                let mut rows=query.query(params![conversation,before_id,take]).map_err(|e|memory_io_error("failed to read transcript page",e))?;
                let mut messages=Vec::new();let mut more=false;
                while let Some(row)=rows.next().map_err(|e|memory_io_error("failed to read transcript page row",e))? {
                    if messages.len()==limit {more=true;break;}
                    messages.push(read_message(connection,row)?);
                }
                messages.reverse();
                let next_before_id=if more {messages.first().and_then(|m|m.id)}else{None};
                Ok(echo_core::memory::conversation::StoredMessagePage{messages,next_before_id})
            }).await
        })
    }

    fn projection_capability(&self) -> ConversationProjectionCapability {
        ConversationProjectionCapability::AtomicV1
    }

    fn persistence_call_capability(&self) -> PersistenceCallCapability {
        PersistenceCallCapability::AbsoluteDeadlineV1
    }

    fn ensure_projection_epoch_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: EnsureConversationProjectionRequest,
    ) -> BoxFuture<'a, Result<ConversationProjectionEpochReceipt>> {
        let store = self.with_persistence_call_context(context);
        Box::pin(async move {
            context.ensure_not_expired()?;
            store.ensure_projection_epoch(request).await
        })
    }

    fn get_projection_authority_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        conversation_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ConversationProjectionAuthority>>> {
        let store = self.with_persistence_call_context(context);
        Box::pin(async move {
            context.ensure_not_expired()?;
            store.get_projection_authority(conversation_id).await
        })
    }

    fn apply_transcript_projection_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        batch: TranscriptProjectionBatch,
    ) -> BoxFuture<'a, Result<TranscriptProjectionApplyReceipt>> {
        let store = self.with_persistence_call_context(context);
        Box::pin(async move {
            context.ensure_not_expired()?;
            store.apply_transcript_projection(batch).await
        })
    }

    fn import_managed_messages_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: ManagedConversationImport,
    ) -> BoxFuture<'a, Result<TranscriptProjectionApplyReceipt>> {
        let store = self.with_persistence_call_context(context);
        Box::pin(async move {
            context.ensure_not_expired()?;
            store.import_managed_messages(request).await
        })
    }

    fn get_latest_managed_import_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        conversation_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ManagedConversationImportLocator>>> {
        let store = self.with_persistence_call_context(context);
        Box::pin(async move {
            context.ensure_not_expired()?;
            store.get_latest_managed_import(conversation_id).await
        })
    }

    fn update_managed_conversation_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: ManagedConversationMetadataUpdate,
    ) -> BoxFuture<'a, Result<ManagedConversationMetadataUpdateReceipt>> {
        let store = self.with_persistence_call_context(context);
        Box::pin(async move {
            context.ensure_not_expired()?;
            store.update_managed_conversation(request).await
        })
    }

    fn delete_managed_conversation_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: ManagedConversationDelete,
    ) -> BoxFuture<'a, Result<ManagedConversationDeleteReceipt>> {
        let store = self.with_persistence_call_context(context);
        Box::pin(async move {
            context.ensure_not_expired()?;
            store.delete_managed_conversation(request).await
        })
    }

    fn create_conversation<'a>(
        &'a self,
        conv: NewConversation,
    ) -> BoxFuture<'a, Result<Conversation>> {
        Box::pin(async move {
            self.run_db(move |conn| {
                let tx=conn;
                if Self::projection_state(tx, &conv.conversation_id)?.is_some() {
                    return Err(Self::managed_conversation_error(&conv.conversation_id));
                }
                tx.execute(
                    "INSERT INTO echo_agent_conversation (conversation_id, user_id, agent_type, title)
                 VALUES (?1, ?2, ?3, ?4)",
                    params![
                        conv.conversation_id,
                        conv.user_id,
                        conv.agent_type,
                        conv.title
                    ],
                )
                .map_err(|e| memory_io_error("failed to insert conversation", e))?;

                let id = tx.last_insert_rowid();
                let row = tx
                    .query_row(
                        "SELECT id, conversation_id, user_id, agent_type, title, summary,
                        compressed_before_id, created_at, updated_at
                 FROM echo_agent_conversation WHERE id = ?1",
                        params![id],
                        |row| {
                            Ok(Conversation {
                                id: row.get(0)?,
                                conversation_id: row.get(1)?,
                                user_id: row.get(2)?,
                                agent_type: row.get(3)?,
                                title: row.get(4)?,
                                summary: row.get(5)?,
                                compressed_before_id: row.get(6)?,
                                created_at: row.get(7)?,
                                updated_at: row.get(8)?,
                            })
                        },
                    )
                    .map_err(|e| memory_io_error("failed to query new conversation", e))?;

                Ok(row)
            })
            .await
        })
    }

    fn get_conversation<'a>(
        &'a self,
        conversation_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Conversation>>> {
        Box::pin(async move {
            let conversation_id = conversation_id.to_string();
            self.read_db(move |conn| {
                let result = conn.query_row(
                    "SELECT c.id, c.conversation_id, c.user_id, c.agent_type, c.title, c.summary,
                        c.compressed_before_id, c.created_at, c.updated_at
                 FROM echo_agent_conversation c
                 LEFT JOIN echo_agent_conversation_projection p ON p.conversation_id = c.conversation_id
                 WHERE c.conversation_id = ?1 AND (p.lifecycle IS NULL OR p.lifecycle = 'live')",
                    params![conversation_id],
                    |row| {
                        Ok(Conversation {
                            id: row.get(0)?,
                            conversation_id: row.get(1)?,
                            user_id: row.get(2)?,
                            agent_type: row.get(3)?,
                            title: row.get(4)?,
                            summary: row.get(5)?,
                            compressed_before_id: row.get(6)?,
                            created_at: row.get(7)?,
                            updated_at: row.get(8)?,
                        })
                    },
                );

                match result {
                    Ok(conv) => Ok(Some(conv)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(memory_io_error("failed to query conversation", e).into()),
                }
            })
            .await
        })
    }

    fn list_conversations<'a>(
        &'a self,
        filter: ConversationFilter,
    ) -> BoxFuture<'a, Result<Vec<ConversationMeta>>> {
        self.list_conversations_with_count(filter, true)
    }

    fn list_conversation_summaries<'a>(
        &'a self,
        filter: ConversationFilter,
    ) -> BoxFuture<'a, Result<Vec<ConversationMeta>>> {
        self.list_conversations_with_count(filter, false)
    }

    fn update_conversation<'a>(
        &'a self,
        conversation_id: &'a str,
        title: Option<&'a str>,
        summary: Option<&'a str>,
        compressed_before_id: Option<i64>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let conversation_id = conversation_id.to_string();
            let title = title.map(str::to_string);
            let summary = summary.map(str::to_string);
            self.run_db(move |conn| {
                let tx = conn;
                if Self::projection_state(tx, &conversation_id)?.is_some() {
                    return Err(Self::managed_conversation_error(&conversation_id));
                }
                // Build dynamic UPDATE — only update fields that are Some
                let mut sets = Vec::new();
                let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

                if let Some(t) = title {
                    sets.push(format!("title = ?{}", params.len() + 1));
                    params.push(Box::new(t));
                }
                if let Some(s) = summary {
                    sets.push(format!("summary = ?{}", params.len() + 1));
                    params.push(Box::new(s));
                }
                if let Some(cbid) = compressed_before_id {
                    sets.push(format!("compressed_before_id = ?{}", params.len() + 1));
                    params.push(Box::new(cbid));
                }

                if sets.is_empty() {
                    return Ok(());
                }

                sets.push("updated_at = datetime('now', 'localtime')".to_string());
                params.push(Box::new(conversation_id));

                let sql = format!(
                    "UPDATE echo_agent_conversation SET {} WHERE conversation_id = ?{}",
                    sets.join(", "),
                    params.len()
                );

                let params_refs: Vec<&dyn rusqlite::types::ToSql> =
                    params.iter().map(|p| p.as_ref()).collect();

                tx.execute(&sql, params_refs.as_slice())
                    .map_err(|e| memory_io_error("failed to update conversation", e))?;

                Ok(())
            })
            .await
        })
    }

    fn delete_conversation<'a>(&'a self, conversation_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let conversation_id = conversation_id.to_string();
            self.run_db(move |conn| {
                let tx = conn;
                if Self::projection_state(tx, &conversation_id)?.is_some() {
                    return Err(Self::managed_conversation_error(&conversation_id));
                }
                tx.execute(
                    "DELETE FROM echo_agent_conversation WHERE conversation_id = ?1",
                    params![conversation_id],
                )
                .map_err(|e| memory_io_error("failed to delete conversation", e))?;

                Ok(())
            })
            .await
        })
    }

    fn save_messages<'a>(
        &'a self,
        conversation_id: &'a str,
        messages: &'a [StoredMessage],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let conversation_id = conversation_id.to_string();
            let messages = messages.to_vec();
            self.run_db(move |conn| {
                let tx = conn;
                if Self::projection_state(tx, &conversation_id)?.is_some() {
                    return Err(Self::managed_conversation_error(&conversation_id));
                }
                Self::replace_messages(tx, &conversation_id, &messages)?;

                tx.execute(
                    "UPDATE echo_agent_conversation
                 SET updated_at = datetime('now', 'localtime'),
                     compressed_before_id = CASE
                         WHEN compressed_before_id IS NULL THEN NULL
                         WHEN EXISTS (
                             SELECT 1 FROM echo_agent_message
                             WHERE conversation_id = ?1 AND id = compressed_before_id
                         ) THEN compressed_before_id
                         ELSE NULL
                     END
                 WHERE conversation_id = ?1",
                    params![conversation_id],
                )
                .map_err(|e| memory_io_error("failed to update conversation timestamp", e))?;

                Ok(())
            })
            .await
        })
    }

    fn get_messages<'a>(
        &'a self,
        conversation_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StoredMessage>>> {
        let conversation_id = conversation_id.to_string();
        Box::pin(async move {
            self.read_db(move |connection|{
            let mut statement=connection.prepare("SELECT m.id,m.conversation_id,m.role,m.content_id,m.attachments_content_id,m.tool_calls_content_id,m.tool_result_content_id,m.created_at,m.native_version_id,m.native_envelope_content_id FROM echo_agent_message m WHERE m.conversation_id=?1 AND EXISTS(SELECT 1 FROM echo_agent_conversation c LEFT JOIN echo_agent_conversation_projection p ON p.conversation_id=c.conversation_id WHERE c.conversation_id=m.conversation_id AND (p.lifecycle IS NULL OR p.lifecycle='live')) ORDER BY m.canonical_ordinal ASC").map_err(|e|memory_io_error("failed to prepare transcript read",e))?;
            let mut rows=statement.query(params![conversation_id]).map_err(|e|memory_io_error("failed to read transcript",e))?;
            let mut messages=Vec::new();
            while let Some(row)=rows.next().map_err(|e|memory_io_error("failed to read transcript row",e))? {messages.push(read_message(connection,row)?);}
            Ok(messages)
        }).await
        })
    }

    fn count_messages<'a>(&'a self, conversation_id: &'a str) -> BoxFuture<'a, Result<usize>> {
        Box::pin(async move {
            let conversation_id = conversation_id.to_string();
            self.read_db(move |conn| {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM echo_agent_message
                         WHERE conversation_id = ?1
                           AND EXISTS (
                               SELECT 1 FROM echo_agent_conversation c
                               LEFT JOIN echo_agent_conversation_projection p
                                 ON p.conversation_id = c.conversation_id
                               WHERE c.conversation_id = echo_agent_message.conversation_id
                                 AND (p.lifecycle IS NULL OR p.lifecycle = 'live')
                           )",
                        params![conversation_id],
                        |row| row.get(0),
                    )
                    .map_err(|e| memory_io_error("failed to count messages", e))?;
                usize::try_from(count).map_err(|_| {
                    echo_core::error::MemoryError::SerializationError(
                        "negative message count".to_string(),
                    )
                    .into()
                })
            })
            .await
        })
    }

    fn ensure_projection_epoch<'a>(
        &'a self,
        request: EnsureConversationProjectionRequest,
    ) -> BoxFuture<'a, Result<ConversationProjectionEpochReceipt>> {
        Box::pin(async move {
            let conversation_id = request.conversation.conversation_id.clone();
            if conversation_id.trim().is_empty() {
                return Err(MemoryError::SerializationError(
                    "managed conversation id must not be empty".to_string(),
                )
                .into());
            }
            let context = self.persistence_call_context;
            self.run_db(move |conn| {
                let tx=conn;
                if let Some(context) = context {
                    context.ensure_not_expired()?;
                }
                if let Some(mut state) = Self::projection_state(tx, &conversation_id)? {
                    if state.lifecycle == ConversationProjectionLifecycle::Live {
                        return Ok(ConversationProjectionEpochReceipt {
                            authority: state.authority(&conversation_id),
                            status: if request.expected_tombstone_epoch.is_some() {
                                ConversationProjectionEpochStatus::EpochConflict
                            } else {
                                ConversationProjectionEpochStatus::Existing
                            },
                        });
                    }
                    if request.expected_tombstone_epoch != Some(state.epoch) {
                        return Ok(ConversationProjectionEpochReceipt {
                            authority: state.authority(&conversation_id),
                            status: if request.expected_tombstone_epoch.is_none() {
                                ConversationProjectionEpochStatus::Tombstoned
                            } else {
                                ConversationProjectionEpochStatus::EpochConflict
                            },
                        });
                    }
                    let next_epoch = state
                        .epoch
                        .checked_add(1)
                        .filter(|epoch| *epoch <= MAX_PROJECTION_EPOCH)
                        .ok_or_else(|| {
                            MemoryError::ProjectionEpochExhausted(conversation_id.clone())
                        })?;
                    let next_revision = state.next_revision(&conversation_id)?;
                    tx.execute(
                        "UPDATE echo_agent_conversation
                         SET user_id = ?2, agent_type = ?3, title = ?4, summary = NULL,
                             compressed_before_id = NULL,
                             created_at = datetime('now', 'localtime'),
                             updated_at = datetime('now', 'localtime')
                         WHERE conversation_id = ?1",
                        params![
                            conversation_id,
                            request.conversation.user_id,
                            request.conversation.agent_type,
                            request.conversation.title,
                        ],
                    )
                    .map_err(|error| {
                        memory_io_error("failed to recreate managed conversation", error)
                    })?;
                    tx.execute("UPDATE echo_agent_transcript_projection_ordinal SET message_id=NULL WHERE conversation_id=?1",params![request.conversation.conversation_id]).map_err(|e|memory_io_error("failed to detach deleted ordinal ids",e))?;
                tx.execute(
                        "DELETE FROM echo_agent_message WHERE conversation_id = ?1",
                        params![conversation_id],
                    )
                    .map_err(|error| {
                        memory_io_error("failed to clear recreated conversation", error)
                    })?;
                    tx.execute(
                        "DELETE FROM echo_agent_transcript_projection_receipt WHERE conversation_id = ?1",
                        params![conversation_id],
                    )
                    .map_err(|error| {
                        memory_io_error("failed to clear old projection receipts", error)
                    })?;
                    tx.execute(
                        "DELETE FROM echo_agent_transcript_projection_ordinal WHERE conversation_id = ?1",
                        params![conversation_id],
                    )
                    .map_err(|error| {
                        memory_io_error("failed to clear old projection ordinals", error)
                    })?;
                    tx.execute(
                        "UPDATE echo_agent_conversation_projection
                         SET epoch = ?2, revision = ?3, lifecycle = 'live'
                         WHERE conversation_id = ?1",
                        params![
                            conversation_id,
                            Self::sqlite_u64(next_epoch, "epoch")?,
                            Self::sqlite_u64(next_revision, "revision")?,
                        ],
                    )
                    .map_err(|error| {
                        memory_io_error("failed to publish recreated projection epoch", error)
                    })?;
                    state.epoch = next_epoch;
                    state.revision = next_revision;
                    state.lifecycle = ConversationProjectionLifecycle::Live;
                    let authority = state.authority(&conversation_id);

                    return Ok(ConversationProjectionEpochReceipt {
                        authority,
                        status: ConversationProjectionEpochStatus::Recreated,
                    });
                }

                let exists = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM echo_agent_conversation WHERE conversation_id = ?1)",
                        params![conversation_id],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(|error| {
                        memory_io_error("failed to inspect legacy conversation", error)
                    })?;
                if request.expected_tombstone_epoch.is_some() {
                    let authority = SqliteProjectionState {
                        epoch: 1,
                        revision: 1,
                        lifecycle: ConversationProjectionLifecycle::Live,
                        retention_floor_epoch: 0,
                    }
                    .authority(&conversation_id);
                    return Ok(ConversationProjectionEpochReceipt {
                        authority,
                        status: ConversationProjectionEpochStatus::EpochConflict,
                    });
                }
                let status = if exists {
                    ConversationProjectionEpochStatus::AdoptedLegacy
                } else {
                    tx.execute(
                        "INSERT INTO echo_agent_conversation (conversation_id, user_id, agent_type, title)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![
                            conversation_id,
                            request.conversation.user_id,
                            request.conversation.agent_type,
                            request.conversation.title,
                        ],
                    )
                    .map_err(|error| {
                        memory_io_error("failed to create managed conversation", error)
                    })?;
                    ConversationProjectionEpochStatus::Created
                };
                tx.execute(
                    "INSERT INTO echo_agent_conversation_projection
                     (conversation_id, epoch, revision, lifecycle, retention_floor_epoch)
                     VALUES (?1, 1, 1, 'live', 0)",
                    params![conversation_id],
                )
                .map_err(|error| {
                    memory_io_error("failed to establish conversation projection", error)
                })?;
                let authority = SqliteProjectionState {
                    epoch: 1,
                    revision: 1,
                    lifecycle: ConversationProjectionLifecycle::Live,
                    retention_floor_epoch: 0,
                }
                .authority(&conversation_id);

                Ok(ConversationProjectionEpochReceipt { authority, status })
            })
            .await
        })
    }

    fn get_projection_authority<'a>(
        &'a self,
        conversation_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ConversationProjectionAuthority>>> {
        Box::pin(async move {
            let conversation_id = conversation_id.to_string();
            if conversation_id.trim().is_empty() {
                return Err(MemoryError::SerializationError(
                    "managed conversation id must not be empty".to_string(),
                )
                .into());
            }
            self.read_db(move |conn| {
                Ok(Self::projection_state(conn, &conversation_id)?
                    .map(|state| state.authority(&conversation_id)))
            })
            .await
        })
    }

    fn get_latest_managed_import<'a>(
        &'a self,
        conversation_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ManagedConversationImportLocator>>> {
        Box::pin(async move {
            let conversation_id = conversation_id.to_string();
            self.read_db(move |conn| {
                let state = Self::projection_state(conn, &conversation_id)?;
                let locator = Self::import_locator(conn, &conversation_id)?;
                Ok(match (state, locator) {
                    (Some(state), Some(locator))
                        if state.lifecycle == ConversationProjectionLifecycle::Live
                            && state.epoch == locator.applied_epoch =>
                    {
                        Some(locator)
                    }
                    _ => None,
                })
            })
            .await
        })
    }

    fn apply_transcript_projection<'a>(
        &'a self,
        batch: TranscriptProjectionBatch,
    ) -> BoxFuture<'a, Result<TranscriptProjectionApplyReceipt>> {
        Box::pin(async move {
            batch.validate()?;
            let context = self.persistence_call_context;
            self.run_db(move |conn| {
                Self::apply_transcript_projection_in_transaction(conn, batch, context)
            })
            .await
        })
    }

    fn import_managed_messages<'a>(
        &'a self,
        request: ManagedConversationImport,
    ) -> BoxFuture<'a, Result<TranscriptProjectionApplyReceipt>> {
        Box::pin(async move {
            request.validate()?;
            let import_digests = request
                .generation_id
                .as_deref()
                .map(|_| {
                    crate::memory::conversation::managed_import_projection_digests(
                        &request.conversation_id,
                        &request.messages,
                    )?;
                    request.ordinal_digests()
                })
                .transpose()?;
            let context = self.persistence_call_context;
            self.run_db(move |conn| {
                let tx=conn;
                if let Some(context) = context {
                    context.ensure_not_expired()?;
                }
                let state = Self::projection_state(tx, &request.conversation_id)?
                    .ok_or_else(|| Self::managed_conversation_error(&request.conversation_id))?;
                if let Some(mut receipt)=Self::lookup_projection_receipt::<TranscriptProjectionApplyReceipt>(tx,&request.conversation_id,&request.operation_id,&request.payload_digest)? {
                    receipt.status=TranscriptProjectionApplyStatus::AlreadyApplied;
                    return Ok(receipt);
                }
                let existing_operation = tx.query_row(
                    "SELECT payload_digest FROM echo_agent_transcript_projection_receipt
                     WHERE conversation_id = ?1 AND operation_id = ?2",
                    params![request.conversation_id, request.operation_id],
                    |row| row.get::<_, String>(0),
                );
                match existing_operation {
                    Ok(existing_digest) => {
                        let mut authority = state.authority(&request.conversation_id);
                        if existing_digest == request.payload_digest
                            && let Some(locator) =
                                Self::import_locator(tx, &request.conversation_id)?
                                    .filter(|locator| locator.matches(&request))
                        {
                            authority.epoch = locator.applied_epoch;
                            authority.revision = locator.applied_revision;
                        }
                        return Ok(TranscriptProjectionApplyReceipt {
                            operation_id: request.operation_id,
                            payload_digest: request.payload_digest.clone(),
                            authority,
                            status: if existing_digest == request.payload_digest {
                                TranscriptProjectionApplyStatus::AlreadyApplied
                            } else {
                                TranscriptProjectionApplyStatus::Conflict {
                                    current_epoch: state.epoch,
                                    current_revision: state.revision,
                                    kind: TranscriptProjectionConflictKind::OperationIdentity,
                                }
                            },
                        });
                    }
                    Err(rusqlite::Error::QueryReturnedNoRows) => {}
                    Err(error) => {
                        return Err(memory_io_error(
                            "failed to query managed import receipt",
                            error,
                        )
                        .into());
                    }
                }
                if state.epoch != request.expected_epoch
                    || state.lifecycle != ConversationProjectionLifecycle::Live
                {
                    return Ok(TranscriptProjectionApplyReceipt {
                        operation_id: request.operation_id,
                        payload_digest: request.payload_digest,
                        authority: state.authority(&request.conversation_id),
                        status: TranscriptProjectionApplyStatus::Fenced {
                            current_epoch: state.epoch,
                            lifecycle: state.lifecycle,
                        },
                    });
                }
                if state.revision != request.expected_revision {
                    return Ok(TranscriptProjectionApplyReceipt {
                        operation_id: request.operation_id,
                        payload_digest: request.payload_digest,
                        authority: state.authority(&request.conversation_id),
                        status: TranscriptProjectionApplyStatus::Conflict {
                            current_epoch: state.epoch,
                            current_revision: state.revision,
                            kind: TranscriptProjectionConflictKind::Revision,
                        },
                    });
                }

                let next_epoch = state
                    .epoch
                    .checked_add(1)
                    .filter(|epoch| *epoch <= MAX_PROJECTION_EPOCH)
                    .ok_or_else(|| {
                        MemoryError::ProjectionEpochExhausted(request.conversation_id.clone())
                    })?;
                let next_revision = state.next_revision(&request.conversation_id)?;
                let applied_authority = SqliteProjectionState {
                    epoch: next_epoch,
                    revision: next_revision,
                    ..state
                }
                .authority(&request.conversation_id);
                let locator =
                    ManagedConversationImportLocator::from_applied(&request, &applied_authority)?;
                Self::replace_messages(tx, &request.conversation_id, &request.messages)?;
                tx.execute(
                    "DELETE FROM echo_agent_transcript_projection_receipt WHERE conversation_id = ?1",
                    params![request.conversation_id],
                )
                .map_err(|error| {
                    memory_io_error("failed to clear pre-import projection receipts", error)
                })?;
                tx.execute(
                    "DELETE FROM echo_agent_transcript_projection_ordinal WHERE conversation_id = ?1",
                    params![request.conversation_id],
                )
                .map_err(|error| {
                    memory_io_error("failed to clear pre-import projection ordinals", error)
                })?;
                tx.execute(
                    "DELETE FROM echo_agent_managed_import_locator WHERE conversation_id = ?1",
                    params![request.conversation_id],
                )
                .map_err(|error| memory_io_error("failed to clear pre-import locator", error))?;
                if let Some(locator) = locator {
                    tx.execute(
                        "INSERT INTO echo_agent_managed_import_locator (conversation_id, locator_json)
                         VALUES (?1, ?2)",
                        params![request.conversation_id, serde_json::to_string(&locator)?,],
                    )
                    .map_err(|error| {
                        memory_io_error("failed to record managed import locator", error)
                    })?;
                }
                if let (Some(generation_id), Some(digests)) =
                    (&request.generation_id, import_digests)
                {
                    for (ordinal, digest) in digests.into_iter().enumerate() {
                        let ordinal = u64::try_from(ordinal).map_err(|_| {
                            MemoryError::SerializationError(
                                "managed import ordinal capacity exhausted".to_string(),
                            )
                        })?;
                        tx.execute(
                            "INSERT INTO echo_agent_transcript_projection_ordinal
                             (conversation_id, generation_id, ordinal, digest, epoch)
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![
                                request.conversation_id,
                                generation_id,
                                Self::sqlite_u64(ordinal, "ordinal")?,
                                digest,
                                Self::sqlite_u64(next_epoch,"epoch")?,
                            ],
                        )
                        .map_err(|error| {
                            memory_io_error("failed to seed managed import ordinal", error)
                        })?;
                    }
                }

                tx.execute(
                    "UPDATE echo_agent_conversation_projection SET epoch = ?2, revision = ?3
                     WHERE conversation_id = ?1",
                    params![
                        request.conversation_id,
                        Self::sqlite_u64(next_epoch, "epoch")?,
                        Self::sqlite_u64(next_revision, "revision")?,
                    ],
                )
                .map_err(|error| {
                    memory_io_error("failed to advance managed import revision", error)
                })?;
                tx.execute(
                    "UPDATE echo_agent_conversation
                     SET updated_at = datetime('now', 'localtime'), summary = NULL,
                         compressed_before_id = NULL
                     WHERE conversation_id = ?1",
                    params![request.conversation_id],
                )
                .map_err(|error| memory_io_error("failed to touch managed import", error))?;
                let receipt = TranscriptProjectionApplyReceipt {
                    operation_id: request.operation_id,
                    payload_digest: request.payload_digest,
                    authority: applied_authority,
                    status: TranscriptProjectionApplyStatus::Applied,
                };
                Self::record_projection_receipt(tx,&receipt.authority,&receipt.operation_id,&receipt.payload_digest,&receipt)?;

                Ok(receipt)
            })
            .await
        })
    }

    fn update_managed_conversation<'a>(
        &'a self,
        request: ManagedConversationMetadataUpdate,
    ) -> BoxFuture<'a, Result<ManagedConversationMetadataUpdateReceipt>> {
        Box::pin(async move {
            request.validate()?;
            let context = self.persistence_call_context;
            self.run_db(move |conn| {
                let tx=conn;
                if let Some(context) = context {
                    context.ensure_not_expired()?;
                }
                let state = Self::projection_state(tx, &request.conversation_id)?
                    .ok_or_else(|| Self::managed_conversation_error(&request.conversation_id))?;
                if let Some(mut receipt)=Self::lookup_projection_receipt::<ManagedConversationMetadataUpdateReceipt>(tx,&request.conversation_id,&request.operation_id,&request.payload_digest)? {
                    receipt.status=ManagedConversationMetadataUpdateStatus::AlreadyUpdated;
                    return Ok(receipt);
                }
                let existing_operation = tx.query_row(
                    "SELECT payload_digest FROM echo_agent_transcript_projection_receipt
                     WHERE conversation_id = ?1 AND operation_id = ?2",
                    params![request.conversation_id, request.operation_id],
                    |row| row.get::<_, String>(0),
                );
                match existing_operation {
                    Ok(existing_digest) => {
                        return Ok(ManagedConversationMetadataUpdateReceipt {
                            operation_id: request.operation_id,
                            payload_digest: request.payload_digest.clone(),
                            authority: state.authority(&request.conversation_id),
                            status: if existing_digest == request.payload_digest {
                                ManagedConversationMetadataUpdateStatus::AlreadyUpdated
                            } else {
                                ManagedConversationMetadataUpdateStatus::IdentityConflict
                            },
                        });
                    }
                    Err(rusqlite::Error::QueryReturnedNoRows) => {}
                    Err(error) => {
                        return Err(memory_io_error(
                            "failed to query managed metadata receipt",
                            error,
                        )
                        .into());
                    }
                }
                if state.epoch != request.expected_epoch
                    || state.lifecycle != ConversationProjectionLifecycle::Live
                {
                    return Ok(ManagedConversationMetadataUpdateReceipt {
                        operation_id: request.operation_id,
                        payload_digest: request.payload_digest,
                        authority: state.authority(&request.conversation_id),
                        status: ManagedConversationMetadataUpdateStatus::EpochConflict,
                    });
                }
                if state.revision != request.expected_revision {
                    return Ok(ManagedConversationMetadataUpdateReceipt {
                        operation_id: request.operation_id,
                        payload_digest: request.payload_digest,
                        authority: state.authority(&request.conversation_id),
                        status: ManagedConversationMetadataUpdateStatus::RevisionConflict,
                    });
                }
                if let Some(compressed_before_id) = request.compressed_before_id {
                    let boundary_exists = tx
                        .query_row(
                            "SELECT EXISTS(
                                SELECT 1 FROM echo_agent_message
                                WHERE conversation_id = ?1 AND id = ?2
                            )",
                            params![request.conversation_id, compressed_before_id],
                            |row| row.get::<_, bool>(0),
                        )
                        .map_err(|error| {
                            memory_io_error("failed to validate compression boundary", error)
                        })?;
                    if !boundary_exists {
                        return Err(MemoryError::NotFound(format!(
                            "conversation compression boundary: {compressed_before_id}"
                        ))
                        .into());
                    }
                }

                let mut sets = Vec::new();
                let mut values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
                if let Some(title) = request.title.as_ref() {
                    sets.push(format!("title = ?{}", values.len() + 1));
                    values.push(Box::new(title.clone()));
                }
                if let Some(summary) = request.summary.as_ref() {
                    sets.push(format!("summary = ?{}", values.len() + 1));
                    values.push(Box::new(summary.clone()));
                }
                if let Some(compressed_before_id) = request.compressed_before_id {
                    sets.push(format!("compressed_before_id = ?{}", values.len() + 1));
                    values.push(Box::new(compressed_before_id));
                }
                sets.push("updated_at = datetime('now', 'localtime')".to_string());
                values.push(Box::new(request.conversation_id.clone()));
                let sql = format!(
                    "UPDATE echo_agent_conversation SET {} WHERE conversation_id = ?{}",
                    sets.join(", "),
                    values.len()
                );
                let value_refs = values
                    .iter()
                    .map(|value| value.as_ref())
                    .collect::<Vec<&dyn rusqlite::types::ToSql>>();
                tx.execute(&sql, value_refs.as_slice()).map_err(|error| {
                    memory_io_error("failed to update managed conversation metadata", error)
                })?;

                let next_revision = state.next_revision(&request.conversation_id)?;
                tx.execute(
                    "UPDATE echo_agent_conversation_projection SET revision = ?2 WHERE conversation_id = ?1",
                    params![
                        request.conversation_id,
                        Self::sqlite_u64(next_revision, "revision")?
                    ],
                )
                .map_err(|error| {
                    memory_io_error("failed to advance managed metadata revision", error)
                })?;
                let receipt = ManagedConversationMetadataUpdateReceipt {
                    operation_id: request.operation_id,
                    payload_digest: request.payload_digest,
                    authority: SqliteProjectionState {
                        revision: next_revision,
                        ..state
                    }
                    .authority(&request.conversation_id),
                    status: ManagedConversationMetadataUpdateStatus::Updated,
                };
                Self::record_projection_receipt(tx,&receipt.authority,&receipt.operation_id,&receipt.payload_digest,&receipt)?;

                Ok(receipt)
            })
            .await
        })
    }

    fn delete_managed_conversation<'a>(
        &'a self,
        request: ManagedConversationDelete,
    ) -> BoxFuture<'a, Result<ManagedConversationDeleteReceipt>> {
        Box::pin(async move {
            request.validate()?;
            let context = self.persistence_call_context;
            self.run_db(move |conn| {
                let tx=conn;
                if let Some(context) = context {
                    context.ensure_not_expired()?;
                }
                let state = Self::projection_state(tx, &request.conversation_id)?
                    .ok_or_else(|| Self::managed_conversation_error(&request.conversation_id))?;
                let existing_receipt = tx.query_row(
                    "SELECT payload_digest, deleted_epoch
                     FROM echo_agent_managed_conversation_delete_receipt
                     WHERE conversation_id = ?1 AND operation_id = ?2",
                    params![request.conversation_id, request.operation_id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                );
                match existing_receipt {
                    Ok((payload_digest, deleted_epoch)) => {
                        return Ok(ManagedConversationDeleteReceipt {
                            operation_id: request.operation_id,
                            payload_digest: payload_digest.clone(),
                            deleted_epoch: u64::try_from(deleted_epoch).map_err(|_| {
                                MemoryError::SerializationError(
                                    "managed delete receipt epoch is negative".to_string(),
                                )
                            })?,
                            retention_floor_epoch: state.retention_floor_epoch,
                            status: if payload_digest == request.payload_digest {
                                ManagedConversationDeleteStatus::AlreadyDeleted
                            } else {
                                ManagedConversationDeleteStatus::IdentityConflict
                            },
                        });
                    }
                    Err(rusqlite::Error::QueryReturnedNoRows) => {}
                    Err(error) => {
                        return Err(memory_io_error(
                            "failed to query managed delete receipt",
                            error,
                        )
                        .into());
                    }
                }
                if request.expected_epoch <= state.retention_floor_epoch {
                    return Ok(ManagedConversationDeleteReceipt {
                        operation_id: request.operation_id,
                        payload_digest: request.payload_digest,
                        deleted_epoch: request.expected_epoch,
                        retention_floor_epoch: state.retention_floor_epoch,
                        status: ManagedConversationDeleteStatus::ReceiptExpired,
                    });
                }
                if state.epoch != request.expected_epoch
                    || state.lifecycle != ConversationProjectionLifecycle::Live
                {
                    return Ok(ManagedConversationDeleteReceipt {
                        operation_id: request.operation_id,
                        payload_digest: request.payload_digest,
                        deleted_epoch: request.expected_epoch,
                        retention_floor_epoch: state.retention_floor_epoch,
                        status: ManagedConversationDeleteStatus::EpochConflict,
                    });
                }

                let next_revision = state.next_revision(&request.conversation_id)?;
                tx.execute("UPDATE echo_agent_transcript_projection_ordinal SET message_id=NULL WHERE conversation_id=?1",params![request.conversation_id]).map_err(|e|memory_io_error("failed to detach deleted ordinal ids",e))?;
                tx.execute(
                    "DELETE FROM echo_agent_message WHERE conversation_id = ?1",
                    params![request.conversation_id],
                )
                .map_err(|error| memory_io_error("failed to clear deleted transcript", error))?;
                tx.execute(
                    "DELETE FROM echo_agent_transcript_projection_receipt WHERE conversation_id = ?1",
                    params![request.conversation_id],
                )
                .map_err(|error| {
                    memory_io_error("failed to clear deleted projection receipts", error)
                })?;
                tx.execute(
                    "DELETE FROM echo_agent_transcript_projection_ordinal WHERE conversation_id = ?1",
                    params![request.conversation_id],
                )
                .map_err(|error| {
                    memory_io_error("failed to clear deleted projection ordinals", error)
                })?;
                tx.execute(
                    "INSERT INTO echo_agent_managed_conversation_delete_receipt
                     (conversation_id, operation_id, payload_digest, deleted_epoch, receipt_json)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        request.conversation_id,
                        request.operation_id,
                        request.payload_digest,
                        Self::sqlite_u64(request.expected_epoch, "delete epoch")?,
                        serde_json::to_string(&ManagedConversationDeleteReceipt{operation_id:request.operation_id.clone(),payload_digest:request.payload_digest.clone(),deleted_epoch:request.expected_epoch,retention_floor_epoch:state.retention_floor_epoch,status:ManagedConversationDeleteStatus::Deleted})?,
                    ],
                )
                .map_err(|error| memory_io_error("failed to record managed delete", error))?;

                let receipt_count = tx
                    .query_row(
                        "SELECT COUNT(*) FROM echo_agent_managed_conversation_delete_receipt
                         WHERE conversation_id = ?1",
                        params![request.conversation_id],
                        |row| row.get::<_, i64>(0),
                    )
                    .map_err(|error| {
                        memory_io_error("failed to count managed delete receipts", error)
                    })?;
                let mut retention_floor_epoch = state.retention_floor_epoch;
                if receipt_count > DELETE_RECEIPT_RETENTION {
                    let excess = receipt_count.saturating_sub(DELETE_RECEIPT_RETENTION);
                    let expired = {
                        let mut statement = tx
                            .prepare(
                                "SELECT operation_id, deleted_epoch
                                 FROM echo_agent_managed_conversation_delete_receipt
                                 WHERE conversation_id = ?1
                                 ORDER BY deleted_epoch ASC
                                 LIMIT ?2",
                            )
                            .map_err(|error| {
                                memory_io_error("failed to prepare delete receipt retention", error)
                            })?;
                        let rows = statement
                            .query_map(params![request.conversation_id, excess], |row| {
                                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                            })
                            .map_err(|error| {
                                memory_io_error("failed to query expired delete receipts", error)
                            })?;
                        let mut expired = Vec::new();
                        for row in rows {
                            expired.push(row.map_err(|error| {
                                memory_io_error("failed to read expired delete receipt", error)
                            })?);
                        }
                        expired
                    };
                    for (operation_id, deleted_epoch) in expired {
                        tx.execute(
                            "DELETE FROM echo_agent_managed_conversation_delete_receipt
                             WHERE conversation_id = ?1 AND operation_id = ?2",
                            params![request.conversation_id, operation_id],
                        )
                        .map_err(|error| {
                            memory_io_error("failed to expire managed delete receipt", error)
                        })?;
                        let deleted_epoch = u64::try_from(deleted_epoch).map_err(|_| {
                            MemoryError::SerializationError(
                                "expired delete receipt epoch is negative".to_string(),
                            )
                        })?;
                        retention_floor_epoch = retention_floor_epoch.max(deleted_epoch);
                    }
                }
                tx.execute(
                    "UPDATE echo_agent_conversation_projection
                     SET revision = ?2, lifecycle = 'deleted', retention_floor_epoch = ?3
                     WHERE conversation_id = ?1",
                    params![
                        request.conversation_id,
                        Self::sqlite_u64(next_revision, "revision")?,
                        Self::sqlite_u64(retention_floor_epoch, "retention floor")?,
                    ],
                )
                .map_err(|error| {
                    memory_io_error("failed to publish managed delete fence", error)
                })?;
                tx.execute(
                    "UPDATE echo_agent_conversation
                     SET summary = NULL, compressed_before_id = NULL,
                         updated_at = datetime('now', 'localtime')
                     WHERE conversation_id = ?1",
                    params![request.conversation_id],
                )
                .map_err(|error| memory_io_error("failed to touch deleted conversation", error))?;
                let receipt = ManagedConversationDeleteReceipt {
                    operation_id: request.operation_id,
                    payload_digest: request.payload_digest,
                    deleted_epoch: request.expected_epoch,
                    retention_floor_epoch,
                    status: ManagedConversationDeleteStatus::Deleted,
                };
                tx.execute("UPDATE echo_agent_managed_conversation_delete_receipt SET receipt_json=?3 WHERE conversation_id=?1 AND operation_id=?2",params![request.conversation_id,receipt.operation_id,serde_json::to_string(&receipt)?]).map_err(|e|memory_io_error("failed to finalize delete receipt",e))?;

                Ok(receipt)
            })
            .await
        })
    }

    fn search_conversations<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<ConversationMeta>>> {
        self.search_conversations_with_count(query, limit, true)
    }

    fn search_conversation_summaries<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<ConversationMeta>>> {
        self.search_conversations_with_count(query, limit, false)
    }

    fn ensure_conversation<'a>(
        &'a self,
        conv: NewConversation,
    ) -> BoxFuture<'a, Result<Conversation>> {
        Box::pin(async move {
            self.run_db(move |conn| {
                let tx=conn;
                if Self::projection_state(tx, &conv.conversation_id)?.is_some() {
                    return Err(Self::managed_conversation_error(&conv.conversation_id));
                }
                let existing = tx.query_row(
                    "SELECT id, conversation_id, user_id, agent_type, title, summary,
                        compressed_before_id, created_at, updated_at
                     FROM echo_agent_conversation WHERE conversation_id = ?1",
                    params![conv.conversation_id],
                    |row| {
                        Ok(Conversation {
                            id: row.get(0)?,
                            conversation_id: row.get(1)?,
                            user_id: row.get(2)?,
                            agent_type: row.get(3)?,
                            title: row.get(4)?,
                            summary: row.get(5)?,
                            compressed_before_id: row.get(6)?,
                            created_at: row.get(7)?,
                            updated_at: row.get(8)?,
                        })
                    },
                );
                match existing {
                    Ok(existing) => return Ok(existing),
                    Err(rusqlite::Error::QueryReturnedNoRows) => {}
                    Err(error) => {
                        return Err(
                            memory_io_error("failed to query ensured conversation", error).into(),
                        );
                    }
                }
                tx.execute(
                    "INSERT INTO echo_agent_conversation (conversation_id, user_id, agent_type, title)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        conv.conversation_id,
                        conv.user_id,
                        conv.agent_type,
                        conv.title
                    ],
                )
                .map_err(|error| memory_io_error("failed to ensure conversation", error))?;
                let id = tx.last_insert_rowid();
                let created = tx
                    .query_row(
                        "SELECT id, conversation_id, user_id, agent_type, title, summary,
                            compressed_before_id, created_at, updated_at
                         FROM echo_agent_conversation WHERE id = ?1",
                        params![id],
                        |row| {
                            Ok(Conversation {
                                id: row.get(0)?,
                                conversation_id: row.get(1)?,
                                user_id: row.get(2)?,
                                agent_type: row.get(3)?,
                                title: row.get(4)?,
                                summary: row.get(5)?,
                                compressed_before_id: row.get(6)?,
                                created_at: row.get(7)?,
                                updated_at: row.get(8)?,
                            })
                        },
                    )
                    .map_err(|error| {
                        memory_io_error("failed to query ensured conversation", error)
                    })?;

                Ok(created)
            })
            .await
        })
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn parts_search_reads_original_text_resource_fields_and_preserves_projection_overrides()
    -> Result<()> {
        use echo_core::llm::types::{
            ContentPart, ImageUrl, LinkedResource, Message, MessageContent,
        };
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "parts-search",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database.clone())?;
        let mut native = Message::user("unused".into());
        native.content = MessageContent::Parts(vec![
            ContentPart::Text {
                text: "bounded-user-text🚀".into(),
            },
            ContentPart::Text {
                text: "hello".into(),
            },
            ContentPart::ImageUrl {
                image_url: ImageUrl {
                    url: format!("image-only-secret{}", "A".repeat(5 * 1024 * 1024)),
                    detail: None,
                },
            },
            ContentPart::File {
                name: "file-only-secret".into(),
                content: "file-body-only-secret".into(),
            },
            ContentPart::Text {
                text: "world".into(),
            },
            ContentPart::ResourceLink {
                resource: Box::new(LinkedResource {
                    annotations: Some(serde_json::json!({"nested": ["annotation-hit"]})),
                    description: Some("resource-description-hit".into()),
                    mime_type: Some("resource-mime-hit".into()),
                    name: "lookup-resource-name".into(),
                    size: Some(i64::MAX),
                    title: Some("resource-title-hit".into()),
                    uri: "opaque-resource-uri".into(),
                    meta: Some(serde_json::json!({"opaque": "opaque-meta-hit"})),
                }),
            },
        ]);
        for (id, projection) in [
            ("canonical-parts", None),
            (
                "override-parts",
                Some(Some("custom-visible-override".to_string())),
            ),
            ("absent-parts", Some(None)),
            ("empty-parts", Some(Some(String::new()))),
        ] {
            store.create_conversation(new_conversation(id)).await?;
            let mut row = crate::memory::project_message(id, &native)?;
            if let Some(projection) = projection {
                row.content = projection;
            }
            store.save_messages(id, &[row]).await?;
        }
        for query in [
            "bounded-user-text",
            "lookup-resource-name",
            "resource-description-hit",
            "resource-mime-hit",
            "resource-title-hit",
            "opaque-resource-uri",
            "opaque-meta-hit",
            "annotation-hit",
            "helloworld",
            "world[Linked resource]",
        ] {
            let results = store.search_conversations(query, 20).await?;
            assert_eq!(
                results
                    .iter()
                    .map(|row| row.conversation_id.as_str())
                    .collect::<Vec<_>>(),
                vec!["canonical-parts"],
                "query {query}"
            );
        }
        let results = store
            .search_conversations("custom-visible-override", 20)
            .await?;
        assert_eq!(
            results
                .iter()
                .map(|row| row.conversation_id.as_str())
                .collect::<Vec<_>>(),
            vec!["override-parts"]
        );
        for query in [
            "image-only-secret",
            "file-only-secret",
            "file-body-only-secret",
            "message-content-parts-references",
            "kind",
        ] {
            assert!(
                store.search_conversations(query, 20).await?.is_empty(),
                "non-text candidate {query} must not masquerade as projected text"
            );
        }
        // The search path reads the selected typed text/resource leaves, not a
        // full Message or an unrelated 5 MiB image payload.
        database.transaction(None, |connection| {
            connection.execute("UPDATE echo_agent_content_blob SET payload=zeroblob(byte_length) WHERE byte_length>1048576", []).map_err(|error| memory_io_error("damage unselected large image", error))?;
            Ok(())
        }).await?;
        assert_eq!(
            store
                .search_conversations("bounded-user-text", 20)
                .await?
                .len(),
            1
        );
        assert!(store.get_messages("canonical-parts").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn parts_search_applies_limit_after_concatenation_and_keeps_complete_result_prefixes()
    -> Result<()> {
        use echo_core::llm::types::{ContentPart, Message, MessageContent};
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "parts-concat-search",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database.clone())?;
        let mut native = Message::user("unused".into());
        native.content = MessageContent::Parts(vec![
            ContentPart::Text {
                text: "hello".into(),
            },
            ContentPart::Text {
                text: "world".into(),
            },
        ]);
        for (index, id) in [
            "concat-old",
            "concat-new",
            "override-none",
            "override-empty",
            "override-text",
            "false-newest",
        ]
        .into_iter()
        .enumerate()
        {
            store.create_conversation(new_conversation(id)).await?;
            let mut row = crate::memory::project_message(id, &native)?;
            match id {
                "override-none" => row.content = None,
                "override-empty" => row.content = Some(String::new()),
                "override-text" => row.content = Some("custom-only-projection".into()),
                "false-newest" => {
                    let mut other = native.clone();
                    other.content = MessageContent::Parts(vec![
                        ContentPart::Text {
                            text: "hello".into(),
                        },
                        ContentPart::Text {
                            text: "other".into(),
                        },
                    ]);
                    row = crate::memory::project_message(id, &other)?;
                }
                _ => {}
            }
            store.save_messages(id, &[row]).await?;
            let id = id.to_string();
            database.transaction(None, move |connection| {
                connection.execute("UPDATE echo_agent_conversation SET updated_at=?2 WHERE conversation_id=?1", params![id, format!("2026-11-15T00:00:{index:02}")]).map_err(|error| memory_io_error("order concatenated-search candidates", error))?;
                Ok(())
            }).await?;
        }
        let all = store.search_conversations("helloworld", 20).await?;
        let all_ids = all
            .iter()
            .map(|row| row.conversation_id.clone())
            .collect::<Vec<_>>();
        assert_eq!(all_ids, vec!["concat-new", "concat-old"]);
        for limit in [0, 1, 2, 3, 20] {
            let page = store.search_conversations("helloworld", limit).await?;
            assert_eq!(
                page.iter()
                    .map(|row| row.conversation_id.clone())
                    .collect::<Vec<_>>(),
                all_ids[..limit.min(all_ids.len())],
                "limit {limit} applies after original text matching"
            );
        }
        assert_eq!(
            store
                .search_conversations("custom-only-projection", 1)
                .await?
                .first()
                .map(|row| row.conversation_id.as_str()),
            Some("override-text")
        );
        Ok(())
    }

    fn native_header_block(sequence: u64, body: &str) -> echo_core::agent::AssistantMessageBlock {
        echo_core::agent::AssistantMessageBlock {
            provider_source: None,
            block_id: format!("block-{sequence}"),
            request_id: "native-header-request".into(),
            sequence,
            phase: echo_core::agent::AssistantPhase::FinalAnswer,
            delta: body.into(),
            complete: true,
            provider: Some("fixture-provider".into()),
            reasoning: Some(echo_core::llm::types::ReasoningBlock::Signed {
                thinking: String::new(),
                signature: "签名🙂".into(),
            }),
        }
    }

    #[tokio::test]
    async fn native_part_headers_preserve_order_digest_scope_and_lazy_bodies() -> Result<()> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "native-header-test",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database.clone())?;
        store
            .create_conversation(new_conversation("native-parts"))
            .await?;
        let blocks = (0..40)
            .map(|i| {
                let mut block =
                    native_header_block(u64::MAX - i, &"中文🙂 native body ".repeat(4096));
                block.block_id = "shared-block".into();
                block
            })
            .collect::<Vec<_>>();
        let mut native = echo_core::llm::types::Message::assistant("candidate".into());
        native.assistant_blocks = Some(blocks.clone());
        native.approved_assistant_blocks = Some(blocks.clone());
        let mut stored = crate::memory::project_message("native-parts", &native)?;
        stored.id = Some(9_007_199_254_740_993);
        store.save_messages("native-parts", &[stored]).await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))?;
        let page = store
            .get_history_page(
                context,
                history_request("native-parts", None, None, 5, 65536),
            )
            .await?;
        let info = page
            .message_info
            .get("9007199254740993")
            .ok_or_else(|| MemoryError::NotFound("native info".into()))?;
        let view = info
            .native_manifest
            .as_ref()
            .and_then(|manifest| manifest.approved.as_ref())
            .ok_or_else(|| MemoryError::NotFound("approved view".into()))?;
        let first = store
            .get_history_part_page(
                context,
                StoreHistoryPartPageRequest {
                    conversation_id: "native-parts".into(),
                    snapshot: page.snapshot.snapshot_id.clone(),
                    view_reference: view.reference.clone(),
                    after: None,
                    limit: 2,
                    byte_budget: 8192,
                },
            )
            .await?;
        assert!(!view.sources_complete);
        assert_eq!(view.sources[0].first_sequence, (u64::MAX - 15).to_string());
        assert_eq!(view.sources[0].last_sequence, u64::MAX.to_string());
        assert_eq!(first.message_id, "9007199254740993");
        assert_eq!(first.block_count, "40");
        assert_eq!(first.items.len(), 2);
        assert!(first.has_more);
        assert!(serde_json::to_vec(&first)?.len() <= 8192);
        let version = first.version_id.clone();
        let plans = database
            .read(None, move |connection| {
                let sql = format!("EXPLAIN QUERY PLAN {}", history::PART_HEADERS_SQL);
                let mut statement = connection
                    .prepare(&sql)
                    .map_err(|e| memory_io_error("explain bounded native part query", e))?;
                [-1_i64, 31]
                    .into_iter()
                    .map(|after| -> Result<Vec<String>> {
                        Ok(statement
                            .query_map(params![version, "approved", after, 3], |row| {
                                row.get::<_, String>(3)
                            })
                            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
                            .map_err(|e| memory_io_error("read native part query plan", e))?)
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .await?;
        for plan in plans {
            eprintln!("native part query plan: {plan:?}");
            assert!(plan.iter().any(|step| {
                step.contains("SEARCH r")
                    && step.contains("version_id=?")
                    && step.contains("view_kind=?")
                    && step.contains("position>?")
            }));
            assert!(
                plan.iter()
                    .all(|step| { !step.contains("SCAN r") && !step.contains("USE TEMP B-TREE") })
            );
        }
        let mut body = String::new();
        let mut body_cursor = None;
        loop {
            let chunk = store
                .read_history_content(
                    context,
                    StoreHistoryContentRequest {
                        conversation_id: "native-parts".into(),
                        snapshot: page.snapshot.snapshot_id.clone(),
                        reference: first.items[0].delta.reference.clone(),
                        cursor: body_cursor.clone(),
                        limit: 4097,
                    },
                )
                .await?;
            assert_eq!(
                chunk.bytes,
                u64::try_from(blocks[0].delta.len())
                    .map_err(|e| MemoryError::SerializationError(e.to_string()))?
            );
            body.push_str(&chunk.content);
            if chunk.complete {
                assert!(chunk.next_cursor.is_none());
                break;
            }
            assert_ne!(chunk.next_cursor, body_cursor);
            body_cursor = chunk.next_cursor;
        }
        assert_eq!(body, blocks[0].delta);
        for (index, item) in first.items.iter().enumerate() {
            assert_eq!(item.position, index.to_string());
            assert_eq!(item.sequence, blocks[index].sequence.to_string());
            assert!(item.reasoning_present);
            assert!(matches!(item.provider_source, StoreHistoryField::Absent));
            assert_eq!(
                item.publication_digest.encoding,
                "assistant-block-canonical-v1"
            );
            assert_eq!(item.publication_digest.algorithm, "sha256");
            let expected = format!(
                "{:x}",
                sha2::Sha256::digest(
                    echo_core::utils::canonical_json::canonical_json_bytes(&blocks[index])
                        .map_err(|e| MemoryError::SerializationError(e.to_string()))?
                )
            );
            assert_eq!(item.publication_digest.hex, expected);
            let raw = format!(
                "{:x}",
                sha2::Sha256::digest(serde_json::to_vec(&blocks[index])?)
            );
            assert_ne!(raw, expected);
            assert!(item.delta.bytes.is_some_and(|bytes| bytes > 65536));
        }
        let mut positions = first
            .items
            .iter()
            .map(|item| item.position.clone())
            .collect::<Vec<_>>();
        let mut after = first.next_after;
        while let Some(cursor) = after {
            let next = store
                .get_history_part_page(
                    context,
                    StoreHistoryPartPageRequest {
                        conversation_id: "native-parts".into(),
                        snapshot: page.snapshot.snapshot_id.clone(),
                        view_reference: view.reference.clone(),
                        after: Some(cursor),
                        limit: 7,
                        byte_budget: 16384,
                    },
                )
                .await?;
            positions.extend(next.items.into_iter().map(|item| item.position));
            after = next.next_after;
        }
        assert_eq!(
            positions,
            (0..40).map(|i| i.to_string()).collect::<Vec<_>>()
        );
        assert!(
            store
                .get_history_part_page(
                    context,
                    StoreHistoryPartPageRequest {
                        conversation_id: "other".into(),
                        snapshot: page.snapshot.snapshot_id.clone(),
                        view_reference: view.reference.clone(),
                        after: None,
                        limit: 2,
                        byte_budget: 8192
                    }
                )
                .await
                .is_err()
        );
        // A body-integrity failure must not force header reads to hydrate it.
        database.transaction(None,|connection| {
            connection.execute("UPDATE echo_agent_content_blob SET payload=zeroblob(byte_length) WHERE content_id IN(SELECT delta_content_id FROM echo_agent_output_delta)",[]).map_err(|e|MemoryError::IoError(e.to_string()))?;Ok(())
        }).await?;
        let header_only = store
            .get_history_part_page(
                context,
                StoreHistoryPartPageRequest {
                    conversation_id: "native-parts".into(),
                    snapshot: page.snapshot.snapshot_id.clone(),
                    view_reference: view.reference.clone(),
                    after: None,
                    limit: 1,
                    byte_budget: 8192,
                },
            )
            .await?;
        assert_eq!(header_only.items.len(), 1);
        assert!(
            database
                .read(None, move |connection| crate::sqlite::load_message(
                    connection,
                    &first.version_id
                ))
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_part_headers_keep_absent_and_empty_approved_views_distinct() -> Result<()> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "native-empty-test",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database)?;
        store
            .create_conversation(new_conversation("native-empty"))
            .await?;
        let mut absent = echo_core::llm::types::Message::assistant("candidate".into());
        absent.assistant_blocks = Some(vec![native_header_block(1, "raw")]);
        let mut empty = absent.clone();
        empty.approved_assistant_blocks = Some(Vec::new());
        store
            .save_messages(
                "native-empty",
                &[
                    crate::memory::project_message("native-empty", &absent)?,
                    crate::memory::project_message("native-empty", &empty)?,
                ],
            )
            .await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(10))?;
        let page = store
            .get_history_page(
                context,
                history_request("native-empty", None, None, 5, 65536),
            )
            .await?;
        let first_id = page.messages[0]
            .id
            .ok_or_else(|| MemoryError::NotFound("first id".into()))?
            .to_string();
        let second_id = page.messages[1]
            .id
            .ok_or_else(|| MemoryError::NotFound("second id".into()))?
            .to_string();
        assert!(
            page.message_info[&first_id]
                .native_manifest
                .as_ref()
                .and_then(|m| m.approved.as_ref())
                .is_none()
        );
        let view = page.message_info[&second_id]
            .native_manifest
            .as_ref()
            .and_then(|m| m.approved.as_ref())
            .ok_or_else(|| MemoryError::NotFound("empty approved".into()))?;
        let parts = store
            .get_history_part_page(
                context,
                StoreHistoryPartPageRequest {
                    conversation_id: "native-empty".into(),
                    snapshot: page.snapshot.snapshot_id,
                    view_reference: view.reference.clone(),
                    after: None,
                    limit: 2,
                    byte_budget: 8192,
                },
            )
            .await?;
        assert_eq!(parts.block_count, "0");
        assert!(parts.items.is_empty());
        assert!(!parts.has_more);
        assert!(parts.next_after.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn native_part_headers_preserve_deferred_status_and_provider_source() -> Result<()> {
        use echo_core::agent::{AgentPhase, ExecutionStatus, ExecutionStatusKind};
        use echo_core::llm::{LlmApiProtocol, types::ProviderOutputSource};
        let db = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "native-presence",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(db)?;
        store
            .create_conversation(new_conversation("native-presence"))
            .await?;
        let source = ProviderOutputSource {
            protocol: LlmApiProtocol::ChatCompletions,
            request_id: "inner-request".into(),
            item_id: "provider-item🙂".repeat(1024),
            output_index: 1,
            content_index: Some(0),
            content_kind: Some("output_text".into()),
            phase: None,
        };
        let mut block = native_header_block(7, "body");
        block.provider_source = Some(source.clone());
        let status = ExecutionStatus {
            adapter_generated: false,
            execution_id: "execution".into(),
            request_id: Some("status-request".into()),
            sequence: u64::MAX,
            phase: AgentPhase::Thinking,
            status: ExecutionStatusKind::Candidate,
            reason: Some("reason🙂".repeat(1024)),
        };
        let mut message = echo_core::llm::types::Message::assistant("candidate".into());
        message.assistant_blocks = Some(vec![block.clone()]);
        message.approved_assistant_blocks = Some(vec![block]);
        message.execution_status = Some(status.clone());
        store
            .save_messages(
                "native-presence",
                &[crate::memory::project_message("native-presence", &message)?],
            )
            .await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))?;
        let page = store
            .get_history_page(
                context,
                history_request("native-presence", None, None, 1, 32768),
            )
            .await?;
        let id = page.messages[0]
            .id
            .ok_or_else(|| MemoryError::NotFound("messageid".into()))?
            .to_string();
        let info = &page.message_info[&id];
        let StoreHistoryField::Deferred {
            reference: status_ref,
        } = &info.execution_status
        else {
            return Err(
                MemoryError::SerializationError("large status was lost or loaded".into()).into(),
            );
        };
        assert!(status_ref.bytes.is_some_and(|bytes| bytes > 2048));
        assert!(matches!(info.provider_response, StoreHistoryField::Absent));
        let view = info
            .native_manifest
            .as_ref()
            .and_then(|m| m.approved.as_ref())
            .ok_or_else(|| MemoryError::NotFound("view".into()))?;
        let parts = store
            .get_history_part_page(
                context,
                StoreHistoryPartPageRequest {
                    conversation_id: "native-presence".into(),
                    snapshot: page.snapshot.snapshot_id.clone(),
                    view_reference: view.reference.clone(),
                    after: None,
                    limit: 1,
                    byte_budget: 8192,
                },
            )
            .await?;
        let StoreHistoryField::Deferred {
            reference: source_ref,
        } = &parts.items[0].provider_source
        else {
            return Err(
                MemoryError::SerializationError("large source was lost or loaded".into()).into(),
            );
        };
        let collect = |reference: String| {
            let snapshot = page.snapshot.snapshot_id.clone();
            let store = &store;
            async move {
                let mut text = String::new();
                let mut cursor = None;
                loop {
                    let chunk = store
                        .read_history_content(
                            context,
                            StoreHistoryContentRequest {
                                conversation_id: "native-presence".into(),
                                snapshot: snapshot.clone(),
                                reference: reference.clone(),
                                cursor,
                                limit: 1024,
                            },
                        )
                        .await?;
                    text.push_str(&chunk.content);
                    if chunk.complete {
                        return Ok::<String, echo_core::error::ReactError>(text);
                    }
                    cursor = chunk.next_cursor;
                }
            }
        };
        let loaded_status: ExecutionStatus =
            serde_json::from_str(&collect(status_ref.reference.clone()).await?)?;
        assert_eq!(loaded_status, status);
        let loaded_source: ProviderOutputSource =
            serde_json::from_str(&collect(source_ref.reference.clone()).await?)?;
        assert_eq!(loaded_source, source);
        Ok(())
    }

    #[tokio::test]
    async fn native_part_headers_reject_changed_inline_provider_source() -> Result<()> {
        use echo_core::llm::{LlmApiProtocol, types::ProviderOutputSource};
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "native-source-integrity",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database.clone())?;
        store
            .create_conversation(new_conversation("native-source-integrity"))
            .await?;
        let source = ProviderOutputSource {
            protocol: LlmApiProtocol::ChatCompletions,
            request_id: "inner-request".into(),
            item_id: "item-1".into(),
            output_index: 0,
            content_index: Some(0),
            content_kind: Some("output_text".into()),
            phase: None,
        };
        let mut block = native_header_block(1, "original body");
        block.provider_source = Some(source.clone());
        let mut message = echo_core::llm::types::Message::assistant("candidate".into());
        message.assistant_blocks = Some(vec![block.clone()]);
        message.approved_assistant_blocks = Some(vec![block]);
        store
            .save_messages(
                "native-source-integrity",
                &[crate::memory::project_message(
                    "native-source-integrity",
                    &message,
                )?],
            )
            .await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))?;
        let page = store
            .get_history_page(
                context,
                history_request("native-source-integrity", None, None, 1, 32768),
            )
            .await?;
        let view = page
            .message_info
            .values()
            .next()
            .and_then(|info| info.native_manifest.as_ref())
            .and_then(|manifest| manifest.approved.as_ref())
            .ok_or_else(|| MemoryError::NotFound("approved view".into()))?;
        let request = StoreHistoryPartPageRequest {
            conversation_id: "native-source-integrity".into(),
            snapshot: page.snapshot.snapshot_id,
            view_reference: view.reference.clone(),
            after: None,
            limit: 1,
            byte_budget: 8192,
        };
        let parts = store
            .get_history_part_page(context, request.clone())
            .await?;
        assert!(matches!(
            &parts.items[0].provider_source,
            StoreHistoryField::Loaded { value, .. } if value == &source
        ));
        database
            .transaction(None, |connection| {
                let changed = connection.execute(
                    "UPDATE echo_agent_content_blob SET payload=CAST(replace(CAST(payload AS TEXT),'item-1','item-2') AS BLOB) WHERE content_id IN (SELECT native_source_content_id FROM echo_agent_model_output_source)",
                    [],
                ).map_err(|e| memory_io_error("change same-length source fixture", e))?;
                assert_eq!(changed, 1);
                Ok(())
            })
            .await?;
        assert!(store.get_history_part_page(context, request).await.is_err());
        Ok(())
    }

    fn native_tool_source_call(index: usize) -> echo_core::llm::types::ToolCall {
        use echo_core::llm::{
            LlmApiProtocol,
            types::{FunctionCall, ProviderOutputSource, ToolCall},
        };
        ToolCall {
            provider_source: (index != 0).then(|| ProviderOutputSource {
                protocol: LlmApiProtocol::ChatCompletions,
                request_id: "original-tool-request".into(),
                item_id: if index == 23 {
                    "大来源🙂".repeat(1024)
                } else {
                    format!("item-{index}")
                },
                output_index: 1,
                content_index: Some(0),
                content_kind: Some("function_call".into()),
                phase: None,
            }),
            id: if index < 2 {
                "duplicate-call".into()
            } else {
                format!("call-{index}")
            },
            call_type: "function".into(),
            function: FunctionCall {
                name: format!("fixture-call-{}", index % 2),
                arguments: "opaque 中文🙂 {not-json} ".repeat(4096),
            },
        }
    }

    #[tokio::test]
    async fn native_tool_call_source_headers_are_ordered_bounded_and_scoped() -> Result<()> {
        use echo_core::memory::StoreHistoryToolCallPageRequest;
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "tool-source",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database.clone())?;
        let authority = store
            .ensure_projection_epoch(EnsureConversationProjectionRequest {
                conversation: new_conversation("tool-source"),
                expected_tombstone_epoch: None,
            })
            .await?
            .authority;
        let calls = (0..24).map(native_tool_source_call).collect::<Vec<_>>();
        let mut message = echo_core::llm::types::Message::assistant_with_tools(calls.clone());
        message.assistant_blocks = Some(Vec::new());
        message.approved_assistant_blocks = Some(Vec::new());
        let stored = crate::memory::project_message("tool-source", &message)?;
        database.transaction(None,|connection| {
            connection.execute("INSERT INTO sqlite_sequence(name,seq) VALUES('echo_agent_message',9007199254740992)",[])
                .map_err(|e|memory_io_error("prepare exact large backend id",e))?;
            Ok(())
        }).await?;
        store
            .apply_transcript_projection(TranscriptProjectionBatch::prepare(
                "tool-source",
                authority.epoch,
                "tool-source-generation",
                0,
                vec![stored],
            )?)
            .await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))?;
        let page = store
            .get_history_page(
                context,
                history_request("tool-source", None, None, 1, 32768),
            )
            .await?;
        let manifest = page
            .message_info
            .get("9007199254740993")
            .and_then(|info| info.tool_calls.as_ref())
            .ok_or_else(|| MemoryError::NotFound("typed tool-call manifest is missing".into()))?;
        assert_eq!(manifest.count, "24");
        let request = StoreHistoryToolCallPageRequest {
            conversation_id: "tool-source".into(),
            snapshot: page.snapshot.snapshot_id.clone(),
            reference: manifest.reference.clone(),
            after: None,
            limit: 3,
            byte_budget: 8192,
        };
        let first = store
            .get_history_tool_call_page(context, request.clone())
            .await?;
        assert_eq!(first.message_id, "9007199254740993");
        assert_eq!(first.count, "24");
        assert_eq!(first.items.len(), 3);
        assert!(first.has_more);
        let initial = first
            .items
            .first()
            .ok_or_else(|| MemoryError::NotFound("first tool header".into()))?;
        assert_eq!(initial.call_id, "duplicate-call");
        assert!(matches!(initial.provider_source, StoreHistoryField::Absent));
        assert!(serde_json::to_vec(&first)?.len() <= 8192);
        let mut items = first.items;
        let mut after = first.next_after;
        while let Some(cursor) = after {
            let next = store
                .get_history_tool_call_page(
                    context,
                    StoreHistoryToolCallPageRequest {
                        after: Some(cursor),
                        limit: 5,
                        ..request.clone()
                    },
                )
                .await?;
            assert!(serde_json::to_vec(&next)?.len() <= 8192);
            items.extend(next.items);
            after = next.next_after;
        }
        assert_eq!(items.len(), calls.len());
        for (index, (item, call)) in items.iter().zip(&calls).enumerate() {
            assert_eq!(item.position, index.to_string());
            assert_eq!(item.call_id, call.id);
            assert_eq!(item.call_type, call.call_type);
            assert_eq!(item.function_name, call.function.name);
        }
        let final_header = items
            .last()
            .ok_or_else(|| MemoryError::NotFound("last tool header".into()))?;
        let StoreHistoryField::Deferred { reference } = &final_header.provider_source else {
            return Err(MemoryError::SerializationError(
                "large source must remain deferred".into(),
            )
            .into());
        };
        let mut cursor = None;
        let mut source_json = String::new();
        loop {
            let chunk = store
                .read_history_content(
                    context,
                    StoreHistoryContentRequest {
                        conversation_id: "tool-source".into(),
                        snapshot: request.snapshot.clone(),
                        reference: reference.reference.clone(),
                        cursor: cursor.clone(),
                        limit: 1025,
                    },
                )
                .await?;
            source_json.push_str(&chunk.content);
            if chunk.complete {
                assert!(chunk.next_cursor.is_none());
                break;
            }
            assert_ne!(chunk.next_cursor, cursor);
            cursor = chunk.next_cursor;
        }
        let source: echo_core::llm::types::ProviderOutputSource =
            serde_json::from_str(&source_json)?;
        assert_eq!(
            Some(&source),
            calls.last().and_then(|call| call.provider_source.as_ref())
        );
        let version_id = first.version_id.clone();
        let original = database
            .read(None, move |connection| {
                crate::sqlite::load_message(connection, &version_id)
            })
            .await?;
        assert_eq!(
            serde_json::to_value(original)?,
            serde_json::to_value(Some(message))?
        );
        let tail =
            echo_core::llm::types::Message::assistant_with_tools(vec![native_tool_source_call(9)]);
        store
            .apply_transcript_projection(TranscriptProjectionBatch::prepare(
                "tool-source",
                authority.epoch,
                "tool-source-generation",
                1,
                vec![crate::memory::project_message("tool-source", &tail)?],
            )?)
            .await?;
        assert_eq!(
            store
                .get_history_tool_call_page(context, request.clone())
                .await?
                .count,
            "24"
        );
        let mut cross = request.clone();
        cross.conversation_id = "other".into();
        assert!(
            store
                .get_history_tool_call_page(context, cross)
                .await
                .is_err()
        );
        // Header lookup must not parse or hydrate the full arguments array.
        let damaged_version = first.version_id.clone();
        database.transaction(None,move|connection| {connection.execute("UPDATE echo_agent_content_blob SET payload=zeroblob(byte_length) WHERE content_id IN (SELECT arguments_content_id FROM echo_agent_message_tool_call WHERE version_id=?1)",params![damaged_version]).map_err(|e|memory_io_error("corrupt deferred calls fixture",e))?;Ok(())}).await?;
        assert_eq!(
            store
                .get_history_tool_call_page(context, request.clone())
                .await?
                .items
                .len(),
            3
        );
        assert!(
            database
                .read(None, move |connection| crate::sqlite::load_message(
                    connection,
                    &first.version_id
                ))
                .await
                .is_err()
        );
        store
            .delete_managed_conversation(ManagedConversationDelete::prepare(
                "tool-source",
                authority.epoch,
            )?)
            .await?;
        assert!(
            store
                .get_history_tool_call_page(context, request)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_tool_call_source_headers_preserve_absent_empty_and_reject_invalid_json()
    -> Result<()> {
        use echo_core::memory::StoreHistoryToolCallPageRequest;
        let store = SqliteConversationStore::from_database(SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "tool-presence",
            Some("workspace"),
        )?)?;
        store
            .create_conversation(new_conversation("tool-presence"))
            .await?;
        let mut rows = Vec::new();
        for (id, calls) in [(1_i64, None), (2, Some(Vec::new()))] {
            let mut native = echo_core::llm::types::Message::assistant("candidate".into());
            native.tool_calls = calls;
            let mut row = crate::memory::project_message("tool-presence", &native)?;
            row.id = Some(id);
            rows.push(row);
        }
        store.save_messages("tool-presence", &rows).await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))?;
        let page = store
            .get_history_page(
                context,
                history_request("tool-presence", None, None, 5, 32768),
            )
            .await?;
        assert!(
            page.message_info
                .get("1")
                .and_then(|info| info.tool_calls.as_ref())
                .is_none()
        );
        let manifest = page
            .message_info
            .get("2")
            .and_then(|info| info.tool_calls.as_ref())
            .ok_or_else(|| MemoryError::NotFound("explicit empty calls were lost".into()))?;
        assert_eq!(manifest.count, "0");
        let empty = store
            .get_history_tool_call_page(
                context,
                StoreHistoryToolCallPageRequest {
                    conversation_id: "tool-presence".into(),
                    snapshot: page.snapshot.snapshot_id,
                    reference: manifest.reference.clone(),
                    after: None,
                    limit: 1,
                    byte_budget: 8192,
                },
            )
            .await?;
        assert!(empty.items.is_empty());
        assert!(!empty.has_more);
        assert!(empty.next_after.is_none());
        let native =
            echo_core::llm::types::Message::assistant_with_tools(vec![native_tool_source_call(1)]);
        let mut invalid = crate::memory::project_message("tool-presence", &native)?;
        invalid.tool_calls_json = Some("not a tool array".into());
        assert!(
            store
                .save_messages("tool-presence", &[invalid])
                .await
                .is_err()
        );
        assert_eq!(store.count_messages("tool-presence").await?, 2);
        Ok(())
    }

    #[tokio::test]
    async fn native_tool_call_source_headers_detect_gaps_and_honor_identity_budget() -> Result<()> {
        use echo_core::memory::StoreHistoryToolCallPageRequest;
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "tool-header-limits",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database.clone())?;
        store
            .create_conversation(new_conversation("tool-header-limits"))
            .await?;
        let mut calls = (0..4).map(native_tool_source_call).collect::<Vec<_>>();
        let long_id = "原始身份🙂".repeat(2048);
        calls
            .first_mut()
            .ok_or_else(|| MemoryError::NotFound("first call".into()))?
            .id = long_id.clone();
        let native = echo_core::llm::types::Message::assistant_with_tools(calls);
        store
            .save_messages(
                "tool-header-limits",
                &[crate::memory::project_message(
                    "tool-header-limits",
                    &native,
                )?],
            )
            .await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))?;
        let page = store
            .get_history_page(
                context,
                history_request("tool-header-limits", None, None, 1, 32768),
            )
            .await?;
        let manifest = page
            .message_info
            .values()
            .next()
            .and_then(|info| info.tool_calls.as_ref())
            .ok_or_else(|| MemoryError::NotFound("tool manifest".into()))?;
        let request = StoreHistoryToolCallPageRequest {
            conversation_id: "tool-header-limits".into(),
            snapshot: page.snapshot.snapshot_id,
            reference: manifest.reference.clone(),
            after: None,
            limit: 50,
            byte_budget: 200000,
        };
        assert!(
            store
                .get_history_tool_call_page(
                    context,
                    StoreHistoryToolCallPageRequest {
                        byte_budget: 2048,
                        ..request.clone()
                    }
                )
                .await
                .is_err()
        );
        let full = store
            .get_history_tool_call_page(context, request.clone())
            .await?;
        assert_eq!(
            full.items
                .first()
                .ok_or_else(|| MemoryError::NotFound("long identity".into()))?
                .call_id,
            long_id
        );
        assert_eq!(full.items.len(), 4);
        assert!(!full.has_more);
        let version = full.version_id.clone();
        let plans = database
            .read(None, move |connection| {
                let mut statement = connection
                    .prepare(&format!(
                        "EXPLAIN QUERY PLAN {}",
                        history::TOOL_CALL_HEADERS_SQL
                    ))
                    .map_err(|e| memory_io_error("explain native tool-call headers", e))?;
                [-1_i64, 2]
                    .into_iter()
                    .map(|after| -> Result<Vec<String>> {
                        Ok(statement
                            .query_map(params![version, after, 3], |row| row.get::<_, String>(3))
                            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
                            .map_err(|e| memory_io_error("read tool header plan", e))?)
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .await?;
        for plan in plans {
            eprintln!("tool-call header query plan: {plan:?}");
            assert!(plan.iter().any(|step| step.contains("SEARCH")
                && step.contains("version_id=?")
                && step.contains("position>?")));
            assert!(
                plan.iter()
                    .all(|step| !step.contains("SCAN ") && !step.contains("USE TEMP B-TREE"))
            );
        }
        database
            .transaction(None, |connection| {
                connection
                    .execute(
                        "DELETE FROM echo_agent_message_tool_call WHERE position>=2",
                        [],
                    )
                    .map_err(|e| memory_io_error("remove required tool header fixture", e))?;
                Ok(())
            })
            .await?;
        assert!(
            store
                .get_history_tool_call_page(context, request)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_coordinates_remain_readable_when_full_payloads_are_deferred() -> Result<()> {
        use echo_core::agent::{AgentPhase, ExecutionStatus, ExecutionStatusKind};
        use echo_core::memory::{
            StoreHistoryExecutionCoordinates, StoreHistoryProviderResponseCoordinates,
            StoreHistoryProviderSourceCoordinates, StoreHistoryToolCallPageRequest,
        };
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "coordinates-large",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database.clone())?;
        store
            .create_conversation(new_conversation("coordinates-large"))
            .await?;
        let mut call = native_tool_source_call(23);
        call.provider_source
            .as_mut()
            .ok_or_else(|| MemoryError::NotFound("source".into()))?
            .protocol = echo_core::llm::LlmApiProtocol::Anthropic;
        let source = call
            .provider_source
            .clone()
            .ok_or_else(|| MemoryError::NotFound("original provider source".into()))?;
        let status = ExecutionStatus {
            adapter_generated: false,
            execution_id: "original-execution".into(),
            request_id: Some("execution-request".into()),
            sequence: u64::MAX,
            phase: AgentPhase::Thinking,
            status: ExecutionStatusKind::Candidate,
            reason: Some("大reason🙂".repeat(4096)),
        };
        let response: echo_core::llm::types::ProviderResponseMetadata = serde_json::from_value(
            serde_json::json!({"protocol":"responses","provider":"original-provider","request_id":"response-request","model":"large-model🙂".repeat(4096)}),
        )?;
        let mut block = native_header_block(u64::MAX, "original block");
        block.provider_source = Some(source.clone());
        let mut native = echo_core::llm::types::Message::assistant_with_tools(vec![call]);
        native.execution_status = Some(status.clone());
        native.provider_response = Some(response.clone());
        native.assistant_blocks = Some(vec![block.clone()]);
        native.approved_assistant_blocks = Some(vec![block]);
        store
            .save_messages(
                "coordinates-large",
                &[crate::memory::project_message(
                    "coordinates-large",
                    &native,
                )?],
            )
            .await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))?;
        let page = store
            .get_history_page(
                context,
                history_request("coordinates-large", None, None, 1, 65536),
            )
            .await?;
        let info = page
            .message_info
            .values()
            .next()
            .ok_or_else(|| MemoryError::NotFound("native info".into()))?;
        assert!(matches!(
            info.execution_status,
            StoreHistoryField::Deferred { .. }
        ));
        assert!(matches!(
            info.provider_response,
            StoreHistoryField::Deferred { .. }
        ));
        let StoreHistoryField::Loaded {
            value: execution, ..
        } = &info.execution_coordinates
        else {
            return Err(MemoryError::NotFound("small execution coordinates missing".into()).into());
        };
        assert_eq!(
            execution,
            &StoreHistoryExecutionCoordinates {
                execution_id: "original-execution".into(),
                request_id: Some("execution-request".into()),
                sequence: u64::MAX.to_string(),
                phase: AgentPhase::Thinking,
                status: ExecutionStatusKind::Candidate
            }
        );
        assert_eq!(execution.sequence, u64::MAX.to_string());
        let StoreHistoryField::Loaded {
            value: observed_response,
            ..
        } = &info.provider_response_coordinates
        else {
            return Err(MemoryError::NotFound("small response coordinates missing".into()).into());
        };
        assert_eq!(
            observed_response,
            &StoreHistoryProviderResponseCoordinates {
                protocol: echo_core::llm::LlmApiProtocol::Responses,
                provider: "original-provider".into(),
                request_id: Some("response-request".into())
            }
        );
        let view = info
            .native_manifest
            .as_ref()
            .and_then(|m| m.approved.as_ref())
            .ok_or_else(|| MemoryError::NotFound("native view".into()))?;
        let hint = view
            .sources
            .first()
            .ok_or_else(|| MemoryError::NotFound("source hint".into()))?;
        assert!(
            matches!(&hint.provider_coordinates,StoreHistoryField::Loaded {value,..} if value==&StoreHistoryProviderSourceCoordinates {protocol:echo_core::llm::LlmApiProtocol::Anthropic,request_id:"original-tool-request".into()})
        );
        let parts = store
            .get_history_part_page(
                context,
                StoreHistoryPartPageRequest {
                    conversation_id: "coordinates-large".into(),
                    snapshot: page.snapshot.snapshot_id.clone(),
                    view_reference: view.reference.clone(),
                    after: None,
                    limit: 1,
                    byte_budget: 8192,
                },
            )
            .await?;
        let part = parts
            .items
            .first()
            .ok_or_else(|| MemoryError::NotFound("part header".into()))?;
        assert!(matches!(
            part.provider_source,
            StoreHistoryField::Deferred { .. }
        ));
        assert!(
            matches!(&part.provider_coordinates,StoreHistoryField::Loaded {value,..} if value==&StoreHistoryProviderSourceCoordinates {protocol:echo_core::llm::LlmApiProtocol::Anthropic,request_id:"original-tool-request".into()})
        );
        let manifest = info
            .tool_calls
            .as_ref()
            .ok_or_else(|| MemoryError::NotFound("tool manifest".into()))?;
        let tool_request = StoreHistoryToolCallPageRequest {
            conversation_id: "coordinates-large".into(),
            snapshot: page.snapshot.snapshot_id.clone(),
            reference: manifest.reference.clone(),
            after: None,
            limit: 1,
            byte_budget: 8192,
        };
        let tools = store
            .get_history_tool_call_page(context, tool_request.clone())
            .await?;
        assert!(
            matches!(tools.items.first().map(|item|&item.provider_coordinates),Some(StoreHistoryField::Loaded {value,..}) if value==&StoreHistoryProviderSourceCoordinates {protocol:echo_core::llm::LlmApiProtocol::Anthropic,request_id:"original-tool-request".into()})
        );
        database.transaction(None,|connection| {connection.execute("UPDATE echo_agent_content_blob SET payload=zeroblob(byte_length) WHERE content_id IN (SELECT execution_status_content_id FROM echo_agent_message_version UNION SELECT provider_response_content_id FROM echo_agent_message_version UNION SELECT native_source_content_id FROM echo_agent_model_output_source)",[]).map_err(|e|memory_io_error("corrupt deferred original payloads",e))?;Ok(())}).await?;
        let again = store
            .get_history_page(
                context,
                history_request("coordinates-large", None, None, 1, 65536),
            )
            .await?;
        assert!(
            matches!(again.message_info.values().next().map(|info|&info.execution_coordinates),Some(StoreHistoryField::Loaded {value,..}) if value==execution)
        );
        assert_eq!(
            store
                .get_history_tool_call_page(context, tool_request)
                .await?
                .items
                .len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_coordinates_preserve_absence_empty_requests_and_large_identity_refs()
    -> Result<()> {
        use echo_core::agent::{AgentPhase, ExecutionStatus, ExecutionStatusKind};
        use echo_core::memory::{
            StoreHistoryExecutionCoordinates, StoreHistoryProviderSourceCoordinates,
            StoreHistoryToolCallPageRequest,
        };
        let store = SqliteConversationStore::from_database(SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "coordinates-presence",
            Some("workspace"),
        )?)?;
        store
            .create_conversation(new_conversation("coordinates-presence"))
            .await?;
        let absent = echo_core::llm::types::Message::assistant("absent".into());
        let status = ExecutionStatus {
            adapter_generated: false,
            execution_id: "长身份🙂".repeat(1024),
            request_id: Some(String::new()),
            sequence: u64::MAX,
            phase: AgentPhase::Thinking,
            status: ExecutionStatusKind::ToolPending,
            reason: None,
        };
        let mut call = native_tool_source_call(1);
        let source = call
            .provider_source
            .as_mut()
            .ok_or_else(|| MemoryError::NotFound("source".into()))?;
        source.request_id = "长request🙂".repeat(1024);
        let expected_source = StoreHistoryProviderSourceCoordinates::from(&*source);
        let mut native = echo_core::llm::types::Message::assistant_with_tools(vec![call]);
        native.execution_status = Some(status.clone());
        native.provider_response = Some(serde_json::from_value(
            serde_json::json!({"protocol":"responses","provider":"provider","request_id":"","model":null}),
        )?);
        let mut rows = Vec::new();
        for (id, message) in [(1_i64, absent), (2, native)] {
            let mut row = crate::memory::project_message("coordinates-presence", &message)?;
            row.id = Some(id);
            rows.push(row);
        }
        store.save_messages("coordinates-presence", &rows).await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))?;
        let page = store
            .get_history_page(
                context,
                history_request("coordinates-presence", None, None, 5, 65536),
            )
            .await?;
        let missing = page
            .message_info
            .get("1")
            .ok_or_else(|| MemoryError::NotFound("absent info".into()))?;
        assert!(matches!(
            missing.execution_coordinates,
            StoreHistoryField::Absent
        ));
        assert!(matches!(
            missing.provider_response_coordinates,
            StoreHistoryField::Absent
        ));
        let info = page
            .message_info
            .get("2")
            .ok_or_else(|| MemoryError::NotFound("present info".into()))?;
        let StoreHistoryField::Deferred {
            reference: execution_ref,
        } = &info.execution_coordinates
        else {
            return Err(
                MemoryError::NotFound("long execution coordinates ref missing".into()).into(),
            );
        };
        assert!(
            matches!(&info.provider_response_coordinates,StoreHistoryField::Loaded {value,..} if value.request_id.as_deref()==Some(""))
        );
        let manifest = info
            .tool_calls
            .as_ref()
            .ok_or_else(|| MemoryError::NotFound("tool view".into()))?;
        let tools = store
            .get_history_tool_call_page(
                context,
                StoreHistoryToolCallPageRequest {
                    conversation_id: "coordinates-presence".into(),
                    snapshot: page.snapshot.snapshot_id.clone(),
                    reference: manifest.reference.clone(),
                    after: None,
                    limit: 1,
                    byte_budget: 8192,
                },
            )
            .await?;
        let StoreHistoryField::Deferred {
            reference: source_ref,
        } = &tools
            .items
            .first()
            .ok_or_else(|| MemoryError::NotFound("tool source header".into()))?
            .provider_coordinates
        else {
            return Err(MemoryError::NotFound("long source coordinates ref missing".into()).into());
        };
        let collect = |reference: String| {
            let snapshot = page.snapshot.snapshot_id.clone();
            let store = &store;
            async move {
                let mut result = String::new();
                let mut cursor = None;
                loop {
                    let chunk = store
                        .read_history_content(
                            context,
                            StoreHistoryContentRequest {
                                conversation_id: "coordinates-presence".into(),
                                snapshot: snapshot.clone(),
                                reference: reference.clone(),
                                cursor: cursor.clone(),
                                limit: 1025,
                            },
                        )
                        .await?;
                    result.push_str(&chunk.content);
                    if chunk.complete {
                        assert!(chunk.next_cursor.is_none());
                        return Ok::<_, echo_core::error::ReactError>(result);
                    }
                    assert_ne!(chunk.next_cursor, cursor);
                    cursor = chunk.next_cursor;
                }
            }
        };
        let execution: StoreHistoryExecutionCoordinates =
            serde_json::from_str(&collect(execution_ref.reference.clone()).await?)?;
        assert_eq!(execution, StoreHistoryExecutionCoordinates::from(&status));
        assert_eq!(execution.request_id, Some(String::new()));
        let observed: StoreHistoryProviderSourceCoordinates =
            serde_json::from_str(&collect(source_ref.reference.clone()).await?)?;
        assert_eq!(observed, expected_source);
        Ok(())
    }

    #[tokio::test]
    async fn native_coordinates_enforce_presence_and_reject_corrupt_small_headers() -> Result<()> {
        use echo_core::agent::{AgentPhase, ExecutionStatus, ExecutionStatusKind};
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "coordinates-integrity",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database.clone())?;
        store
            .create_conversation(new_conversation("coordinates-integrity"))
            .await?;
        let mut native = echo_core::llm::types::Message::assistant("candidate".into());
        native.execution_status = Some(ExecutionStatus {
            adapter_generated: false,
            execution_id: "original-execution".into(),
            request_id: None,
            sequence: u64::MAX,
            phase: AgentPhase::Thinking,
            status: ExecutionStatusKind::Candidate,
            reason: Some("original reason".into()),
        });
        store
            .save_messages(
                "coordinates-integrity",
                &[crate::memory::project_message(
                    "coordinates-integrity",
                    &native,
                )?],
            )
            .await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))?;
        let page = store
            .get_history_page(
                context,
                history_request("coordinates-integrity", None, None, 1, 32768),
            )
            .await?;
        let info = page
            .message_info
            .values()
            .next()
            .ok_or_else(|| MemoryError::NotFound("coordinates info".into()))?;
        let StoreHistoryField::Loaded { reference, .. } = &info.execution_coordinates else {
            return Err(MemoryError::NotFound("small execution header".into()).into());
        };
        assert!(
            store
                .read_history_content(
                    context,
                    StoreHistoryContentRequest {
                        conversation_id: "other".into(),
                        snapshot: page.snapshot.snapshot_id,
                        reference: reference.reference.clone(),
                        cursor: None,
                        limit: 1024
                    }
                )
                .await
                .is_err()
        );
        assert!(database.transaction(None,|connection| {connection.execute("UPDATE echo_agent_message_version SET execution_coordinates_id=NULL WHERE execution_status_content_id IS NOT NULL",[]).map_err(|e|memory_io_error("remove paired execution coordinates fixture",e))?;Ok(())}).await.is_err());
        assert!(
            store
                .get_history_page(
                    context,
                    history_request("coordinates-integrity", None, None, 1, 32768)
                )
                .await
                .is_ok()
        );
        database.transaction(None,|connection| {let changed=connection.execute("UPDATE echo_agent_content_blob SET payload=zeroblob(byte_length) WHERE content_id IN (SELECT execution_coordinates_id FROM echo_agent_message_version)",[]).map_err(|e|memory_io_error("corrupt small execution header fixture",e))?;assert_eq!(changed,1);Ok(())}).await?;
        assert!(
            store
                .get_history_page(
                    context,
                    history_request("coordinates-integrity", None, None, 1, 32768)
                )
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn metadata_paths_read_import_headers_without_loading_large_values() -> Result<()> {
        use echo_core::memory::{
            StoreHistoryMetadataKind, StoreHistoryMetadataNodesRequest,
            StoreHistoryMetadataPageRequest, StoreHistoryMetadataSelector,
        };
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "metadata-paths",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database.clone())?;
        store
            .create_conversation(new_conversation("metadata-paths"))
            .await?;
        let large = "原文🙂 opaque {not-json} ".repeat(4096);
        let mut native = echo_core::llm::types::Message::assistant("candidate".into());
        let block = native_header_block(u64::MAX, &large);
        native.assistant_blocks = Some(vec![block.clone()]);
        native.approved_assistant_blocks = Some(vec![block]);
        let mut stored = crate::memory::project_message("metadata-paths", &native)?;
        stored.id = Some(9_007_199_254_740_993);
        let mut metadata: serde_json::Value = serde_json::from_str(
            stored
                .attachments_json
                .as_deref()
                .ok_or_else(|| MemoryError::NotFound("metadata".into()))?,
        )?;
        let records=(0..24).map(|index|serde_json::json!({"event_id":format!("original-{index}"),"sequence":u64::MAX-index,"delta":large})).collect::<Vec<_>>();
        metadata.as_object_mut().ok_or_else(||MemoryError::SerializationError("metadata object".into()))?.insert("native_history_import".into(),serde_json::json!({"message_content_sha256":"f".repeat(64),"source":{"workspace":"original-source","generation":"original-generation"},"records":records,"explicit_null":null,"empty_array":[],"empty_object":{}}));
        metadata
            .as_object_mut()
            .ok_or_else(|| MemoryError::SerializationError("metadata object".into()))?
            .insert(
                "key/with~".into(),
                serde_json::json!("{\"opaque\":true}签名🙂"),
            );
        stored.attachments_json = Some(serde_json::to_string(&metadata)?);
        store.save_messages("metadata-paths", &[stored]).await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))?;
        let page = store
            .get_history_page(
                context,
                history_request("metadata-paths", None, None, 1, 65536),
            )
            .await?;
        let root = page
            .message_info
            .get("9007199254740993")
            .and_then(|info| info.metadata_extensions.as_ref())
            .ok_or_else(|| MemoryError::NotFound("metadata extension index missing".into()))?;
        assert!(
            root.child_count
                .parse::<u64>()
                .map_err(|e| MemoryError::SerializationError(e.to_string()))?
                >= 2
        );
        // Fixed ten-element fixture; the literal accesses below are all in range.
        let paths = [
            "/native_history_import/source/workspace",
            "/native_history_import/message_content_sha256",
            "/not-present",
            "/native_history_import/explicit_null",
            "/native_history_import/empty_array",
            "/native_history_import/empty_object",
            "/key~1with~0",
            "/native_history_import/records",
            "/native_history_import/records/0/sequence",
            "/native_history_import/records/0/delta",
        ];
        let request = StoreHistoryMetadataNodesRequest {
            conversation_id: "metadata-paths".into(),
            snapshot: page.snapshot.snapshot_id.clone(),
            selectors: paths
                .into_iter()
                .map(|path| StoreHistoryMetadataSelector {
                    message_id: "9007199254740993".into(),
                    path: path.into(),
                })
                .collect(),
            byte_budget: 65536,
        };
        let nodes = store
            .get_history_metadata_nodes(context, request.clone())
            .await?;
        assert_eq!(nodes.items.len(), paths.len());
        let find = |path: &str| {
            nodes
                .items
                .iter()
                .find(|item| item.path == path)
                .and_then(|item| item.node.as_ref())
        };
        assert!(
            matches!(find(paths[0]).and_then(|node|node.value.as_ref()),Some(StoreHistoryField::Loaded {value,..}) if value==&serde_json::json!("original-source"))
        );
        assert!(
            matches!(find(paths[1]).and_then(|node|node.value.as_ref()),Some(StoreHistoryField::Loaded {value,..}) if value==&serde_json::json!("f".repeat(64)))
        );
        assert!(find(paths[2]).is_none());
        assert!(
            matches!(find(paths[3]).and_then(|node|node.value.as_ref()),Some(StoreHistoryField::Loaded {value,..}) if value.is_null())
        );
        assert_eq!(
            find(paths[4]).map(|node| node.kind),
            Some(StoreHistoryMetadataKind::Array)
        );
        assert_eq!(
            find(paths[4]).and_then(|node| node.child_count.as_deref()),
            Some("0")
        );
        assert_eq!(
            find(paths[5]).map(|node| node.kind),
            Some(StoreHistoryMetadataKind::Object)
        );
        assert!(
            matches!(find(paths[6]).and_then(|node|node.value.as_ref()),Some(StoreHistoryField::Loaded {value,..}) if value==&serde_json::json!("{\"opaque\":true}签名🙂"))
        );
        assert!(
            matches!(find(paths[8]).and_then(|node|node.value.as_ref()),Some(StoreHistoryField::Loaded {value,..}) if value.as_u64()==Some(u64::MAX))
        );
        let expected = large.clone();
        let envelope = nodes
            .items
            .first()
            .ok_or_else(|| MemoryError::NotFound("metadata lookup".into()))?
            .envelope_id
            .clone();
        let plans=database.read(None,move |connection| {
            let count:i64=connection.query_row("SELECT COUNT(*) FROM echo_agent_content_blob WHERE codec='text/utf-8' AND payload=?1",params![expected.as_bytes()],|record|record.get(0)).map_err(|e|memory_io_error("count shared original metadata bytes",e))?;
            assert_eq!(count,1);
            let max_bytes:i64=connection.query_row("SELECT MAX(byte_length) FROM echo_agent_content_blob",[],|record|record.get(0)).map_err(|e|memory_io_error("measure immutable content rows",e))?;
            assert_eq!(usize::try_from(max_bytes).map_err(|e|MemoryError::SerializationError(e.to_string()))?,expected.len());
            let parent=crate::sqlite::transcript::metadata_node_key("/native_history_import/records");
            let mut statement=connection.prepare(&format!("EXPLAIN QUERY PLAN {}",history::METADATA_CHILDREN_SQL)).map_err(|e|memory_io_error("explain metadata children",e))?;
            [-1_i64,19].into_iter().map(|after|->Result<Vec<String>>{Ok(statement.query_map(params![envelope,&parent[..],after,6],|row|row.get::<_,String>(3)).and_then(|rows|rows.collect::<rusqlite::Result<Vec<_>>>()).map_err(|e|memory_io_error("read metadata child query plan",e))?)}).collect::<Result<Vec<_>>>()
        }).await?;
        for plan in plans {
            eprintln!("metadata child query plan: {plan:?}");
            assert!(plan.iter().any(|step| step.contains("SEARCH")
                && step.contains("root_content_id=?")
                && step.contains("parent_key=?")
                && step.contains("position>?")));
            assert!(
                plan.iter()
                    .all(|step| !step.contains("SCAN ") && !step.contains("USE TEMP B-TREE"))
            );
        }
        let array = find(paths[7]).ok_or_else(|| MemoryError::NotFound("records node".into()))?;
        assert_eq!(array.child_count.as_deref(), Some("24"));
        let mut after = None;
        let mut positions = Vec::new();
        loop {
            let next = store
                .get_history_metadata_page(
                    context,
                    StoreHistoryMetadataPageRequest {
                        conversation_id: "metadata-paths".into(),
                        snapshot: page.snapshot.snapshot_id.clone(),
                        reference: array.reference.clone(),
                        after: after.clone(),
                        limit: 5,
                        byte_budget: 32768,
                    },
                )
                .await?;
            positions.extend(next.items.iter().map(|node| node.position.clone()));
            if !next.has_more {
                assert!(next.next_after.is_none());
                break;
            }
            assert_ne!(next.next_after, after);
            after = next.next_after;
        }
        assert_eq!(
            positions,
            (0..24).map(|index| index.to_string()).collect::<Vec<_>>()
        );
        let StoreHistoryField::Deferred { reference } = find(paths[9])
            .and_then(|node| node.value.as_ref())
            .ok_or_else(|| MemoryError::NotFound("deferred body".into()))?
        else {
            return Err(MemoryError::NotFound("large scalar was hydrated".into()).into());
        };
        let mut cursor = None;
        let mut content = String::new();
        loop {
            let chunk = store
                .read_history_content(
                    context,
                    StoreHistoryContentRequest {
                        conversation_id: "metadata-paths".into(),
                        snapshot: page.snapshot.snapshot_id.clone(),
                        reference: reference.reference.clone(),
                        cursor: cursor.clone(),
                        limit: 1025,
                    },
                )
                .await?;
            content.push_str(&chunk.content);
            if chunk.complete {
                break;
            }
            assert_ne!(chunk.next_cursor, cursor);
            cursor = chunk.next_cursor;
        }
        assert_eq!(content, large);
        let restored = store.get_messages("metadata-paths").await?;
        let roundtrip: serde_json::Value = serde_json::from_str(
            restored
                .first()
                .and_then(|row| row.attachments_json.as_deref())
                .ok_or_else(|| MemoryError::NotFound("restored metadata".into()))?,
        )?;
        assert_eq!(roundtrip, metadata);
        database.transaction(None,|connection| {connection.execute("UPDATE echo_agent_content_blob SET payload=zeroblob(byte_length) WHERE byte_length>65536 AND codec='text/utf-8'",[]).map_err(|e|memory_io_error("corrupt deferred metadata scalar",e))?;Ok(())}).await?;
        assert_eq!(
            store
                .get_history_metadata_nodes(
                    context,
                    StoreHistoryMetadataNodesRequest {
                        selectors: vec![
                            request
                                .selectors
                                .first()
                                .ok_or_else(|| MemoryError::NotFound("selector".into()))?
                                .clone()
                        ],
                        ..request
                    }
                )
                .await?
                .items
                .len(),
            1
        );
        assert!(store.get_messages("metadata-paths").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn metadata_paths_distinguish_empty_roots_missing_and_unprepared() -> Result<()> {
        use echo_core::memory::{
            StoreHistoryMetadataNodesRequest, StoreHistoryMetadataPageRequest,
            StoreHistoryMetadataSelector,
        };
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "metadata-empty",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database.clone())?;
        store
            .create_conversation(new_conversation("metadata-empty"))
            .await?;
        let native = echo_core::llm::types::Message::assistant("original".into());
        let mut row = crate::memory::project_message("metadata-empty", &native)?;
        row.id = Some(1);
        store.save_messages("metadata-empty", &[row]).await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))?;
        let page = store
            .get_history_page(
                context,
                history_request("metadata-empty", None, None, 1, 32768),
            )
            .await?;
        let root = page
            .message_info
            .get("1")
            .and_then(|info| info.metadata_extensions.as_ref())
            .ok_or_else(|| MemoryError::NotFound("verified empty index missing".into()))?;
        assert_eq!(root.child_count, "0");
        let empty = store
            .get_history_metadata_page(
                context,
                StoreHistoryMetadataPageRequest {
                    conversation_id: "metadata-empty".into(),
                    snapshot: page.snapshot.snapshot_id.clone(),
                    reference: root.reference.clone(),
                    after: None,
                    limit: 5,
                    byte_budget: 8192,
                },
            )
            .await?;
        assert!(empty.items.is_empty());
        assert!(!empty.has_more);
        let request = StoreHistoryMetadataNodesRequest {
            conversation_id: "metadata-empty".into(),
            snapshot: page.snapshot.snapshot_id.clone(),
            selectors: vec![StoreHistoryMetadataSelector {
                message_id: "1".into(),
                path: "/native_history_import".into(),
            }],
            byte_budget: 8192,
        };
        let absent = store
            .get_history_metadata_nodes(context, request.clone())
            .await?;
        assert!(absent.items.first().is_some_and(|item| item.node.is_none()));
        let mut wrong = request.clone();
        wrong.conversation_id = "other".into();
        assert!(
            store
                .get_history_metadata_nodes(context, wrong)
                .await
                .is_err()
        );
        assert!(
            store
                .get_history_metadata_nodes(
                    context,
                    StoreHistoryMetadataNodesRequest {
                        selectors: vec![StoreHistoryMetadataSelector {
                            message_id: "1".into(),
                            path: "/bad~2pointer".into()
                        }],
                        ..request.clone()
                    }
                )
                .await
                .is_err()
        );
        database
            .transaction(None, |connection| {
                connection
                    .execute("DELETE FROM echo_agent_metadata_node", [])
                    .map_err(|e| memory_io_error("remove initialized metadata root", e))?;
                Ok(())
            })
            .await?;
        assert!(
            store
                .get_history_metadata_nodes(context, request)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn metadata_paths_do_not_report_missing_import_after_index_gap() -> Result<()> {
        use echo_core::memory::{StoreHistoryMetadataNodesRequest, StoreHistoryMetadataSelector};
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "metadata-gap",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database.clone())?;
        store
            .create_conversation(new_conversation("metadata-gap"))
            .await?;
        let native = echo_core::llm::types::Message::assistant("candidate".into());
        let mut row = crate::memory::project_message("metadata-gap", &native)?;
        row.id = Some(1);
        let mut metadata: serde_json::Value = serde_json::from_str(
            row.attachments_json
                .as_deref()
                .ok_or_else(|| MemoryError::NotFound("metadata".into()))?,
        )?;
        let object = metadata
            .as_object_mut()
            .ok_or_else(|| MemoryError::NotFound("metadata object".into()))?;
        object.insert("a".into(), serde_json::json!(false));
        object.insert("z".into(), serde_json::json!(true));
        object.insert(
            "native_history_import".into(),
            serde_json::json!({"source":"original-scope","records":[]}),
        );
        row.attachments_json = Some(serde_json::to_string(&metadata)?);
        store.save_messages("metadata-gap", &[row]).await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))?;
        let page = store
            .get_history_page(
                context,
                history_request("metadata-gap", None, None, 1, 32768),
            )
            .await?;
        let request = StoreHistoryMetadataNodesRequest {
            conversation_id: "metadata-gap".into(),
            snapshot: page.snapshot.snapshot_id,
            selectors: vec![StoreHistoryMetadataSelector {
                message_id: "1".into(),
                path: "/native_history_import".into(),
            }],
            byte_budget: 8192,
        };
        assert!(
            store
                .get_history_metadata_nodes(context, request.clone())
                .await?
                .items
                .first()
                .is_some_and(|item| item.node.is_some())
        );
        database.transaction(None,|connection|{connection.execute("DELETE FROM echo_agent_metadata_node WHERE path='/native_history_import' OR path LIKE '/native_history_import/%'",[]).map_err(|e|memory_io_error("remove original import index subtree",e))?;Ok(())}).await?;
        assert!(
            store
                .get_history_metadata_nodes(context, request)
                .await
                .is_err()
        );
        Ok(())
    }

    use super::*;
    use echo_core::memory::conversation::{
        ConversationProjectionCapability, ConversationProjectionEpochStatus,
        EnsureConversationProjectionRequest, ManagedConversationDelete,
        ManagedConversationDeleteStatus, ManagedConversationImport, PersistenceCallContext,
        TranscriptProjectionApplyStatus, TranscriptProjectionBatch,
        TranscriptProjectionConflictKind,
    };
    use echo_core::memory::{StoreHistoryContentRequest, StoreHistoryPageRequest};
    use echo_core::memory::{StoreHistoryField, StoreHistoryPartPageRequest};
    use sha2::Digest;

    fn history_request(
        conversation_id: &str,
        snapshot: Option<String>,
        before: Option<String>,
        limit: usize,
        budget: usize,
    ) -> StoreHistoryPageRequest {
        StoreHistoryPageRequest {
            conversation_id: conversation_id.into(),
            snapshot,
            before,
            limit,
            byte_budget: budget,
        }
    }

    #[tokio::test]
    async fn frozen_history_pages_exclude_appended_tail_and_keep_canonical_order() -> Result<()> {
        let database =
            SqliteDatabase::open_in_memory(DatabaseKind::Workspace, "history", Some("workspace"))?;
        let store = SqliteConversationStore::from_database(database)?;
        store
            .create_conversation(new_conversation("history"))
            .await?;
        let authority = store
            .ensure_projection_epoch(EnsureConversationProjectionRequest {
                conversation: new_conversation("history"),
                expected_tombstone_epoch: None,
            })
            .await?
            .authority;
        let messages = (0..12)
            .map(|index| StoredMessage {
                id: None,
                conversation_id: "history".into(),
                role: "user".into(),
                content: Some(format!("row-{index}")),
                attachments_json: None,
                tool_calls_json: None,
                tool_result_json: None,
                created_at: format!("time-{index}"),
            })
            .collect::<Vec<_>>();
        let batch = TranscriptProjectionBatch::prepare(
            "history",
            authority.epoch,
            "generation",
            0,
            messages,
        )?;
        store.apply_transcript_projection(batch).await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(5))?;
        let first = store
            .get_history_page(context, history_request("history", None, None, 5, 32768))
            .await?;
        assert_eq!(
            serde_json::to_value(&first.snapshot)?.get("frozen_message_count"),
            Some(&serde_json::json!("12"))
        );
        assert_eq!(
            first
                .messages
                .iter()
                .filter_map(|message| message.content.as_deref())
                .collect::<Vec<_>>(),
            vec!["row-7", "row-8", "row-9", "row-10", "row-11"]
        );
        let tail = TranscriptProjectionBatch::prepare(
            "history",
            authority.epoch,
            "generation",
            12,
            vec![StoredMessage {
                id: None,
                conversation_id: "history".into(),
                role: "user".into(),
                content: Some("new-tail".into()),
                attachments_json: None,
                tool_calls_json: None,
                tool_result_json: None,
                created_at: "new-time".into(),
            }],
        )?;
        store.apply_transcript_projection(tail).await?;
        let second = store
            .get_history_page(
                context,
                history_request(
                    "history",
                    Some(first.snapshot.snapshot_id.clone()),
                    first.next_before_id.clone(),
                    5,
                    32768,
                ),
            )
            .await?;
        let validated = store
            .validate_history_snapshot(context, "history", &first.snapshot.snapshot_id)
            .await?;
        assert_eq!(
            serde_json::to_value(validated)?.get("frozen_message_count"),
            Some(&serde_json::json!("12")),
            "validation must retain the frozen count after tail append"
        );
        let last = store
            .get_history_page(
                context,
                history_request(
                    "history",
                    Some(first.snapshot.snapshot_id),
                    second.next_before_id.clone(),
                    5,
                    32768,
                ),
            )
            .await?;
        assert_eq!(
            second
                .messages
                .iter()
                .filter_map(|message| message.content.as_deref())
                .collect::<Vec<_>>(),
            vec!["row-2", "row-3", "row-4", "row-5", "row-6"]
        );
        assert_eq!(
            last.messages
                .iter()
                .filter_map(|message| message.content.as_deref())
                .collect::<Vec<_>>(),
            vec!["row-0", "row-1"]
        );
        assert!(!last.has_more);
        assert!(last.next_before_id.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn frozen_history_binds_canonical_tail_with_nonmonotonic_message_ids() -> Result<()> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "history-low-id",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database)?;
        store
            .create_conversation(new_conversation("history"))
            .await?;
        let records = [200, 100]
            .into_iter()
            .map(|id| stored_message("history", Some(id), "frozen"))
            .collect::<Vec<_>>();
        store.save_messages("history", &records).await?;
        let authority = store
            .ensure_projection_epoch(EnsureConversationProjectionRequest {
                conversation: new_conversation("history"),
                expected_tombstone_epoch: None,
            })
            .await?
            .authority;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(5))?;
        let first = store
            .get_history_page(context, history_request("history", None, None, 5, 32768))
            .await?;
        assert_eq!(first.snapshot.frozen_message_count, "2");
        assert_eq!(first.snapshot.frozen_head.as_deref(), Some("100"));
        store
            .apply_transcript_projection(TranscriptProjectionBatch::prepare(
                "history",
                authority.epoch,
                "generation",
                0,
                vec![stored_message("history", None, "tail")],
            )?)
            .await?;
        let validated = store
            .validate_history_snapshot(context, "history", &first.snapshot.snapshot_id)
            .await?;
        assert_eq!(validated.frozen_message_count, "2");
        assert_eq!(validated.frozen_head.as_deref(), Some("100"));
        let latest = store
            .get_history_page(context, history_request("history", None, None, 5, 32768))
            .await?;
        assert_eq!(latest.snapshot.frozen_head.as_deref(), Some("201"));
        assert_eq!(latest.snapshot.frozen_message_count, "3");
        let ids = store
            .get_messages("history")
            .await?
            .iter()
            .filter_map(|message| message.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec![200, 100, 201]);

        // A corrupted local token must not bind an unrelated row to this ordinal.
        let raw = first
            .snapshot
            .snapshot_id
            .strip_prefix("hs2:")
            .ok_or_else(|| MemoryError::SerializationError("snapshot prefix".into()))?;
        let mut corrupt: serde_json::Value = serde_json::from_str(raw)?;
        corrupt["h"] = serde_json::json!(200);
        assert!(
            store
                .validate_history_snapshot(context, "history", &format!("hs2:{corrupt}"))
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn frozen_history_budget_counts_escaped_text_and_deferred_entries() -> Result<()> {
        let store = SqliteConversationStore::from_database(SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "history-budget",
            Some("workspace"),
        )?)?;
        store
            .create_conversation(new_conversation("history"))
            .await?;
        let rows = (1..=3)
            .map(|id| {
                let mut row = stored_message("history", Some(id), &"中文🙂\n\"\\".repeat(90));
                row.attachments_json =
                    Some(serde_json::json!({"oversized": "x".repeat(20_000)}).to_string());
                row
            })
            .collect::<Vec<_>>();
        store.save_messages("history", &rows).await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(5))?;
        let request = history_request("history", None, None, 2, 16_384);
        let page = store.get_history_page(context, request.clone()).await?;
        assert_eq!(page.messages.len(), 2);
        assert_eq!(page.deferred_fields.len(), 2);
        assert!(page.has_more);
        let expected = serde_json::to_vec(&page)?;

        let mut request = StoreHistoryPageRequest {
            snapshot: Some(page.snapshot.snapshot_id.clone()),
            byte_budget: expected.len(),
            ..request
        };
        let exact = store.get_history_page(context, request.clone()).await?;
        assert_eq!(serde_json::to_vec(&exact)?, expected);

        request.byte_budget -= 1;
        let trimmed = store.get_history_page(context, request.clone()).await?;
        assert!(trimmed.has_more);
        assert_eq!(trimmed.messages.len(), 1);
        assert_eq!(trimmed.messages[0].id, rows[2].id);
        request.before = trimmed.next_before_id;
        let older = store.get_history_page(context, request).await?;
        assert_eq!(older.messages.last().and_then(|row| row.id), rows[1].id);
        Ok(())
    }

    #[tokio::test]
    async fn frozen_history_content_is_utf8_complete_and_replacement_invalidates_snapshot()
    -> Result<()> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "history-content",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database)?;
        store
            .create_conversation(new_conversation("history"))
            .await?;
        let body = "中文🙂 / text\n".repeat(1000);
        let message = StoredMessage {
            id: Some(9_007_199_254_740_993),
            conversation_id: "history".into(),
            role: "user".into(),
            content: Some(body.clone()),
            attachments_json: None,
            tool_calls_json: None,
            tool_result_json: None,
            created_at: "time".into(),
        };
        store
            .save_messages("history", std::slice::from_ref(&message))
            .await?;
        let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(5))?;
        let page = store
            .get_history_page(context, history_request("history", None, None, 5, 4096))
            .await?;
        assert_eq!(
            page.messages.first().and_then(|message| message.id),
            message.id
        );
        let reference = page
            .content_refs
            .get("9007199254740993")
            .ok_or_else(|| MemoryError::NotFound("body ref".into()))?;
        assert_eq!(
            reference.bytes,
            Some(
                u64::try_from(body.len())
                    .map_err(|error| MemoryError::SerializationError(error.to_string()))?
            )
        );
        let mut cursor = None;
        let mut joined = String::new();
        loop {
            let chunk = store
                .read_history_content(
                    context,
                    StoreHistoryContentRequest {
                        conversation_id: "history".into(),
                        snapshot: page.snapshot.snapshot_id.clone(),
                        reference: reference.reference.clone(),
                        cursor: cursor.clone(),
                        limit: 17,
                    },
                )
                .await?;
            joined.push_str(&chunk.content);
            if chunk.complete {
                assert!(chunk.next_cursor.is_none());
                break;
            }
            assert_ne!(chunk.next_cursor, cursor);
            assert!(!chunk.content.is_empty());
            cursor = chunk.next_cursor;
        }
        assert_eq!(joined, body);
        let mut replacement = message;
        replacement.content = Some("replacement".into());
        store.save_messages("history", &[replacement]).await?;
        assert!(
            store
                .validate_history_snapshot(context, "history", &page.snapshot.snapshot_id)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn canonical_messages_use_shared_versions_without_hidden_block_arrays() -> Result<()> {
        use crate::memory::conversation::{
            project_message, restore_message, transcript_projection_message_digest,
        };
        use echo_core::agent::{AssistantMessageBlock, AssistantPhase};
        use echo_core::llm::types::Message;
        let path = std::env::temp_dir().join(format!(
            "echo-conversation-format-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let store = SqliteConversationStore::new(&path)?;
        store
            .create_conversation(new_conversation("normalized"))
            .await?;
        let block = AssistantMessageBlock {
            provider_source: None,
            block_id: "b".into(),
            request_id: "r".into(),
            sequence: 1,
            phase: AssistantPhase::FinalAnswer,
            delta: "原始🙂".repeat(4000),
            complete: true,
            provider: Some("fixture".into()),
            reasoning: None,
        };
        let mut native = Message::assistant("visible".to_string());
        native.assistant_blocks = Some(vec![block.clone()]);
        native.approved_assistant_blocks = Some(vec![block]);
        let mut projected = project_message("normalized", &native)?;
        let mut attachments: serde_json::Value =
            serde_json::from_str(projected.attachments_json.as_deref().unwrap_or("null"))?;
        attachments["consumer_key"] = serde_json::json!({"keep":null});
        projected.attachments_json = Some(serde_json::to_string(&attachments)?);
        let digest = transcript_projection_message_digest(&projected)?;
        store.save_messages("normalized", &[projected]).await?;
        let connection =
            Connection::open(&path).map_err(|e| memory_io_error("inspection open failed", e))?;
        let deltas: i64 = connection
            .query_row("SELECT COUNT(*) FROM echo_agent_output_delta", [], |row| {
                row.get(0)
            })
            .map_err(|e| memory_io_error("normalized delta read failed", e))?;
        assert_eq!(deltas, 1);
        let (version,opaque,envelope):(Option<String>,Option<String>,Option<String>)=connection.query_row("SELECT native_version_id,attachments_content_id,native_envelope_content_id FROM echo_agent_message WHERE conversation_id='normalized'",[],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).map_err(|e|memory_io_error("canonical references read failed",e))?;
        assert!(version.is_some());
        assert!(opaque.is_none());
        let envelope = envelope
            .ok_or_else(|| MemoryError::SerializationError("native envelope missing".into()))?;
        let payload: Vec<u8> = connection
            .query_row(
                "SELECT payload FROM echo_agent_content_blob WHERE content_id=?1",
                params![envelope],
                |row| row.get(0),
            )
            .map_err(|e| memory_io_error("envelope read failed", e))?;
        assert!(
            payload.len() < 1000,
            "known native arrays must not be hidden in envelope content"
        );
        let restored = store.get_messages("normalized").await?;
        let message = restored
            .first()
            .ok_or_else(|| MemoryError::SerializationError("restored message missing".into()))?;
        assert_eq!(digest, transcript_projection_message_digest(message)?);
        assert_eq!(
            serde_json::to_value(restore_message(message)?)?,
            serde_json::to_value(native)?
        );
        Ok(())
    }

    fn stored_message(conversation_id: &str, id: Option<i64>, content: &str) -> StoredMessage {
        StoredMessage {
            id,
            conversation_id: conversation_id.to_string(),
            role: "user".to_string(),
            content: Some(content.to_string()),
            attachments_json: None,
            tool_calls_json: None,
            tool_result_json: None,
            created_at: "2026-08-13T00:00:00Z".to_string(),
        }
    }

    #[tokio::test]
    async fn save_rebinds_copied_messages_to_the_explicit_target() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("echo-copy-target-{}.sqlite", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(&path)?;
        store
            .create_conversation(new_conversation("source"))
            .await?;
        store
            .create_conversation(new_conversation("target"))
            .await?;
        store
            .save_messages("target", &[stored_message("source", None, "copied")])
            .await?;
        assert!(store.get_messages("source").await?.is_empty());
        let target = store.get_messages("target").await?;
        assert_eq!(target.len(), 1);
        assert_eq!(
            target.first().map(|m| m.conversation_id.as_str()),
            Some("target")
        );
        Ok(())
    }

    #[tokio::test]
    async fn indexed_page_does_not_decode_unrequested_older_messages() -> Result<()> {
        let path = std::env::temp_dir().join(format!("echo-page-{}.sqlite", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(&path)?;
        store.create_conversation(new_conversation("page")).await?;
        let messages = (1..=5)
            .map(|id| stored_message("page", Some(id), &format!("row-{id}")))
            .collect::<Vec<_>>();
        store.save_messages("page", &messages).await?;
        execute_test_sql(
            &store,
            "UPDATE echo_agent_content_blob SET payload=x'FF',byte_length=1 WHERE content_id=(SELECT content_id FROM echo_agent_message WHERE id=1)",
        )?;
        let first = store.get_message_page("page", None, 2).await?;
        assert_eq!(
            first
                .messages
                .iter()
                .filter_map(|m| m.id)
                .collect::<Vec<_>>(),
            vec![4, 5]
        );
        assert_eq!(first.next_before_id, Some(4));
        let second = store
            .get_message_page("page", first.next_before_id, 2)
            .await?;
        assert_eq!(
            second
                .messages
                .iter()
                .filter_map(|m| m.id)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert!(
            store
                .get_message_page("page", second.next_before_id, 2)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn replay_keeps_original_applied_authority_after_later_revision() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("echo-receipt-{}.sqlite", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(&path)?;
        store
            .ensure_projection_epoch(ensure_projection_request("receipt-stable", None))
            .await?;
        let first = projection_batch("receipt-stable", 1, "generation", 0, &["one"])?;
        let applied = store.apply_transcript_projection(first.clone()).await?;
        store
            .apply_transcript_projection(projection_batch(
                "receipt-stable",
                1,
                "generation",
                1,
                &["two"],
            )?)
            .await?;
        let replay = store.apply_transcript_projection(first).await?;
        assert_eq!(
            replay.status,
            TranscriptProjectionApplyStatus::AlreadyApplied
        );
        assert_eq!(
            replay.authority, applied.authority,
            "replay must report the persisted operation receipt, not invent a later revision"
        );
        Ok(())
    }

    fn new_conversation(conversation_id: &str) -> NewConversation {
        NewConversation {
            conversation_id: conversation_id.to_string(),
            user_id: "local".to_string(),
            agent_type: None,
            title: None,
        }
    }

    fn projection_batch(
        conversation_id: &str,
        epoch: u64,
        generation_id: &str,
        first_ordinal: u64,
        contents: &[&str],
    ) -> Result<TranscriptProjectionBatch> {
        TranscriptProjectionBatch::prepare(
            conversation_id,
            epoch,
            generation_id,
            first_ordinal,
            contents
                .iter()
                .map(|content| stored_message(conversation_id, None, content))
                .collect(),
        )
    }

    fn ensure_projection_request(
        conversation_id: &str,
        expected_tombstone_epoch: Option<u64>,
    ) -> EnsureConversationProjectionRequest {
        EnsureConversationProjectionRequest {
            conversation: new_conversation(conversation_id),
            expected_tombstone_epoch,
        }
    }

    #[tokio::test]
    async fn transcript_transaction_cannot_append_to_a_different_database_owner() -> Result<()> {
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "transaction-test",
            Some("workspace"),
        )?;
        let foreign = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "transaction-test",
            Some("workspace"),
        )?;
        let conversation = SqliteConversationStore::from_database(database.clone())?;
        let ep = conversation
            .ensure_projection_epoch(ensure_projection_request("conversation", None))
            .await?;
        let batch = projection_batch(
            "conversation",
            ep.authority.epoch,
            "generation",
            0,
            &["body"],
        )?;
        let participant = SqliteConversationTransaction::for_store(&conversation)
            .ok_or_else(|| MemoryError::Unsupported("missing SQLite participant".into()))?;
        foreign.transaction_blocking(None, |transaction| {
            assert!(participant.lookup(transaction, &batch).is_err());
            assert!(
                participant
                    .append(transaction, batch.clone(), None)
                    .is_err()
            );
            Ok(())
        })?;
        database.transaction_blocking(None, |transaction| {
            assert!(participant.lookup(transaction, &batch)?.is_none());
            let receipt = participant.append(transaction, batch.clone(), None)?;
            assert_eq!(receipt.status, TranscriptProjectionApplyStatus::Applied);
            assert!(participant.lookup(transaction, &batch)?.is_some());
            Ok(())
        })?;
        assert_eq!(conversation.count_messages("conversation").await?, 1);
        Ok(())
    }

    fn managed_import(
        conversation_id: &str,
        expected_epoch: u64,
        expected_revision: u64,
        contents: &[&str],
    ) -> Result<ManagedConversationImport> {
        ManagedConversationImport::prepare(
            conversation_id,
            expected_epoch,
            expected_revision,
            contents
                .iter()
                .map(|content| stored_message(conversation_id, None, content))
                .collect(),
        )
    }

    fn managed_delete(
        conversation_id: &str,
        expected_epoch: u64,
    ) -> Result<ManagedConversationDelete> {
        ManagedConversationDelete::prepare(conversation_id, expected_epoch)
    }

    fn managed_metadata_update(
        conversation_id: &str,
        expected_epoch: u64,
        expected_revision: u64,
        title: &str,
        summary: &str,
        compressed_before_id: i64,
    ) -> Result<ManagedConversationMetadataUpdate> {
        ManagedConversationMetadataUpdate::prepare(
            conversation_id,
            expected_epoch,
            expected_revision,
            Some(title.to_string()),
            Some(summary.to_string()),
            Some(compressed_before_id),
        )
    }

    fn is_managed_projection_error<T>(result: Result<T>) -> bool {
        matches!(
            result,
            Err(echo_core::error::ReactError::Memory(error))
                if matches!(
                    error.as_ref(),
                    MemoryError::ManagedConversationRequiresProjection(_)
                )
        )
    }

    fn is_deadline_exceeded<T>(result: Result<T>) -> bool {
        matches!(
            result,
            Err(echo_core::error::ReactError::Memory(error))
                if matches!(error.as_ref(), MemoryError::DeadlineExceeded(_))
        )
    }

    fn execute_test_sql(store: &SqliteConversationStore, sql: &str) -> Result<()> {
        store.database.read_blocking(None, |guard| {
            guard
                .execute_batch(sql)
                .map_err(|error| memory_io_error("execute SQLite test fault", error))?;
            Ok(())
        })
    }

    #[tokio::test]
    async fn projection_epoch_recreation_requires_a_matching_tombstone() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(dir.join("conversations.db"))?;

        let absent = store
            .ensure_projection_epoch(ensure_projection_request("absent-epoch", Some(7)))
            .await?;
        assert_eq!(
            absent.status,
            ConversationProjectionEpochStatus::EpochConflict
        );
        assert!(store.get_conversation("absent-epoch").await?.is_none());
        assert_eq!(
            store
                .ensure_projection_epoch(ensure_projection_request("absent-epoch", None))
                .await?
                .status,
            ConversationProjectionEpochStatus::Created
        );
        assert_eq!(
            store
                .ensure_projection_epoch(ensure_projection_request("absent-epoch", Some(1)))
                .await?
                .status,
            ConversationProjectionEpochStatus::EpochConflict
        );
        assert_eq!(
            store
                .ensure_projection_epoch(ensure_projection_request("absent-epoch", None))
                .await?
                .status,
            ConversationProjectionEpochStatus::Existing
        );

        store
            .create_conversation(new_conversation("legacy-epoch"))
            .await?;
        store
            .save_messages(
                "legacy-epoch",
                &[stored_message("legacy-epoch", None, "before-conflict")],
            )
            .await?;
        let legacy = store
            .ensure_projection_epoch(ensure_projection_request("legacy-epoch", Some(1)))
            .await?;
        assert_eq!(
            legacy.status,
            ConversationProjectionEpochStatus::EpochConflict
        );
        assert_eq!(store.count_messages("legacy-epoch").await?, 1);
        assert_eq!(
            store
                .ensure_projection_epoch(ensure_projection_request("legacy-epoch", None))
                .await?
                .status,
            ConversationProjectionEpochStatus::AdoptedLegacy
        );

        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn projection_authority_query_is_read_only_and_fails_closed_on_corruption() -> Result<()>
    {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(dir.join("conversations.db"))?;

        assert!(
            store
                .get_projection_authority("authority-live")
                .await?
                .is_none()
        );
        assert!(store.get_conversation("authority-live").await?.is_none());
        let acquired = store
            .ensure_projection_epoch(ensure_projection_request("authority-live", None))
            .await?;
        assert_eq!(acquired.status, ConversationProjectionEpochStatus::Created);
        assert_eq!(
            store
                .get_projection_authority_with_context(
                    PersistenceCallContext {
                        absolute_deadline_unix_ms: i64::MAX,
                    },
                    "authority-live",
                )
                .await?,
            Some(acquired.authority.clone())
        );

        store
            .create_conversation(new_conversation("authority-legacy"))
            .await?;
        assert!(
            store
                .get_projection_authority("authority-legacy")
                .await?
                .is_none()
        );
        assert_eq!(
            store
                .ensure_projection_epoch(ensure_projection_request("authority-legacy", None))
                .await?
                .status,
            ConversationProjectionEpochStatus::AdoptedLegacy
        );

        let deleted = store
            .delete_managed_conversation(managed_delete(
                "authority-live",
                acquired.authority.epoch,
            )?)
            .await?;
        let deleted_authority = store
            .get_projection_authority("authority-live")
            .await?
            .ok_or_else(|| MemoryError::NotFound("deleted authority".to_string()))?;
        assert_eq!(deleted_authority.conversation_id, "authority-live");
        assert_eq!(deleted_authority.epoch, deleted.deleted_epoch);
        assert_eq!(
            deleted_authority.revision,
            acquired.authority.revision.checked_add(1).ok_or_else(|| {
                MemoryError::Unsupported("deleted authority revision overflow".to_string())
            })?
        );
        assert_eq!(
            deleted_authority.lifecycle,
            ConversationProjectionLifecycle::Deleted
        );
        assert_eq!(
            deleted_authority.delete_receipt_retention_floor_epoch,
            deleted.retention_floor_epoch
        );

        store
            .ensure_projection_epoch(ensure_projection_request("authority-corrupt", None))
            .await?;
        execute_test_sql(
            &store,
            "PRAGMA ignore_check_constraints = ON;
             UPDATE echo_agent_conversation_projection SET lifecycle = 'corrupt'
             WHERE conversation_id = 'authority-corrupt';
             PRAGMA ignore_check_constraints = OFF;",
        )?;
        let query = store.get_projection_authority("authority-corrupt").await;
        assert!(matches!(
            query,
            Err(echo_core::error::ReactError::Memory(error))
                if matches!(error.as_ref(), MemoryError::SerializationError(_))
        ));
        let lifecycle=store.database.read_blocking(None,|guard| {
            Ok(guard.query_row("SELECT lifecycle FROM echo_agent_conversation_projection WHERE conversation_id=?1",params!["authority-corrupt"],|row|row.get::<_,String>(0)).map_err(|error|memory_io_error("query corrupt projection lifecycle",error))?)
        })?;
        assert_eq!(lifecycle, "corrupt");

        let invalid = store.get_projection_authority("  ").await;
        assert!(matches!(
            invalid,
            Err(echo_core::error::ReactError::Memory(error))
                if matches!(error.as_ref(), MemoryError::SerializationError(_))
        ));

        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn transcript_projection_rejects_non_contiguous_generation_batches() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(dir.join("conversations.db"))?;
        store
            .ensure_projection_epoch(ensure_projection_request("frontier", None))
            .await?;

        let ordinal_ten = store
            .apply_transcript_projection(projection_batch(
                "frontier",
                1,
                "generation-a",
                10,
                &["ordinal-10"],
            )?)
            .await?;
        assert!(matches!(
            ordinal_ten.status,
            TranscriptProjectionApplyStatus::Conflict {
                kind: TranscriptProjectionConflictKind::OrdinalDigest,
                ..
            }
        ));
        assert_eq!(ordinal_ten.authority.revision, 1);
        assert_eq!(store.count_messages("frontier").await?, 0);

        let first = projection_batch("frontier", 1, "generation-a", 0, &["ordinal-0"])?;
        assert_eq!(
            store
                .apply_transcript_projection(first.clone())
                .await?
                .status,
            TranscriptProjectionApplyStatus::Applied
        );
        assert_eq!(
            store.apply_transcript_projection(first).await?.status,
            TranscriptProjectionApplyStatus::AlreadyApplied
        );

        let gap = store
            .apply_transcript_projection(projection_batch(
                "frontier",
                1,
                "generation-a",
                2,
                &["ordinal-2"],
            )?)
            .await?;
        assert!(matches!(
            gap.status,
            TranscriptProjectionApplyStatus::Conflict {
                kind: TranscriptProjectionConflictKind::OrdinalDigest,
                ..
            }
        ));
        assert_eq!(gap.authority.revision, 2);
        assert_eq!(store.count_messages("frontier").await?, 1);

        assert_eq!(
            store
                .apply_transcript_projection(projection_batch(
                    "frontier",
                    1,
                    "generation-a",
                    1,
                    &["ordinal-1"],
                )?)
                .await?
                .status,
            TranscriptProjectionApplyStatus::Applied
        );
        let late_zero = store
            .apply_transcript_projection(projection_batch(
                "frontier",
                1,
                "generation-a",
                0,
                &["late-ordinal-0"],
            )?)
            .await?;
        assert!(matches!(
            late_zero.status,
            TranscriptProjectionApplyStatus::Conflict {
                kind: TranscriptProjectionConflictKind::OrdinalDigest,
                ..
            }
        ));
        assert_eq!(late_zero.authority.revision, 3);
        let messages = store.get_messages("frontier").await?;
        assert_eq!(
            messages
                .iter()
                .filter_map(|message| message.content.as_deref())
                .collect::<Vec<_>>(),
            vec!["ordinal-0", "ordinal-1"]
        );

        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn atomic_projection_is_idempotent_and_merges_generations() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(dir.join("conversations.db"))?;
        assert_eq!(
            store.projection_capability(),
            ConversationProjectionCapability::AtomicV1
        );
        let acquired = store
            .ensure_projection_epoch(ensure_projection_request("atomic", None))
            .await?;
        assert_eq!(acquired.status, ConversationProjectionEpochStatus::Created);

        let first = projection_batch("atomic", 1, "generation-a", 0, &["a0", "a1"])?;
        assert_eq!(
            store
                .apply_transcript_projection(first.clone())
                .await?
                .status,
            TranscriptProjectionApplyStatus::Applied
        );
        assert_eq!(
            store.apply_transcript_projection(first).await?.status,
            TranscriptProjectionApplyStatus::AlreadyApplied
        );
        assert_eq!(
            store
                .apply_transcript_projection(projection_batch(
                    "atomic",
                    1,
                    "generation-b",
                    0,
                    &["b0"],
                )?)
                .await?
                .status,
            TranscriptProjectionApplyStatus::Applied
        );
        let messages = store.get_messages("atomic").await?;
        assert_eq!(
            messages
                .iter()
                .filter_map(|message| message.content.as_deref())
                .collect::<Vec<_>>(),
            vec!["a0", "a1", "b0"]
        );

        let conflict = store
            .apply_transcript_projection(projection_batch(
                "atomic",
                1,
                "generation-a",
                0,
                &["changed"],
            )?)
            .await?;
        assert!(matches!(
            conflict.status,
            TranscriptProjectionApplyStatus::Conflict {
                kind: TranscriptProjectionConflictKind::OrdinalDigest,
                ..
            }
        ));
        assert_eq!(store.count_messages("atomic").await?, 3);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn managed_projection_context_rejects_expired_deadlines() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let db_path = dir.join("conversations.db");
        let store = SqliteConversationStore::new(&db_path)?;
        assert_eq!(
            store.persistence_call_capability(),
            PersistenceCallCapability::AbsoluteDeadlineV1
        );
        let expired = PersistenceCallContext {
            absolute_deadline_unix_ms: 0,
        };

        assert!(is_deadline_exceeded(
            store
                .ensure_projection_epoch_with_context(
                    expired,
                    ensure_projection_request("expired", None),
                )
                .await
        ));
        assert!(is_deadline_exceeded(
            store
                .get_projection_authority_with_context(expired, "expired")
                .await
        ));
        assert!(is_deadline_exceeded(
            store
                .apply_transcript_projection_with_context(
                    expired,
                    projection_batch("expired", 1, "generation", 0, &["message"])?
                )
                .await
        ));
        assert!(is_deadline_exceeded(
            store
                .import_managed_messages_with_context(
                    expired,
                    managed_import("expired", 1, 0, &["message"])?
                )
                .await
        ));
        assert!(is_deadline_exceeded(
            store
                .update_managed_conversation_with_context(
                    expired,
                    managed_metadata_update("expired", 1, 0, "title", "summary", 1)?
                )
                .await
        ));
        assert!(is_deadline_exceeded(
            store
                .delete_managed_conversation_with_context(expired, managed_delete("expired", 1)?)
                .await
        ));
        assert!(store.get_conversation("expired").await?.is_none());

        let database = store.database.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocker = std::thread::spawn(move || -> Result<()> {
            database.read_blocking(None, |_| {
                locked_tx.send(()).map_err(|error| {
                    MemoryError::IoError(format!("publish SQLite deadline blocker: {error}"))
                })?;
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .map_err(|error| {
                        MemoryError::IoError(format!("release SQLite deadline blocker: {error}"))
                    })?;
                Ok(())
            })
        });
        locked_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|error| {
                MemoryError::IoError(format!("wait for SQLite deadline blocker: {error}"))
            })?;
        let locked_context =
            PersistenceCallContext::with_timeout(std::time::Duration::from_millis(25))?;
        let (locked_result, release_result) = tokio::join!(
            store.ensure_projection_epoch_with_context(
                locked_context,
                ensure_projection_request("locked-expiry", None),
            ),
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(75)).await;
                release_tx.send(()).map_err(|error| {
                    MemoryError::IoError(format!("release SQLite deadline blocker: {error}"))
                })
            }
        );
        release_result?;
        blocker
            .join()
            .map_err(|_| MemoryError::IoError("SQLite deadline blocker panicked".to_string()))??;
        assert!(is_deadline_exceeded(locked_result));
        assert!(store.get_conversation("locked-expiry").await?.is_none());

        let transaction_blocker = Connection::open(&db_path)
            .map_err(|error| memory_io_error("open SQLite transaction blocker", error))?;
        transaction_blocker
            .execute_batch("PRAGMA busy_timeout=2000; BEGIN IMMEDIATE")
            .map_err(|error| memory_io_error("begin SQLite transaction blocker", error))?;
        let transaction_context =
            PersistenceCallContext::with_timeout(std::time::Duration::from_millis(25))?;
        let (transaction_result, release_result) = tokio::join!(
            store.ensure_projection_epoch_with_context(
                transaction_context,
                ensure_projection_request("transaction-expiry", None),
            ),
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(75)).await;
                transaction_blocker
                    .execute_batch("ROLLBACK")
                    .map_err(|error| memory_io_error("release SQLite transaction blocker", error))
            }
        );
        release_result?;
        assert!(is_deadline_exceeded(transaction_result));
        assert!(
            store
                .get_conversation("transaction-expiry")
                .await?
                .is_none()
        );

        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn managed_import_uses_revision_cas_and_fences_raw_mutators() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(dir.join("conversations.db"))?;
        store
            .create_conversation(new_conversation("managed-import"))
            .await?;
        store
            .save_messages(
                "managed-import",
                &[stored_message("managed-import", None, "legacy")],
            )
            .await?;
        let adopted = store
            .ensure_projection_epoch(ensure_projection_request("managed-import", None))
            .await?;
        assert_eq!(
            adopted.status,
            ConversationProjectionEpochStatus::AdoptedLegacy
        );
        assert!(is_managed_projection_error(
            store
                .save_messages(
                    "managed-import",
                    &[stored_message("managed-import", None, "raw-overwrite")],
                )
                .await
        ));
        assert!(is_managed_projection_error(
            store.delete_conversation("managed-import").await
        ));
        assert!(is_managed_projection_error(
            store
                .ensure_conversation(new_conversation("managed-import"))
                .await
        ));
        assert!(is_managed_projection_error(
            store
                .create_conversation(new_conversation("managed-import"))
                .await
        ));
        assert!(is_managed_projection_error(
            store
                .update_conversation("managed-import", Some("late"), Some("late"), Some(1))
                .await
        ));

        let old_batch = projection_batch(
            "managed-import",
            adopted.authority.epoch,
            "pre-import-generation",
            0,
            &["old-projection"],
        )?;
        let projected = store.apply_transcript_projection(old_batch.clone()).await?;
        assert_eq!(projected.status, TranscriptProjectionApplyStatus::Applied);
        let import = managed_import(
            "managed-import",
            adopted.authority.epoch,
            projected.authority.revision,
            &["restored"],
        )?;
        let imported = store.import_managed_messages(import.clone()).await?;
        assert_eq!(imported.status, TranscriptProjectionApplyStatus::Applied);
        let repeated = store.import_managed_messages(import.clone()).await?;
        assert_eq!(
            repeated.status,
            TranscriptProjectionApplyStatus::AlreadyApplied
        );
        let mut tampered_import = import;
        tampered_import.messages = vec![stored_message("managed-import", None, "tampered")];
        assert!(
            store
                .import_managed_messages(tampered_import)
                .await
                .is_err()
        );
        let late_old_projection = store.apply_transcript_projection(old_batch).await?;
        assert!(matches!(
            late_old_projection.status,
            TranscriptProjectionApplyStatus::Fenced {
                current_epoch: 2,
                ..
            }
        ));
        let stale = store
            .import_managed_messages(managed_import(
                "managed-import",
                imported.authority.epoch,
                adopted.authority.revision,
                &["stale"],
            )?)
            .await?;
        assert!(matches!(
            stale.status,
            TranscriptProjectionApplyStatus::Conflict {
                kind: TranscriptProjectionConflictKind::Revision,
                ..
            }
        ));
        let messages = store.get_messages("managed-import").await?;
        assert_eq!(
            messages
                .first()
                .and_then(|message| message.content.as_deref()),
            Some("restored")
        );
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn generation_bound_import_seeds_projection_frontier() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(dir.join("conversations.db"))?;
        let acquired = store
            .ensure_projection_epoch(ensure_projection_request("import-frontier", None))
            .await?;
        let imported_message = crate::memory::conversation::project_message(
            "import-frontier",
            &echo_core::llm::types::Message::user("restored".to_string()),
        )?;
        let import = ManagedConversationImport::prepare_for_generation(
            "import-frontier",
            acquired.authority.epoch,
            acquired.authority.revision,
            "import-frontier",
            vec![imported_message.clone()],
        )?;
        let imported = store.import_managed_messages(import.clone()).await?;
        assert_eq!(imported.status, TranscriptProjectionApplyStatus::Applied);
        let locator = store
            .get_latest_managed_import("import-frontier")
            .await?
            .ok_or_else(|| MemoryError::NotFound("managed import locator".to_string()))?;
        assert!(locator.matches(&import));
        let renamed = store
            .update_managed_conversation(ManagedConversationMetadataUpdate::prepare(
                "import-frontier",
                imported.authority.epoch,
                imported.authority.revision,
                Some("Renamed".to_string()),
                None,
                None,
            )?)
            .await?;
        assert_eq!(
            renamed.status,
            ManagedConversationMetadataUpdateStatus::Updated
        );
        let repeated = store.import_managed_messages(import).await?;
        assert_eq!(
            repeated.status,
            TranscriptProjectionApplyStatus::AlreadyApplied
        );
        assert_eq!(repeated.authority.revision, imported.authority.revision);
        assert_eq!(
            store
                .get_latest_managed_import("import-frontier")
                .await?
                .map(|locator| locator.applied_revision),
            Some(imported.authority.revision)
        );
        let replay = TranscriptProjectionBatch::prepare(
            "import-frontier",
            imported.authority.epoch,
            "import-frontier",
            0,
            vec![imported_message],
        )?;
        assert!(matches!(
            store.apply_transcript_projection(replay).await?.status,
            TranscriptProjectionApplyStatus::Conflict {
                kind: TranscriptProjectionConflictKind::OrdinalDigest,
                ..
            }
        ));
        let appended = store
            .apply_transcript_projection(projection_batch(
                "import-frontier",
                imported.authority.epoch,
                "import-frontier",
                1,
                &["next"],
            )?)
            .await?;
        assert_eq!(appended.status, TranscriptProjectionApplyStatus::Applied);
        assert_eq!(store.get_messages("import-frontier").await?.len(), 2);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn managed_metadata_update_is_idempotent_and_epoch_fenced() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(dir.join("conversations.db"))?;
        let acquired = store
            .ensure_projection_epoch(ensure_projection_request("metadata", None))
            .await?;
        let applied = store
            .apply_transcript_projection(projection_batch(
                "metadata",
                acquired.authority.epoch,
                "generation-a",
                0,
                &["message"],
            )?)
            .await?;
        let message_id = store
            .get_messages("metadata")
            .await?
            .first()
            .and_then(|message| message.id)
            .ok_or_else(|| MemoryError::NotFound("managed message id".to_string()))?;
        let update = managed_metadata_update(
            "metadata",
            applied.authority.epoch,
            applied.authority.revision,
            "title",
            "summary",
            message_id,
        )?;
        let updated = store.update_managed_conversation(update.clone()).await?;
        assert_eq!(
            updated.status,
            ManagedConversationMetadataUpdateStatus::Updated
        );
        assert_eq!(
            store
                .update_managed_conversation(update.clone())
                .await?
                .status,
            ManagedConversationMetadataUpdateStatus::AlreadyUpdated
        );
        let mut tampered = update.clone();
        tampered.summary = Some("tampered".to_string());
        assert!(store.update_managed_conversation(tampered).await.is_err());
        let stale = store
            .update_managed_conversation(managed_metadata_update(
                "metadata",
                updated.authority.epoch,
                applied.authority.revision,
                "stale",
                "stale",
                message_id,
            )?)
            .await?;
        assert_eq!(
            stale.status,
            ManagedConversationMetadataUpdateStatus::RevisionConflict
        );
        let conversation = store
            .get_conversation("metadata")
            .await?
            .ok_or_else(|| MemoryError::NotFound("managed conversation".to_string()))?;
        assert_eq!(conversation.title.as_deref(), Some("title"));
        assert_eq!(conversation.summary.as_deref(), Some("summary"));
        assert_eq!(conversation.compressed_before_id, Some(message_id));

        let imported = store
            .import_managed_messages(managed_import(
                "metadata",
                updated.authority.epoch,
                updated.authority.revision,
                &["replacement"],
            )?)
            .await?;
        let after_import = store
            .get_conversation("metadata")
            .await?
            .ok_or_else(|| MemoryError::NotFound("conversation after import".to_string()))?;
        assert!(after_import.summary.is_none());
        assert!(after_import.compressed_before_id.is_none());
        assert_eq!(
            store.update_managed_conversation(update).await?.status,
            ManagedConversationMetadataUpdateStatus::EpochConflict
        );
        let replacement_id = store
            .get_messages("metadata")
            .await?
            .first()
            .and_then(|message| message.id)
            .ok_or_else(|| MemoryError::NotFound("imported message id".to_string()))?;
        let after_import = managed_metadata_update(
            "metadata",
            imported.authority.epoch,
            imported.authority.revision,
            "new-title",
            "new-summary",
            replacement_id,
        )?;
        let updated_again = store
            .update_managed_conversation(after_import.clone())
            .await?;
        let deleted = store
            .delete_managed_conversation(managed_delete("metadata", updated_again.authority.epoch)?)
            .await?;
        assert_eq!(deleted.status, ManagedConversationDeleteStatus::Deleted);
        let recreated = store
            .ensure_projection_epoch(ensure_projection_request(
                "metadata",
                Some(updated_again.authority.epoch),
            ))
            .await?;
        assert_eq!(
            store
                .update_managed_conversation(after_import)
                .await?
                .status,
            ManagedConversationMetadataUpdateStatus::EpochConflict
        );
        assert!(is_managed_projection_error(
            store
                .update_conversation("metadata", Some("late"), Some("late"), Some(1))
                .await
        ));
        let conversation = store
            .get_conversation("metadata")
            .await?
            .ok_or_else(|| MemoryError::NotFound("recreated conversation".to_string()))?;
        assert_eq!(recreated.authority.epoch, 3);
        assert!(conversation.title.is_none());
        assert!(conversation.summary.is_none());
        assert!(conversation.compressed_before_id.is_none());
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn managed_delete_receipt_fences_late_effects_and_survives_recreate() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(dir.join("conversations.db"))?;
        let acquired = store
            .ensure_projection_epoch(ensure_projection_request("delete-fence", None))
            .await?;
        let batch = projection_batch("delete-fence", 1, "generation-a", 0, &["before"])?;
        assert_eq!(
            store
                .apply_transcript_projection(batch.clone())
                .await?
                .status,
            TranscriptProjectionApplyStatus::Applied
        );
        let delete = managed_delete("delete-fence", acquired.authority.epoch)?;
        assert_eq!(
            store
                .delete_managed_conversation(delete.clone())
                .await?
                .status,
            ManagedConversationDeleteStatus::Deleted
        );
        assert_eq!(
            store
                .delete_managed_conversation(delete.clone())
                .await?
                .status,
            ManagedConversationDeleteStatus::AlreadyDeleted
        );
        let mut tampered_delete = delete.clone();
        tampered_delete.payload_digest = "different-delete-payload".to_string();
        assert!(
            store
                .delete_managed_conversation(tampered_delete)
                .await
                .is_err()
        );
        assert!(store.get_conversation("delete-fence").await?.is_none());
        assert_eq!(
            store
                .ensure_projection_epoch(ensure_projection_request("delete-fence", None))
                .await?
                .status,
            ConversationProjectionEpochStatus::Tombstoned
        );

        let recreated = store
            .ensure_projection_epoch(ensure_projection_request("delete-fence", Some(1)))
            .await?;
        assert_eq!(
            recreated.status,
            ConversationProjectionEpochStatus::Recreated
        );
        assert_eq!(recreated.authority.epoch, 2);
        assert_eq!(
            store.delete_managed_conversation(delete).await?.status,
            ManagedConversationDeleteStatus::AlreadyDeleted
        );
        assert!(store.get_conversation("delete-fence").await?.is_some());
        assert_eq!(
            store
                .delete_managed_conversation(managed_delete("delete-fence", 3)?)
                .await?
                .status,
            ManagedConversationDeleteStatus::EpochConflict
        );
        assert!(matches!(
            store.apply_transcript_projection(batch).await?.status,
            TranscriptProjectionApplyStatus::Fenced {
                current_epoch: 2,
                ..
            }
        ));
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_generations_merge_without_lost_updates() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("conversations.db");
        let store = SqliteConversationStore::new(&path)?;
        store
            .ensure_projection_epoch(ensure_projection_request("concurrent", None))
            .await?;
        let first_store = SqliteConversationStore::new(&path)?;
        let second_store = SqliteConversationStore::new(&path)?;
        let first = projection_batch("concurrent", 1, "generation-a", 0, &["a"])?;
        let second = projection_batch("concurrent", 1, "generation-b", 0, &["b"])?;
        let (first, second) = tokio::join!(
            first_store.apply_transcript_projection(first),
            second_store.apply_transcript_projection(second),
        );
        assert_eq!(first?.status, TranscriptProjectionApplyStatus::Applied);
        assert_eq!(second?.status, TranscriptProjectionApplyStatus::Applied);
        let mut contents = store
            .get_messages("concurrent")
            .await?
            .into_iter()
            .filter_map(|message| message.content)
            .collect::<Vec<_>>();
        contents.sort();
        assert_eq!(contents, vec!["a", "b"]);
        drop(first_store);
        drop(second_store);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn managed_transactions_roll_back_before_receipt_publish() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(dir.join("conversations.db"))?;
        let acquired = store
            .ensure_projection_epoch(ensure_projection_request("fault", None))
            .await?;
        let batch = projection_batch("fault", acquired.authority.epoch, "generation-a", 0, &["a"])?;

        execute_test_sql(
            &store,
            "CREATE TRIGGER fail_projection_receipt
             BEFORE INSERT ON echo_agent_transcript_projection_receipt
             BEGIN SELECT RAISE(ABORT, 'projection receipt fault'); END;",
        )?;
        assert!(
            store
                .apply_transcript_projection(batch.clone())
                .await
                .is_err()
        );
        execute_test_sql(&store, "DROP TRIGGER fail_projection_receipt;")?;
        assert_eq!(store.count_messages("fault").await?, 0);
        let after_failed_apply = store
            .ensure_projection_epoch(ensure_projection_request("fault", None))
            .await?;
        assert_eq!(after_failed_apply.authority, acquired.authority);
        let applied = store.apply_transcript_projection(batch).await?;
        assert_eq!(applied.status, TranscriptProjectionApplyStatus::Applied);

        let pre_import_message_id = store
            .get_messages("fault")
            .await?
            .first()
            .and_then(|message| message.id)
            .ok_or_else(|| MemoryError::NotFound("pre-import message id".to_string()))?;
        let pre_import_metadata = store
            .update_managed_conversation(managed_metadata_update(
                "fault",
                applied.authority.epoch,
                applied.authority.revision,
                "pre-import-title",
                "pre-import-summary",
                pre_import_message_id,
            )?)
            .await?;
        let import = managed_import(
            "fault",
            pre_import_metadata.authority.epoch,
            pre_import_metadata.authority.revision,
            &["imported"],
        )?;
        execute_test_sql(
            &store,
            "CREATE TRIGGER fail_projection_receipt
             BEFORE INSERT ON echo_agent_transcript_projection_receipt
             BEGIN SELECT RAISE(ABORT, 'import receipt fault'); END;",
        )?;
        assert!(store.import_managed_messages(import.clone()).await.is_err());
        execute_test_sql(&store, "DROP TRIGGER fail_projection_receipt;")?;
        assert_eq!(
            store
                .get_messages("fault")
                .await?
                .first()
                .and_then(|message| message.content.as_deref()),
            Some("a")
        );
        let after_failed_import_metadata = store
            .get_conversation("fault")
            .await?
            .ok_or_else(|| MemoryError::NotFound("conversation after import fault".to_string()))?;
        assert_eq!(
            after_failed_import_metadata.summary.as_deref(),
            Some("pre-import-summary")
        );
        assert_eq!(
            after_failed_import_metadata.compressed_before_id,
            Some(pre_import_message_id)
        );
        let after_failed_import = store
            .ensure_projection_epoch(ensure_projection_request("fault", None))
            .await?;
        assert_eq!(after_failed_import.authority, pre_import_metadata.authority);
        let imported = store.import_managed_messages(import).await?;
        assert_eq!(imported.status, TranscriptProjectionApplyStatus::Applied);
        let after_import_metadata = store
            .get_conversation("fault")
            .await?
            .ok_or_else(|| MemoryError::NotFound("conversation after import".to_string()))?;
        assert!(after_import_metadata.summary.is_none());
        assert!(after_import_metadata.compressed_before_id.is_none());

        let imported_message_id = store
            .get_messages("fault")
            .await?
            .first()
            .and_then(|message| message.id)
            .ok_or_else(|| MemoryError::NotFound("imported message id".to_string()))?;
        let metadata = managed_metadata_update(
            "fault",
            imported.authority.epoch,
            imported.authority.revision,
            "metadata-title",
            "metadata-summary",
            imported_message_id,
        )?;
        execute_test_sql(
            &store,
            "CREATE TRIGGER fail_projection_receipt
             BEFORE INSERT ON echo_agent_transcript_projection_receipt
             BEGIN SELECT RAISE(ABORT, 'metadata receipt fault'); END;",
        )?;
        assert!(
            store
                .update_managed_conversation(metadata.clone())
                .await
                .is_err()
        );
        execute_test_sql(&store, "DROP TRIGGER fail_projection_receipt;")?;
        let after_failed_metadata = store.get_conversation("fault").await?.ok_or_else(|| {
            MemoryError::NotFound("conversation after metadata fault".to_string())
        })?;
        assert_eq!(
            after_failed_metadata.title.as_deref(),
            Some("pre-import-title")
        );
        assert!(after_failed_metadata.summary.is_none());
        assert!(after_failed_metadata.compressed_before_id.is_none());
        let after_failed_metadata_authority = store
            .ensure_projection_epoch(ensure_projection_request("fault", None))
            .await?;
        assert_eq!(
            after_failed_metadata_authority.authority,
            imported.authority
        );
        let metadata_updated = store.update_managed_conversation(metadata).await?;
        assert_eq!(
            metadata_updated.status,
            ManagedConversationMetadataUpdateStatus::Updated
        );

        let delete = managed_delete("fault", metadata_updated.authority.epoch)?;
        execute_test_sql(
            &store,
            "CREATE TRIGGER fail_delete_receipt
             BEFORE INSERT ON echo_agent_managed_conversation_delete_receipt
             BEGIN SELECT RAISE(ABORT, 'delete receipt fault'); END;",
        )?;
        assert!(
            store
                .delete_managed_conversation(delete.clone())
                .await
                .is_err()
        );
        execute_test_sql(&store, "DROP TRIGGER fail_delete_receipt;")?;
        assert!(store.get_conversation("fault").await?.is_some());
        assert_eq!(
            store
                .get_messages("fault")
                .await?
                .first()
                .and_then(|message| message.content.as_deref()),
            Some("imported")
        );
        let after_failed_delete = store
            .ensure_projection_epoch(ensure_projection_request("fault", None))
            .await?;
        assert_eq!(after_failed_delete.authority, metadata_updated.authority);
        assert_eq!(
            store.delete_managed_conversation(delete).await?.status,
            ManagedConversationDeleteStatus::Deleted
        );
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn delete_receipt_retention_floor_prevents_expired_replay() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(dir.join("conversations.db"))?;
        store
            .ensure_projection_epoch(ensure_projection_request("retention", None))
            .await?;
        let cycles = DELETE_RECEIPT_RETENTION.saturating_add(1);
        for offset in 0..cycles {
            let epoch = u64::try_from(offset)
                .map_err(|error| {
                    MemoryError::Unsupported(format!("test epoch conversion failed: {error}"))
                })?
                .saturating_add(1);
            let receipt = store
                .delete_managed_conversation(managed_delete("retention", epoch)?)
                .await?;
            assert_eq!(receipt.status, ManagedConversationDeleteStatus::Deleted);
            if offset.saturating_add(1) < cycles {
                let recreated = store
                    .ensure_projection_epoch(ensure_projection_request("retention", Some(epoch)))
                    .await?;
                assert_eq!(
                    recreated.status,
                    ConversationProjectionEpochStatus::Recreated
                );
            }
        }
        let expired = store
            .delete_managed_conversation(managed_delete("retention", 1)?)
            .await?;
        assert_eq!(
            expired.status,
            ManagedConversationDeleteStatus::ReceiptExpired
        );
        assert!(expired.retention_floor_epoch >= 1);
        let last_epoch = u64::try_from(cycles).map_err(|error| {
            MemoryError::Unsupported(format!("test epoch conversion failed: {error}"))
        })?;
        let live = store
            .ensure_projection_epoch(ensure_projection_request("retention", Some(last_epoch)))
            .await?;
        let mut tampered_expired = managed_delete("retention", 1)?;
        tampered_expired.expected_epoch = live.authority.epoch;
        assert!(
            store
                .delete_managed_conversation(tampered_expired)
                .await
                .is_err()
        );
        assert!(store.get_conversation("retention").await?.is_some());
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn maximum_projection_epoch_cannot_be_recreated() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let store = SqliteConversationStore::new(dir.join("conversations.db"))?;
        store
            .ensure_projection_epoch(ensure_projection_request("epoch-max", None))
            .await?;
        store.database.read_blocking(None,|guard| {
            guard.execute("UPDATE echo_agent_conversation_projection SET epoch=?2,lifecycle='deleted' WHERE conversation_id=?1",params!["epoch-max",SqliteConversationStore::sqlite_u64(MAX_PROJECTION_EPOCH,"epoch")?]).map_err(|error|memory_io_error("set maximum test epoch",error))?;
            Ok(())
        })?;
        let result = store
            .ensure_projection_epoch(ensure_projection_request(
                "epoch-max",
                Some(MAX_PROJECTION_EPOCH),
            ))
            .await;
        assert!(matches!(
            result,
            Err(echo_core::error::ReactError::Memory(error))
                if matches!(error.as_ref(), MemoryError::ProjectionEpochExhausted(_))
        ));
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn managed_receipts_survive_store_reopen() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("conversations.db");
        let batch = projection_batch("reopen", 1, "generation-a", 0, &["durable"])?;
        let delete = managed_delete("reopen", 1)?;
        {
            let store = SqliteConversationStore::new(&path)?;
            store
                .ensure_projection_epoch(ensure_projection_request("reopen", None))
                .await?;
            assert_eq!(
                store
                    .apply_transcript_projection(batch.clone())
                    .await?
                    .status,
                TranscriptProjectionApplyStatus::Applied
            );
        }
        {
            let reopened = SqliteConversationStore::new(&path)?;
            assert_eq!(
                reopened.apply_transcript_projection(batch).await?.status,
                TranscriptProjectionApplyStatus::AlreadyApplied
            );
            assert_eq!(
                reopened
                    .delete_managed_conversation(delete.clone())
                    .await?
                    .status,
                ManagedConversationDeleteStatus::Deleted
            );
        }
        let reopened = SqliteConversationStore::new(&path)?;
        assert_eq!(
            reopened.delete_managed_conversation(delete).await?.status,
            ManagedConversationDeleteStatus::AlreadyDeleted
        );
        assert_eq!(
            reopened
                .ensure_projection_epoch(ensure_projection_request("reopen", Some(1)))
                .await?
                .status,
            ConversationProjectionEpochStatus::Recreated
        );
        drop(reopened);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn replace_preserves_explicit_ids_and_clears_stale_boundary() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)
            .map_err(|error| memory_io_error("failed to create test directory", error))?;
        let store = SqliteConversationStore::new(dir.join("conversations.db"))?;
        let conversation_id = "conversation-1";
        store
            .create_conversation(NewConversation {
                conversation_id: conversation_id.to_string(),
                user_id: "local".to_string(),
                agent_type: None,
                title: None,
            })
            .await?;
        store
            .save_messages(
                conversation_id,
                &[stored_message(conversation_id, Some(41), "one")],
            )
            .await?;
        store
            .update_conversation(conversation_id, None, Some("summary"), Some(41))
            .await?;

        store
            .save_messages(
                conversation_id,
                &[stored_message(conversation_id, Some(42), "two")],
            )
            .await?;

        let messages = store.get_messages(conversation_id).await?;
        assert_eq!(messages.first().and_then(|message| message.id), Some(42));
        let conversation = store.get_conversation(conversation_id).await?;
        assert!(conversation.is_some_and(|value| value.compressed_before_id.is_none()));
        Ok(())
    }
    #[tokio::test]
    async fn native_replay_metadata_survives_sqlite_projection() -> Result<()> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "replay-test",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database.clone())?;
        store
            .create_conversation(new_conversation("replay"))
            .await?;
        let mut msg = echo_core::llm::types::Message::assistant("引用🙂".into());
        msg.provider_response = Some(serde_json::from_value(serde_json::json!({
            "protocol":"responses","provider":"origin","request_id":"r","status":"completed",
            "replay":{"endpoint":"endpoint-hash","items":{"m":{"status":"completed","annotations":{
                "0":[{"type":"url_citation","title":"来源","url":"https://example.org","start_index":0,"end_index":2}]
            }}}}
        }))?);
        let stored = crate::memory::project_message("replay", &msg)?;
        store.save_messages("replay", &[stored]).await?;
        drop(store);
        let reopened = SqliteConversationStore::from_database(database)?;
        let rows = reopened.get_messages("replay").await?;
        let restored = crate::memory::restore_messages(&rows)?;
        assert_eq!(restored.len(), 1);
        assert_eq!(
            restored.first().and_then(|m| m.provider_response.as_ref()),
            msg.provider_response.as_ref()
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_text_content_envelope_preserves_public_round_trip() -> Result<()> {
        use crate::memory::{restore_message, transcript_projection_message_digest};
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "content-test",
            Some("workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database)?;
        store
            .create_conversation(new_conversation("native-text"))
            .await?;
        let mut originals = Vec::new();
        for text in ["hello", "", "中文🙂"] {
            for projected_text in [None, Some(text), Some("search projection")] {
                originals.push(StoredMessage {
                    id: None,
                    conversation_id: "native-text".into(),
                    role: "user".into(),
                    content: projected_text.map(str::to_string),
                    attachments_json: Some(
                        serde_json::json!({"_echo_message_version":1,"content":text}).to_string(),
                    ),
                    tool_calls_json: None,
                    tool_result_json: None,
                    created_at: "2026-11-13T00:00:00Z".into(),
                });
            }
        }
        store.save_messages("native-text", &originals).await?;
        let loaded = store.get_messages("native-text").await?;
        let page = store.get_message_page("native-text", None, 100).await?;
        assert_eq!(loaded.len(), originals.len());
        assert_eq!(page.messages.len(), originals.len());
        for records in [&loaded, &page.messages] {
            for (before, after) in originals.iter().zip(records) {
                assert_eq!(before.content, after.content);
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(
                        before.attachments_json.as_deref().unwrap_or("null")
                    )?,
                    serde_json::from_str::<serde_json::Value>(
                        after.attachments_json.as_deref().unwrap_or("null")
                    )?
                );
                assert_eq!(
                    transcript_projection_message_digest(before)?,
                    transcript_projection_message_digest(after)?
                );
                assert_eq!(
                    serde_json::to_value(restore_message(before)?)?,
                    serde_json::to_value(restore_message(after)?)?
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn native_escape_variants_reference_body_without_duplicate_literals() -> Result<()> {
        use crate::memory::conversation::project_message;
        use echo_core::agent::{AssistantMessageBlock, AssistantPhase};
        use echo_core::llm::types::Message;
        for (text, escaped, count) in [
            ("A", "\\u0041", 8000),
            ("/", "\\/", 8000),
            ("中", "\\u4E2D", 8000),
            ("🙂", "\\uD83D\\uDE42", 8000),
            (
                "A中🙂/\"\n\\",
                "\\u0041\\u4e2D\\ud83D\\uDe42\\/\\u0022\\u000A\\u005c",
                30,
            ),
        ] {
            let database = SqliteDatabase::open_in_memory(
                DatabaseKind::Workspace,
                "escape-test",
                Some("workspace"),
            )?;
            let store = SqliteConversationStore::from_database(database.clone())?;
            store
                .create_conversation(new_conversation("escape-native"))
                .await?;
            let delta = text.repeat(count);
            let block = AssistantMessageBlock {
                provider_source: None,
                block_id: "block".into(),
                request_id: "request".into(),
                sequence: 1,
                phase: AssistantPhase::FinalAnswer,
                delta: delta.clone(),
                complete: true,
                provider: None,
                reasoning: None,
            };
            let mut native = Message::assistant("visible".into());
            native.assistant_blocks = Some(vec![block.clone()]);
            native.approved_assistant_blocks = Some(vec![block]);
            let mut message = project_message("escape-native", &native)?;
            let canonical = serde_json::to_string(&delta)?;
            let spelling = format!("\"{}\"", escaped.repeat(count));
            message.attachments_json = message
                .attachments_json
                .map(|raw| raw.replace(&canonical, &spelling));
            let mut batch = TranscriptProjectionBatch::prepare(
                "escape-native",
                1,
                "escape-runtime",
                0,
                vec![message.clone()],
            )?;
            store
                .save_messages("escape-native", std::slice::from_ref(&message))
                .await?;
            database.read_blocking(None,|connection| {
                let id:String=connection.query_row("SELECT native_envelope_content_id FROM echo_agent_message WHERE conversation_id='escape-native'",[],|row|row.get(0))
                    .map_err(|e|memory_io_error("read envelope id",e))?;
                let (_,bytes)=crate::sqlite::get_content(connection,&id)?.ok_or_else(||MemoryError::NotFound("envelope".into()))?;
                assert!(bytes.len()<8000,"escaped native bodies were copied into the envelope: {} bytes",bytes.len());
                Ok(())
            })?;
            let mut loaded = store
                .get_messages("escape-native")
                .await?
                .pop()
                .ok_or_else(|| MemoryError::NotFound("loaded message".into()))?;
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(
                    loaded.attachments_json.as_deref().unwrap_or("null")
                )?,
                serde_json::from_str::<serde_json::Value>(
                    message.attachments_json.as_deref().unwrap_or("null")
                )?
            );
            loaded.id = None;
            batch
                .items
                .first_mut()
                .ok_or_else(|| MemoryError::NotFound("batch item".into()))?
                .message = loaded;
            batch.validate()?;
        }
        Ok(())
    }
}
