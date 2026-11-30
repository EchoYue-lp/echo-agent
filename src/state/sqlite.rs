//! SQLite-backed [`RuntimeStateStore`] implementation.

use super::{
    AgentCheckpoint, ManagedAgentCheckpointPayload, ManagedRuntimeStateSnapshot,
    RuntimeCheckpointCasReceipt, RuntimeCheckpointCasRequest, RuntimeCheckpointCasStatus,
    RuntimeGenerationRetireReceipt, RuntimeGenerationRetireRequest, RuntimeGenerationRetireStatus,
    RuntimeScopeAuthority, RuntimeScopeLifecycle, RuntimeStateCapability, RuntimeStateClearReceipt,
    RuntimeStateExpectedVersion, RuntimeStateScopeClearReceipt, RuntimeStateStore,
    RuntimeStateVersion, RuntimeTranscriptAckRequest, ScopeRetirementAdvance, ScopeRetirementItem,
    ScopeRetirementItemStatus, ScopeRetirementManifest, ScopeRetirementReceipt,
    ScopeRetirementRequest, ScopeRetirementStatus,
};
use crate::error::{Result, RuntimeStateError};
use echo_core::utils::canonical_json::canonical_json_bytes;
use echo_state::sqlite::{
    CODEC_JSON, DatabaseKind, SqliteDatabase, SqliteTranscriptMessageRef, decode_sequence,
    encode_sequence, get_content, load_message, load_transcript_message_ref, put_json,
    store_message, store_transcript_message_ref,
};
use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

const MAX_CONVERSATION_EPOCH: u64 = i64::MAX as u64;
const PENDING_REFERENCE_CODEC: &str = "json/runtime-pending-references-v1";
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SqlitePendingReference {
    schema_version: u16,
    metadata: serde_json::Value,
    messages: Vec<SqliteTranscriptMessageRef>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SqliteRuntimeScopeRecord {
    authority: RuntimeScopeAuthority,
    current_retirement: Option<ScopeRetirementManifest>,
    completed_retirements: Vec<ScopeRetirementReceipt>,
}

#[derive(Clone, Debug)]
struct SqliteRuntimeStateRecord {
    runtime_state_id: String,
    scope_id: String,
    version: RuntimeStateVersion,
    conversation_epoch: Option<u64>,
    scope_revision: u64,
    scope_lifecycle: RuntimeScopeLifecycle,
    cas_expected_state_version: Option<RuntimeStateExpectedVersion>,
    cas_expected_scope_revision: u64,
    transcript_ack_proof: Option<SqliteRuntimeTranscriptAckProof>,
    checkpoint: Option<AgentCheckpoint>,
}

/// The original checkpoint and its fully checked payload stay borrowed only
/// within one synchronous state-record operation.
struct ValidatedCheckpoint<'a> {
    checkpoint: &'a AgentCheckpoint,
    payload: &'a ManagedAgentCheckpointPayload,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct SqliteRuntimeTranscriptAckProof {
    operation_id: String,
    payload_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    joint_request_digest: Option<String>,
}

/// SQLite-backed runtime checkpoint store.
#[derive(Clone)]
pub struct SqliteRuntimeStateStore {
    database: SqliteDatabase,
    call_context: Option<crate::memory::PersistenceCallContext>,
}

impl SqliteRuntimeStateStore {
    /// Open a standalone workspace database, preserving the public constructor.
    pub fn new(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_database(SqliteDatabase::open_workspace(
            path,
            "standalone",
            "standalone",
        )?)
    }

    /// Borrow the same live database owner as the conversation and journal stores.
    pub fn from_database(database: SqliteDatabase) -> Result<Self> {
        if database.kind() != DatabaseKind::Workspace {
            return Err(RuntimeStateError::SerializationError(
                "runtime state requires a workspace database".into(),
            )
            .into());
        }
        Ok(Self {
            database,
            call_context: None,
        })
    }

    /// Shared transaction owner; equal paths alone do not enable joint saving.
    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    /// Schema creation belongs to the database owner, before publication.
    pub fn init_tables(&self) -> Result<()> {
        self.database
            .read_blocking(self.call_context, |_| Ok(()))
            .map_err(Self::map_database_error)
    }

    #[cfg(test)]
    fn open_conn(&self) -> Result<Connection> {
        Connection::open(self.database.path())
            .map_err(|error| RuntimeStateError::Io(error.to_string()).into())
    }

    fn map_database_error(error: crate::error::ReactError) -> crate::error::ReactError {
        match error {
            crate::error::ReactError::Memory(error) => match *error {
                echo_core::error::MemoryError::DeadlineExceeded(message) => {
                    RuntimeStateError::DeadlineExceeded(message).into()
                }
                echo_core::error::MemoryError::IoError(message) => {
                    RuntimeStateError::Io(message).into()
                }
                echo_core::error::MemoryError::SerializationError(message) => {
                    RuntimeStateError::SerializationError(message).into()
                }
                other => other.into(),
            },
            other => other,
        }
    }

    fn managed_state_error(message: impl Into<String>) -> crate::error::ReactError {
        RuntimeStateError::ManagedStateRequiresCas(message.into()).into()
    }

    fn with_call_context(&self, context: crate::memory::PersistenceCallContext) -> Self {
        let mut store = self.clone();
        store.call_context = Some(context);
        store
    }

    fn ensure_call_deadline(
        context: crate::memory::PersistenceCallContext,
        operation: &str,
    ) -> Result<()> {
        context.ensure_not_expired().map_err(|error| match error {
            echo_core::error::MemoryError::DeadlineExceeded(_) => {
                RuntimeStateError::DeadlineExceeded(operation.to_string()).into()
            }
            other => RuntimeStateError::SerializationError(format!(
                "invalid persistence deadline for {operation}: {other}"
            ))
            .into(),
        })
    }

    fn next_revision(current: u64, identity: &str) -> Result<u64> {
        current
            .checked_add(1)
            .ok_or_else(|| RuntimeStateError::RevisionExhausted(identity.to_string()).into())
    }

    fn checkpoint_digest(checkpoint: &AgentCheckpoint) -> Result<String> {
        let encoded = canonical_json_bytes(checkpoint).map_err(|error| {
            RuntimeStateError::SerializationError(format!(
                "failed to encode checkpoint identity: {error}"
            ))
        })?;
        Ok(format!("{:x}", Sha256::digest(encoded)))
    }

    fn joint_request_digest(request: &RuntimeCheckpointCasRequest) -> Result<String> {
        let encoded = canonical_json_bytes(request).map_err(|error| {
            RuntimeStateError::SerializationError(format!(
                "failed to encode original joint CAS identity: {error}"
            ))
        })?;
        Ok(format!("{:x}", Sha256::digest(encoded)))
    }

    fn serialized_eq<T: Serialize>(left: &T, right: &T) -> Result<bool> {
        let left = canonical_json_bytes(left).map_err(|error| {
            RuntimeStateError::SerializationError(format!(
                "failed to serialize runtime payload: {error}"
            ))
        })?;
        let right = canonical_json_bytes(right).map_err(|error| {
            RuntimeStateError::SerializationError(format!(
                "failed to serialize runtime payload: {error}"
            ))
        })?;
        Ok(left == right)
    }

    fn validate_unmanaged_checkpoint(
        checkpoint: &AgentCheckpoint,
    ) -> Result<&ManagedAgentCheckpointPayload> {
        let payload = checkpoint.restore_managed_runtime_payload()?;
        if payload.pending_transcript_projection.is_some() {
            return Err(Self::managed_state_error(
                "pending checkpoint payload requires compare-and-save",
            ));
        }
        Ok(payload)
    }

    fn encode<T: Serialize>(value: &T, label: &str) -> Result<String> {
        serde_json::to_string(value).map_err(|error| {
            RuntimeStateError::SerializationError(format!("failed to serialize {label}: {error}"))
                .into()
        })
    }

    fn decode<T: serde::de::DeserializeOwned>(value: &str, label: &str) -> Result<T> {
        serde_json::from_str(value).map_err(|error| {
            RuntimeStateError::SerializationError(format!("failed to deserialize {label}: {error}"))
                .into()
        })
    }

    fn state_revision(version: &RuntimeStateVersion) -> u64 {
        match version {
            RuntimeStateVersion::Absent => 0,
            RuntimeStateVersion::Unmanaged { .. } => 0,
            RuntimeStateVersion::Managed { revision }
            | RuntimeStateVersion::Retired { revision, .. } => *revision,
        }
    }

    fn state_matches_expected(
        current: Option<&RuntimeStateVersion>,
        expected: &RuntimeStateExpectedVersion,
    ) -> bool {
        match (current, expected) {
            (None, RuntimeStateExpectedVersion::Absent) => true,
            (
                Some(RuntimeStateVersion::Unmanaged { digest: current }),
                RuntimeStateExpectedVersion::Unmanaged { digest: expected },
            ) => current == expected,
            (
                Some(RuntimeStateVersion::Managed { revision: current }),
                RuntimeStateExpectedVersion::Managed { revision: expected },
            ) => current == expected,
            _ => false,
        }
    }

    fn epoch_is_valid(epoch: Option<u64>) -> bool {
        epoch.is_none_or(|epoch| (1..=MAX_CONVERSATION_EPOCH).contains(&epoch))
    }

    fn validate_checkpoint_cas_request(
        request: &RuntimeCheckpointCasRequest,
    ) -> Result<&ManagedAgentCheckpointPayload> {
        if request.scope_id.trim().is_empty() || request.runtime_state_id.trim().is_empty() {
            return Err(RuntimeStateError::SerializationError(
                "checkpoint CAS scope and runtime identities must not be empty".to_string(),
            )
            .into());
        }
        if request.checkpoint.conversation_id != request.runtime_state_id {
            return Err(RuntimeStateError::SerializationError(
                "checkpoint identity does not match CAS runtime identity".to_string(),
            )
            .into());
        }
        if !Self::epoch_is_valid(request.conversation_epoch) {
            return Err(RuntimeStateError::SerializationError(
                "conversation epoch is outside the supported range".to_string(),
            )
            .into());
        }
        if let Some(import) = request.managed_import.as_ref() {
            import.validate_for(request)?;
        }
        let payload = request.checkpoint.restore_managed_runtime_payload()?;
        if let Some(pending) = payload.pending_transcript_projection.as_ref()
            && (pending.batch.conversation_id != request.scope_id
                || Some(pending.batch.conversation_epoch) != request.conversation_epoch
                || payload.transcript_projection.as_ref() != Some(&pending.cursor_before))
        {
            return Err(RuntimeStateError::SerializationError(
                "pending transcript projection does not match CAS scope, epoch, and cursor"
                    .to_string(),
            )
            .into());
        }
        Ok(payload)
    }

    fn validate_pending_transition(
        state: Option<&SqliteRuntimeStateRecord>,
        checkpoint: &AgentCheckpoint,
    ) -> Result<()> {
        let next = checkpoint.restore_managed_runtime_payload()?;
        let current = match state {
            Some(state) if matches!(state.version, RuntimeStateVersion::Managed { .. }) => Some(
                state
                    .checkpoint
                    .as_ref()
                    .ok_or_else(|| {
                        RuntimeStateError::SerializationError(format!(
                            "managed runtime state {} lost its checkpoint",
                            state.runtime_state_id
                        ))
                    })?
                    .restore_managed_runtime_payload()?,
            ),
            _ => None,
        };
        let current_revision = state
            .map(|state| Self::state_revision(&state.version))
            .unwrap_or(0);
        let resulting_revision =
            Self::next_revision(current_revision, &checkpoint.conversation_id)?;
        if let (Some(state), Some(current_pending)) = (
            state,
            current
                .as_ref()
                .and_then(|payload| payload.pending_transcript_projection.as_ref()),
        ) && current_pending.base_runtime_revision != Self::state_revision(&state.version)
        {
            return Err(RuntimeStateError::SerializationError(
                "current pending transcript revision does not match runtime authority".to_string(),
            )
            .into());
        }
        let messages_match = match current.as_ref() {
            Some(current) => Self::serialized_eq(&current.messages, &next.messages)?,
            None => true,
        };
        match (
            current
                .as_ref()
                .and_then(|payload| payload.pending_transcript_projection.as_ref()),
            next.pending_transcript_projection.as_ref(),
        ) {
            (None, None) => Ok(()),
            (None, Some(next_pending))
                if next_pending.base_runtime_revision == resulting_revision =>
            {
                Ok(())
            }
            (None, Some(_)) => Err(RuntimeStateError::SerializationError(
                "new pending transcript revision does not match resulting runtime revision"
                    .to_string(),
            )
            .into()),
            (Some(_), None) => Err(Self::managed_state_error(
                "pending transcript projection requires proof-carrying acknowledgement",
            )),
            (Some(current_pending), Some(next_pending))
                if current_pending.batch == next_pending.batch
                    && current_pending.cursor_before == next_pending.cursor_before
                    && current_pending.cursor_after == next_pending.cursor_after
                    && next_pending.base_runtime_revision == resulting_revision
                    && current_pending.prepared_at == next_pending.prepared_at
                    && Self::valid_pending_attempt_transition(current_pending, next_pending)
                    && messages_match
                    && state.is_some_and(|state| {
                        state.checkpoint.as_ref().is_some_and(|current_checkpoint| {
                            current_checkpoint.active_skills == checkpoint.active_skills
                                && current_checkpoint.blocked_reason == checkpoint.blocked_reason
                                && current_checkpoint.working_dir == checkpoint.working_dir
                        })
                    })
                    && current.as_ref().is_some_and(|current| {
                        current.transcript_projection == next.transcript_projection
                    }) =>
            {
                Ok(())
            }
            (Some(_), Some(_)) => Err(Self::managed_state_error(
                "pending transcript projection identity is immutable until acknowledgement",
            )),
        }
    }

    fn valid_pending_attempt_transition(
        current: &super::PendingTranscriptProjection,
        next: &super::PendingTranscriptProjection,
    ) -> bool {
        let next_has_failure = next.last_attempt_class.is_some()
            && next
                .last_error
                .as_deref()
                .is_some_and(|error| !error.trim().is_empty());
        let same_attempt_failure = next.attempt == current.attempt
            && current.last_attempt_class.is_none()
            && current.last_error.is_none()
            && next_has_failure;
        let retry_dispatch = current
            .attempt
            .checked_add(1)
            .is_some_and(|attempt| next.attempt == attempt)
            && next.last_attempt_class.is_none()
            && next.last_error.is_none()
            && current
                .last_attempt_class
                .as_ref()
                .is_none_or(Self::retryable_attempt_class);
        same_attempt_failure || retry_dispatch
    }

    fn retryable_attempt_class(class: &super::TranscriptProjectionAttemptClass) -> bool {
        matches!(
            class,
            super::TranscriptProjectionAttemptClass::OutcomeUnknown
                | super::TranscriptProjectionAttemptClass::TransientNoCommit
                | super::TranscriptProjectionAttemptClass::RevisionConflict
                | super::TranscriptProjectionAttemptClass::DeadlineExceeded
        )
    }

    fn validate_transcript_ack(
        state: &SqliteRuntimeStateRecord,
        request: &RuntimeTranscriptAckRequest,
    ) -> Result<()> {
        let checkpoint = state.checkpoint.as_ref().ok_or_else(|| {
            RuntimeStateError::SerializationError(format!(
                "managed runtime state {} lost its checkpoint",
                state.runtime_state_id
            ))
        })?;
        let current = checkpoint.restore_managed_runtime_payload()?;
        let pending = current
            .pending_transcript_projection
            .as_ref()
            .ok_or_else(|| {
                Self::managed_state_error(
                    "runtime transcript acknowledgement has no current pending projection",
                )
            })?;
        if pending.base_runtime_revision != Self::state_revision(&state.version) {
            return Err(RuntimeStateError::SerializationError(
                "current pending transcript revision does not match runtime authority".to_string(),
            )
            .into());
        }
        let acknowledged = request.checkpoint.restore_managed_runtime_payload()?;
        let messages_match = Self::serialized_eq(&acknowledged.messages, &current.messages)?;
        if pending.batch.operation_id != request.projection_receipt.operation_id
            || pending.batch.payload_digest != request.projection_receipt.payload_digest
            || pending.batch.conversation_id != request.scope_id
            || pending.batch.generation_id != request.runtime_state_id
            || pending.batch.conversation_epoch != request.conversation_epoch
            || acknowledged.transcript_projection.as_ref() != Some(&pending.cursor_after)
            || !messages_match
            || request.checkpoint.active_skills != checkpoint.active_skills
            || request.checkpoint.blocked_reason != checkpoint.blocked_reason
            || request.checkpoint.working_dir != checkpoint.working_dir
        {
            return Err(Self::managed_state_error(
                "runtime transcript acknowledgement does not match current pending projection",
            ));
        }
        Ok(())
    }

    fn is_direct_cas_replay(
        state: &SqliteRuntimeStateRecord,
        request: &RuntimeCheckpointCasRequest,
    ) -> Result<bool> {
        Ok(matches!(state.version, RuntimeStateVersion::Managed { .. })
            && state.cas_expected_state_version.as_ref() == Some(&request.expected_state_version)
            && state.cas_expected_scope_revision == request.expected_scope_revision
            && request.expected_scope_revision.checked_add(1) == Some(state.scope_revision)
            && Self::checkpoint_is_current(state, &request.checkpoint)?)
    }

    fn is_direct_retirement_replay(
        state: &SqliteRuntimeStateRecord,
        request: &RuntimeGenerationRetireRequest,
    ) -> bool {
        matches!(
            &state.version,
            RuntimeStateVersion::Retired { operation_id, .. }
                if operation_id == &request.operation_id
        ) && state.cas_expected_state_version.as_ref() == Some(&request.expected_state_version)
            && state.cas_expected_scope_revision == request.expected_scope_revision
            && request.expected_scope_revision.checked_add(1) == Some(state.scope_revision)
    }

    fn load_checkpoint_on_connection(
        conn: &Connection,
        conversation_id: &str,
    ) -> Result<Option<AgentCheckpoint>> {
        let row = conn.query_row(
            "SELECT c.payload_schema_version,c.active_skills_json,c.blocked_reason,c.working_dir,
                    c.transcript_cursor_content_id,c.pending_projection_content_id,c.timestamp,
                    c.checkpoint_revision,v.state_revision
             FROM echo_agent_agent_checkpoints c
             JOIN echo_agent_runtime_state_versions v ON v.runtime_state_id=c.conversation_id
             WHERE c.conversation_id=?1",
            params![conversation_id], |row| Ok((row.get::<_,u16>(0)?,row.get::<_,String>(1)?,
                row.get::<_,Option<String>>(2)?,row.get::<_,Option<String>>(3)?,
                row.get::<_,Option<String>>(4)?,row.get::<_,Option<String>>(5)?,row.get::<_,String>(6)?,
                row.get::<_,Vec<u8>>(7)?,row.get::<_,Vec<u8>>(8)?)))
            .optional().map_err(|e|RuntimeStateError::Io(format!("failed to query checkpoint: {e}")))?;
        let Some((
            schema,
            skills,
            blocked_reason,
            working_dir,
            cursor,
            pending,
            timestamp,
            revision,
            state_revision,
        )) = row
        else {
            return Ok(None);
        };
        if schema != 4 || revision != state_revision {
            return Err(RuntimeStateError::SerializationError(
                "checkpoint schema or revision is inconsistent".into(),
            )
            .into());
        }
        decode_sequence(&revision)?;
        let active_skills = serde_json::from_str(&skills).map_err(|e| {
            RuntimeStateError::SerializationError(format!("invalid checkpoint active_skills: {e}"))
        })?;
        let timestamp = chrono::DateTime::parse_from_rfc3339(&timestamp)
            .map_err(|e| {
                RuntimeStateError::SerializationError(format!("invalid checkpoint timestamp: {e}"))
            })?
            .with_timezone(&chrono::Utc);
        let mut statement=conn.prepare("SELECT position,version_id FROM echo_agent_checkpoint_message_ref WHERE runtime_state_id=?1 ORDER BY position")
            .map_err(|e|RuntimeStateError::Io(e.to_string()))?;
        let refs = statement
            .query_map(params![conversation_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| RuntimeStateError::Io(e.to_string()))?;
        let mut messages = Vec::new();
        for reference in refs {
            let (position, version) =
                reference.map_err(|e| RuntimeStateError::Io(e.to_string()))?;
            let position = usize::try_from(position)
                .map_err(|error| RuntimeStateError::SerializationError(error.to_string()))?;
            if position != messages.len() {
                return Err(RuntimeStateError::SerializationError(
                    "checkpoint window positions are not contiguous".into(),
                )
                .into());
            }
            messages.push(load_message(conn, &version)?.ok_or_else(|| {
                RuntimeStateError::SerializationError(
                    "checkpoint references a missing message version".into(),
                )
            })?);
        }
        let transcript_projection = Self::load_checkpoint_json(conn, cursor)?;
        let pending_transcript_projection = Self::load_checkpoint_pending(conn, pending)?;
        Ok(Some(AgentCheckpoint {
            conversation_id: conversation_id.to_string(),
            payload: AgentCheckpoint::prepare_managed_payload(
                messages,
                transcript_projection,
                pending_transcript_projection,
            )?,
            active_skills,
            blocked_reason,
            working_dir: working_dir.map(std::path::PathBuf::from),
            timestamp,
        }))
    }

    fn store_checkpoint_pending(
        conn: &Connection,
        pending: &super::PendingTranscriptProjection,
    ) -> Result<String> {
        pending.batch.validate()?;
        let mut metadata = serde_json::to_value(pending)?;
        let items = metadata
            .get_mut("batch")
            .and_then(|batch| batch.get_mut("items"))
            .and_then(serde_json::Value::as_array_mut)
            .ok_or_else(|| {
                RuntimeStateError::SerializationError("pending projection has no items".into())
            })?;
        if items.len() != pending.batch.items.len() {
            return Err(RuntimeStateError::SerializationError(
                "pending projection shape changed".into(),
            )
            .into());
        }
        let mut messages = Vec::with_capacity(items.len());
        for (item, original) in items.iter_mut().zip(&pending.batch.items) {
            item.as_object_mut()
                .and_then(|object| object.remove("message"))
                .ok_or_else(|| {
                    RuntimeStateError::SerializationError(
                        "pending projection item has no message".into(),
                    )
                })?;
            messages.push(store_transcript_message_ref(conn, &original.message)?);
        }
        put_json(
            conn,
            PENDING_REFERENCE_CODEC,
            &SqlitePendingReference {
                schema_version: 1,
                metadata,
                messages,
            },
        )
    }

    fn load_checkpoint_pending(
        conn: &Connection,
        id: Option<String>,
    ) -> Result<Option<super::PendingTranscriptProjection>> {
        id.map(|id| {
            let (codec, bytes) = get_content(conn, &id)?.ok_or_else(|| {
                RuntimeStateError::SerializationError(
                    "pending projection reference is missing".into(),
                )
            })?;
            if codec != PENDING_REFERENCE_CODEC {
                return Err(RuntimeStateError::SerializationError(
                    "unexpected pending projection reference codec".into(),
                )
                .into());
            }
            let mut reference: SqlitePendingReference = serde_json::from_slice(&bytes)?;
            if reference.schema_version != 1 {
                return Err(RuntimeStateError::SerializationError(
                    "unsupported pending projection reference version".into(),
                )
                .into());
            }
            let items = reference
                .metadata
                .get_mut("batch")
                .and_then(|batch| batch.get_mut("items"))
                .and_then(serde_json::Value::as_array_mut)
                .ok_or_else(|| {
                    RuntimeStateError::SerializationError(
                        "pending projection reference has no items".into(),
                    )
                })?;
            if items.len() != reference.messages.len() {
                return Err(RuntimeStateError::SerializationError(
                    "pending message reference count mismatch".into(),
                )
                .into());
            }
            for (item, message) in items.iter_mut().zip(reference.messages) {
                let object = item.as_object_mut().ok_or_else(|| {
                    RuntimeStateError::SerializationError(
                        "pending item metadata is not an object".into(),
                    )
                })?;
                if object.contains_key("message") {
                    return Err(RuntimeStateError::SerializationError(
                        "pending item embeds an unreferenced message".into(),
                    )
                    .into());
                }
                object.insert(
                    "message".into(),
                    serde_json::to_value(load_transcript_message_ref(conn, message)?)?,
                );
            }
            let pending: super::PendingTranscriptProjection =
                serde_json::from_value(reference.metadata)?;
            pending.batch.validate()?;
            Ok(pending)
        })
        .transpose()
    }

    /// Read pending transcript batches from the current scope index for an
    /// offline snapshot or a caller holding the original database owner.
    pub fn visit_pending_transcript_messages(
        connection: &Connection,
        mut visit: impl FnMut(&crate::memory::StoredMessage) -> Result<()>,
    ) -> Result<()> {
        let mut statement = connection
            .prepare(
                "SELECT c.pending_projection_content_id
                 FROM echo_agent_agent_checkpoints c
                 JOIN echo_agent_runtime_state_scopes s ON s.runtime_state_id = c.conversation_id
                 WHERE c.pending_projection_content_id IS NOT NULL",
            )
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        for row in rows {
            let id = row.map_err(|error| RuntimeStateError::Io(error.to_string()))?;
            if let Some(pending) = Self::load_checkpoint_pending(connection, Some(id))? {
                for item in &pending.batch.items {
                    visit(&item.message)?;
                }
            }
        }
        Ok(())
    }

    fn load_checkpoint_json<T: serde::de::DeserializeOwned>(
        conn: &Connection,
        id: Option<String>,
    ) -> Result<Option<T>> {
        id.map(|id| {
            let (codec, bytes) = get_content(conn, &id)?.ok_or_else(|| {
                RuntimeStateError::SerializationError(
                    "checkpoint metadata content is missing".into(),
                )
            })?;
            if codec != CODEC_JSON {
                return Err(RuntimeStateError::SerializationError(
                    "unexpected checkpoint metadata codec".into(),
                )
                .into());
            }
            serde_json::from_slice(&bytes).map_err(|e| {
                RuntimeStateError::SerializationError(format!("invalid checkpoint metadata: {e}"))
                    .into()
            })
        })
        .transpose()
    }

    fn load_scope_record_on_connection(
        conn: &Connection,
        scope_id: &str,
    ) -> Result<Option<SqliteRuntimeScopeRecord>> {
        let row = conn
            .query_row(
                "SELECT authority_json, current_retirement_json, completed_retirements_json
                 FROM echo_agent_runtime_state_authorities WHERE scope_id = ?1",
                params![scope_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| {
                RuntimeStateError::Io(format!("failed to query runtime scope: {error}"))
            })?;
        let Some((authority, current, completed)) = row else {
            return Ok(None);
        };
        let authority: RuntimeScopeAuthority = Self::decode(&authority, "runtime scope")?;
        if authority.revision == 0
            && authority.scope_id == scope_id
            && authority.conversation_epoch.is_none()
            && authority.lifecycle == RuntimeScopeLifecycle::Active
            && current.is_none()
            && completed == "[]"
        {
            return Ok(None);
        }
        if authority.scope_id != scope_id || authority.revision == 0 {
            return Err(RuntimeStateError::SerializationError(format!(
                "runtime scope authority mismatch for {scope_id}"
            ))
            .into());
        }
        if !Self::epoch_is_valid(authority.conversation_epoch) {
            return Err(RuntimeStateError::SerializationError(format!(
                "runtime scope {scope_id} has an invalid conversation epoch"
            ))
            .into());
        }
        let current_retirement = current
            .as_deref()
            .map(|value| Self::decode(value, "scope retirement manifest"))
            .transpose()?;
        let record = SqliteRuntimeScopeRecord {
            authority,
            current_retirement,
            completed_retirements: Self::decode(&completed, "completed scope retirements")?,
        };
        Self::validate_scope_record(&record)?;
        Self::validate_retirement_tombstones_on_connection(conn, &record)?;
        Ok(Some(record))
    }

    fn save_scope_record_on_connection(
        conn: &Connection,
        record: &SqliteRuntimeScopeRecord,
    ) -> Result<()> {
        Self::validate_scope_record(record)?;
        Self::validate_retirement_tombstones_on_connection(conn, record)?;
        conn.execute(
            "INSERT INTO echo_agent_runtime_state_authorities
             (scope_id, authority_json, current_retirement_json, completed_retirements_json)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(scope_id) DO UPDATE SET
                 authority_json = excluded.authority_json,
                 current_retirement_json = excluded.current_retirement_json,
                 completed_retirements_json = excluded.completed_retirements_json",
            params![
                &record.authority.scope_id,
                Self::encode(&record.authority, "runtime scope")?,
                record
                    .current_retirement
                    .as_ref()
                    .map(|manifest| Self::encode(manifest, "scope retirement manifest"))
                    .transpose()?,
                Self::encode(&record.completed_retirements, "completed scope retirements")?,
            ],
        )
        .map_err(|error| RuntimeStateError::Io(format!("failed to save runtime scope: {error}")))?;
        Ok(())
    }

    fn validate_scope_record(record: &SqliteRuntimeScopeRecord) -> Result<()> {
        match (
            record.authority.lifecycle,
            record.current_retirement.as_ref(),
        ) {
            (RuntimeScopeLifecycle::Retiring, Some(manifest)) => {
                if record.authority.conversation_epoch != Some(manifest.expected_conversation_epoch)
                {
                    return Err(RuntimeStateError::SerializationError(
                        "retiring runtime scope manifest epoch does not match its authority"
                            .to_string(),
                    )
                    .into());
                }
                manifest.validate(&record.authority.scope_id)?;
            }
            (RuntimeScopeLifecycle::Retiring, None) => {
                return Err(RuntimeStateError::SerializationError(
                    "retiring runtime scope is missing its manifest".to_string(),
                )
                .into());
            }
            (RuntimeScopeLifecycle::Active | RuntimeScopeLifecycle::Tombstoned, Some(_)) => {
                return Err(RuntimeStateError::SerializationError(
                    "non-retiring runtime scope must not retain a retirement manifest".to_string(),
                )
                .into());
            }
            (RuntimeScopeLifecycle::Active | RuntimeScopeLifecycle::Tombstoned, None) => {}
        }
        for receipt in &record.completed_retirements {
            if receipt.scope.scope_id != record.authority.scope_id {
                return Err(RuntimeStateError::SerializationError(
                    "completed retirement receipt belongs to a different scope".to_string(),
                )
                .into());
            }
            if receipt.status != ScopeRetirementStatus::Completed
                || receipt.scope.lifecycle != RuntimeScopeLifecycle::Tombstoned
                || receipt.scope.conversation_epoch
                    != Some(receipt.manifest.expected_conversation_epoch)
            {
                return Err(RuntimeStateError::SerializationError(
                    "completed retirement history contains a non-completed receipt".to_string(),
                )
                .into());
            }
            receipt.validate()?;
        }
        Ok(())
    }

    fn validate_retirement_tombstones_on_connection(
        conn: &Connection,
        record: &SqliteRuntimeScopeRecord,
    ) -> Result<()> {
        let manifests = record.current_retirement.iter().chain(
            record
                .completed_retirements
                .iter()
                .map(|receipt| &receipt.manifest),
        );
        for manifest in manifests {
            for item in manifest
                .items
                .iter()
                .filter(|item| item.status == ScopeRetirementItemStatus::DroppedByDelete)
            {
                let state = Self::load_state_record_on_connection(conn, &item.runtime_state_id)?
                    .ok_or_else(|| {
                        RuntimeStateError::SerializationError(format!(
                            "dropped runtime state {} is missing its retirement tombstone",
                            item.runtime_state_id
                        ))
                    })?;
                if state.scope_id != record.authority.scope_id
                    || !matches!(
                        state.version,
                        RuntimeStateVersion::Retired { ref operation_id, .. }
                            if operation_id == &manifest.delete_operation_id
                    )
                {
                    return Err(RuntimeStateError::SerializationError(format!(
                        "dropped runtime state {} lacks the matching retirement tombstone",
                        item.runtime_state_id
                    ))
                    .into());
                }
            }
        }
        Ok(())
    }

    fn load_state_record_on_connection(
        conn: &Connection,
        runtime_state_id: &str,
    ) -> Result<Option<SqliteRuntimeStateRecord>> {
        let managed = conn
            .query_row(
                "SELECT scope_id, state_version_json, conversation_epoch, scope_revision,
                        scope_lifecycle_json, cas_expected_state_version_json,
                        cas_expected_scope_revision, transcript_ack_proof_json, state_revision
                 FROM echo_agent_runtime_state_versions WHERE runtime_state_id = ?1",
                params![runtime_state_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Vec<u8>>(8)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| {
                RuntimeStateError::Io(format!("failed to query runtime version: {error}"))
            })?;
        if let Some((
            scope_id,
            version,
            epoch,
            scope_revision,
            lifecycle,
            cas_expected_state_version,
            cas_expected_scope_revision,
            transcript_ack_proof,
            stored_revision,
        )) = managed
        {
            let epoch = epoch
                .map(|value| {
                    u64::try_from(value).map_err(|error| {
                        RuntimeStateError::SerializationError(format!(
                            "invalid runtime conversation epoch: {error}"
                        ))
                    })
                })
                .transpose()?;
            let version: RuntimeStateVersion = Self::decode(&version, "runtime state version")?;
            if decode_sequence(&stored_revision)? != Self::state_revision(&version) {
                return Err(RuntimeStateError::SerializationError(
                    "runtime version revision binding is inconsistent".into(),
                )
                .into());
            }
            let scope_revision = scope_revision.parse::<u64>().map_err(|error| {
                RuntimeStateError::SerializationError(format!(
                    "invalid runtime scope revision: {error}"
                ))
            })?;
            if version == RuntimeStateVersion::Absent {
                return Err(RuntimeStateError::SerializationError(format!(
                    "runtime state {runtime_state_id} persisted an absent version"
                ))
                .into());
            }
            if !Self::epoch_is_valid(epoch) {
                return Err(RuntimeStateError::SerializationError(format!(
                    "runtime state {runtime_state_id} has an invalid conversation epoch"
                ))
                .into());
            }
            let checkpoint = Self::load_checkpoint_on_connection(conn, runtime_state_id)?;
            if matches!(version, RuntimeStateVersion::Retired { .. }) && checkpoint.is_some() {
                return Err(RuntimeStateError::SerializationError(format!(
                    "retired runtime state {runtime_state_id} retained a checkpoint"
                ))
                .into());
            }
            if matches!(version, RuntimeStateVersion::Managed { .. }) && checkpoint.is_none() {
                return Err(RuntimeStateError::SerializationError(format!(
                    "managed runtime state {runtime_state_id} lost its checkpoint"
                ))
                .into());
            }
            let record = SqliteRuntimeStateRecord {
                runtime_state_id: runtime_state_id.to_string(),
                scope_id,
                version,
                conversation_epoch: epoch,
                scope_revision,
                scope_lifecycle: Self::decode(&lifecycle, "runtime scope lifecycle")?,
                cas_expected_state_version: cas_expected_state_version
                    .as_deref()
                    .map(|value| Self::decode(value, "runtime CAS predecessor"))
                    .transpose()?,
                cas_expected_scope_revision: cas_expected_scope_revision
                    .as_deref()
                    .map(|value| {
                        value.parse::<u64>().map_err(|error| {
                            crate::error::ReactError::from(RuntimeStateError::SerializationError(
                                format!("invalid runtime CAS scope predecessor: {error}"),
                            ))
                        })
                    })
                    .transpose()?
                    .unwrap_or(0),
                transcript_ack_proof: transcript_ack_proof
                    .as_deref()
                    .map(|value| Self::decode(value, "runtime transcript acknowledgement proof"))
                    .transpose()?,
                checkpoint,
            };
            let _ = Self::validate_state_record(&record)?;
            return Ok(Some(record));
        }
        let orphan:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM echo_agent_agent_checkpoints WHERE conversation_id=?1) OR EXISTS(SELECT 1 FROM echo_agent_runtime_state_scopes WHERE runtime_state_id=?1)",params![runtime_state_id],|row|row.get(0))
            .map_err(|error|RuntimeStateError::Io(format!("failed to verify runtime absence: {error}")))?;
        if orphan {
            return Err(RuntimeStateError::SerializationError(
                "runtime binding has no current version".into(),
            )
            .into());
        }
        Ok(None)
    }

    fn save_state_record_on_connection(
        conn: &Connection,
        record: &SqliteRuntimeStateRecord,
    ) -> Result<()> {
        let checkpoint = Self::validate_state_record(record)?;
        let conversation_epoch = record
            .conversation_epoch
            .map(|value| {
                i64::try_from(value).map_err(|error| {
                    RuntimeStateError::SerializationError(format!(
                        "runtime conversation epoch exceeds SQLite integer range: {error}"
                    ))
                })
            })
            .transpose()?;
        let unmanaged = RuntimeScopeAuthority {
            scope_id: record.scope_id.clone(),
            conversation_epoch: None,
            revision: 0,
            lifecycle: RuntimeScopeLifecycle::Active,
        };
        conn.execute("INSERT INTO echo_agent_runtime_state_authorities(scope_id,authority_json,current_retirement_json,completed_retirements_json) VALUES(?1,?2,NULL,'[]') ON CONFLICT(scope_id) DO NOTHING",params![record.scope_id,Self::encode(&unmanaged,"unmanaged runtime scope")?])
            .map_err(|e|RuntimeStateError::Io(e.to_string()))?;
        conn.execute(
            "INSERT INTO echo_agent_runtime_state_versions
             (runtime_state_id, scope_id, state_version_json, conversation_epoch, scope_revision,
              scope_lifecycle_json, cas_expected_state_version_json, cas_expected_scope_revision,
              transcript_ack_proof_json, state_revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(runtime_state_id) DO UPDATE SET
                 scope_id = excluded.scope_id,
                 state_version_json = excluded.state_version_json,
                 conversation_epoch = excluded.conversation_epoch,
                 scope_revision = excluded.scope_revision,
                 scope_lifecycle_json = excluded.scope_lifecycle_json,
                 cas_expected_state_version_json = excluded.cas_expected_state_version_json,
                 cas_expected_scope_revision = excluded.cas_expected_scope_revision,
                 transcript_ack_proof_json = excluded.transcript_ack_proof_json,
                 state_revision = excluded.state_revision",
            params![
                &record.runtime_state_id,
                &record.scope_id,
                Self::encode(&record.version, "runtime state version")?,
                conversation_epoch,
                record.scope_revision.to_string(),
                Self::encode(&record.scope_lifecycle, "runtime scope lifecycle")?,
                record
                    .cas_expected_state_version
                    .as_ref()
                    .map(|version| Self::encode(version, "runtime CAS predecessor"))
                    .transpose()?,
                record.cas_expected_scope_revision.to_string(),
                record
                    .transcript_ack_proof
                    .as_ref()
                    .map(|proof| Self::encode(proof, "runtime transcript acknowledgement proof"))
                    .transpose()?,
                encode_sequence(Self::state_revision(&record.version)).as_slice(),
            ],
        )
        .map_err(|error| {
            RuntimeStateError::Io(format!("failed to save managed runtime version: {error}"))
        })?;
        conn.execute(
            "INSERT INTO echo_agent_runtime_state_scopes (scope_id, runtime_state_id) VALUES (?1, ?2)
             ON CONFLICT(scope_id, runtime_state_id) DO NOTHING",
            params![&record.scope_id, &record.runtime_state_id],
        )
        .map_err(|error| {
            RuntimeStateError::Io(format!("failed to bind managed runtime scope: {error}"))
        })?;
        if let Some(checkpoint) = checkpoint {
            Self::save_checkpoint_on_connection(conn, checkpoint)?;
        } else {
            Self::delete_checkpoint_on_connection(conn, &record.runtime_state_id).map_err(
                |error| {
                    RuntimeStateError::Io(format!("failed to clear retired checkpoint: {error}"))
                },
            )?;
        }
        Ok(())
    }

    fn validate_state_record(
        record: &SqliteRuntimeStateRecord,
    ) -> Result<Option<ValidatedCheckpoint<'_>>> {
        let checkpoint = match &record.version {
            RuntimeStateVersion::Unmanaged { digest } => {
                let checkpoint = record.checkpoint.as_ref().ok_or_else(|| {
                    RuntimeStateError::SerializationError(
                        "unmanaged runtime state lost its checkpoint".to_string(),
                    )
                })?;
                let payload = Self::validate_unmanaged_checkpoint(checkpoint)?;
                if *digest != Self::checkpoint_digest(checkpoint)? {
                    return Err(RuntimeStateError::SerializationError(
                        "unmanaged checkpoint digest does not match its payload".into(),
                    )
                    .into());
                }
                Some(ValidatedCheckpoint {
                    checkpoint,
                    payload,
                })
            }
            RuntimeStateVersion::Managed { revision } => {
                let checkpoint = record.checkpoint.as_ref().ok_or_else(|| {
                    RuntimeStateError::SerializationError(
                        "managed runtime state lost its checkpoint".to_string(),
                    )
                })?;
                let payload = checkpoint.restore_managed_runtime_payload()?;
                if payload
                    .pending_transcript_projection
                    .as_ref()
                    .is_some_and(|pending| pending.base_runtime_revision != *revision)
                {
                    return Err(RuntimeStateError::SerializationError(
                        "pending transcript base revision does not match managed state".to_string(),
                    )
                    .into());
                }
                Some(ValidatedCheckpoint {
                    checkpoint,
                    payload,
                })
            }
            RuntimeStateVersion::Retired { .. } => {
                if record.checkpoint.is_some() || record.transcript_ack_proof.is_some() {
                    return Err(RuntimeStateError::SerializationError(
                        "retired runtime state retained checkpoint or acknowledgement proof"
                            .to_string(),
                    )
                    .into());
                }
                None
            }
            RuntimeStateVersion::Absent => {
                return Err(RuntimeStateError::SerializationError(
                    "runtime state persisted an absent version".to_string(),
                )
                .into());
            }
        };
        if let Some(proof) = record.transcript_ack_proof.as_ref() {
            let payload = checkpoint
                .as_ref()
                .ok_or_else(|| {
                    RuntimeStateError::SerializationError(
                        "acknowledged runtime state is missing checkpoint".to_string(),
                    )
                })?
                .payload;
            if proof.payload_digest.len() != 64
                || !proof
                    .payload_digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                || proof.operation_id
                    != format!("transcript-projection-v2:{}", proof.payload_digest)
                || proof.joint_request_digest.as_ref().is_some_and(|digest| {
                    digest.len() != 64
                        || !digest
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
                || !matches!(record.version, RuntimeStateVersion::Managed { .. })
                || payload.pending_transcript_projection.is_some()
                || payload.transcript_projection.is_none()
            {
                return Err(RuntimeStateError::SerializationError(
                    "runtime transcript acknowledgement proof is corrupt".to_string(),
                )
                .into());
            }
        }
        Ok(checkpoint)
    }

    fn scope_state_records_on_connection(
        conn: &Connection,
        scope_id: &str,
    ) -> Result<Vec<SqliteRuntimeStateRecord>> {
        let mut statement = conn
            .prepare(
                "SELECT runtime_state_id FROM echo_agent_runtime_state_scopes
                 WHERE scope_id = ?1 ORDER BY runtime_state_id",
            )
            .map_err(|error| {
                RuntimeStateError::Io(format!("failed to prepare runtime scope query: {error}"))
            })?;
        let rows = statement
            .query_map(params![scope_id], |row| row.get::<_, String>(0))
            .map_err(|error| {
                RuntimeStateError::Io(format!("failed to query runtime scope: {error}"))
            })?;
        let mut records = Vec::new();
        for row in rows {
            let runtime_state_id = row.map_err(|error| {
                RuntimeStateError::Io(format!("failed to read runtime scope: {error}"))
            })?;
            let record = Self::load_state_record_on_connection(conn, &runtime_state_id)?
                .ok_or_else(|| {
                    RuntimeStateError::SerializationError(format!(
                        "runtime scope {scope_id} references missing state {runtime_state_id}"
                    ))
                })?;
            if record.scope_id != scope_id {
                return Err(RuntimeStateError::SerializationError(format!(
                    "runtime state {runtime_state_id} has conflicting scope ownership"
                ))
                .into());
            }
            records.push(record);
        }
        if !records
            .iter()
            .any(|record| record.runtime_state_id == scope_id)
        {
            let owner = conn
                .query_row(
                    "SELECT scope_id FROM echo_agent_runtime_state_scopes WHERE runtime_state_id = ?1",
                    params![scope_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(|error| {
                    RuntimeStateError::Io(format!(
                        "failed to inspect same-id legacy runtime state: {error}"
                    ))
                })?;
            if owner.is_none()
                && let Some(record) = Self::load_state_record_on_connection(conn, scope_id)?
            {
                records.push(record);
                records.sort_by(|left, right| left.runtime_state_id.cmp(&right.runtime_state_id));
            }
        }
        Ok(records)
    }

    fn authority_or_unmanaged(
        scope_id: &str,
        scope: Option<&SqliteRuntimeScopeRecord>,
        states: &[SqliteRuntimeStateRecord],
    ) -> RuntimeScopeAuthority {
        scope
            .map(|record| record.authority.clone())
            .or_else(|| {
                states
                    .iter()
                    .max_by_key(|state| state.scope_revision)
                    .map(|state| RuntimeScopeAuthority {
                        scope_id: scope_id.to_string(),
                        conversation_epoch: state.conversation_epoch,
                        revision: state.scope_revision,
                        lifecycle: state.scope_lifecycle,
                    })
            })
            .unwrap_or(RuntimeScopeAuthority {
                scope_id: scope_id.to_string(),
                conversation_epoch: None,
                revision: 0,
                lifecycle: RuntimeScopeLifecycle::Active,
            })
    }

    fn pending_operation_id(record: &SqliteRuntimeStateRecord) -> Result<Option<String>> {
        let Some(checkpoint) = record.checkpoint.as_ref() else {
            return Ok(None);
        };
        Ok(checkpoint
            .restore_managed_runtime_payload()?
            .pending_transcript_projection
            .as_ref()
            .map(|pending| pending.batch.operation_id.clone()))
    }

    fn checkpoint_is_current(
        record: &SqliteRuntimeStateRecord,
        checkpoint: &AgentCheckpoint,
    ) -> Result<bool> {
        match record.checkpoint.as_ref() {
            Some(current) => {
                Ok(Self::checkpoint_digest(current)? == Self::checkpoint_digest(checkpoint)?)
            }
            None => Ok(false),
        }
    }

    fn retirement_receipt(
        scope: RuntimeScopeAuthority,
        manifest: ScopeRetirementManifest,
        status: ScopeRetirementStatus,
    ) -> ScopeRetirementReceipt {
        let mut dropped_operation_ids = manifest
            .items
            .iter()
            .filter(|item| item.status == ScopeRetirementItemStatus::DroppedByDelete)
            .filter_map(|item| item.pending_operation_id.clone())
            .collect::<Vec<_>>();
        dropped_operation_ids.sort();
        dropped_operation_ids.dedup();
        let retention_floor_epoch = manifest
            .conversation_delete_receipt
            .as_ref()
            .map(|receipt| receipt.retention_floor_epoch)
            .unwrap_or(0);
        ScopeRetirementReceipt {
            scope,
            manifest,
            dropped_operation_ids,
            retention_floor_epoch,
            status,
        }
    }

    fn completed_retirement(
        record: &SqliteRuntimeScopeRecord,
        delete_operation_id: &str,
    ) -> Option<ScopeRetirementReceipt> {
        let retention_floor_epoch = record
            .completed_retirements
            .iter()
            .map(|receipt| receipt.retention_floor_epoch)
            .chain(
                record
                    .current_retirement
                    .as_ref()
                    .and_then(|manifest| manifest.conversation_delete_receipt.as_ref())
                    .map(|receipt| receipt.retention_floor_epoch),
            )
            .max()
            .unwrap_or(0);
        record
            .completed_retirements
            .iter()
            .find(|receipt| receipt.manifest.delete_operation_id == delete_operation_id)
            .cloned()
            .map(|mut receipt| {
                receipt.retention_floor_epoch = retention_floor_epoch;
                receipt.status =
                    if retention_floor_epoch >= receipt.manifest.expected_conversation_epoch {
                        ScopeRetirementStatus::ReceiptExpired
                    } else {
                        ScopeRetirementStatus::AlreadyCompleted
                    };
                receipt
            })
    }

    fn successful_conversation_delete(
        receipt: &crate::memory::ManagedConversationDeleteReceipt,
    ) -> bool {
        matches!(
            receipt.status,
            crate::memory::ManagedConversationDeleteStatus::Deleted
                | crate::memory::ManagedConversationDeleteStatus::AlreadyDeleted
        ) && receipt.retention_floor_epoch < receipt.deleted_epoch
    }

    fn conversation_delete_failure_status(
        receipt: &crate::memory::ManagedConversationDeleteReceipt,
    ) -> Option<ScopeRetirementStatus> {
        match receipt.status {
            crate::memory::ManagedConversationDeleteStatus::Deleted
            | crate::memory::ManagedConversationDeleteStatus::AlreadyDeleted => None,
            crate::memory::ManagedConversationDeleteStatus::EpochConflict => {
                Some(ScopeRetirementStatus::EpochConflict)
            }
            crate::memory::ManagedConversationDeleteStatus::ReceiptExpired => {
                Some(ScopeRetirementStatus::ReceiptExpired)
            }
            crate::memory::ManagedConversationDeleteStatus::IdentityConflict => {
                Some(ScopeRetirementStatus::IdentityConflict)
            }
        }
    }

    fn same_conversation_delete_effect(
        left: &crate::memory::ManagedConversationDeleteReceipt,
        right: &crate::memory::ManagedConversationDeleteReceipt,
    ) -> bool {
        left.operation_id == right.operation_id
            && left.payload_digest == right.payload_digest
            && left.deleted_epoch == right.deleted_epoch
            && Self::successful_conversation_delete(left)
            && Self::successful_conversation_delete(right)
    }

    /// Delete a conversation checkpoint synchronously.
    pub fn clear_conversation_sync(&self, conversation_id: &str) -> Result<()> {
        self.database
            .transaction_blocking(self.call_context, |transaction| {
                if Self::load_scope_record_on_connection(transaction, conversation_id)?.is_some()
                    || Self::load_state_record_on_connection(transaction, conversation_id)?
                        .is_some_and(|state| {
                            !matches!(state.version, RuntimeStateVersion::Unmanaged { .. })
                        })
                {
                    return Err(Self::managed_state_error(format!(
                        "runtime state {conversation_id} is revision managed"
                    )));
                }
                let owner = transaction
            .query_row(
                "SELECT scope_id FROM echo_agent_runtime_state_scopes WHERE runtime_state_id = ?1",
                params![conversation_id],
                |row| row.get::<_, String>(0),
            )
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                error => Err(error),
            })
            .map_err(|error| {
                RuntimeStateError::Io(format!("failed to inspect checkpoint owner: {error}"))
            })?;
                if let Some(owner) = owner.as_deref()
                    && owner != conversation_id
                {
                    return Err(RuntimeStateError::SerializationError(format!(
                "runtime state {conversation_id} belongs to scope {owner}, not {conversation_id}"
            ))
            .into());
                }
                Self::delete_checkpoint_on_connection(transaction, conversation_id).map_err(
                    |error| RuntimeStateError::Io(format!("failed to clear checkpoint: {error}")),
                )?;
                transaction
                    .execute(
                        "DELETE FROM echo_agent_runtime_state_scopes WHERE runtime_state_id = ?1",
                        params![conversation_id],
                    )
                    .map_err(|error| {
                        RuntimeStateError::Io(format!(
                            "failed to clear checkpoint scope binding: {error}"
                        ))
                    })?;
                Ok(())
            })
            .map_err(Self::map_database_error)
    }

    fn save_checkpoint_on_connection(
        conn: &Connection,
        validated: ValidatedCheckpoint<'_>,
    ) -> Result<()> {
        let checkpoint = validated.checkpoint;
        let payload = validated.payload;
        let active_skills = Self::encode(&checkpoint.active_skills, "checkpoint active_skills")?;
        let cursor = payload
            .transcript_projection
            .as_ref()
            .map(|value| put_json(conn, CODEC_JSON, value))
            .transpose()?;
        let pending = payload
            .pending_transcript_projection
            .as_ref()
            .map(|value| Self::store_checkpoint_pending(conn, value))
            .transpose()?;
        let revision:Vec<u8>=conn.query_row("SELECT state_revision FROM echo_agent_runtime_state_versions WHERE runtime_state_id=?1",params![checkpoint.conversation_id],|row|row.get(0))
            .map_err(|e|RuntimeStateError::Io(format!("checkpoint has no runtime version: {e}")))?;
        conn.execute("INSERT INTO echo_agent_agent_checkpoints(conversation_id,checkpoint_revision,payload_schema_version,active_skills_json,blocked_reason,working_dir,transcript_cursor_content_id,pending_projection_content_id,timestamp)
                      VALUES(?1,?2,4,?3,?4,?5,?6,?7,?8)
                      ON CONFLICT(conversation_id) DO UPDATE SET checkpoint_revision=excluded.checkpoint_revision,payload_schema_version=excluded.payload_schema_version,active_skills_json=excluded.active_skills_json,blocked_reason=excluded.blocked_reason,working_dir=excluded.working_dir,transcript_cursor_content_id=excluded.transcript_cursor_content_id,pending_projection_content_id=excluded.pending_projection_content_id,timestamp=excluded.timestamp",
            params![checkpoint.conversation_id,revision,active_skills,checkpoint.blocked_reason,checkpoint.working_dir.as_ref().and_then(|path|path.to_str()),cursor,pending,crate::utils::time::to_local(checkpoint.timestamp).to_rfc3339()])
            .map_err(|e|RuntimeStateError::Io(format!("failed to save checkpoint: {e}")))?;
        conn.execute(
            "DELETE FROM echo_agent_checkpoint_message_ref WHERE runtime_state_id=?1",
            params![checkpoint.conversation_id],
        )
        .map_err(|e| RuntimeStateError::Io(e.to_string()))?;
        for (position, message) in payload.messages.iter().enumerate() {
            let version = store_message(conn, message, &checkpoint.timestamp.to_rfc3339())?;
            let position = i64::try_from(position)
                .map_err(|e| RuntimeStateError::SerializationError(e.to_string()))?;
            conn.execute("INSERT INTO echo_agent_checkpoint_message_ref(runtime_state_id,position,version_id) VALUES(?1,?2,?3)",params![checkpoint.conversation_id,position,version.version_id])
                .map_err(|e|RuntimeStateError::Io(e.to_string()))?;
        }
        Ok(())
    }

    fn delete_checkpoint_on_connection(conn: &Connection, runtime_state_id: &str) -> Result<usize> {
        let removed = conn
            .execute(
                "DELETE FROM echo_agent_agent_checkpoints WHERE conversation_id=?1",
                params![runtime_state_id],
            )
            .map_err(|e| RuntimeStateError::Io(e.to_string()))?;
        // Revision zero belongs only to the public unmanaged store menu. Managed
        // tombstones keep their versions and fences after checkpoint removal.
        conn.execute("DELETE FROM echo_agent_runtime_state_versions WHERE runtime_state_id=?1 AND state_revision=?2",params![runtime_state_id,encode_sequence(0).as_slice()])
            .map_err(|e|RuntimeStateError::Io(e.to_string()))?;
        Ok(removed)
    }

    fn run_read<'a, T, F>(&'a self, operation: F) -> BoxFuture<'a, Result<T>>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    {
        let database = self.database.clone();
        let context = self.call_context;
        Box::pin(async move {
            database
                .read(context, move |connection| {
                    // The database owner holds the exclusive connection loan. A
                    // deferred transaction gives all SELECTs the same WAL snapshot.
                    let transaction =
                        Transaction::new_unchecked(connection, TransactionBehavior::Deferred)
                            .map_err(|error| {
                                RuntimeStateError::Io(format!(
                                    "failed to begin runtime read snapshot: {error}"
                                ))
                            })?;
                    let result = operation(&transaction)?;
                    transaction.commit().map_err(|error| {
                        RuntimeStateError::Io(format!(
                            "failed to finish runtime read snapshot: {error}"
                        ))
                    })?;
                    Ok(result)
                })
                .await
                .map_err(Self::map_database_error)
        })
    }

    fn compare_and_save_checkpoint_on_transaction(
        transaction: &Transaction<'_>,
        request: RuntimeCheckpointCasRequest,
    ) -> Result<RuntimeCheckpointCasReceipt> {
        let mut scope_record =
            Self::load_scope_record_on_connection(transaction, &request.scope_id)?;
        let state = Self::load_state_record_on_connection(transaction, &request.runtime_state_id)?;
        if let Some(state) = state.as_ref()
            && state.scope_id != request.scope_id
        {
            return Err(RuntimeStateError::SerializationError(format!(
                "runtime state {} already belongs to scope {}",
                request.runtime_state_id, state.scope_id
            ))
            .into());
        }
        let states = state.iter().cloned().collect::<Vec<_>>();
        let scope = Self::authority_or_unmanaged(&request.scope_id, scope_record.as_ref(), &states);
        let current_version = state.as_ref().map(|state| state.version.clone());
        if matches!(current_version, Some(RuntimeStateVersion::Retired { .. })) {
            return Ok(RuntimeCheckpointCasReceipt {
                scope,
                runtime_state_id: request.runtime_state_id,
                version: current_version
                    .clone()
                    .unwrap_or(RuntimeStateVersion::Absent),
                status: RuntimeCheckpointCasStatus::GenerationRetired,
            });
        }
        let epoch_matches = scope.conversation_epoch == request.conversation_epoch;
        let can_bind_epoch = scope.revision == 0 && scope.conversation_epoch.is_none();
        let can_bind_import = request.managed_import.as_ref().is_some_and(|import| {
            scope.lifecycle == RuntimeScopeLifecycle::Active
                && scope.conversation_epoch == Some(import.request.expected_epoch)
        });
        let can_reopen = scope.lifecycle == RuntimeScopeLifecycle::Tombstoned
            && request.conversation_epoch.is_some()
            && request.conversation_epoch > scope.conversation_epoch;
        let fenced = match scope.lifecycle {
            RuntimeScopeLifecycle::Active => !epoch_matches && !can_bind_epoch && !can_bind_import,
            RuntimeScopeLifecycle::Retiring => true,
            RuntimeScopeLifecycle::Tombstoned => !can_reopen,
        };
        if fenced {
            return Ok(RuntimeCheckpointCasReceipt {
                scope,
                runtime_state_id: request.runtime_state_id,
                version: current_version.unwrap_or(RuntimeStateVersion::Absent),
                status: RuntimeCheckpointCasStatus::ScopeFenced,
            });
        }
        if let Some(state) = state.as_ref()
            && Self::is_direct_cas_replay(state, &request)?
        {
            return Ok(RuntimeCheckpointCasReceipt {
                scope,
                runtime_state_id: request.runtime_state_id,
                version: state.version.clone(),
                status: RuntimeCheckpointCasStatus::AlreadyCurrent,
            });
        }
        if scope.revision != request.expected_scope_revision
            || !Self::state_matches_expected(
                current_version.as_ref(),
                &request.expected_state_version,
            )
        {
            return Ok(RuntimeCheckpointCasReceipt {
                scope,
                runtime_state_id: request.runtime_state_id,
                version: current_version.unwrap_or(RuntimeStateVersion::Absent),
                status: RuntimeCheckpointCasStatus::RevisionConflict,
            });
        }
        Self::validate_pending_transition(state.as_ref(), &request.checkpoint)?;
        let state_revision = Self::next_revision(
            current_version
                .as_ref()
                .map(Self::state_revision)
                .unwrap_or(0),
            &request.runtime_state_id,
        )?;
        let scope_revision = Self::next_revision(scope.revision, &request.scope_id)?;
        let version = RuntimeStateVersion::Managed {
            revision: state_revision,
        };
        let authority = RuntimeScopeAuthority {
            scope_id: request.scope_id.clone(),
            conversation_epoch: request.conversation_epoch,
            revision: scope_revision,
            lifecycle: RuntimeScopeLifecycle::Active,
        };
        Self::save_state_record_on_connection(
            transaction,
            &SqliteRuntimeStateRecord {
                runtime_state_id: request.runtime_state_id.clone(),
                scope_id: request.scope_id.clone(),
                version: version.clone(),
                conversation_epoch: request.conversation_epoch,
                scope_revision,
                scope_lifecycle: RuntimeScopeLifecycle::Active,
                cas_expected_state_version: Some(request.expected_state_version),
                cas_expected_scope_revision: request.expected_scope_revision,
                transcript_ack_proof: None,
                checkpoint: Some(request.checkpoint),
            },
        )?;
        Self::save_scope_record_on_connection(
            transaction,
            &SqliteRuntimeScopeRecord {
                authority: authority.clone(),
                current_retirement: None,
                completed_retirements: scope_record
                    .take()
                    .map(|record| record.completed_retirements)
                    .unwrap_or_default(),
            },
        )?;
        Ok(RuntimeCheckpointCasReceipt {
            scope: authority,
            runtime_state_id: request.runtime_state_id,
            version,
            status: RuntimeCheckpointCasStatus::Applied,
        })
    }

    fn acknowledge_transcript_projection_on_transaction(
        transaction: &Transaction<'_>,
        request: RuntimeTranscriptAckRequest,
        joint_request_digest: Option<String>,
    ) -> Result<RuntimeCheckpointCasReceipt> {
        let mut scope_record =
            Self::load_scope_record_on_connection(transaction, &request.scope_id)?;
        let state = Self::load_state_record_on_connection(transaction, &request.runtime_state_id)?;
        if let Some(state) = state.as_ref()
            && state.scope_id != request.scope_id
        {
            return Err(RuntimeStateError::SerializationError(format!(
                "runtime state {} belongs to scope {}, not {}",
                request.runtime_state_id, state.scope_id, request.scope_id
            ))
            .into());
        }
        let states = state.iter().cloned().collect::<Vec<_>>();
        let scope = Self::authority_or_unmanaged(&request.scope_id, scope_record.as_ref(), &states);
        let current_version = state.as_ref().map(|state| state.version.clone());
        if matches!(current_version, Some(RuntimeStateVersion::Retired { .. })) {
            return Ok(RuntimeCheckpointCasReceipt {
                scope,
                runtime_state_id: request.runtime_state_id,
                version: current_version.unwrap_or(RuntimeStateVersion::Absent),
                status: RuntimeCheckpointCasStatus::GenerationRetired,
            });
        }
        if scope.lifecycle != RuntimeScopeLifecycle::Active
            || scope.conversation_epoch != Some(request.conversation_epoch)
        {
            return Ok(RuntimeCheckpointCasReceipt {
                scope,
                runtime_state_id: request.runtime_state_id,
                version: current_version.unwrap_or(RuntimeStateVersion::Absent),
                status: RuntimeCheckpointCasStatus::ScopeFenced,
            });
        }
        if let Some(state) = state.as_ref()
            && state.cas_expected_state_version.as_ref() == Some(&request.expected_state_version)
            && state.cas_expected_scope_revision == request.expected_scope_revision
            && request.expected_scope_revision.checked_add(1) == Some(state.scope_revision)
            && state.transcript_ack_proof.as_ref().is_some_and(|proof| {
                proof.operation_id == request.projection_receipt.operation_id
                    && proof.payload_digest == request.projection_receipt.payload_digest
            })
            && Self::checkpoint_is_current(state, &request.checkpoint)?
        {
            return Ok(RuntimeCheckpointCasReceipt {
                scope,
                runtime_state_id: request.runtime_state_id,
                version: state.version.clone(),
                status: RuntimeCheckpointCasStatus::AlreadyCurrent,
            });
        }
        if scope.revision != request.expected_scope_revision
            || !Self::state_matches_expected(
                current_version.as_ref(),
                &request.expected_state_version,
            )
        {
            return Ok(RuntimeCheckpointCasReceipt {
                scope,
                runtime_state_id: request.runtime_state_id,
                version: current_version.unwrap_or(RuntimeStateVersion::Absent),
                status: RuntimeCheckpointCasStatus::RevisionConflict,
            });
        }
        let state = state.as_ref().ok_or_else(|| {
            RuntimeStateError::NotFound(format!(
                "runtime state {} is absent",
                request.runtime_state_id
            ))
        })?;
        Self::validate_transcript_ack(state, &request)?;
        let state_revision = Self::next_revision(
            current_version
                .as_ref()
                .map(Self::state_revision)
                .unwrap_or(0),
            &request.runtime_state_id,
        )?;
        let scope_revision = Self::next_revision(scope.revision, &request.scope_id)?;
        let version = RuntimeStateVersion::Managed {
            revision: state_revision,
        };
        let authority = RuntimeScopeAuthority {
            scope_id: request.scope_id.clone(),
            conversation_epoch: Some(request.conversation_epoch),
            revision: scope_revision,
            lifecycle: RuntimeScopeLifecycle::Active,
        };
        Self::save_state_record_on_connection(
            transaction,
            &SqliteRuntimeStateRecord {
                runtime_state_id: request.runtime_state_id.clone(),
                scope_id: request.scope_id.clone(),
                version: version.clone(),
                conversation_epoch: Some(request.conversation_epoch),
                scope_revision,
                scope_lifecycle: RuntimeScopeLifecycle::Active,
                cas_expected_state_version: Some(request.expected_state_version),
                cas_expected_scope_revision: request.expected_scope_revision,
                transcript_ack_proof: Some(SqliteRuntimeTranscriptAckProof {
                    operation_id: request.projection_receipt.operation_id,
                    payload_digest: request.projection_receipt.payload_digest,
                    joint_request_digest,
                }),
                checkpoint: Some(request.checkpoint),
            },
        )?;
        Self::save_scope_record_on_connection(
            transaction,
            &SqliteRuntimeScopeRecord {
                authority: authority.clone(),
                current_retirement: None,
                completed_retirements: scope_record
                    .take()
                    .map(|record| record.completed_retirements)
                    .unwrap_or_default(),
            },
        )?;
        Ok(RuntimeCheckpointCasReceipt {
            scope: authority,
            runtime_state_id: request.runtime_state_id,
            version,
            status: RuntimeCheckpointCasStatus::Applied,
        })
    }

    fn run_blocking<'a, T, F>(&'a self, operation: F) -> BoxFuture<'a, Result<T>>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    {
        let database = self.database.clone();
        let context = self.call_context;
        Box::pin(async move {
            database
                .transaction(context, operation)
                .await
                .map_err(Self::map_database_error)
        })
    }
}

impl RuntimeStateStore for SqliteRuntimeStateStore {
    fn commit_transcript_checkpoint_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        conversation_store: &'a dyn crate::memory::ConversationStore,
        request: &'a RuntimeCheckpointCasRequest,
    ) -> BoxFuture<'a, Result<Option<super::RuntimeTranscriptCommitOutcome>>> {
        use super::RuntimeTranscriptCommitOutcome;
        use echo_state::memory::sqlite_conversation::SqliteConversationStore;
        let participant = conversation_store
            .transaction_participant()
            .and_then(|value| value.downcast_ref::<SqliteConversationStore>());
        if participant.is_none_or(|value| !self.database.same_owner(value.database())) {
            return Box::pin(async { Ok(None) });
        }
        let request = request.clone();
        let preflight = (|| -> Result<_> {
            let _stage = super::PersistenceStage::new(context, "sqlite_joint.preflight");
            Self::ensure_call_deadline(context, "joint transcript checkpoint")?;
            let payload = Self::validate_checkpoint_cas_request(&request)?;
            if request.managed_import.is_some() {
                return Err(Self::managed_state_error(
                    "joint append does not perform imports",
                ));
            }
            let pending = payload
                .pending_transcript_projection
                .clone()
                .ok_or_else(|| {
                    Self::managed_state_error("joint commit requires prepared projection")
                })?;
            let expected_revision = match &request.expected_state_version {
                RuntimeStateExpectedVersion::Absent
                | RuntimeStateExpectedVersion::Unmanaged { .. } => Some(1),
                RuntimeStateExpectedVersion::Managed { revision } => revision.checked_add(1),
            };
            if Some(pending.base_runtime_revision) != expected_revision {
                return Err(Self::managed_state_error(
                    "joint pending revision differs from original CAS",
                ));
            }
            let mut settled = request.checkpoint.clone();
            settled.payload.transcript_projection = Some(pending.cursor_after.clone());
            settled.payload.pending_transcript_projection = None;
            settled.restore_managed_runtime_payload()?;
            Ok((pending, settled))
        })();
        let (pending, settled) = match preflight {
            Ok(value) => value,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let store = self.with_call_context(context);
        Box::pin(async move {
            store.run_blocking(move |transaction| {
                let (joint_request_digest, prior, scope) = {
                    let _stage = super::PersistenceStage::new(context, "sqlite_joint.current");
                    let digest = Self::joint_request_digest(&request)?;
                    let prior = Self::load_state_record_on_connection(transaction, &request.runtime_state_id)?;
                    let scope = Self::load_scope_record_on_connection(transaction, &request.scope_id)?;
                    (digest, prior, scope)
                };
                let prepared_scope = request.expected_scope_revision.checked_add(1);
                let final_scope = prepared_scope.and_then(|revision| revision.checked_add(1));
                let final_state = pending.base_runtime_revision.checked_add(1);
                if let (Some(prior), Some(scope), Some(prepared_scope), Some(final_scope), Some(final_state)) =
                    (prior.as_ref(), scope.as_ref(), prepared_scope, final_scope, final_state)
                    && prior.scope_id == request.scope_id
                    && prior.conversation_epoch == request.conversation_epoch
                    && prior.scope_revision == final_scope
                    && prior.version == (RuntimeStateVersion::Managed { revision: final_state })
                    && prior.cas_expected_scope_revision == prepared_scope
                    && prior.cas_expected_state_version == Some(RuntimeStateExpectedVersion::Managed { revision: pending.base_runtime_revision })
                    && scope.authority.revision == final_scope
                    && scope.authority.lifecycle == RuntimeScopeLifecycle::Active
                    && scope.authority.conversation_epoch == request.conversation_epoch
                    && prior.transcript_ack_proof.as_ref().is_some_and(|proof| {
                        proof.operation_id == pending.batch.operation_id
                            && proof.payload_digest == pending.batch.payload_digest
                            && proof.joint_request_digest.as_deref() == Some(joint_request_digest.as_str())
                    })
                    && Self::checkpoint_is_current(prior, &settled)?
                {
                    let mut projection = SqliteConversationStore::lookup_transcript_projection_in_transaction(transaction, &pending.batch)?
                        .ok_or_else(|| Self::managed_state_error("joint ACK proof lost its original transcript receipt"))?;
                    if projection.operation_id != pending.batch.operation_id
                        || projection.payload_digest != pending.batch.payload_digest
                        || projection.authority.conversation_id != pending.batch.conversation_id
                        || projection.authority.epoch != pending.batch.conversation_epoch
                        || !matches!(projection.status, crate::memory::TranscriptProjectionApplyStatus::Applied | crate::memory::TranscriptProjectionApplyStatus::AlreadyApplied)
                    { return Err(Self::managed_state_error("joint replay transcript witness is invalid")); }
                    projection.status = crate::memory::TranscriptProjectionApplyStatus::AlreadyApplied;
                    return Ok(RuntimeTranscriptCommitOutcome::Committed {
                        runtime: RuntimeCheckpointCasReceipt {
                            scope: scope.authority.clone(), runtime_state_id: request.runtime_state_id,
                            version: prior.version.clone(), status: RuntimeCheckpointCasStatus::AlreadyCurrent,
                        }, projection,
                    });
                }
                transaction.execute_batch("SAVEPOINT echo_agent_joint_checkpoint")
                    .map_err(|error| RuntimeStateError::Io(format!("begin joint checkpoint savepoint: {error}")))?;
                let prepared = {
                    let _stage = super::PersistenceStage::new(context, "sqlite_joint.cas");
                    Self::compare_and_save_checkpoint_on_transaction(transaction, request)?
                };
                if !matches!(prepared.status, RuntimeCheckpointCasStatus::Applied | RuntimeCheckpointCasStatus::AlreadyCurrent) {
                    transaction.execute_batch("ROLLBACK TO echo_agent_joint_checkpoint; RELEASE echo_agent_joint_checkpoint")
                        .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
                    return Ok(RuntimeTranscriptCommitOutcome::RuntimeRejected(prepared));
                }
                let projection = {
                    let _stage = super::PersistenceStage::new(context, "sqlite_joint.projection");
                    SqliteConversationStore::apply_transcript_projection_in_transaction(
                        transaction, pending.batch.clone(), Some(context),
                    )?
                };
                if !matches!(projection.status, crate::memory::TranscriptProjectionApplyStatus::Applied | crate::memory::TranscriptProjectionApplyStatus::AlreadyApplied) {
                    transaction.execute_batch("ROLLBACK TO echo_agent_joint_checkpoint; RELEASE echo_agent_joint_checkpoint")
                        .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
                    return Ok(RuntimeTranscriptCommitOutcome::ProjectionRejected(projection));
                }
                let runtime = {
                    let _stage = super::PersistenceStage::new(context, "sqlite_joint.ack");
                    let ack = RuntimeTranscriptAckRequest {
                        scope_id: pending.batch.conversation_id.clone(), runtime_state_id: pending.batch.generation_id.clone(),
                        conversation_epoch: pending.batch.conversation_epoch,
                        expected_scope_revision: prepared.scope.revision,
                        expected_state_version: RuntimeStateExpectedVersion::Managed { revision: pending.base_runtime_revision },
                        projection_receipt: projection.clone(), checkpoint: settled,
                    };
                    ack.validate()?;
                    Self::acknowledge_transcript_projection_on_transaction(transaction, ack, Some(joint_request_digest))?
                };
                if !matches!(runtime.status, RuntimeCheckpointCasStatus::Applied | RuntimeCheckpointCasStatus::AlreadyCurrent) {
                    return Err(Self::managed_state_error("joint ACK changed authority inside its transaction"));
                }
                transaction.execute_batch("RELEASE echo_agent_joint_checkpoint")
                    .map_err(|error| RuntimeStateError::Io(format!("release joint checkpoint savepoint: {error}")))?;
                Ok(RuntimeTranscriptCommitOutcome::Committed { runtime, projection })
            }).await.map(Some)
        })
    }

    fn runtime_state_capability(&self) -> RuntimeStateCapability {
        RuntimeStateCapability::RevisionedV1
    }

    fn persistence_call_capability(&self) -> crate::memory::PersistenceCallCapability {
        crate::memory::PersistenceCallCapability::AbsoluteDeadlineV1
    }

    fn load_runtime_state_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        scope_id: &'a str,
        runtime_state_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ManagedRuntimeStateSnapshot>>> {
        if let Err(error) = Self::ensure_call_deadline(context, "runtime-state load") {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        let scope_id = scope_id.to_string();
        let runtime_state_id = runtime_state_id.to_string();
        Box::pin(async move { store.load_runtime_state(&scope_id, &runtime_state_id).await })
    }

    fn load_retired_runtime_epoch_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        scope_id: &'a str,
        runtime_state_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<u64>>> {
        if let Err(error) = Self::ensure_call_deadline(context, "retired runtime epoch load") {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        let scope_id = scope_id.to_string();
        let runtime_state_id = runtime_state_id.to_string();
        Box::pin(async move {
            store
                .run_read(move |transaction| {
                    let state =
                        Self::load_state_record_on_connection(transaction, &runtime_state_id)?
                            .ok_or_else(|| RuntimeStateError::NotFound(runtime_state_id.clone()))?;
                    if state.scope_id != scope_id
                        || !matches!(state.version, RuntimeStateVersion::Retired { .. })
                    {
                        return Err(Self::managed_state_error(format!(
                            "runtime state {runtime_state_id} is not retired in scope {scope_id}"
                        )));
                    }
                    Ok(state.conversation_epoch)
                })
                .await
        })
    }

    fn load_scope_authority_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        scope_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RuntimeScopeAuthority>>> {
        if let Err(error) = Self::ensure_call_deadline(context, "runtime scope load") {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        let scope_id = scope_id.to_string();
        Box::pin(async move { store.load_scope_authority(&scope_id).await })
    }

    fn load_completed_scope_retirement<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        scope_id: &'a str,
        deleted_epoch: u64,
    ) -> BoxFuture<'a, Result<Option<ScopeRetirementReceipt>>> {
        if let Err(error) =
            Self::ensure_call_deadline(context, "completed runtime scope retirement load")
        {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        let scope_id = scope_id.to_string();
        Box::pin(async move {
            let delete =
                crate::memory::ManagedConversationDelete::prepare(&scope_id, deleted_epoch)?;
            store
                .run_read(move |transaction| {
                    let Some(record) =
                        Self::load_scope_record_on_connection(transaction, &scope_id)?
                    else {
                        return Ok(None);
                    };
                    Ok(Self::completed_retirement(&record, &delete.operation_id))
                })
                .await
        })
    }

    fn compare_and_save_checkpoint_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        request: RuntimeCheckpointCasRequest,
    ) -> BoxFuture<'a, Result<RuntimeCheckpointCasReceipt>> {
        if let Err(error) = Self::ensure_call_deadline(context, "runtime checkpoint CAS") {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        Box::pin(async move { store.compare_and_save_checkpoint(request).await })
    }

    fn acknowledge_transcript_projection_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        request: RuntimeTranscriptAckRequest,
    ) -> BoxFuture<'a, Result<RuntimeCheckpointCasReceipt>> {
        if let Err(error) =
            Self::ensure_call_deadline(context, "runtime transcript acknowledgement")
        {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        Box::pin(async move { store.acknowledge_transcript_projection(request).await })
    }

    fn retire_runtime_generation_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        request: RuntimeGenerationRetireRequest,
    ) -> BoxFuture<'a, Result<RuntimeGenerationRetireReceipt>> {
        if let Err(error) = Self::ensure_call_deadline(context, "runtime generation retirement") {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        Box::pin(async move { store.retire_runtime_generation(request).await })
    }

    fn begin_scope_retirement_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        request: ScopeRetirementRequest,
    ) -> BoxFuture<'a, Result<ScopeRetirementReceipt>> {
        if let Err(error) = Self::ensure_call_deadline(context, "runtime scope retirement begin") {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        Box::pin(async move { store.begin_scope_retirement(request).await })
    }

    fn continue_scope_retirement_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        scope_id: &'a str,
        delete_operation_id: &'a str,
        expected_scope_revision: u64,
        advance: ScopeRetirementAdvance,
    ) -> BoxFuture<'a, Result<ScopeRetirementReceipt>> {
        if let Err(error) = Self::ensure_call_deadline(context, "runtime scope retirement advance")
        {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        let scope_id = scope_id.to_string();
        let delete_operation_id = delete_operation_id.to_string();
        Box::pin(async move {
            store
                .continue_scope_retirement(
                    &scope_id,
                    &delete_operation_id,
                    expected_scope_revision,
                    advance,
                )
                .await
        })
    }

    fn load_runtime_state<'a>(
        &'a self,
        scope_id: &'a str,
        runtime_state_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ManagedRuntimeStateSnapshot>>> {
        let scope_id = scope_id.to_string();
        let runtime_state_id = runtime_state_id.to_string();
        self.run_read(move |transaction| {
            let Some(state) =
                Self::load_state_record_on_connection(transaction, &runtime_state_id)?
            else {
                return Ok(None);
            };
            if state.scope_id != scope_id {
                return Err(RuntimeStateError::SerializationError(format!(
                    "runtime state {runtime_state_id} belongs to scope {}, not {scope_id}",
                    state.scope_id
                ))
                .into());
            }
            let scope_record = Self::load_scope_record_on_connection(transaction, &scope_id)?;
            let scope = Self::authority_or_unmanaged(
                &scope_id,
                scope_record.as_ref(),
                std::slice::from_ref(&state),
            );
            let snapshot = ManagedRuntimeStateSnapshot {
                scope,
                runtime_state_id,
                version: state.version,
                checkpoint: state.checkpoint,
            };
            Ok(Some(snapshot))
        })
    }

    fn load_scope_authority<'a>(
        &'a self,
        scope_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RuntimeScopeAuthority>>> {
        let scope_id = scope_id.to_string();
        self.run_read(move |transaction| {
            let authority = if let Some(record) =
                Self::load_scope_record_on_connection(transaction, &scope_id)?
            {
                Some(record.authority)
            } else {
                let states = Self::scope_state_records_on_connection(transaction, &scope_id)?;
                (!states.is_empty()).then(|| Self::authority_or_unmanaged(&scope_id, None, &states))
            };
            Ok(authority)
        })
    }

    fn compare_and_save_checkpoint<'a>(
        &'a self,
        request: RuntimeCheckpointCasRequest,
    ) -> BoxFuture<'a, Result<RuntimeCheckpointCasReceipt>> {
        if let Err(error) = Self::validate_checkpoint_cas_request(&request) {
            return Box::pin(async move { Err(error) });
        }
        self.run_blocking(move |transaction| {
            Self::compare_and_save_checkpoint_on_transaction(transaction, request)
        })
    }

    fn acknowledge_transcript_projection<'a>(
        &'a self,
        request: RuntimeTranscriptAckRequest,
    ) -> BoxFuture<'a, Result<RuntimeCheckpointCasReceipt>> {
        if let Err(error) = request.validate() {
            return Box::pin(async move { Err(error) });
        }
        self.run_blocking(move |transaction| {
            Self::acknowledge_transcript_projection_on_transaction(transaction, request, None)
        })
    }

    fn retire_runtime_generation<'a>(
        &'a self,
        request: RuntimeGenerationRetireRequest,
    ) -> BoxFuture<'a, Result<RuntimeGenerationRetireReceipt>> {
        if let Err(error) = request.validate() {
            return Box::pin(async move { Err(error) });
        }
        self.run_blocking(move |transaction| {
            let mut scope_record =
                Self::load_scope_record_on_connection(transaction, &request.scope_id)?;
            let state =
                Self::load_state_record_on_connection(transaction, &request.runtime_state_id)?;
            if let Some(state) = state.as_ref()
                && state.scope_id != request.scope_id
            {
                return Err(RuntimeStateError::SerializationError(format!(
                    "runtime state {} belongs to scope {}",
                    request.runtime_state_id, state.scope_id
                ))
                .into());
            }
            let states = state.iter().cloned().collect::<Vec<_>>();
            let scope =
                Self::authority_or_unmanaged(&request.scope_id, scope_record.as_ref(), &states);
            let current_version = state.as_ref().map(|state| state.version.clone());
            if matches!(current_version, Some(RuntimeStateVersion::Retired { .. })) {
                let is_replay = state
                    .as_ref()
                    .is_some_and(|state| Self::is_direct_retirement_replay(state, &request));
                return Ok(RuntimeGenerationRetireReceipt {
                    scope,
                    runtime_state_id: request.runtime_state_id,
                    version: current_version
                        .clone()
                        .unwrap_or(RuntimeStateVersion::Absent),
                    status: if is_replay {
                        RuntimeGenerationRetireStatus::AlreadyRetired
                    } else {
                        RuntimeGenerationRetireStatus::Conflict
                    },
                });
            }
            if scope.lifecycle != RuntimeScopeLifecycle::Active {
                return Ok(RuntimeGenerationRetireReceipt {
                    scope,
                    runtime_state_id: request.runtime_state_id,
                    version: current_version.unwrap_or(RuntimeStateVersion::Absent),
                    status: RuntimeGenerationRetireStatus::ScopeFenced,
                });
            }
            if let Some(state) = state.as_ref()
                && Self::pending_operation_id(state)?.is_some()
            {
                return Ok(RuntimeGenerationRetireReceipt {
                    scope,
                    runtime_state_id: request.runtime_state_id,
                    version: state.version.clone(),
                    status: RuntimeGenerationRetireStatus::PendingProjection,
                });
            }
            if scope.revision != request.expected_scope_revision
                || !Self::state_matches_expected(
                    current_version.as_ref(),
                    &request.expected_state_version,
                )
            {
                return Ok(RuntimeGenerationRetireReceipt {
                    scope,
                    runtime_state_id: request.runtime_state_id,
                    version: current_version.unwrap_or(RuntimeStateVersion::Absent),
                    status: RuntimeGenerationRetireStatus::Conflict,
                });
            }
            let state_revision = Self::next_revision(
                current_version
                    .as_ref()
                    .map(Self::state_revision)
                    .unwrap_or(0),
                &request.runtime_state_id,
            )?;
            let scope_revision = Self::next_revision(scope.revision, &request.scope_id)?;
            let version = RuntimeStateVersion::Retired {
                revision: state_revision,
                operation_id: request.operation_id,
            };
            Self::save_state_record_on_connection(
                transaction,
                &SqliteRuntimeStateRecord {
                    runtime_state_id: request.runtime_state_id.clone(),
                    scope_id: request.scope_id.clone(),
                    version: version.clone(),
                    conversation_epoch: scope.conversation_epoch,
                    scope_revision,
                    scope_lifecycle: RuntimeScopeLifecycle::Active,
                    cas_expected_state_version: Some(request.expected_state_version),
                    cas_expected_scope_revision: request.expected_scope_revision,
                    transcript_ack_proof: None,
                    checkpoint: None,
                },
            )?;
            let mut record = scope_record.take().unwrap_or(SqliteRuntimeScopeRecord {
                authority: scope,
                current_retirement: None,
                completed_retirements: Vec::new(),
            });
            record.authority.revision = scope_revision;
            Self::save_scope_record_on_connection(transaction, &record)?;
            Ok(RuntimeGenerationRetireReceipt {
                scope: record.authority,
                runtime_state_id: request.runtime_state_id,
                version,
                status: RuntimeGenerationRetireStatus::Retired,
            })
        })
    }

    fn begin_scope_retirement<'a>(
        &'a self,
        request: ScopeRetirementRequest,
    ) -> BoxFuture<'a, Result<ScopeRetirementReceipt>> {
        if let Err(error) = request.validate() {
            return Box::pin(async move { Err(error) });
        }
        self.run_blocking(move |transaction| {
            let mut record = Self::load_scope_record_on_connection(transaction, &request.scope_id)?;
            if let Some(record) = record.as_ref() {
                if let Some(mut receipt) =
                    Self::completed_retirement(record, &request.delete_operation_id)
                {
                    if receipt.manifest.payload_digest != request.payload_digest
                        || receipt.manifest.expected_conversation_epoch
                            != request.expected_conversation_epoch
                    {
                        receipt.status = ScopeRetirementStatus::IdentityConflict;
                    }
                    return Ok(receipt);
                }
                if let Some(manifest) = record.current_retirement.as_ref()
                    && manifest.delete_operation_id == request.delete_operation_id
                {
                    let status = if manifest.payload_digest == request.payload_digest
                        && manifest.expected_conversation_epoch
                            == request.expected_conversation_epoch
                    {
                        ScopeRetirementStatus::InProgress
                    } else {
                        ScopeRetirementStatus::IdentityConflict
                    };
                    return Ok(Self::retirement_receipt(
                        record.authority.clone(),
                        manifest.clone(),
                        status,
                    ));
                }
            }
            let states = Self::scope_state_records_on_connection(transaction, &request.scope_id)?;
            let authority =
                Self::authority_or_unmanaged(&request.scope_id, record.as_ref(), &states);
            // Explicit recreation can advance the transcript without opening
            // a checkpoint window. Check that exact live epoch in this
            // transaction before retiring an already empty scope again.
            let recreated_without_checkpoint = authority.lifecycle
                == RuntimeScopeLifecycle::Tombstoned
                && authority
                    .conversation_epoch
                    .is_some_and(|old| old < request.expected_conversation_epoch)
                && states.iter().all(|state| {
                    matches!(state.version, RuntimeStateVersion::Retired { .. })
                        && state.checkpoint.is_none()
                })
                && transaction
                    .query_row(
                        "SELECT EXISTS (
                            SELECT 1 FROM echo_agent_conversation_projection
                            WHERE conversation_id = ?1 AND epoch = ?2 AND lifecycle = 'live'
                        )",
                        params![
                            request.scope_id,
                            i64::try_from(request.expected_conversation_epoch).map_err(|_| {
                                RuntimeStateError::SerializationError(
                                    "recreated conversation epoch exceeds SQLite integer range"
                                        .into(),
                                )
                            })?
                        ],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(|error| {
                        RuntimeStateError::Io(format!(
                            "failed to verify recreated conversation for retirement: {error}"
                        ))
                    })?;
            if !recreated_without_checkpoint
                && authority.conversation_epoch.is_some()
                && authority.conversation_epoch != Some(request.expected_conversation_epoch)
            {
                return Ok(Self::retirement_receipt(
                    authority,
                    ScopeRetirementManifest {
                        delete_operation_id: request.delete_operation_id,
                        payload_digest: request.payload_digest,
                        expected_conversation_epoch: request.expected_conversation_epoch,
                        items: Vec::new(),
                        conversation_delete_receipt: None,
                    },
                    ScopeRetirementStatus::EpochConflict,
                ));
            }
            if !recreated_without_checkpoint && authority.lifecycle != RuntimeScopeLifecycle::Active
            {
                let status = if authority.lifecycle == RuntimeScopeLifecycle::Retiring {
                    ScopeRetirementStatus::IdentityConflict
                } else {
                    ScopeRetirementStatus::EpochConflict
                };
                return Ok(Self::retirement_receipt(
                    authority,
                    ScopeRetirementManifest {
                        delete_operation_id: request.delete_operation_id,
                        payload_digest: request.payload_digest,
                        expected_conversation_epoch: request.expected_conversation_epoch,
                        items: Vec::new(),
                        conversation_delete_receipt: None,
                    },
                    status,
                ));
            }
            if authority.revision != request.expected_scope_revision {
                return Ok(Self::retirement_receipt(
                    authority,
                    ScopeRetirementManifest {
                        delete_operation_id: request.delete_operation_id,
                        payload_digest: request.payload_digest,
                        expected_conversation_epoch: request.expected_conversation_epoch,
                        items: Vec::new(),
                        conversation_delete_receipt: None,
                    },
                    ScopeRetirementStatus::RevisionConflict,
                ));
            }
            let mut items = Vec::new();
            for state in &states {
                if matches!(state.version, RuntimeStateVersion::Retired { .. }) {
                    continue;
                }
                items.push(ScopeRetirementItem {
                    runtime_state_id: state.runtime_state_id.clone(),
                    state_version: state.version.clone(),
                    pending_operation_id: Self::pending_operation_id(state)?,
                    status: ScopeRetirementItemStatus::Pending,
                });
            }
            let manifest = ScopeRetirementManifest {
                delete_operation_id: request.delete_operation_id,
                payload_digest: request.payload_digest,
                expected_conversation_epoch: request.expected_conversation_epoch,
                items,
                conversation_delete_receipt: None,
            };
            let authority = RuntimeScopeAuthority {
                scope_id: request.scope_id.clone(),
                conversation_epoch: Some(request.expected_conversation_epoch),
                revision: Self::next_revision(authority.revision, &request.scope_id)?,
                lifecycle: RuntimeScopeLifecycle::Retiring,
            };
            let record = SqliteRuntimeScopeRecord {
                authority: authority.clone(),
                current_retirement: Some(manifest.clone()),
                completed_retirements: record
                    .take()
                    .map(|record| record.completed_retirements)
                    .unwrap_or_default(),
            };
            Self::save_scope_record_on_connection(transaction, &record)?;
            Ok(Self::retirement_receipt(
                authority,
                manifest,
                ScopeRetirementStatus::Begun,
            ))
        })
    }

    fn continue_scope_retirement<'a>(
        &'a self,
        scope_id: &'a str,
        delete_operation_id: &'a str,
        expected_scope_revision: u64,
        advance: ScopeRetirementAdvance,
    ) -> BoxFuture<'a, Result<ScopeRetirementReceipt>> {
        let scope_id = scope_id.to_string();
        let delete_operation_id = delete_operation_id.to_string();
        self.run_blocking(move |transaction| {
            let mut record = Self::load_scope_record_on_connection(transaction, &scope_id)?
                .ok_or_else(|| {
                    RuntimeStateError::NotFound(format!("runtime scope {scope_id} is absent"))
                })?;
            if let Some(receipt) = Self::completed_retirement(&record, &delete_operation_id) {
                return Ok(receipt);
            }
            let Some(mut manifest) = record.current_retirement.take() else {
                return Ok(Self::retirement_receipt(
                    record.authority.clone(),
                    ScopeRetirementManifest {
                        delete_operation_id,
                        payload_digest: String::new(),
                        expected_conversation_epoch: record
                            .authority
                            .conversation_epoch
                            .unwrap_or(0),
                        items: Vec::new(),
                        conversation_delete_receipt: None,
                    },
                    ScopeRetirementStatus::IdentityConflict,
                ));
            };
            if manifest.delete_operation_id != delete_operation_id {
                return Ok(Self::retirement_receipt(
                    record.authority,
                    manifest,
                    ScopeRetirementStatus::IdentityConflict,
                ));
            }
            if let ScopeRetirementAdvance::ConversationDeleted { receipt } = &advance {
                if receipt.operation_id != manifest.delete_operation_id
                    || receipt.payload_digest != manifest.payload_digest
                    || receipt.deleted_epoch != manifest.expected_conversation_epoch
                {
                    return Ok(Self::retirement_receipt(
                        record.authority,
                        manifest,
                        ScopeRetirementStatus::IdentityConflict,
                    ));
                }
                if let Some(status) = Self::conversation_delete_failure_status(receipt) {
                    let mut result = Self::retirement_receipt(
                        record.authority,
                        manifest,
                        status,
                    );
                    if status == ScopeRetirementStatus::ReceiptExpired {
                        result.retention_floor_epoch = receipt.retention_floor_epoch;
                    }
                    return Ok(result);
                }
            }
            if let ScopeRetirementAdvance::ConversationDeleted { receipt } = &advance
                && let Some(current_floor) = manifest
                    .conversation_delete_receipt
                    .as_ref()
                    .filter(|current| Self::same_conversation_delete_effect(current, receipt))
                    .map(|current| current.retention_floor_epoch)
            {
                if receipt.retention_floor_epoch > current_floor {
                    if let Some(current) = manifest.conversation_delete_receipt.as_mut() {
                        current.retention_floor_epoch = receipt.retention_floor_epoch;
                    }
                    record.authority.revision =
                        Self::next_revision(record.authority.revision, &scope_id)?;
                    record.current_retirement = Some(manifest.clone());
                    Self::save_scope_record_on_connection(transaction, &record)?;
                }
                return Ok(Self::retirement_receipt(
                    record.authority,
                    manifest,
                    ScopeRetirementStatus::InProgress,
                ));
            }
            match &advance {
                ScopeRetirementAdvance::ConversationDeleted { .. } => {}
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id,
                    pending_operation_id,
                } if manifest.items.iter().any(|item| {
                    item.runtime_state_id == *runtime_state_id
                        && item.pending_operation_id == *pending_operation_id
                        && item.status == ScopeRetirementItemStatus::DroppedByDelete
                }) => {
                    return Ok(Self::retirement_receipt(
                        record.authority,
                        manifest,
                        ScopeRetirementStatus::InProgress,
                    ));
                }
                _ => {}
            }
            if record.authority.revision != expected_scope_revision {
                return Ok(Self::retirement_receipt(
                    record.authority,
                    manifest,
                    ScopeRetirementStatus::RevisionConflict,
                ));
            }

            let completing = matches!(&advance, ScopeRetirementAdvance::Complete);
            let mut changed_state: Option<SqliteRuntimeStateRecord> = None;
            let can_complete = match advance {
                ScopeRetirementAdvance::ConversationDeleted { receipt } => {
                    if receipt.operation_id != manifest.delete_operation_id
                        || receipt.payload_digest != manifest.payload_digest
                        || receipt.deleted_epoch != manifest.expected_conversation_epoch
                        || !Self::successful_conversation_delete(&receipt)
                    {
                        return Ok(Self::retirement_receipt(
                            record.authority,
                            manifest,
                            ScopeRetirementStatus::IdentityConflict,
                        ));
                    }
                    if let Some(current) = manifest.conversation_delete_receipt.as_ref()
                        && !Self::same_conversation_delete_effect(current, &receipt)
                    {
                        return Ok(Self::retirement_receipt(
                            record.authority,
                            manifest,
                            ScopeRetirementStatus::IdentityConflict,
                        ));
                    }
                    manifest.conversation_delete_receipt = Some(receipt);
                    false
                }
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id,
                    pending_operation_id,
                } => {
                    if manifest.conversation_delete_receipt.is_none() {
                        return Ok(Self::retirement_receipt(
                            record.authority,
                            manifest,
                            ScopeRetirementStatus::InProgress,
                        ));
                    }
                    let item = manifest
                        .items
                        .iter_mut()
                        .find(|item| item.runtime_state_id == runtime_state_id)
                        .ok_or_else(|| {
                            RuntimeStateError::NotFound(format!(
                                "runtime state {runtime_state_id} is absent from retirement manifest"
                            ))
                        })?;
                    if item.pending_operation_id != pending_operation_id {
                        return Ok(Self::retirement_receipt(
                            record.authority,
                            manifest,
                            ScopeRetirementStatus::IdentityConflict,
                        ));
                    }
                    let state = Self::load_state_record_on_connection(
                        transaction,
                        &runtime_state_id,
                    )?
                    .ok_or_else(|| {
                        RuntimeStateError::NotFound(format!(
                            "runtime state {runtime_state_id} disappeared during retirement"
                        ))
                    })?;
                    if state.scope_id != scope_id || state.version != item.state_version {
                        return Ok(Self::retirement_receipt(
                            record.authority,
                            manifest,
                            ScopeRetirementStatus::IdentityConflict,
                        ));
                    }
                    changed_state = Some(SqliteRuntimeStateRecord {
                        runtime_state_id: runtime_state_id.clone(),
                        scope_id: scope_id.clone(),
                        version: RuntimeStateVersion::Retired {
                            revision: Self::next_revision(
                                Self::state_revision(&item.state_version),
                                &runtime_state_id,
                            )?,
                            operation_id: delete_operation_id.clone(),
                        },
                        conversation_epoch: record.authority.conversation_epoch,
                        scope_revision: 0,
                        scope_lifecycle: RuntimeScopeLifecycle::Retiring,
                        cas_expected_state_version: None,
                        cas_expected_scope_revision: 0,
                        transcript_ack_proof: None,
                        checkpoint: None,
                    });
                    item.status = ScopeRetirementItemStatus::DroppedByDelete;
                    false
                }
                ScopeRetirementAdvance::Complete => {
                    manifest.conversation_delete_receipt.is_some()
                        && manifest.items.iter().all(|item| {
                            item.status == ScopeRetirementItemStatus::DroppedByDelete
                        })
                }
            };
            if completing && !can_complete {
                return Ok(Self::retirement_receipt(
                    record.authority,
                    manifest,
                    ScopeRetirementStatus::InProgress,
                ));
            }
            let revision = Self::next_revision(record.authority.revision, &scope_id)?;
            if let Some(mut state) = changed_state {
                state.scope_revision = revision;
                Self::save_state_record_on_connection(transaction, &state)?;
            }
            record.authority.revision = revision;
            if can_complete {
                record.authority.lifecycle = RuntimeScopeLifecycle::Tombstoned;
                let completed = Self::retirement_receipt(
                    record.authority.clone(),
                    manifest.clone(),
                    ScopeRetirementStatus::Completed,
                );
                record.completed_retirements.push(completed.clone());
                record.current_retirement = None;
                Self::save_scope_record_on_connection(transaction, &record)?;
                return Ok(completed);
            }
            record.current_retirement = Some(manifest.clone());
            Self::save_scope_record_on_connection(transaction, &record)?;
            Ok(Self::retirement_receipt(
                record.authority,
                manifest,
                ScopeRetirementStatus::InProgress,
            ))
        })
    }

    fn get_checkpoint<'a>(
        &'a self,
        conversation_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<AgentCheckpoint>>> {
        let conversation_id = conversation_id.to_string();
        self.run_read(move |transaction| {
            let conn = transaction;
            Ok(
                Self::load_state_record_on_connection(conn, &conversation_id)?
                    .and_then(|record| record.checkpoint),
            )
        })
    }

    fn save_checkpoint<'a>(&'a self, checkpoint: &'a AgentCheckpoint) -> BoxFuture<'a, Result<()>> {
        self.save_checkpoint_for_scope(&checkpoint.conversation_id, checkpoint)
    }

    fn save_checkpoint_for_scope<'a>(
        &'a self,
        scope_id: &'a str,
        checkpoint: &'a AgentCheckpoint,
    ) -> BoxFuture<'a, Result<()>> {
        if let Err(error) = Self::validate_unmanaged_checkpoint(checkpoint) {
            return Box::pin(async move { Err(error) });
        }
        let scope_id = scope_id.to_string();
        let checkpoint = checkpoint.clone();
        self.run_blocking(move |transaction| {
            if Self::load_scope_record_on_connection(transaction, &scope_id)?.is_some()
                || Self::load_state_record_on_connection(transaction, &checkpoint.conversation_id)?
                    .is_some_and(|state| {
                        !matches!(state.version, RuntimeStateVersion::Unmanaged { .. })
                    })
            {
                return Err(Self::managed_state_error(format!(
                    "runtime state {} is revision managed",
                    checkpoint.conversation_id
                )));
            }
            Self::save_state_record_on_connection(
                transaction,
                &SqliteRuntimeStateRecord {
                    runtime_state_id: checkpoint.conversation_id.clone(),
                    scope_id,
                    version: RuntimeStateVersion::Unmanaged {
                        digest: Self::checkpoint_digest(&checkpoint)?,
                    },
                    conversation_epoch: None,
                    scope_revision: 0,
                    scope_lifecycle: RuntimeScopeLifecycle::Active,
                    cas_expected_state_version: None,
                    cas_expected_scope_revision: 0,
                    transcript_ack_proof: None,
                    checkpoint: Some(checkpoint),
                },
            )?;
            Ok(())
        })
    }

    fn runtime_state_ids<'a>(&'a self, scope_id: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        let scope_id = scope_id.to_string();
        self.run_read(move |transaction| {
            let conn = transaction;
            let mut statement = conn
                .prepare(
                    "SELECT runtime_state_id FROM echo_agent_runtime_state_scopes WHERE scope_id = ?1 ORDER BY runtime_state_id",
                )
                .map_err(|error| {
                    RuntimeStateError::Io(format!("failed to prepare scope query: {error}"))
                })?;
            let rows = statement
                .query_map(params![&scope_id], |row| row.get::<_, String>(0))
                .map_err(|error| {
                    RuntimeStateError::Io(format!("failed to query checkpoint scope: {error}"))
                })?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row.map_err(|error| {
                    RuntimeStateError::Io(format!("failed to read checkpoint scope: {error}"))
                })?);
            }
            Ok(ids)
        })
    }

    fn clear_runtime_state<'a>(
        &'a self,
        scope_id: &'a str,
        runtime_state_id: &'a str,
    ) -> BoxFuture<'a, Result<RuntimeStateClearReceipt>> {
        let scope_id = scope_id.to_string();
        let runtime_state_id = runtime_state_id.to_string();
        self.run_blocking(move |transaction| {

            if Self::load_scope_record_on_connection(transaction, &scope_id)?.is_some()
                || Self::load_state_record_on_connection(transaction, &runtime_state_id)?
                    .is_some_and(|state| {
                        !matches!(state.version, RuntimeStateVersion::Unmanaged { .. })
                    })
            {
                return Err(Self::managed_state_error(format!(
                    "runtime state {runtime_state_id} is revision managed"
                )));
            }
            let owner = transaction
                .query_row(
                    "SELECT scope_id FROM echo_agent_runtime_state_scopes WHERE runtime_state_id = ?1",
                    params![&runtime_state_id],
                    |row| row.get::<_, String>(0),
                )
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    error => Err(error),
                })
                .map_err(|error| {
                    RuntimeStateError::Io(format!("failed to inspect runtime scope: {error}"))
                })?;
            if let Some(owner) = owner.as_deref()
                && owner != scope_id
            {
                return Err(RuntimeStateError::SerializationError(format!(
                    "runtime state {runtime_state_id} belongs to scope {owner}, not {scope_id}"
                ))
                .into());
            }
            let indexed = owner.as_deref() == Some(scope_id.as_str());
            let legacy = owner.is_none() && scope_id == runtime_state_id;
            let checkpoint_removed = if indexed || legacy {
                Self::delete_checkpoint_on_connection(transaction, &runtime_state_id)
                    .map_err(|error| {
                        RuntimeStateError::Io(format!("failed to delete checkpoint: {error}"))
                    })?
                    != 0
            } else {
                false
            };
            if indexed {
                transaction
                    .execute(
                        "DELETE FROM echo_agent_runtime_state_scopes WHERE scope_id = ?1 AND runtime_state_id = ?2",
                        params![&scope_id, &runtime_state_id],
                    )
                    .map_err(|error| {
                        RuntimeStateError::Io(format!("failed to delete scope binding: {error}"))
                    })?;
            }
            Ok(RuntimeStateClearReceipt {
                scope_id,
                runtime_state_id,
                checkpoint_removed,
            })
        })
    }

    fn clear_runtime_state_scope<'a>(
        &'a self,
        scope_id: &'a str,
    ) -> BoxFuture<'a, Result<RuntimeStateScopeClearReceipt>> {
        let scope_id = scope_id.to_string();
        self.run_blocking(move |transaction| {

            if Self::load_scope_record_on_connection(transaction, &scope_id)?.is_some() {
                return Err(Self::managed_state_error(format!(
                    "runtime scope {scope_id} is revision managed"
                )));
            }
            if Self::scope_state_records_on_connection(transaction, &scope_id)?
                .iter()
                .any(|state| !matches!(state.version, RuntimeStateVersion::Unmanaged { .. }))
            {
                return Err(Self::managed_state_error(format!(
                    "runtime scope {scope_id} contains revision-managed state"
                )));
            }
            let mut runtime_state_ids = {
                let mut statement = transaction
                    .prepare(
                        "SELECT runtime_state_id FROM echo_agent_runtime_state_scopes WHERE scope_id = ?1 ORDER BY runtime_state_id",
                    )
                    .map_err(|error| {
                        RuntimeStateError::Io(format!("failed to prepare scope clear: {error}"))
                    })?;
                let rows = statement
                    .query_map(params![&scope_id], |row| row.get::<_, String>(0))
                    .map_err(|error| {
                        RuntimeStateError::Io(format!("failed to query scope clear: {error}"))
                    })?;
                let mut ids = Vec::new();
                for row in rows {
                    ids.push(row.map_err(|error| {
                        RuntimeStateError::Io(format!("failed to read scope clear: {error}"))
                    })?);
                }
                ids
            };
            let legacy_owner = transaction
                .query_row(
                    "SELECT scope_id FROM echo_agent_runtime_state_scopes WHERE runtime_state_id = ?1",
                    params![&scope_id],
                    |row| row.get::<_, String>(0),
                )
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    error => Err(error),
                })
                .map_err(|error| {
                    RuntimeStateError::Io(format!("failed to inspect legacy owner: {error}"))
                })?;
            // A foreign scope may legitimately own a runtime ID equal to this
            // scope's name. That only disables the legacy same-ID fallback; it
            // must not block deletion of rows actually owned by `scope_id`.
            let legacy_exists = legacy_owner.is_none()
                && transaction
                .query_row(
                    "SELECT 1 FROM echo_agent_agent_checkpoints WHERE conversation_id = ?1",
                    params![&scope_id],
                    |_row| Ok(()),
                )
                .map(|()| true)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(false),
                    error => Err(error),
                })
                .map_err(|error| {
                    RuntimeStateError::Io(format!("failed to inspect legacy checkpoint: {error}"))
                })?;
            if legacy_exists
                && !runtime_state_ids
                    .iter()
                    .any(|runtime_id| runtime_id == &scope_id)
            {
                runtime_state_ids.push(scope_id.to_string());
                runtime_state_ids.sort();
            }
            for runtime_state_id in &runtime_state_ids {
                Self::delete_checkpoint_on_connection(transaction, runtime_state_id)
                    .map_err(|error| {
                        RuntimeStateError::Io(format!("failed to delete scope checkpoint: {error}"))
                    })?;
            }
            transaction
                .execute(
                    "DELETE FROM echo_agent_runtime_state_scopes WHERE scope_id = ?1",
                    params![&scope_id],
                )
                .map_err(|error| {
                    RuntimeStateError::Io(format!("failed to delete runtime scope: {error}"))
                })?;
            Ok(RuntimeStateScopeClearReceipt {
                scope_id,
                runtime_state_ids,
            })
        })
    }

    fn clear_conversation<'a>(&'a self, conversation_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.clear_runtime_state(conversation_id, conversation_id)
                .await
                .map(|_receipt| ())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::time::Duration;

    #[tokio::test]
    async fn runtime_readers_keep_wal_snapshot_while_another_writer_is_active() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = SqliteRuntimeStateStore::new(root.path().join("state.sqlite"))?;
        store
            .save_checkpoint_for_scope("read-scope", &checkpoint("read-runtime", "committed")?)
            .await?;
        let writer = store.open_conn()?;
        writer
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| RuntimeStateError::Io(e.to_string()))?;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        let mut readers = Vec::new();
        for kind in 0..4 {
            let store = store.clone();
            let sender = sender.clone();
            readers.push(tokio::spawn(async move {
                let result = match kind {
                    0 => store
                        .get_checkpoint("read-runtime")
                        .await
                        .map(|value| value.is_some()),
                    1 => store
                        .runtime_state_ids("read-scope")
                        .await
                        .map(|value| value == ["read-runtime"]),
                    2 => store
                        .load_runtime_state("read-scope", "read-runtime")
                        .await
                        .map(|value| value.is_some()),
                    _ => store
                        .load_scope_authority("read-scope")
                        .await
                        .map(|value| value.is_some()),
                }
                .map_err(|error| error.to_string());
                sender
                    .send(result)
                    .await
                    .map_err(|e| RuntimeStateError::Io(e.to_string()))
            }));
        }
        drop(sender);
        let observed = tokio::time::timeout(Duration::from_millis(500), async {
            let mut values = Vec::new();
            while let Some(value) = receiver.recv().await {
                values.push(value);
            }
            values
        })
        .await;
        let released = writer.execute_batch("ROLLBACK");
        drop(writer);
        for reader in readers {
            reader
                .await
                .map_err(|e| RuntimeStateError::Io(e.to_string()))??;
        }
        released.map_err(|e| RuntimeStateError::Io(e.to_string()))?;
        assert!(
            matches!(observed, Ok(ref values) if values.len() == 4 && values.iter().all(|value| matches!(value, Ok(true)))),
            "read results while writer held: {observed:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn unmanaged_digest_rejects_a_mismatched_checkpoint() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = SqliteRuntimeStateStore::new(root.path().join("state.sqlite"))?;
        store
            .save_checkpoint(&checkpoint("unmanaged-corrupt", "original")?)
            .await?;
        store.open_conn()?.execute("UPDATE echo_agent_agent_checkpoints SET active_skills_json='[\"changed\"]' WHERE conversation_id='unmanaged-corrupt'",[])
            .map_err(|e| RuntimeStateError::Io(e.to_string()))?;
        assert!(store.get_checkpoint("unmanaged-corrupt").await.is_err());
        assert!(
            store
                .load_runtime_state("unmanaged-corrupt", "unmanaged-corrupt")
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn pending_messages_share_native_versions_and_preserve_operation_bytes() -> Result<()> {
        use echo_core::agent::{AssistantMessageBlock, AssistantPhase};
        for variant in 0..3 {
            let pretty = variant == 1;
            let root = tempfile::tempdir()?;
            let store = SqliteRuntimeStateStore::new(root.path().join("state.sqlite"))?;
            let native_delta = "输出🙂\"\\\n".repeat(8000);
            let block = AssistantMessageBlock {
                provider_source: None,
                block_id: "block".into(),
                request_id: "request".into(),
                sequence: 1,
                phase: AssistantPhase::FinalAnswer,
                delta: native_delta.clone(),
                complete: true,
                provider: None,
                reasoning: None,
            };
            let mut message = crate::llm::types::Message::assistant("visible".into());
            message.assistant_blocks = Some(vec![block.clone()]);
            message.approved_assistant_blocks = Some(vec![block]);
            let mut checkpoint = pending_checkpoint_for_messages(
                "pending-native",
                "pending-scope",
                1,
                vec![message],
            )?;
            let mut payload = checkpoint.restore_managed_runtime_payload()?.clone();
            if pretty || variant == 2 {
                let pending = payload
                    .pending_transcript_projection
                    .as_mut()
                    .ok_or_else(|| RuntimeStateError::NotFound("pending".into()))?;
                let mut messages = pending
                    .batch
                    .items
                    .iter()
                    .map(|item| item.message.clone())
                    .collect::<Vec<_>>();
                for message in &mut messages {
                    if variant == 2 {
                        let from = serde_json::to_string(&native_delta)?;
                        let mut escaped = String::new();
                        for unit in native_delta.encode_utf16() {
                            escaped.push_str(&format!("\\u{unit:04x}"));
                        }
                        let to = format!("\"{escaped}\"");
                        message.attachments_json = message
                            .attachments_json
                            .take()
                            .map(|raw| raw.replace(&from, &to));
                    } else {
                        let mut metadata: serde_json::Value = serde_json::from_str(
                            message.attachments_json.as_deref().unwrap_or("null"),
                        )?;
                        metadata["consumer_opaque"] = serde_json::json!({"keep":"中文🙂"});
                        metadata
                            .get_mut("assistant_blocks")
                            .and_then(serde_json::Value::as_array_mut)
                            .and_then(|blocks| blocks.first_mut())
                            .and_then(serde_json::Value::as_object_mut)
                            .ok_or_else(|| {
                                RuntimeStateError::NotFound("native block metadata".into())
                            })?
                            .insert(
                                "consumer_opaque".into(),
                                serde_json::json!({"wire":"keep \\ and 中文🙂"}),
                            );
                        message.attachments_json = Some(serde_json::to_string_pretty(&metadata)?);
                    }
                }
                pending.batch = crate::memory::TranscriptProjectionBatch::prepare(
                    "pending-scope",
                    1,
                    "pending-native",
                    0,
                    messages,
                )?;
                pending.cursor_after.projected = pending
                    .batch
                    .items
                    .iter()
                    .map(|item| {
                        Ok(super::super::TranscriptProjectionMessage {
                            ordinal: item.ordinal,
                            digest: crate::memory::transcript_projection_message_digest(
                                &item.message,
                            )?,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                checkpoint.payload = AgentCheckpoint::prepare_managed_payload(
                    payload.messages,
                    payload.transcript_projection,
                    payload.pending_transcript_projection,
                )?;
            }
            let original = checkpoint
                .restore_managed_runtime_payload()?
                .clone()
                .pending_transcript_projection
                .ok_or_else(|| RuntimeStateError::NotFound("original pending".into()))?;
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "pending-scope".into(),
                    runtime_state_id: "pending-native".into(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: 0,
                    expected_state_version: RuntimeStateExpectedVersion::Absent,
                    checkpoint,
                })
                .await?;
            store.database.read_blocking(None, |connection| {
                let id:String=connection.query_row("SELECT pending_projection_content_id FROM echo_agent_agent_checkpoints WHERE conversation_id='pending-native'",[],|row|row.get(0))
                    .map_err(|e|RuntimeStateError::Io(e.to_string()))?;
                let (_,bytes)=get_content(connection,&id)?.ok_or_else(||RuntimeStateError::NotFound("pending content".into()))?;
                assert!(bytes.len()<8000,"pending body still contains message payloads: {} bytes",bytes.len());
                let text=String::from_utf8(bytes).map_err(|e|RuntimeStateError::SerializationError(e.to_string()))?;
                assert!(!text.contains("assistant_blocks"));
                let versions:i64=connection.query_row("SELECT count(*) FROM echo_agent_message_version",[],|row|row.get(0)).map_err(|e|RuntimeStateError::Io(e.to_string()))?;
                let deltas:i64=connection.query_row("SELECT count(*) FROM echo_agent_output_delta",[],|row|row.get(0)).map_err(|e|RuntimeStateError::Io(e.to_string()))?;
                assert_eq!((versions,deltas),(1,1));
                Ok(())
            })?;
            let loaded = store
                .get_checkpoint("pending-native")
                .await?
                .ok_or_else(|| RuntimeStateError::NotFound("loaded pending".into()))?;
            let pending = loaded
                .restore_managed_runtime_payload()?
                .clone()
                .pending_transcript_projection
                .ok_or_else(|| RuntimeStateError::NotFound("restored pending".into()))?;
            pending.batch.validate()?;
            assert_eq!(pending.batch, original.batch);
        }
        Ok(())
    }

    #[tokio::test]
    async fn normalized_checkpoint_cas_replays_json_with_whitespace() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = SqliteRuntimeStateStore::new(root.path().join("state.sqlite"))?;
        let mut checkpoint = checkpoint("pretty-managed", "正文🙂")?;
        checkpoint = serde_json::from_str(&serde_json::to_string_pretty(&checkpoint)?)?;
        let request = RuntimeCheckpointCasRequest {
            managed_import: None,
            scope_id: "pretty-scope".into(),
            runtime_state_id: "pretty-managed".into(),
            conversation_epoch: Some(1),
            expected_scope_revision: 0,
            expected_state_version: RuntimeStateExpectedVersion::Absent,
            checkpoint,
        };
        let first = store.compare_and_save_checkpoint(request.clone()).await?;
        let replay = store.compare_and_save_checkpoint(request).await?;
        assert_eq!(first.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(replay.status, RuntimeCheckpointCasStatus::AlreadyCurrent);
        assert_eq!(first.version, replay.version);
        assert_eq!(first.scope, replay.scope);
        Ok(())
    }

    #[tokio::test]
    async fn normalized_unmanaged_version_matches_exported_checkpoint() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = SqliteRuntimeStateStore::new(root.path().join("state.sqlite"))?;
        let mut checkpoint = checkpoint("pretty-unmanaged", "正文🙂")?;
        checkpoint = serde_json::from_str(&serde_json::to_string_pretty(&checkpoint)?)?;
        store.save_checkpoint(&checkpoint).await?;
        let loaded = store
            .load_runtime_state("pretty-unmanaged", "pretty-unmanaged")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("unmanaged checkpoint".into()))?;
        let exported = loaded
            .checkpoint
            .ok_or_else(|| RuntimeStateError::NotFound("exported checkpoint".into()))?;
        assert_eq!(
            loaded.version,
            RuntimeStateVersion::Unmanaged {
                digest: SqliteRuntimeStateStore::checkpoint_digest(&exported)?,
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn runtime_and_transcript_share_normalized_message_versions() -> Result<()> {
        use crate::memory::{ConversationStore, SqliteConversationStore, project_messages};
        use echo_state::sqlite::SqliteDatabase;
        let root = tempfile::tempdir()?;
        let path = root.path().join("state.sqlite");
        let runtime = SqliteRuntimeStateStore::new(&path)?;
        let transcript = SqliteConversationStore::new(&path)?;
        let checkpoint = checkpoint("shared-runtime", "共享正文🙂")?;
        let messages = checkpoint.restore_messages()?;
        runtime.save_checkpoint(&checkpoint).await?;
        transcript
            .create_conversation(crate::memory::NewConversation {
                conversation_id: "shared-runtime".into(),
                user_id: "default".into(),
                agent_type: None,
                title: None,
            })
            .await?;
        transcript
            .save_messages(
                "shared-runtime",
                &project_messages("shared-runtime", &messages)?,
            )
            .await?;
        let database = SqliteDatabase::open_workspace(&path, "standalone", "standalone")?;
        database.read_blocking(None, |connection| {
            let versions: i64 = connection.query_row("SELECT count(*) FROM echo_agent_message_version", [], |row| row.get(0))
                .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
            let window: i64 = connection.query_row("SELECT count(*) FROM echo_agent_checkpoint_message_ref", [], |row| row.get(0))
                .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
            let nested: i64 = connection.query_row("SELECT count(*) FROM pragma_table_info('echo_agent_agent_checkpoints') WHERE name='payload'", [], |row| row.get(0))
                .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
            assert_eq!((versions, window, nested), (1, 1, 0));
            Ok(())
        })?;
        let loaded = runtime
            .get_checkpoint("shared-runtime")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("shared checkpoint".into()))?;
        assert_eq!(loaded.payload, checkpoint.payload);
        Ok(())
    }

    struct JointFixture {
        conversations: echo_state::memory::sqlite_conversation::SqliteConversationStore,
        runtime: SqliteRuntimeStateStore,
        request: RuntimeCheckpointCasRequest,
    }

    async fn joint_fixture() -> Result<JointFixture> {
        use crate::memory::ConversationStore;
        let database = SqliteDatabase::open_in_memory(
            echo_state::sqlite::DatabaseKind::Workspace,
            "joint-test",
            Some("workspace"),
        )?;
        let conversations =
            echo_state::memory::sqlite_conversation::SqliteConversationStore::from_database(
                database.clone(),
            )?;
        conversations
            .ensure_projection_epoch(crate::memory::EnsureConversationProjectionRequest {
                conversation: crate::memory::NewConversation {
                    conversation_id: "joint-scope".into(),
                    user_id: "local".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await?;
        let runtime = SqliteRuntimeStateStore::from_database(database)?;
        let request = RuntimeCheckpointCasRequest {
            managed_import: None,
            scope_id: "joint-scope".into(),
            runtime_state_id: "joint-runtime".into(),
            conversation_epoch: Some(1),
            expected_scope_revision: 0,
            expected_state_version: RuntimeStateExpectedVersion::Absent,
            checkpoint: pending_checkpoint("joint-runtime", "joint-scope")?,
        };
        Ok(JointFixture {
            conversations,
            runtime,
            request,
        })
    }

    #[tokio::test]
    async fn same_database_joint_commit_settles_original_units_and_replays_once() -> Result<()> {
        use super::super::RuntimeTranscriptCommitOutcome;
        use crate::memory::ConversationStore;
        let fixture = joint_fixture().await?;
        let context = crate::memory::PersistenceCallContext::with_timeout(
            std::time::Duration::from_secs(10),
        )?;
        for expected in [
            RuntimeCheckpointCasStatus::Applied,
            RuntimeCheckpointCasStatus::AlreadyCurrent,
        ] {
            let outcome = fixture
                .runtime
                .commit_transcript_checkpoint_with_context(
                    context,
                    &fixture.conversations,
                    &fixture.request,
                )
                .await?;
            let Some(RuntimeTranscriptCommitOutcome::Committed {
                runtime,
                projection,
            }) = outcome
            else {
                return Err(RuntimeStateError::Unsupported(
                    "same-owner joint commit is unavailable".into(),
                )
                .into());
            };
            assert_eq!(runtime.status, expected);
            assert_eq!(runtime.scope.revision, 2);
            assert_eq!(
                runtime.version,
                RuntimeStateVersion::Managed { revision: 2 }
            );
            assert_eq!(
                projection.operation_id,
                fixture
                    .request
                    .checkpoint
                    .payload
                    .pending_transcript_projection
                    .as_ref()
                    .ok_or_else(|| RuntimeStateError::NotFound("pending fixture".into()))?
                    .batch
                    .operation_id
            );
        }
        let current = fixture
            .runtime
            .load_runtime_state("joint-scope", "joint-runtime")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("joint checkpoint".into()))?;
        let payload = current
            .checkpoint
            .as_ref()
            .ok_or_else(|| RuntimeStateError::NotFound("checkpoint".into()))?
            .restore_managed_runtime_payload()?;
        assert!(payload.pending_transcript_projection.is_none());
        assert_eq!(
            payload
                .transcript_projection
                .as_ref()
                .map(|cursor| cursor.next_ordinal),
            Some(1)
        );
        assert_eq!(
            fixture
                .conversations
                .get_messages("joint-scope")
                .await?
                .len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn same_database_joint_ack_failure_rolls_back_checkpoint_transcript_and_content()
    -> Result<()> {
        use crate::memory::ConversationStore;
        let fixture = joint_fixture().await?;
        fixture
            .runtime
            .database
            .transaction_blocking(None, |connection| {
                connection.execute_batch(
                "CREATE TRIGGER reject_joint_ack BEFORE INSERT ON echo_agent_runtime_state_versions
                 WHEN NEW.transcript_ack_proof_json IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'joint ACK fault'); END;"
            ).map_err(|error| RuntimeStateError::Io(error.to_string()))?;
                Ok(())
            })?;
        let context = crate::memory::PersistenceCallContext::with_timeout(
            std::time::Duration::from_secs(10),
        )?;
        let outcome = fixture
            .runtime
            .commit_transcript_checkpoint_with_context(
                context,
                &fixture.conversations,
                &fixture.request,
            )
            .await;
        assert!(
            outcome.is_err(),
            "the final ACK fault must abort the whole transaction"
        );
        assert!(
            fixture
                .runtime
                .load_runtime_state("joint-scope", "joint-runtime")
                .await?
                .is_none()
        );
        assert!(
            fixture
                .conversations
                .get_messages("joint-scope")
                .await?
                .is_empty()
        );
        fixture.runtime.database.read_blocking(None, |connection| {
            for table in [
                "echo_agent_content_blob",
                "echo_agent_agent_checkpoints",
                "echo_agent_runtime_state_versions",
                "echo_agent_transcript_projection_receipt",
                "echo_agent_transcript_projection_ordinal",
            ] {
                let count: i64 = connection
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                        row.get(0)
                    })
                    .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
                assert_eq!(count, 0, "no partial records in {table}");
            }
            Ok(())
        })?;
        Ok(())
    }

    #[tokio::test]
    async fn joint_commit_different_database_owner_is_not_advertised_or_written() -> Result<()> {
        use crate::memory::ConversationStore;
        let fixture = joint_fixture().await?;
        let other_database = SqliteDatabase::open_in_memory(
            echo_state::sqlite::DatabaseKind::Workspace,
            "joint-test",
            Some("workspace"),
        )?;
        let other =
            echo_state::memory::sqlite_conversation::SqliteConversationStore::from_database(
                other_database,
            )?;
        assert!(!fixture.runtime.database.same_owner(other.database()));
        let context = crate::memory::PersistenceCallContext::with_timeout(
            std::time::Duration::from_secs(10),
        )?;
        assert!(
            fixture
                .runtime
                .commit_transcript_checkpoint_with_context(context, &other, &fixture.request)
                .await?
                .is_none()
        );
        assert!(
            fixture
                .runtime
                .load_runtime_state("joint-scope", "joint-runtime")
                .await?
                .is_none()
        );
        assert!(
            fixture
                .conversations
                .get_messages("joint-scope")
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn joint_commit_stale_cas_cannot_append_or_overwrite_checkpoint() -> Result<()> {
        use crate::memory::ConversationStore;
        let fixture = joint_fixture().await?;
        let mut first = fixture.request.clone();
        first.checkpoint = managed_checkpoint("joint-runtime", "before")?;
        let saved = fixture.runtime.compare_and_save_checkpoint(first).await?;
        let context = crate::memory::PersistenceCallContext::with_timeout(
            std::time::Duration::from_secs(10),
        )?;
        let rejected = fixture
            .runtime
            .commit_transcript_checkpoint_with_context(
                context,
                &fixture.conversations,
                &fixture.request,
            )
            .await?;
        assert!(matches!(
            rejected,
            Some(
                super::super::RuntimeTranscriptCommitOutcome::RuntimeRejected(
                    RuntimeCheckpointCasReceipt {
                        status: RuntimeCheckpointCasStatus::RevisionConflict,
                        ..
                    }
                )
            )
        ));
        let current = fixture
            .runtime
            .load_runtime_state("joint-scope", "joint-runtime")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("original checkpoint".into()))?;
        assert_eq!(current.version, saved.version);
        assert_eq!(
            current
                .checkpoint
                .ok_or_else(|| RuntimeStateError::NotFound("checkpoint".into()))?
                .restore_messages()?
                .first()
                .and_then(|message| message.text_content())
                .as_deref(),
            Some("before")
        );
        assert!(
            fixture
                .conversations
                .get_messages("joint-scope")
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn joint_commit_projection_epoch_rejection_rolls_back_prepared_runtime() -> Result<()> {
        use crate::memory::ConversationStore;
        let fixture = joint_fixture().await?;
        fixture
            .conversations
            .delete_managed_conversation(crate::memory::ManagedConversationDelete::prepare(
                "joint-scope",
                1,
            )?)
            .await?;
        fixture
            .conversations
            .ensure_projection_epoch(crate::memory::EnsureConversationProjectionRequest {
                conversation: crate::memory::NewConversation {
                    conversation_id: "joint-scope".into(),
                    user_id: "local".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: Some(1),
            })
            .await?;
        let context = crate::memory::PersistenceCallContext::with_timeout(
            std::time::Duration::from_secs(10),
        )?;
        let rejected = fixture
            .runtime
            .commit_transcript_checkpoint_with_context(
                context,
                &fixture.conversations,
                &fixture.request,
            )
            .await?;
        assert!(matches!(
            rejected,
            Some(
                super::super::RuntimeTranscriptCommitOutcome::ProjectionRejected(
                    crate::memory::TranscriptProjectionApplyReceipt {
                        status: crate::memory::TranscriptProjectionApplyStatus::Fenced { .. },
                        ..
                    }
                )
            )
        ));
        assert!(
            fixture
                .runtime
                .load_runtime_state("joint-scope", "joint-runtime")
                .await?
                .is_none()
        );
        assert!(
            fixture
                .runtime
                .load_scope_authority("joint-scope")
                .await?
                .is_none()
        );
        assert!(
            fixture
                .conversations
                .get_messages("joint-scope")
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn joint_commit_old_retry_after_new_checkpoint_preserves_new_authority() -> Result<()> {
        use crate::memory::ConversationStore;
        let fixture = joint_fixture().await?;
        let context = crate::memory::PersistenceCallContext::with_timeout(
            std::time::Duration::from_secs(10),
        )?;
        let Some(super::super::RuntimeTranscriptCommitOutcome::Committed { runtime, .. }) = fixture
            .runtime
            .commit_transcript_checkpoint_with_context(
                context,
                &fixture.conversations,
                &fixture.request,
            )
            .await?
        else {
            return Err(RuntimeStateError::Unsupported("joint commit".into()).into());
        };
        let mut checkpoint = fixture
            .runtime
            .get_checkpoint("joint-runtime")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("checkpoint".into()))?;
        checkpoint.active_skills.push("new-skill".into());
        fixture
            .runtime
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "joint-scope".into(),
                runtime_state_id: "joint-runtime".into(),
                conversation_epoch: Some(1),
                expected_scope_revision: runtime.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 2 },
                checkpoint,
            })
            .await?;
        let retry = fixture
            .runtime
            .commit_transcript_checkpoint_with_context(
                context,
                &fixture.conversations,
                &fixture.request,
            )
            .await?;
        assert!(matches!(
            retry,
            Some(
                super::super::RuntimeTranscriptCommitOutcome::RuntimeRejected(
                    RuntimeCheckpointCasReceipt {
                        status: RuntimeCheckpointCasStatus::RevisionConflict,
                        ..
                    }
                )
            )
        ));
        assert_eq!(
            fixture
                .runtime
                .get_checkpoint("joint-runtime")
                .await?
                .ok_or_else(|| RuntimeStateError::NotFound("new checkpoint".into()))?
                .active_skills,
            vec!["new-skill"]
        );
        assert_eq!(
            fixture
                .conversations
                .get_messages("joint-scope")
                .await?
                .len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn joint_commit_expired_call_cannot_prepare_or_append() -> Result<()> {
        use crate::memory::ConversationStore;
        let fixture = joint_fixture().await?;
        let expired = crate::memory::PersistenceCallContext {
            absolute_deadline_unix_ms: 0,
        };
        assert!(
            fixture
                .runtime
                .commit_transcript_checkpoint_with_context(
                    expired,
                    &fixture.conversations,
                    &fixture.request
                )
                .await
                .is_err()
        );
        assert!(
            fixture
                .runtime
                .load_runtime_state("joint-scope", "joint-runtime")
                .await?
                .is_none()
        );
        assert!(
            fixture
                .conversations
                .get_messages("joint-scope")
                .await?
                .is_empty()
        );
        Ok(())
    }

    async fn joint_fixture_with_unmanaged_base() -> Result<JointFixture> {
        use crate::memory::ConversationStore;
        let database = SqliteDatabase::open_in_memory(
            echo_state::sqlite::DatabaseKind::Workspace,
            "joint-test",
            Some("workspace"),
        )?;
        let conversations =
            echo_state::memory::sqlite_conversation::SqliteConversationStore::from_database(
                database.clone(),
            )?;
        let id = "joint-unmanaged";
        conversations
            .ensure_projection_epoch(crate::memory::EnsureConversationProjectionRequest {
                conversation: crate::memory::NewConversation {
                    conversation_id: id.into(),
                    user_id: "local".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await?;
        let runtime = SqliteRuntimeStateStore::from_database(database)?;
        runtime
            .save_checkpoint(&managed_checkpoint(id, "unmanaged before")?)
            .await?;
        let before = runtime
            .load_runtime_state(id, id)
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("unmanaged fixture".into()))?;
        let RuntimeStateVersion::Unmanaged { digest } = before.version else {
            return Err(
                RuntimeStateError::SerializationError("fixture is not unmanaged".into()).into(),
            );
        };
        assert_eq!(before.scope.revision, 0);
        Ok(JointFixture {
            conversations,
            runtime,
            request: RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: id.into(),
                runtime_state_id: id.into(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Unmanaged { digest },
                checkpoint: pending_checkpoint(id, id)?,
            },
        })
    }

    async fn assert_changed_joint_request_rejected(
        fixture: JointFixture,
        change: impl FnOnce(&mut RuntimeCheckpointCasRequest) -> Result<()>,
    ) -> Result<()> {
        use crate::memory::ConversationStore;
        let context = crate::memory::PersistenceCallContext::with_timeout(
            std::time::Duration::from_secs(10),
        )?;
        assert!(matches!(
            fixture
                .runtime
                .commit_transcript_checkpoint_with_context(
                    context,
                    &fixture.conversations,
                    &fixture.request
                )
                .await?,
            Some(super::super::RuntimeTranscriptCommitOutcome::Committed { .. })
        ));
        let mut altered = fixture.request.clone();
        change(&mut altered)?;
        assert_ne!(
            serde_json::to_value(&altered)?,
            serde_json::to_value(&fixture.request)?
        );
        let result = fixture
            .runtime
            .commit_transcript_checkpoint_with_context(context, &fixture.conversations, &altered)
            .await?;
        assert!(
            matches!(
                result,
                Some(
                    super::super::RuntimeTranscriptCommitOutcome::RuntimeRejected(
                        RuntimeCheckpointCasReceipt {
                            status: RuntimeCheckpointCasStatus::RevisionConflict,
                            ..
                        }
                    )
                )
            ),
            "a different original CAS request must not be certified AlreadyCurrent"
        );
        assert_eq!(
            fixture
                .conversations
                .get_messages(&fixture.request.scope_id)
                .await?
                .len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn joint_replay_rejects_absent_changed_to_unmanaged() -> Result<()> {
        assert_changed_joint_request_rejected(joint_fixture().await?, |request| {
            request.expected_state_version = RuntimeStateExpectedVersion::Unmanaged {
                digest: "a".repeat(64),
            };
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn joint_replay_rejects_unmanaged_changed_to_absent() -> Result<()> {
        assert_changed_joint_request_rejected(
            joint_fixture_with_unmanaged_base().await?,
            |request| {
                request.expected_state_version = RuntimeStateExpectedVersion::Absent;
                Ok(())
            },
        )
        .await
    }

    #[tokio::test]
    async fn joint_replay_rejects_different_unmanaged_digest() -> Result<()> {
        assert_changed_joint_request_rejected(
            joint_fixture_with_unmanaged_base().await?,
            |request| {
                request.expected_state_version = RuntimeStateExpectedVersion::Unmanaged {
                    digest: "b".repeat(64),
                };
                Ok(())
            },
        )
        .await
    }

    #[tokio::test]
    async fn joint_replay_rejects_changed_pending_attempt() -> Result<()> {
        assert_changed_joint_request_rejected(joint_fixture().await?, |request| {
            request
                .checkpoint
                .payload
                .pending_transcript_projection
                .as_mut()
                .ok_or_else(|| RuntimeStateError::NotFound("pending fixture".into()))?
                .attempt = 2;
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn joint_replay_preserves_original_ack_request_semantics() -> Result<()> {
        let fixture = joint_fixture().await?;
        let context = crate::memory::PersistenceCallContext::with_timeout(
            std::time::Duration::from_secs(10),
        )?;
        let Some(super::super::RuntimeTranscriptCommitOutcome::Committed { projection, .. }) =
            fixture
                .runtime
                .commit_transcript_checkpoint_with_context(
                    context,
                    &fixture.conversations,
                    &fixture.request,
                )
                .await?
        else {
            return Err(RuntimeStateError::Unsupported("joint fixture".into()).into());
        };
        let checkpoint = fixture
            .runtime
            .get_checkpoint("joint-runtime")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("settled checkpoint".into()))?;
        let repeated = fixture
            .runtime
            .acknowledge_transcript_projection(RuntimeTranscriptAckRequest {
                scope_id: "joint-scope".into(),
                runtime_state_id: "joint-runtime".into(),
                conversation_epoch: 1,
                expected_scope_revision: 1,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                projection_receipt: projection,
                checkpoint,
            })
            .await?;
        assert_eq!(repeated.status, RuntimeCheckpointCasStatus::AlreadyCurrent);
        assert_eq!(repeated.scope.revision, 2);
        Ok(())
    }

    fn joint_crash_wait_for_parent(root: &std::path::Path) -> Result<()> {
        std::fs::write(root.join("phase-ready"), b"ready")?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !root.join("release").exists() {
            if std::time::Instant::now() >= deadline {
                return Err(
                    RuntimeStateError::Io("parent did not terminate crash helper".into()).into(),
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Err(RuntimeStateError::Io("crash helper unexpectedly released".into()).into())
    }

    #[tokio::test]
    async fn joint_crash_child_process() -> Result<()> {
        use crate::memory::ConversationStore;
        let Some(root) = std::env::var_os("ECHO_JOINT_CRASH_TEST_ROOT") else {
            return Ok(()); // Helper dispatch only; parent scenarios perform assertions.
        };
        let root = std::path::PathBuf::from(root);
        let mode = std::env::var("ECHO_JOINT_CRASH_TEST_MODE")
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        let database = SqliteDatabase::open_workspace(
            root.join("state.sqlite"),
            "crash-test",
            "crash-workspace",
        )?;
        let conversations =
            echo_state::memory::sqlite_conversation::SqliteConversationStore::from_database(
                database.clone(),
            )?;
        conversations
            .ensure_projection_epoch(crate::memory::EnsureConversationProjectionRequest {
                conversation: crate::memory::NewConversation {
                    conversation_id: "crash-scope".into(),
                    user_id: "local".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await?;
        let runtime = SqliteRuntimeStateStore::from_database(database.clone())?;
        let request = RuntimeCheckpointCasRequest {
            managed_import: None,
            scope_id: "crash-scope".into(),
            runtime_state_id: "crash-runtime".into(),
            conversation_epoch: Some(1),
            expected_scope_revision: 0,
            expected_state_version: RuntimeStateExpectedVersion::Absent,
            checkpoint: pending_checkpoint("crash-runtime", "crash-scope")?,
        };
        // This is a test client input archive, never a production persistence file.
        std::fs::write(root.join("request.json"), serde_json::to_vec(&request)?)?;
        match mode.as_str() {
            "before_commit" => {
                let pending = request
                    .checkpoint
                    .payload
                    .pending_transcript_projection
                    .clone()
                    .ok_or_else(|| RuntimeStateError::NotFound("crash pending".into()))?;
                let mut settled = request.checkpoint.clone();
                settled.payload.pending_transcript_projection = None;
                settled.payload.transcript_projection = Some(pending.cursor_after.clone());
                let digest = SqliteRuntimeStateStore::joint_request_digest(&request)?;
                database.transaction_blocking(None, |transaction| {
                    // Same production units; the test pauses after all units but before outer COMMIT.
                    let prepared = SqliteRuntimeStateStore::compare_and_save_checkpoint_on_transaction(transaction, request)?;
                    assert_eq!(prepared.status, RuntimeCheckpointCasStatus::Applied);
                    let projection = echo_state::memory::sqlite_conversation::SqliteConversationStore::apply_transcript_projection_in_transaction(transaction, pending.batch.clone(), None)?;
                    let ack = RuntimeTranscriptAckRequest {
                        scope_id: "crash-scope".into(), runtime_state_id: "crash-runtime".into(), conversation_epoch: 1,
                        expected_scope_revision: prepared.scope.revision,
                        expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                        projection_receipt: projection, checkpoint: settled,
                    };
                    ack.validate()?;
                    let committed = SqliteRuntimeStateStore::acknowledge_transcript_projection_on_transaction(transaction, ack, Some(digest))?;
                    assert_eq!(committed.status, RuntimeCheckpointCasStatus::Applied);
                    joint_crash_wait_for_parent(&root)
                })?;
            }
            "after_commit" => {
                let context = crate::memory::PersistenceCallContext::with_timeout(
                    std::time::Duration::from_secs(10),
                )?;
                assert!(matches!(
                    runtime
                        .commit_transcript_checkpoint_with_context(
                            context,
                            &conversations,
                            &request
                        )
                        .await?,
                    Some(super::super::RuntimeTranscriptCommitOutcome::Committed { .. })
                ));
                joint_crash_wait_for_parent(&root)?;
            }
            _ => return Err(RuntimeStateError::Io("invalid crash helper mode".into()).into()),
        }
        Ok(())
    }

    async fn joint_crash_case(mode: &str) -> Result<()> {
        use crate::memory::ConversationStore;
        let root =
            std::env::temp_dir().join(format!("echo-joint-crash-{mode}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root)?;
        let stdout = std::fs::File::create(root.join("child.stdout.log"))?;
        let stderr = std::fs::File::create(root.join("child.stderr.log"))?;
        let mut child = std::process::Command::new(std::env::current_exe()?)
            .arg("state::sqlite::tests::joint_crash_child_process")
            .arg("--exact")
            .arg("--nocapture")
            .arg("--test-threads=1")
            .env("ECHO_JOINT_CRASH_TEST_ROOT", &root)
            .env("ECHO_JOINT_CRASH_TEST_MODE", mode)
            .stdout(stdout)
            .stderr(stderr)
            .spawn()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            if root.join("phase-ready").exists() {
                break;
            }
            if let Some(status) = child.try_wait()? {
                return Err(RuntimeStateError::Io(format!(
                    "crash helper exited before phase: {status}; logs={}",
                    root.display()
                ))
                .into());
            }
            if std::time::Instant::now() >= deadline {
                let killed = child.kill();
                let waited = child.wait();
                return Err(RuntimeStateError::Io(format!(
                    "crash phase timeout; kill={killed:?};wait={waited:?};logs={}",
                    root.display()
                ))
                .into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        child.kill()?;
        let exit = child.wait()?;
        assert!(!exit.success());
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(exit.signal(), Some(9));
        }
        let request: RuntimeCheckpointCasRequest =
            serde_json::from_slice(&std::fs::read(root.join("request.json"))?)?;
        let database = SqliteDatabase::open_workspace(
            root.join("state.sqlite"),
            "crash-test",
            "crash-workspace",
        )?;
        let conversations =
            echo_state::memory::sqlite_conversation::SqliteConversationStore::from_database(
                database.clone(),
            )?;
        let runtime = SqliteRuntimeStateStore::from_database(database.clone())?;
        let before = runtime
            .load_runtime_state("crash-scope", "crash-runtime")
            .await?;
        let messages_before = conversations.get_messages("crash-scope").await?.len();
        let expected = if mode == "before_commit" {
            assert!(before.is_none());
            assert_eq!(messages_before, 0);
            RuntimeCheckpointCasStatus::Applied
        } else {
            let state = before.ok_or_else(|| {
                RuntimeStateError::NotFound("committed checkpoint after crash".into())
            })?;
            assert_eq!(state.version, RuntimeStateVersion::Managed { revision: 2 });
            assert!(
                state
                    .checkpoint
                    .ok_or_else(|| RuntimeStateError::NotFound("checkpoint".into()))?
                    .payload
                    .pending_transcript_projection
                    .is_none()
            );
            assert_eq!(messages_before, 1);
            RuntimeCheckpointCasStatus::AlreadyCurrent
        };
        let context = crate::memory::PersistenceCallContext::with_timeout(
            std::time::Duration::from_secs(10),
        )?;
        let Some(super::super::RuntimeTranscriptCommitOutcome::Committed {
            runtime: receipt, ..
        }) = runtime
            .commit_transcript_checkpoint_with_context(context, &conversations, &request)
            .await?
        else {
            return Err(RuntimeStateError::Unsupported("crash replay".into()).into());
        };
        assert_eq!(receipt.status, expected);
        assert_eq!(
            receipt.version,
            RuntimeStateVersion::Managed { revision: 2 }
        );
        assert_eq!(conversations.get_messages("crash-scope").await?.len(), 1);
        database.read_blocking(None, |connection| {
            let broken: i64 = connection
                .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                    row.get(0)
                })
                .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
            assert_eq!(broken, 0);
            Ok(())
        })?;
        std::fs::write(
            root.join("result.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "mode":mode,"child_pid":child.id(),"child_exit":format!("{exit:?}"),"messages_before":messages_before,
                "retry_status":expected,"scope":"process termination and SQLite reopen only; not power loss/App/GUI qualification",
            }))?,
        )?;
        println!("JOINT_CRASH_RESULT {}", root.display());
        Ok(())
    }

    #[tokio::test]
    async fn joint_crash_before_commit_rolls_back_on_reopen() -> Result<()> {
        joint_crash_case("before_commit").await
    }

    #[tokio::test]
    async fn joint_crash_after_commit_replays_once_on_reopen() -> Result<()> {
        joint_crash_case("after_commit").await
    }

    fn checkpoint(runtime_state_id: &str, marker: &str) -> Result<AgentCheckpoint> {
        Ok(AgentCheckpoint {
            conversation_id: runtime_state_id.to_string(),
            payload: AgentCheckpoint::prepare_payload(
                vec![crate::llm::types::Message::user(marker.to_string())],
                None,
            )?,

            active_skills: Vec::new(),
            blocked_reason: None,
            working_dir: None,
            timestamp: Utc::now(),
        })
    }

    fn managed_checkpoint(runtime_state_id: &str, marker: &str) -> Result<AgentCheckpoint> {
        let mut checkpoint = checkpoint(runtime_state_id, marker)?;
        checkpoint.payload = AgentCheckpoint::prepare_payload(
            vec![crate::llm::types::Message::user(marker.to_string())],
            None,
        )?;
        Ok(checkpoint)
    }

    fn pending_checkpoint(runtime_state_id: &str, scope_id: &str) -> Result<AgentCheckpoint> {
        pending_checkpoint_at_revision(runtime_state_id, scope_id, 1)
    }

    fn pending_checkpoint_at_revision(
        runtime_state_id: &str,
        scope_id: &str,
        base_runtime_revision: u64,
    ) -> Result<AgentCheckpoint> {
        pending_checkpoint_for_messages(
            runtime_state_id,
            scope_id,
            base_runtime_revision,
            vec![crate::llm::types::Message::user("pending".to_string())],
        )
    }

    fn pending_checkpoint_for_messages(
        runtime_state_id: &str,
        scope_id: &str,
        base_runtime_revision: u64,
        messages: Vec<crate::llm::types::Message>,
    ) -> Result<AgentCheckpoint> {
        let projected = crate::memory::project_messages(scope_id, &messages)?;
        let batch = crate::memory::TranscriptProjectionBatch::prepare(
            scope_id,
            1,
            runtime_state_id,
            0,
            projected,
        )?;
        let cursor_before = super::super::TranscriptProjectionCheckpoint {
            context_only: None,
            generation_id: runtime_state_id.to_string(),
            next_ordinal: 0,
            projected: Vec::new(),
        };
        let projected = batch
            .items
            .iter()
            .map(|item| {
                Ok(super::super::TranscriptProjectionMessage {
                    ordinal: item.ordinal,
                    digest: crate::memory::transcript_projection_message_digest(&item.message)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let cursor_after = super::super::TranscriptProjectionCheckpoint {
            context_only: None,
            generation_id: runtime_state_id.to_string(),
            next_ordinal: 1,
            projected,
        };
        Ok(AgentCheckpoint {
            conversation_id: runtime_state_id.to_string(),
            payload: AgentCheckpoint::prepare_managed_payload(
                messages,
                Some(cursor_before.clone()),
                Some(super::super::PendingTranscriptProjection {
                    batch,
                    cursor_before,
                    cursor_after,
                    base_runtime_revision,
                    prepared_at: Utc::now(),
                    attempt: 1,
                    last_attempt_class: None,
                    last_error: None,
                }),
            )?,

            active_skills: Vec::new(),
            blocked_reason: None,
            working_dir: None,
            timestamp: Utc::now(),
        })
    }

    fn transcript_ack_request(
        checkpoint: &AgentCheckpoint,
        scope_revision: u64,
        state_revision: u64,
        status: crate::memory::TranscriptProjectionApplyStatus,
    ) -> Result<RuntimeTranscriptAckRequest> {
        let payload = checkpoint.restore_managed_runtime_payload()?.clone();
        let pending = payload.pending_transcript_projection.ok_or_else(|| {
            RuntimeStateError::NotFound(
                "test checkpoint has no pending transcript projection".to_string(),
            )
        })?;
        let mut acknowledged = checkpoint.clone();
        acknowledged.payload = AgentCheckpoint::prepare_managed_payload(
            payload.messages,
            Some(pending.cursor_after.clone()),
            None,
        )?;
        acknowledged.timestamp = Utc::now();
        Ok(RuntimeTranscriptAckRequest {
            scope_id: pending.batch.conversation_id.clone(),
            runtime_state_id: pending.batch.generation_id.clone(),
            conversation_epoch: pending.batch.conversation_epoch,
            expected_scope_revision: scope_revision,
            expected_state_version: RuntimeStateExpectedVersion::Managed {
                revision: state_revision,
            },
            projection_receipt: crate::memory::TranscriptProjectionApplyReceipt {
                operation_id: pending.batch.operation_id,
                payload_digest: pending.batch.payload_digest,
                authority: crate::memory::ConversationProjectionAuthority {
                    conversation_id: pending.batch.conversation_id,
                    epoch: pending.batch.conversation_epoch,
                    revision: 1,
                    lifecycle: crate::memory::ConversationProjectionLifecycle::Live,
                    delete_receipt_retention_floor_epoch: 0,
                },
                status,
            },
            checkpoint: acknowledged,
        })
    }

    fn update_pending_checkpoint(
        checkpoint: &AgentCheckpoint,
        update: impl FnOnce(&mut super::super::PendingTranscriptProjection),
    ) -> Result<AgentCheckpoint> {
        let payload = checkpoint.restore_managed_runtime_payload()?.clone();
        let mut pending = payload
            .pending_transcript_projection
            .ok_or_else(|| RuntimeStateError::NotFound("pending debt".to_string()))?;
        update(&mut pending);
        let mut updated = checkpoint.clone();
        updated.payload = AgentCheckpoint::prepare_managed_payload(
            payload.messages,
            payload.transcript_projection,
            Some(pending),
        )?;
        updated.timestamp = Utc::now();
        Ok(updated)
    }

    fn retirement_manifest(scope_id: &str, epoch: u64) -> Result<ScopeRetirementManifest> {
        let delete = crate::memory::ManagedConversationDelete::prepare(scope_id, epoch)?;
        Ok(ScopeRetirementManifest {
            delete_operation_id: delete.operation_id,
            payload_digest: delete.payload_digest,
            expected_conversation_epoch: epoch,
            items: Vec::new(),
            conversation_delete_receipt: None,
        })
    }

    fn inject_scope_record(
        store: &SqliteRuntimeStateStore,
        authority: &RuntimeScopeAuthority,
        manifest: &ScopeRetirementManifest,
    ) -> Result<()> {
        let connection = store.open_conn()?;
        connection
            .execute(
                "INSERT OR REPLACE INTO echo_agent_runtime_state_authorities
                 (scope_id, authority_json, current_retirement_json, completed_retirements_json)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    &authority.scope_id,
                    serde_json::to_string(authority).map_err(|error| {
                        RuntimeStateError::SerializationError(error.to_string())
                    })?,
                    serde_json::to_string(manifest).map_err(|error| {
                        RuntimeStateError::SerializationError(error.to_string())
                    })?,
                    "[]",
                ],
            )
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        Ok(())
    }

    #[tokio::test]
    async fn revisioned_runtime_state_contract_is_supported() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-revisioned-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;

        assert_eq!(
            store.runtime_state_capability(),
            super::super::RuntimeStateCapability::RevisionedV1
        );
        assert!(store.load_scope_authority("scope-a").await?.is_none());

        for epoch in [0, MAX_CONVERSATION_EPOCH.saturating_add(1)] {
            assert!(
                store
                    .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                        managed_import: None,
                        scope_id: "scope-a".to_string(),
                        runtime_state_id: "runtime-a".to_string(),
                        conversation_epoch: Some(epoch),
                        expected_scope_revision: 0,
                        expected_state_version: RuntimeStateExpectedVersion::Absent,
                        checkpoint: checkpoint("runtime-a", "invalid-epoch")?,
                    })
                    .await
                    .is_err()
            );
        }
        assert!(store.load_scope_authority("scope-a").await?.is_none());

        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn empty_text_tool_managed_import_preserves_typed_window() -> Result<()> {
        use crate::llm::types::{FunctionCall, Message, MessageContent, ToolCall};
        use crate::memory::{ConversationStore, SqliteConversationStore};
        let root = std::env::temp_dir().join(format!("empty-tool-import-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root)?;
        let transcript = SqliteConversationStore::new(root.join("transcript.sqlite"))?;
        let runtime = SqliteRuntimeStateStore::new(root.join("runtime.sqlite"))?;
        let id = "empty-import";
        let acquired = transcript
            .ensure_projection_epoch(crate::memory::EnsureConversationProjectionRequest {
                conversation: crate::memory::NewConversation {
                    conversation_id: id.into(),
                    user_id: "local".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await?;
        let initial = runtime
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: id.into(),
                runtime_state_id: id.into(),
                conversation_epoch: Some(acquired.authority.epoch),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint(id, "before")?,
            })
            .await?;
        let mut assistant = Message::assistant_with_tools(vec![ToolCall {
            provider_source: None,
            id: "empty-call".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "empty_tool".into(),
                arguments: "{}".into(),
            },
        }]);
        assistant.content = MessageContent::Text(String::new());
        let messages = vec![
            Message::user("request".into()),
            assistant,
            Message::tool_result("empty-call".into(), "empty_tool".into(), "result".into()),
            Message::assistant("done".into()),
        ];
        let import = crate::memory::ManagedConversationImport::prepare_for_generation(
            id,
            acquired.authority.epoch,
            acquired.authority.revision,
            id,
            crate::memory::project_messages(id, &messages)?,
        )?;
        let receipt = transcript.import_managed_messages(import.clone()).await?;
        let digests = crate::memory::managed_import_projection_digests(id, &import.messages)?;
        let projected = digests
            .into_iter()
            .enumerate()
            .map(|(ordinal, digest)| {
                Ok(super::super::TranscriptProjectionMessage {
                    ordinal: u64::try_from(ordinal).map_err(|error| {
                        RuntimeStateError::SerializationError(error.to_string())
                    })?,
                    digest,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let mut checkpoint = AgentCheckpoint::new(id);
        checkpoint.payload = AgentCheckpoint::prepare_payload(
            messages.clone(),
            Some(super::super::TranscriptProjectionCheckpoint {
                context_only: None,
                generation_id: id.into(),
                next_ordinal: 4,
                projected,
            }),
        )?;
        let saved = runtime
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: Some(super::super::ManagedImportEpochTransition {
                    request: import,
                    receipt: receipt.clone(),
                }),
                scope_id: id.into(),
                runtime_state_id: id.into(),
                conversation_epoch: Some(receipt.authority.epoch),
                expected_scope_revision: initial.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                checkpoint,
            })
            .await?;
        assert_eq!(saved.status, RuntimeCheckpointCasStatus::Applied);
        let loaded = runtime
            .get_checkpoint(id)
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("imported checkpoint".into()))?;
        assert_eq!(
            serde_json::to_value(loaded.restore_messages()?)?,
            serde_json::to_value(messages)?
        );
        drop(runtime);
        drop(transcript);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn managed_import_receipt_rebinds_runtime_epoch() -> Result<()> {
        use crate::memory::{ConversationStore, SqliteConversationStore};

        let root = std::env::temp_dir().join(format!("echo-import-cas-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root)?;
        let transcript = SqliteConversationStore::new(root.join("transcript.sqlite"))?;
        let runtime = SqliteRuntimeStateStore::new(root.join("runtime.sqlite"))?;
        let id = "import-rebind";
        let acquired = transcript
            .ensure_projection_epoch(crate::memory::EnsureConversationProjectionRequest {
                conversation: crate::memory::NewConversation {
                    conversation_id: id.to_string(),
                    user_id: "test".to_string(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await?;
        let initial = runtime
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: id.to_string(),
                runtime_state_id: id.to_string(),
                conversation_epoch: Some(acquired.authority.epoch),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint(id, "before")?,
            })
            .await?;
        let message = crate::llm::types::Message::user("imported".to_string());
        let row = crate::memory::project_message(id, &message)?;
        let import = crate::memory::ManagedConversationImport::prepare_for_generation(
            id,
            acquired.authority.epoch,
            acquired.authority.revision,
            id,
            vec![row],
        )?;
        let receipt = transcript.import_managed_messages(import.clone()).await?;
        let digest = crate::memory::managed_import_projection_digests(id, &import.messages)?
            .into_iter()
            .next()
            .ok_or_else(|| {
                RuntimeStateError::SerializationError("import digest missing".to_string())
            })?;
        let mut checkpoint = managed_checkpoint(id, "imported")?;
        checkpoint.payload = AgentCheckpoint::prepare_payload(
            vec![message],
            Some(super::super::TranscriptProjectionCheckpoint {
                context_only: None,
                generation_id: id.to_string(),
                next_ordinal: 1,
                projected: vec![super::super::TranscriptProjectionMessage { ordinal: 0, digest }],
            }),
        )?;
        let mut request = RuntimeCheckpointCasRequest {
            managed_import: None,
            scope_id: id.to_string(),
            runtime_state_id: id.to_string(),
            conversation_epoch: Some(receipt.authority.epoch),
            expected_scope_revision: initial.scope.revision,
            expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
            checkpoint,
        };
        assert_eq!(
            runtime
                .compare_and_save_checkpoint(request.clone())
                .await?
                .status,
            RuntimeCheckpointCasStatus::ScopeFenced
        );
        request.managed_import = Some(super::super::ManagedImportEpochTransition {
            request: import,
            receipt,
        });
        let mut mismatched = request.clone();
        mismatched.checkpoint.payload = AgentCheckpoint::prepare_payload(
            vec![crate::llm::types::Message::user("wrong".to_string())],
            mismatched.checkpoint.restore_transcript_projection()?,
        )?;
        assert!(
            runtime
                .compare_and_save_checkpoint(mismatched)
                .await
                .is_err()
        );
        let rebound = runtime.compare_and_save_checkpoint(request).await?;
        assert_eq!(rebound.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(rebound.scope.conversation_epoch, Some(2));
        drop(transcript);
        drop(runtime);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn revisioned_cas_replays_and_fences_raw_mutators() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-cas-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        let initial = checkpoint("runtime-a", "initial")?;
        let create = RuntimeCheckpointCasRequest {
            managed_import: None,
            scope_id: "scope-a".to_string(),
            runtime_state_id: "runtime-a".to_string(),
            conversation_epoch: Some(1),
            expected_scope_revision: 0,
            expected_state_version: RuntimeStateExpectedVersion::Absent,
            checkpoint: initial.clone(),
        };
        let applied = store.compare_and_save_checkpoint(create.clone()).await?;
        assert_eq!(applied.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            applied.version,
            RuntimeStateVersion::Managed { revision: 1 }
        );
        assert_eq!(
            store.compare_and_save_checkpoint(create).await?.status,
            RuntimeCheckpointCasStatus::AlreadyCurrent
        );
        let false_replay = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-a".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 99,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 99 },
                checkpoint: initial.clone(),
            })
            .await?;
        assert_eq!(
            false_replay.status,
            RuntimeCheckpointCasStatus::RevisionConflict
        );
        let stale = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-a".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                checkpoint: checkpoint("runtime-a", "stale")?,
            })
            .await?;
        assert_eq!(stale.status, RuntimeCheckpointCasStatus::RevisionConflict);
        assert!(store.save_checkpoint(&initial).await.is_err());
        assert!(store.clear_conversation_sync("runtime-a").is_err());
        assert!(
            store
                .clear_runtime_state("scope-a", "runtime-a")
                .await
                .is_err()
        );

        let updated = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-a".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 1,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                checkpoint: checkpoint("runtime-a", "updated")?,
            })
            .await?;
        assert_eq!(updated.status, RuntimeCheckpointCasStatus::Applied);
        let retired = store
            .retire_runtime_generation(RuntimeGenerationRetireRequest::prepare(
                "scope-a",
                "runtime-a",
                updated.scope.revision,
                RuntimeStateExpectedVersion::Managed { revision: 2 },
            )?)
            .await?;
        assert_eq!(retired.status, RuntimeGenerationRetireStatus::Retired);
        assert!(store.get_checkpoint("runtime-a").await?.is_none());
        drop(store);

        let restarted = SqliteRuntimeStateStore::new(&path)?;
        let snapshot = restarted
            .load_runtime_state("scope-a", "runtime-a")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("retirement tombstone".to_string()))?;
        assert!(matches!(
            snapshot.version,
            RuntimeStateVersion::Retired { .. }
        ));
        assert_eq!(
            restarted
                .retire_runtime_generation(RuntimeGenerationRetireRequest::prepare(
                    "scope-a",
                    "runtime-a",
                    updated.scope.revision,
                    RuntimeStateExpectedVersion::Managed { revision: 2 },
                )?)
                .await?
                .status,
            RuntimeGenerationRetireStatus::AlreadyRetired
        );
        assert_eq!(
            restarted
                .retire_runtime_generation(RuntimeGenerationRetireRequest::prepare(
                    "scope-a",
                    "runtime-a",
                    1,
                    RuntimeStateExpectedVersion::Managed { revision: 1 },
                )?)
                .await?
                .status,
            RuntimeGenerationRetireStatus::Conflict
        );

        let legacy = AgentCheckpoint {
            conversation_id: "runtime-b".to_string(),
            payload: crate::state::ManagedAgentCheckpointPayload {
                schema_version: 4,
                messages: Vec::new(),
                transcript_projection: None,
                pending_transcript_projection: None,
            },

            active_skills: Vec::new(),
            blocked_reason: None,
            working_dir: None,
            timestamp: Utc::now(),
        };
        restarted
            .save_checkpoint_for_scope("scope-b", &legacy)
            .await?;
        let unmanaged = restarted
            .load_runtime_state("scope-b", "runtime-b")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("unmanaged checkpoint".to_string()))?;
        let RuntimeStateVersion::Unmanaged { digest } = unmanaged.version else {
            return Err(RuntimeStateError::SerializationError(
                "legacy checkpoint was not reported as unmanaged".to_string(),
            )
            .into());
        };
        let adopted = restarted
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-b".to_string(),
                runtime_state_id: "runtime-b".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Unmanaged { digest },
                checkpoint: checkpoint("runtime-b", "adopted")?,
            })
            .await?;
        assert_eq!(adopted.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            adopted.version,
            RuntimeStateVersion::Managed { revision: 1 }
        );
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn pending_transcript_requires_proof_carrying_acknowledgement() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-pending-ack-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        let pending = pending_checkpoint("runtime-pending", "scope-pending")?;
        let created = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-pending".to_string(),
                runtime_state_id: "runtime-pending".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: pending.clone(),
            })
            .await?;

        let clear = transcript_ack_request(
            &pending,
            created.scope.revision,
            1,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?
        .checkpoint;
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-pending".to_string(),
                    runtime_state_id: "runtime-pending".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: created.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: clear,
                })
                .await
                .is_err()
        );
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-pending".to_string(),
                    runtime_state_id: "runtime-pending".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: created.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: pending_checkpoint("runtime-pending", "scope-pending")?,
                })
                .await
                .is_err()
        );

        let payload = pending.restore_managed_runtime_payload()?.clone();
        let mut retry_debt = payload
            .pending_transcript_projection
            .ok_or_else(|| RuntimeStateError::NotFound("pending debt".to_string()))?;
        retry_debt.base_runtime_revision = 2;
        let mut invalid_retry = pending.clone();
        invalid_retry.payload = AgentCheckpoint::prepare_managed_payload(
            payload.messages.clone(),
            Some(retry_debt.cursor_before.clone()),
            Some(retry_debt.clone()),
        )?;
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-pending".to_string(),
                    runtime_state_id: "runtime-pending".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: created.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: invalid_retry,
                })
                .await
                .is_err()
        );
        retry_debt.last_attempt_class =
            Some(super::super::TranscriptProjectionAttemptClass::TransientNoCommit);
        retry_debt.last_error = Some("retryable".to_string());
        let mut recorded = pending.clone();
        recorded.payload = AgentCheckpoint::prepare_managed_payload(
            payload.messages.clone(),
            Some(retry_debt.cursor_before.clone()),
            Some(retry_debt.clone()),
        )?;
        recorded.timestamp = Utc::now();
        let mut jumped = recorded.clone();
        let mut jumped_debt = retry_debt.clone();
        jumped_debt.attempt = 3;
        jumped.payload = AgentCheckpoint::prepare_managed_payload(
            payload.messages.clone(),
            Some(jumped_debt.cursor_before.clone()),
            Some(jumped_debt),
        )?;
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-pending".to_string(),
                    runtime_state_id: "runtime-pending".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: created.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: jumped,
                })
                .await
                .is_err()
        );
        let mut metadata_rewrites = Vec::new();
        let mut changed_skills = recorded.clone();
        changed_skills.active_skills = vec!["forged-skill".to_string()];
        metadata_rewrites.push(changed_skills);
        let mut changed_block = recorded.clone();
        changed_block.blocked_reason = Some("forged block".to_string());
        metadata_rewrites.push(changed_block);
        let mut changed_workdir = recorded.clone();
        changed_workdir.working_dir = Some(std::path::PathBuf::from("/forged"));
        metadata_rewrites.push(changed_workdir);
        for checkpoint in metadata_rewrites {
            assert!(
                store
                    .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                        managed_import: None,
                        scope_id: "scope-pending".to_string(),
                        runtime_state_id: "runtime-pending".to_string(),
                        conversation_epoch: Some(1),
                        expected_scope_revision: created.scope.revision,
                        expected_state_version: RuntimeStateExpectedVersion::Managed {
                            revision: 1,
                        },
                        checkpoint,
                    })
                    .await
                    .is_err()
            );
        }
        let failure = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-pending".to_string(),
                runtime_state_id: "runtime-pending".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: created.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                checkpoint: recorded.clone(),
            })
            .await?;
        assert_eq!(failure.status, RuntimeCheckpointCasStatus::Applied);
        let recorded_payload = recorded.restore_managed_runtime_payload()?.clone();
        let mut dispatch_debt = recorded_payload
            .pending_transcript_projection
            .ok_or_else(|| RuntimeStateError::NotFound("recorded debt".to_string()))?;
        dispatch_debt.attempt = 2;
        dispatch_debt.base_runtime_revision = 3;
        let mut carried = recorded.clone();
        carried.payload = AgentCheckpoint::prepare_managed_payload(
            recorded_payload.messages.clone(),
            Some(dispatch_debt.cursor_before.clone()),
            Some(dispatch_debt.clone()),
        )?;
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-pending".to_string(),
                    runtime_state_id: "runtime-pending".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: failure.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 2 },
                    checkpoint: carried,
                })
                .await
                .is_err()
        );
        dispatch_debt.last_attempt_class = None;
        dispatch_debt.last_error = None;
        let mut retried = recorded;
        retried.payload = AgentCheckpoint::prepare_managed_payload(
            recorded_payload.messages,
            Some(dispatch_debt.cursor_before.clone()),
            Some(dispatch_debt),
        )?;
        retried.timestamp = Utc::now();
        let retry = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-pending".to_string(),
                runtime_state_id: "runtime-pending".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: failure.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 2 },
                checkpoint: retried.clone(),
            })
            .await?;
        assert_eq!(retry.status, RuntimeCheckpointCasStatus::Applied);

        let mut forged = transcript_ack_request(
            &retried,
            retry.scope.revision,
            3,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        forged.projection_receipt.payload_digest = "forged".to_string();
        assert!(
            store
                .acknowledge_transcript_projection(forged)
                .await
                .is_err()
        );
        let unchanged = store
            .load_runtime_state("scope-pending", "runtime-pending")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("runtime-pending".to_string()))?;
        assert_eq!(
            unchanged.version,
            RuntimeStateVersion::Managed { revision: 3 }
        );
        assert!(
            unchanged
                .checkpoint
                .as_ref()
                .ok_or_else(|| {
                    RuntimeStateError::NotFound("runtime-pending checkpoint".to_string())
                })?
                .restore_managed_runtime_payload()?
                .clone()
                .pending_transcript_projection
                .is_some()
        );

        let ack = transcript_ack_request(
            &retried,
            retry.scope.revision,
            3,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        let mut forged_replay = ack.clone();
        forged_replay.projection_receipt.payload_digest = "forged-after-apply".to_string();
        let applied = store.acknowledge_transcript_projection(ack.clone()).await?;
        assert_eq!(applied.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            store
                .acknowledge_transcript_projection(forged_replay)
                .await?
                .status,
            RuntimeCheckpointCasStatus::RevisionConflict
        );
        let replay = store.acknowledge_transcript_projection(ack).await?;
        assert_eq!(replay.status, RuntimeCheckpointCasStatus::AlreadyCurrent);
        assert_eq!(replay.scope, applied.scope);
        assert_eq!(replay.version, applied.version);

        let second = pending_checkpoint("runtime-pending-2", "scope-pending")?;
        let generic_checkpoint = checkpoint("runtime-generic", "generic")?;
        let generic = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-pending".to_string(),
                runtime_state_id: "runtime-generic".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: applied.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: generic_checkpoint.clone(),
            })
            .await?;
        let mut impersonation = transcript_ack_request(
            &second,
            applied.scope.revision,
            1,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        impersonation.runtime_state_id = "runtime-generic".to_string();
        impersonation.checkpoint = generic_checkpoint;
        assert_eq!(
            store
                .acknowledge_transcript_projection(impersonation)
                .await?
                .status,
            RuntimeCheckpointCasStatus::RevisionConflict
        );
        let prepared = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-pending".to_string(),
                runtime_state_id: "runtime-pending-2".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: generic.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: second.clone(),
            })
            .await?;
        let already_applied = store
            .acknowledge_transcript_projection(transcript_ack_request(
                &second,
                prepared.scope.revision,
                1,
                crate::memory::TranscriptProjectionApplyStatus::AlreadyApplied,
            )?)
            .await?;
        assert_eq!(already_applied.status, RuntimeCheckpointCasStatus::Applied);

        let connection = store.open_conn()?;
        let proof_json = connection
            .query_row(
                "SELECT transcript_ack_proof_json FROM echo_agent_runtime_state_versions
                 WHERE runtime_state_id = ?1",
                params!["runtime-pending"],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        let mut proof: SqliteRuntimeTranscriptAckProof =
            SqliteRuntimeStateStore::decode(&proof_json, "test acknowledgement proof")?;
        let original_proof = proof.clone();
        proof.payload_digest = proof.payload_digest.to_ascii_uppercase();
        proof.operation_id = format!("transcript-projection-v2:{}", proof.payload_digest);
        connection
            .execute(
                "UPDATE echo_agent_runtime_state_versions SET transcript_ack_proof_json = ?1
                 WHERE runtime_state_id = ?2",
                params![
                    SqliteRuntimeStateStore::encode(&proof, "test acknowledgement proof")?,
                    "runtime-pending"
                ],
            )
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        assert!(
            store
                .load_runtime_state("scope-pending", "runtime-pending")
                .await
                .is_err()
        );
        connection
            .execute(
                "UPDATE echo_agent_runtime_state_versions
                 SET state_version_json = ?1, transcript_ack_proof_json = ?2
                 WHERE runtime_state_id = ?3",
                params![
                    SqliteRuntimeStateStore::encode(
                        &RuntimeStateVersion::Unmanaged {
                            digest: "legacy".to_string()
                        },
                        "test unmanaged version"
                    )?,
                    SqliteRuntimeStateStore::encode(&original_proof, "test acknowledgement proof")?,
                    "runtime-pending"
                ],
            )
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        assert!(
            store
                .load_runtime_state("scope-pending", "runtime-pending")
                .await
                .is_err()
        );

        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn raw_pending_is_rejected_without_side_effects() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-legacy-pending-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        let pending = pending_checkpoint("legacy-pending", "legacy-scope")?;
        assert!(
            store
                .save_checkpoint_for_scope("legacy-scope", &pending)
                .await
                .is_err()
        );
        let checkpoint_only = managed_checkpoint("legacy-v2", "managed")?;
        store.save_checkpoint(&checkpoint_only).await?;
        assert!(store.get_checkpoint("legacy-pending").await?.is_none());
        let restored = store
            .get_checkpoint("legacy-v2")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("legacy-v2".to_string()))?
            .restore_messages()?;
        assert!(SqliteRuntimeStateStore::serialized_eq(
            &restored,
            &checkpoint_only.restore_messages()?
        )?);
        let cursor = super::super::TranscriptProjectionCheckpoint {
            context_only: None,
            generation_id: "legacy-cursor".to_string(),
            next_ordinal: 0,
            projected: Vec::new(),
        };
        let mut cursor_checkpoint = checkpoint("legacy-cursor", "cursor")?;
        cursor_checkpoint.payload = AgentCheckpoint::prepare_payload(
            vec![crate::llm::types::Message::user("cursor".to_string())],
            Some(cursor.clone()),
        )?;
        store.save_checkpoint(&cursor_checkpoint).await?;
        assert_eq!(
            store
                .get_checkpoint("legacy-cursor")
                .await?
                .ok_or_else(|| RuntimeStateError::NotFound("legacy-cursor".to_string()))?
                .restore_transcript_projection()?,
            Some(cursor)
        );
        assert!(store.runtime_state_ids("legacy-scope").await?.is_empty());
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_pending_base_revision_fails_closed() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-base-corrupt-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        let pending = pending_checkpoint("runtime-base-corrupt", "scope-base-corrupt")?;
        store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-base-corrupt".to_string(),
                runtime_state_id: "runtime-base-corrupt".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: pending.clone(),
            })
            .await?;
        let payload = pending.restore_managed_runtime_payload()?.clone();
        let mut debt = payload
            .pending_transcript_projection
            .ok_or_else(|| RuntimeStateError::NotFound("pending debt".to_string()))?;
        debt.base_runtime_revision = 99;
        let tampered = serde_json::to_value(&debt)?;
        let persisted_id=store.database.transaction_blocking(None, |connection| {
            let id=SqliteRuntimeStateStore::store_checkpoint_pending(connection, &debt)?;
            connection.execute("UPDATE echo_agent_agent_checkpoints SET pending_projection_content_id=?1 WHERE conversation_id=?2",params![id,"runtime-base-corrupt"])
                .map_err(|error|RuntimeStateError::Io(error.to_string()))?;
            Ok(id)
        })?;
        let connection = store.open_conn()?;
        assert!(
            store
                .load_runtime_state("scope-base-corrupt", "runtime-base-corrupt")
                .await
                .is_err()
        );
        assert!(store.get_checkpoint("runtime-base-corrupt").await.is_err());
        let persisted = connection
            .query_row(
                "SELECT pending_projection_content_id FROM echo_agent_agent_checkpoints WHERE conversation_id = ?1",
                params!["runtime-base-corrupt"],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        assert_eq!(persisted, persisted_id);
        let decoded =
            SqliteRuntimeStateStore::load_checkpoint_pending(&connection, Some(persisted))?
                .ok_or_else(|| RuntimeStateError::NotFound("tampered metadata".into()))?;
        assert_eq!(serde_json::to_value(decoded)?, tampered);
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn retry_terminal_failure_remains_durably_blocked() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-terminal-retry-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        let initial = pending_checkpoint("runtime-terminal", "scope-terminal")?;
        let created = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-terminal".to_string(),
                runtime_state_id: "runtime-terminal".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: initial.clone(),
            })
            .await?;
        let failure = update_pending_checkpoint(&initial, |pending| {
            pending.base_runtime_revision = 2;
            pending.last_attempt_class =
                Some(super::super::TranscriptProjectionAttemptClass::DeadlineExceeded);
            pending.last_error = Some("attempt one deadline".to_string());
        })?;
        let failed = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-terminal".to_string(),
                runtime_state_id: "runtime-terminal".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: created.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                checkpoint: failure.clone(),
            })
            .await?;
        let dispatch = update_pending_checkpoint(&failure, |pending| {
            pending.attempt = 2;
            pending.base_runtime_revision = 3;
            pending.last_attempt_class = None;
            pending.last_error = None;
        })?;
        let dispatched = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-terminal".to_string(),
                runtime_state_id: "runtime-terminal".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: failed.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 2 },
                checkpoint: dispatch.clone(),
            })
            .await?;
        let terminal = update_pending_checkpoint(&dispatch, |pending| {
            pending.base_runtime_revision = 4;
            pending.last_attempt_class =
                Some(super::super::TranscriptProjectionAttemptClass::SemanticConflict);
            pending.last_error = Some("attempt two semantic conflict".to_string());
        })?;
        let terminal_receipt = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-terminal".to_string(),
                runtime_state_id: "runtime-terminal".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: dispatched.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 3 },
                checkpoint: terminal.clone(),
            })
            .await?;
        let loaded = store
            .load_runtime_state("scope-terminal", "runtime-terminal")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("runtime-terminal".to_string()))?;
        let debt = loaded
            .checkpoint
            .ok_or_else(|| RuntimeStateError::NotFound("runtime-terminal checkpoint".to_string()))?
            .restore_managed_runtime_payload()?
            .clone()
            .pending_transcript_projection
            .ok_or_else(|| RuntimeStateError::NotFound("terminal debt".to_string()))?;
        assert_eq!(debt.attempt, 2);
        assert_eq!(
            debt.last_attempt_class,
            Some(super::super::TranscriptProjectionAttemptClass::SemanticConflict)
        );
        let retry = update_pending_checkpoint(&terminal, |pending| {
            pending.attempt = 3;
            pending.base_runtime_revision = 5;
            pending.last_attempt_class = None;
            pending.last_error = None;
        })?;
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-terminal".to_string(),
                    runtime_state_id: "runtime-terminal".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: terminal_receipt.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 4 },
                    checkpoint: retry,
                })
                .await
                .is_err()
        );
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn managed_deadline_expires_in_queue_without_side_effects() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-deadline-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        assert_eq!(
            store.persistence_call_capability(),
            crate::memory::PersistenceCallCapability::AbsoluteDeadlineV1
        );
        let blocker_store = store.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocker = tokio::spawn(async move {
            blocker_store
                .run_blocking(move |_transaction| {
                    let _ignored = entered_tx.send(());
                    release_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
                    Ok(())
                })
                .await
        });
        entered_rx
            .await
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        let context = crate::memory::PersistenceCallContext::with_timeout(
            std::time::Duration::from_millis(25),
        )?;
        let queued_store = store.clone();
        let queued = tokio::spawn(async move {
            queued_store
                .compare_and_save_checkpoint_with_context(
                    context,
                    RuntimeCheckpointCasRequest {
                        managed_import: None,
                        scope_id: "deadline-scope".to_string(),
                        runtime_state_id: "deadline-runtime".to_string(),
                        conversation_epoch: Some(1),
                        expected_scope_revision: 0,
                        expected_state_version: RuntimeStateExpectedVersion::Absent,
                        checkpoint: managed_checkpoint("deadline-runtime", "deadline")?,
                    },
                )
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        release_tx
            .send(())
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        blocker
            .await
            .map_err(|error| RuntimeStateError::Io(error.to_string()))??;
        let error = queued
            .await
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?
            .err()
            .ok_or_else(|| {
                RuntimeStateError::SerializationError(
                    "expired runtime write was accepted".to_string(),
                )
            })?;
        assert!(matches!(
            error,
            crate::error::ReactError::RuntimeState(error)
                if matches!(error.as_ref(), RuntimeStateError::DeadlineExceeded(_))
        ));
        assert!(
            store
                .load_runtime_state("deadline-scope", "deadline-runtime")
                .await?
                .is_none()
        );
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn managed_deadline_expires_while_waiting_for_sqlite_writer() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-deadline-writer-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        let writer = store.open_conn()?;
        writer
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        let context = crate::memory::PersistenceCallContext::with_timeout(
            std::time::Duration::from_millis(25),
        )?;
        let queued_store = store.clone();
        let queued = tokio::spawn(async move {
            queued_store
                .compare_and_save_checkpoint_with_context(
                    context,
                    RuntimeCheckpointCasRequest {
                        managed_import: None,
                        scope_id: "deadline-writer-scope".to_string(),
                        runtime_state_id: "deadline-writer-runtime".to_string(),
                        conversation_epoch: Some(1),
                        expected_scope_revision: 0,
                        expected_state_version: RuntimeStateExpectedVersion::Absent,
                        checkpoint: managed_checkpoint("deadline-writer-runtime", "deadline")?,
                    },
                )
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        writer
            .execute_batch("ROLLBACK")
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        drop(writer);
        let error = queued
            .await
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?
            .err()
            .ok_or_else(|| {
                RuntimeStateError::SerializationError(
                    "expired writer-blocked runtime write was accepted".to_string(),
                )
            })?;
        assert!(matches!(
            error,
            crate::error::ReactError::RuntimeState(error)
                if matches!(error.as_ref(), RuntimeStateError::DeadlineExceeded(_))
        ));
        assert!(
            store
                .load_runtime_state("deadline-writer-scope", "deadline-writer-runtime")
                .await?
                .is_none()
        );
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_runtime_state_requests_have_no_durable_side_effects() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-validation-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        let applied = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-validation".to_string(),
                runtime_state_id: "runtime-validation".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: checkpoint("runtime-validation", "original")?,
            })
            .await?;
        let authority_before = applied.scope;

        let mut invalid_retirement = RuntimeGenerationRetireRequest::prepare(
            "scope-validation",
            "runtime-validation",
            authority_before.revision,
            RuntimeStateExpectedVersion::Managed { revision: 1 },
        )?;
        invalid_retirement.payload_digest = "tampered".to_string();
        assert!(
            store
                .retire_runtime_generation(invalid_retirement)
                .await
                .is_err()
        );

        let delete = crate::memory::ManagedConversationDelete::prepare("scope-validation", 1)?;
        let mut invalid_scope_retirement = ScopeRetirementRequest::prepare(
            "scope-validation",
            authority_before.revision,
            &delete,
        )?;
        invalid_scope_retirement.payload_digest = "tampered".to_string();
        assert!(
            store
                .begin_scope_retirement(invalid_scope_retirement)
                .await
                .is_err()
        );

        let mut malformed_checkpoint = checkpoint("runtime-validation", "invalid")?;
        malformed_checkpoint.payload.schema_version = 0;
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-validation".to_string(),
                    runtime_state_id: "runtime-validation".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: authority_before.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: malformed_checkpoint,
                })
                .await
                .is_err()
        );

        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: String::new(),
                    runtime_state_id: "runtime-validation".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: authority_before.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: checkpoint("runtime-validation", "invalid scope")?,
                })
                .await
                .is_err()
        );
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-validation".to_string(),
                    runtime_state_id: String::new(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: authority_before.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: checkpoint("", "invalid runtime")?,
                })
                .await
                .is_err()
        );

        assert_eq!(
            store.load_scope_authority("scope-validation").await?,
            Some(authority_before)
        );
        let state = store
            .load_runtime_state("scope-validation", "runtime-validation")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("runtime state".to_string()))?;
        assert_eq!(state.version, RuntimeStateVersion::Managed { revision: 1 });
        assert!(
            state
                .checkpoint
                .is_some_and(
                    |checkpoint| checkpoint.payload.messages.iter().any(|message| message
                        .text_content()
                        .is_some_and(|text| text.contains("original")))
                )
        );
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_runtime_scope_saga_fails_closed() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-corrupt-saga-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        let mut authority = RuntimeScopeAuthority {
            scope_id: "scope-corrupt".to_string(),
            conversation_epoch: Some(1),
            revision: 1,
            lifecycle: RuntimeScopeLifecycle::Active,
        };
        inject_scope_record(
            &store,
            &authority,
            &retirement_manifest("scope-corrupt", 1)?,
        )?;
        assert!(store.load_scope_authority("scope-corrupt").await.is_err());
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-corrupt".to_string(),
                    runtime_state_id: "runtime-corrupt".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: 1,
                    expected_state_version: RuntimeStateExpectedVersion::Absent,
                    checkpoint: checkpoint("runtime-corrupt", "must not persist")?,
                })
                .await
                .is_err()
        );
        assert!(
            store
                .load_runtime_state("scope-corrupt", "runtime-corrupt")
                .await?
                .is_none()
        );

        authority.lifecycle = RuntimeScopeLifecycle::Retiring;
        inject_scope_record(
            &store,
            &authority,
            &retirement_manifest("scope-corrupt", 2)?,
        )?;
        assert!(store.load_scope_authority("scope-corrupt").await.is_err());

        let mut identity_mismatch = retirement_manifest("scope-corrupt", 1)?;
        identity_mismatch.payload_digest = "tampered".to_string();
        inject_scope_record(&store, &authority, &identity_mismatch)?;
        assert!(store.load_scope_authority("scope-corrupt").await.is_err());

        let checkpoint = checkpoint("runtime-false-drop", "still-active")?;
        let created = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-false-drop".to_string(),
                runtime_state_id: "runtime-false-drop".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint,
            })
            .await?;
        let delete = crate::memory::ManagedConversationDelete::prepare("scope-false-drop", 1)?;
        let dropped_item = ScopeRetirementItem {
            runtime_state_id: "runtime-false-drop".to_string(),
            state_version: RuntimeStateVersion::Managed { revision: 1 },
            pending_operation_id: None,
            status: ScopeRetirementItemStatus::DroppedByDelete,
        };
        let manifest = ScopeRetirementManifest {
            delete_operation_id: delete.operation_id.clone(),
            payload_digest: delete.payload_digest.clone(),
            expected_conversation_epoch: 1,
            items: vec![dropped_item.clone()],
            conversation_delete_receipt: None,
        };
        let false_drop_authority = RuntimeScopeAuthority {
            lifecycle: RuntimeScopeLifecycle::Retiring,
            revision: created.scope.revision.saturating_add(1),
            ..created.scope
        };
        inject_scope_record(&store, &false_drop_authority, &manifest)?;
        let checkpoint_before = store
            .get_checkpoint("runtime-false-drop")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("runtime-false-drop".to_string()))?;
        assert!(
            store
                .continue_scope_retirement(
                    "scope-false-drop",
                    &delete.operation_id,
                    false_drop_authority.revision,
                    ScopeRetirementAdvance::Complete,
                )
                .await
                .is_err()
        );
        assert_eq!(
            store
                .get_checkpoint("runtime-false-drop")
                .await?
                .ok_or_else(|| { RuntimeStateError::NotFound("runtime-false-drop".to_string()) })?
                .payload,
            checkpoint_before.payload
        );

        let mut duplicate = manifest.clone();
        duplicate.items.push(dropped_item);
        inject_scope_record(&store, &false_drop_authority, &duplicate)?;
        assert!(
            store
                .load_scope_authority("scope-false-drop")
                .await
                .is_err()
        );

        let mut forged_receipt = manifest;
        forged_receipt.conversation_delete_receipt =
            Some(crate::memory::ManagedConversationDeleteReceipt {
                operation_id: delete.operation_id,
                payload_digest: delete.payload_digest,
                deleted_epoch: 1,
                retention_floor_epoch: 0,
                status: crate::memory::ManagedConversationDeleteStatus::EpochConflict,
            });
        inject_scope_record(&store, &false_drop_authority, &forged_receipt)?;
        assert!(
            store
                .load_scope_authority("scope-false-drop")
                .await
                .is_err()
        );
        assert_eq!(
            store
                .get_checkpoint("runtime-false-drop")
                .await?
                .ok_or_else(|| { RuntimeStateError::NotFound("runtime-false-drop".to_string()) })?
                .payload,
            checkpoint_before.payload
        );

        let incomplete_manifest = retirement_manifest("scope-false-drop", 1)?;
        let completed_authority = RuntimeScopeAuthority {
            lifecycle: RuntimeScopeLifecycle::Active,
            revision: false_drop_authority.revision.saturating_add(1),
            ..false_drop_authority.clone()
        };
        let incomplete_history = vec![ScopeRetirementReceipt {
            scope: RuntimeScopeAuthority {
                lifecycle: RuntimeScopeLifecycle::Tombstoned,
                ..false_drop_authority.clone()
            },
            manifest: incomplete_manifest,
            dropped_operation_ids: Vec::new(),
            retention_floor_epoch: 0,
            status: ScopeRetirementStatus::InProgress,
        }];
        let connection = store.open_conn()?;
        connection
            .execute(
                "INSERT OR REPLACE INTO echo_agent_runtime_state_authorities
                 (scope_id, authority_json, current_retirement_json, completed_retirements_json)
                 VALUES (?1, ?2, NULL, ?3)",
                params![
                    &completed_authority.scope_id,
                    serde_json::to_string(&completed_authority).map_err(|error| {
                        RuntimeStateError::SerializationError(error.to_string())
                    })?,
                    serde_json::to_string(&incomplete_history).map_err(|error| {
                        RuntimeStateError::SerializationError(error.to_string())
                    })?,
                ],
            )
            .map_err(|error| RuntimeStateError::Io(error.to_string()))?;
        assert!(
            store
                .load_scope_authority("scope-false-drop")
                .await
                .is_err()
        );
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn runtime_state_scope_retirement_replays_and_isolates_new_incarnation() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-retirement-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        let first_request = RuntimeCheckpointCasRequest {
            managed_import: None,
            scope_id: "scope-a".to_string(),
            runtime_state_id: "runtime-a1".to_string(),
            conversation_epoch: Some(10),
            expected_scope_revision: 0,
            expected_state_version: RuntimeStateExpectedVersion::Absent,
            checkpoint: checkpoint("runtime-a1", "one")?,
        };
        let first = store
            .compare_and_save_checkpoint(first_request.clone())
            .await?;
        let second = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-a2".to_string(),
                conversation_epoch: Some(10),
                expected_scope_revision: first.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: checkpoint("runtime-a2", "two")?,
            })
            .await?;
        assert_eq!(
            store
                .compare_and_save_checkpoint(first_request)
                .await?
                .status,
            RuntimeCheckpointCasStatus::AlreadyCurrent
        );
        let delete = crate::memory::ManagedConversationDelete::prepare("scope-a", 10)?;
        let request = ScopeRetirementRequest::prepare("scope-a", second.scope.revision, &delete)?;
        let begun = store.begin_scope_retirement(request.clone()).await?;
        assert_eq!(begun.manifest.items.len(), 2);
        assert_eq!(begun.retention_floor_epoch, 0);
        let premature_drop = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                begun.scope.revision,
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id: "runtime-a1".to_string(),
                    pending_operation_id: None,
                },
            )
            .await?;
        assert_eq!(premature_drop.status, ScopeRetirementStatus::InProgress);
        assert_eq!(premature_drop.scope.revision, begun.scope.revision);
        assert_eq!(premature_drop.retention_floor_epoch, 0);
        assert!(store.get_checkpoint("runtime-a1").await?.is_some());
        let expired = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                begun.scope.revision,
                ScopeRetirementAdvance::ConversationDeleted {
                    receipt: crate::memory::ManagedConversationDeleteReceipt {
                        operation_id: request.delete_operation_id.clone(),
                        payload_digest: request.payload_digest.clone(),
                        deleted_epoch: 10,
                        retention_floor_epoch: 11,
                        status: crate::memory::ManagedConversationDeleteStatus::ReceiptExpired,
                    },
                },
            )
            .await?;
        assert_eq!(expired.status, ScopeRetirementStatus::ReceiptExpired);
        assert_eq!(expired.retention_floor_epoch, 11);
        let conversation = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                begun.scope.revision,
                ScopeRetirementAdvance::ConversationDeleted {
                    receipt: crate::memory::ManagedConversationDeleteReceipt {
                        operation_id: request.delete_operation_id.clone(),
                        payload_digest: request.payload_digest.clone(),
                        deleted_epoch: 10,
                        retention_floor_epoch: 1,
                        status: crate::memory::ManagedConversationDeleteStatus::Deleted,
                    },
                },
            )
            .await?;
        let conversation_replay = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                begun.scope.revision,
                ScopeRetirementAdvance::ConversationDeleted {
                    receipt: crate::memory::ManagedConversationDeleteReceipt {
                        operation_id: request.delete_operation_id.clone(),
                        payload_digest: request.payload_digest.clone(),
                        deleted_epoch: 10,
                        retention_floor_epoch: 2,
                        status: crate::memory::ManagedConversationDeleteStatus::AlreadyDeleted,
                    },
                },
            )
            .await?;
        assert_eq!(
            conversation_replay.scope.revision,
            conversation.scope.revision.saturating_add(1)
        );
        assert_eq!(conversation_replay.retention_floor_epoch, 2);
        let first_drop = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                conversation_replay.scope.revision,
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id: "runtime-a1".to_string(),
                    pending_operation_id: None,
                },
            )
            .await?;
        let replay = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                conversation_replay.scope.revision,
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id: "runtime-a1".to_string(),
                    pending_operation_id: None,
                },
            )
            .await?;
        assert_eq!(replay.scope.revision, first_drop.scope.revision);
        let second_drop = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                first_drop.scope.revision,
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id: "runtime-a2".to_string(),
                    pending_operation_id: None,
                },
            )
            .await?;
        let completed = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                second_drop.scope.revision,
                ScopeRetirementAdvance::Complete,
            )
            .await?;
        assert_eq!(completed.status, ScopeRetirementStatus::Completed);

        let old_epoch_reopen = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-old-epoch".to_string(),
                conversation_epoch: Some(10),
                expected_scope_revision: completed.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: checkpoint("runtime-old-epoch", "stale")?,
            })
            .await?;
        assert_eq!(
            old_epoch_reopen.status,
            RuntimeCheckpointCasStatus::ScopeFenced
        );

        let next = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-a3".to_string(),
                conversation_epoch: Some(11),
                expected_scope_revision: completed.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: checkpoint("runtime-a3", "three")?,
            })
            .await?;
        assert_eq!(next.scope.conversation_epoch, Some(11));
        let lost_ack = store.begin_scope_retirement(request.clone()).await?;
        assert_eq!(lost_ack.status, ScopeRetirementStatus::AlreadyCompleted);
        assert_eq!(lost_ack.scope, completed.scope);
        lost_ack.validate()?;

        let second_delete = crate::memory::ManagedConversationDelete::prepare("scope-a", 11)?;
        let second_request =
            ScopeRetirementRequest::prepare("scope-a", next.scope.revision, &second_delete)?;
        let second_begun = store.begin_scope_retirement(second_request.clone()).await?;
        assert_eq!(second_begun.status, ScopeRetirementStatus::Begun);
        assert_eq!(second_begun.manifest.items.len(), 1);
        let second_conversation = store
            .continue_scope_retirement(
                "scope-a",
                &second_request.delete_operation_id,
                second_begun.scope.revision,
                ScopeRetirementAdvance::ConversationDeleted {
                    receipt: crate::memory::ManagedConversationDeleteReceipt {
                        operation_id: second_request.delete_operation_id.clone(),
                        payload_digest: second_request.payload_digest.clone(),
                        deleted_epoch: 11,
                        retention_floor_epoch: 10,
                        status: crate::memory::ManagedConversationDeleteStatus::Deleted,
                    },
                },
            )
            .await?;
        let second_dropped = store
            .continue_scope_retirement(
                "scope-a",
                &second_request.delete_operation_id,
                second_conversation.scope.revision,
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id: "runtime-a3".to_string(),
                    pending_operation_id: None,
                },
            )
            .await?;
        let second_completed = store
            .continue_scope_retirement(
                "scope-a",
                &second_request.delete_operation_id,
                second_dropped.scope.revision,
                ScopeRetirementAdvance::Complete,
            )
            .await?;
        assert_eq!(second_completed.status, ScopeRetirementStatus::Completed);
        let authority_before_old_replay = store
            .load_scope_authority("scope-a")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("scope authority".to_string()))?;
        let expired_old_receipt = store.begin_scope_retirement(request.clone()).await?;
        assert_eq!(
            expired_old_receipt.status,
            ScopeRetirementStatus::ReceiptExpired
        );
        assert_eq!(expired_old_receipt.retention_floor_epoch, 10);
        assert_eq!(expired_old_receipt.scope, completed.scope);
        expired_old_receipt.validate()?;
        assert_eq!(
            store.load_scope_authority("scope-a").await?,
            Some(authority_before_old_replay.clone())
        );

        let mut invalid_request = request;
        invalid_request.payload_digest = "different-digest".to_string();
        assert!(store.begin_scope_retirement(invalid_request).await.is_err());
        assert_eq!(
            store.load_scope_authority("scope-a").await?,
            Some(authority_before_old_replay)
        );
        let stale_delete = crate::memory::ManagedConversationDelete::prepare("scope-a", 9)?;
        assert_eq!(
            store
                .begin_scope_retirement(ScopeRetirementRequest::prepare(
                    "scope-a",
                    second_completed.scope.revision,
                    &stale_delete,
                )?)
                .await?
                .status,
            ScopeRetirementStatus::EpochConflict
        );
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn current_tables_preserve_raw_adoption_and_generation_retirement() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-current-layout-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        store
            .save_checkpoint(&checkpoint("current-raw", "raw")?)
            .await?;
        store
            .save_checkpoint(&checkpoint("current-delete", "delete")?)
            .await?;
        let delete = crate::memory::ManagedConversationDelete::prepare("current-delete", 10)?;
        let request = ScopeRetirementRequest::prepare("current-delete", 0, &delete)?;
        let begun = store.begin_scope_retirement(request.clone()).await?;
        assert_eq!(begun.manifest.items.len(), 1);
        assert_eq!(
            begun
                .manifest
                .items
                .first()
                .map(|item| item.runtime_state_id.as_str()),
            Some("current-delete")
        );
        let conversation = store
            .continue_scope_retirement(
                "current-delete",
                &request.delete_operation_id,
                begun.scope.revision,
                ScopeRetirementAdvance::ConversationDeleted {
                    receipt: crate::memory::ManagedConversationDeleteReceipt {
                        operation_id: request.delete_operation_id.clone(),
                        payload_digest: request.payload_digest.clone(),
                        deleted_epoch: 10,
                        retention_floor_epoch: 0,
                        status: crate::memory::ManagedConversationDeleteStatus::Deleted,
                    },
                },
            )
            .await?;
        let dropped = store
            .continue_scope_retirement(
                "current-delete",
                &request.delete_operation_id,
                conversation.scope.revision,
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id: "current-delete".to_string(),
                    pending_operation_id: None,
                },
            )
            .await?;
        let completed = store
            .continue_scope_retirement(
                "current-delete",
                &request.delete_operation_id,
                dropped.scope.revision,
                ScopeRetirementAdvance::Complete,
            )
            .await?;
        assert_eq!(completed.status, ScopeRetirementStatus::Completed);
        assert!(store.get_checkpoint("current-delete").await?.is_none());

        let unmanaged = store
            .load_runtime_state("current-raw", "current-raw")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("current raw checkpoint".to_string()))?;
        let RuntimeStateVersion::Unmanaged { digest } = unmanaged.version else {
            return Err(RuntimeStateError::SerializationError(
                "current raw checkpoint was not exposed as unmanaged".to_string(),
            )
            .into());
        };
        let adopted = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "current-raw".to_string(),
                runtime_state_id: "current-raw".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Unmanaged { digest },
                checkpoint: checkpoint("current-raw", "adopted")?,
            })
            .await?;
        assert_eq!(adopted.status, RuntimeCheckpointCasStatus::Applied);
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn generation_retirement_waits_for_pending_projection() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-pending-retirement-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        let initial = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-p".to_string(),
                runtime_state_id: "runtime-p".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: checkpoint("runtime-p", "initial")?,
            })
            .await?;
        let pending = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-p".to_string(),
                runtime_state_id: "runtime-p".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: initial.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                checkpoint: pending_checkpoint_at_revision("runtime-p", "scope-p", 2)?,
            })
            .await?;
        let retirement = store
            .retire_runtime_generation(RuntimeGenerationRetireRequest::prepare(
                "scope-p",
                "runtime-p",
                pending.scope.revision,
                RuntimeStateExpectedVersion::Managed { revision: 2 },
            )?)
            .await?;
        assert_eq!(
            retirement.status,
            RuntimeGenerationRetireStatus::PendingProjection
        );
        assert!(store.get_checkpoint("runtime-p").await?.is_some());
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_generation_writers_cannot_overwrite_each_other() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-concurrent-cas-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let first_store = SqliteRuntimeStateStore::new(&path)?;
        let second_store = SqliteRuntimeStateStore::new(&path)?;
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(3));
        let first_barrier = std::sync::Arc::clone(&barrier);
        let first = tokio::spawn(async move {
            first_barrier.wait().await;
            first_store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-c".to_string(),
                    runtime_state_id: "runtime-c".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: 0,
                    expected_state_version: RuntimeStateExpectedVersion::Absent,
                    checkpoint: checkpoint("runtime-c", "first")?,
                })
                .await
        });
        let second_barrier = std::sync::Arc::clone(&barrier);
        let second = tokio::spawn(async move {
            second_barrier.wait().await;
            second_store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-c".to_string(),
                    runtime_state_id: "runtime-c".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: 0,
                    expected_state_version: RuntimeStateExpectedVersion::Absent,
                    checkpoint: checkpoint("runtime-c", "second")?,
                })
                .await
        });
        barrier.wait().await;
        let first = first
            .await
            .map_err(|error| RuntimeStateError::Io(error.to_string()))??;
        let second = second
            .await
            .map_err(|error| RuntimeStateError::Io(error.to_string()))??;
        let statuses = [first.status, second.status];
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == RuntimeCheckpointCasStatus::Applied)
                .count(),
            1
        );
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == RuntimeCheckpointCasStatus::RevisionConflict)
                .count(),
            1
        );
        let authority = SqliteRuntimeStateStore::new(&path)?
            .load_scope_authority("scope-c")
            .await?
            .ok_or_else(|| RuntimeStateError::NotFound("concurrent scope".to_string()))?;
        assert_eq!(authority.revision, 1);
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_runtime_checkpoint_lifecycle() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-test-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        let checkpoint = AgentCheckpoint {
            conversation_id: "conv-1".to_string(),
            payload: crate::state::ManagedAgentCheckpointPayload {
                schema_version: 4,
                messages: Vec::new(),
                transcript_projection: None,
                pending_transcript_projection: None,
            },

            active_skills: vec!["coding".to_string()],
            blocked_reason: None,
            working_dir: Some(std::path::PathBuf::from("/tmp/work")),
            timestamp: Utc::now(),
        };
        store.save_checkpoint(&checkpoint).await?;

        let loaded = store
            .get_checkpoint("conv-1")
            .await?
            .ok_or_else(|| RuntimeStateError::Io("checkpoint missing after save".to_string()))?;
        assert_eq!(loaded.active_skills, vec!["coding"]);
        assert_eq!(loaded.working_dir, checkpoint.working_dir);

        store.clear_conversation("conv-1").await?;
        assert!(store.get_checkpoint("conv-1").await?.is_none());
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_scope_index_survives_restart_and_clears_exactly() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-scope-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let checkpoint = |runtime_state_id: &str| AgentCheckpoint {
            conversation_id: runtime_state_id.to_string(),
            payload: crate::state::ManagedAgentCheckpointPayload {
                schema_version: 4,
                messages: Vec::new(),
                transcript_projection: None,
                pending_transcript_projection: None,
            },

            active_skills: Vec::new(),
            blocked_reason: None,
            working_dir: None,
            timestamp: Utc::now(),
        };
        let store = SqliteRuntimeStateStore::new(&path)?;
        store
            .save_checkpoint_for_scope("alice", &checkpoint("alice-1"))
            .await?;
        store
            .save_checkpoint_for_scope("alice", &checkpoint("alice-2"))
            .await?;
        store
            .save_checkpoint_for_scope("bob", &checkpoint("bob-1"))
            .await?;
        assert!(
            store
                .save_checkpoint_for_scope("bob", &checkpoint("alice-2"))
                .await
                .is_err()
        );
        drop(store);

        let restarted = SqliteRuntimeStateStore::new(&path)?;
        assert_eq!(
            restarted.runtime_state_ids("alice").await?,
            vec!["alice-1".to_string(), "alice-2".to_string()]
        );
        assert!(
            restarted
                .clear_runtime_state("alice-2", "alice-2")
                .await
                .is_err()
        );
        assert!(
            restarted
                .clear_runtime_state_scope("alice-2")
                .await?
                .runtime_state_ids
                .is_empty()
        );
        assert!(restarted.clear_conversation("alice-2").await.is_err());
        assert!(restarted.clear_conversation_sync("alice-2").is_err());
        assert!(restarted.get_checkpoint("alice-2").await?.is_some());
        assert!(
            restarted
                .clear_runtime_state("alice", "alice-1")
                .await?
                .checkpoint_removed
        );
        assert!(restarted.get_checkpoint("alice-1").await?.is_none());
        assert!(restarted.get_checkpoint("alice-2").await?.is_some());
        assert!(restarted.get_checkpoint("bob-1").await?.is_some());

        restarted
            .save_checkpoint_for_scope("scope-a", &checkpoint("scope-a-1"))
            .await?;
        restarted
            .save_checkpoint_for_scope("scope-b", &checkpoint("scope-a"))
            .await?;
        let same_name = restarted.clear_runtime_state_scope("scope-a").await?;
        assert_eq!(same_name.runtime_state_ids, vec!["scope-a-1".to_string()]);
        assert!(restarted.get_checkpoint("scope-a-1").await?.is_none());
        assert!(restarted.get_checkpoint("scope-a").await?.is_some());
        assert_eq!(
            restarted.runtime_state_ids("scope-b").await?,
            vec!["scope-a".to_string()]
        );
        let cleared = restarted.clear_runtime_state_scope("alice").await?;
        assert_eq!(cleared.runtime_state_ids, vec!["alice-2".to_string()]);
        assert!(restarted.get_checkpoint("alice-2").await?.is_none());
        assert!(restarted.get_checkpoint("bob-1").await?.is_some());
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_checkpoint_is_rejected() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-corrupt-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        store
            .save_checkpoint(&checkpoint("corrupt", "original")?)
            .await?;
        let connection = store.open_conn()?;
        connection.execute("UPDATE echo_agent_agent_checkpoints SET active_skills_json='not-json',timestamp='not-a-timestamp' WHERE conversation_id='corrupt'",[])
            .map_err(|error|RuntimeStateError::Io(error.to_string()))?;
        drop(connection);

        let error =
            store.get_checkpoint("corrupt").await.err().ok_or_else(|| {
                RuntimeStateError::Io("corrupt checkpoint was accepted".to_string())
            })?;
        assert!(error.to_string().contains("active_skills"));
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sqlite_blocking_owner_preserves_runtime_heartbeat() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "echo-state-blocking-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SqliteRuntimeStateStore::new(&path)?;
        let operation_store = store.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let operation = tokio::spawn(async move {
            operation_store
                .run_blocking(move |_transaction| {
                    let _ignored = entered_tx.send(());
                    release_rx
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(|error| {
                            RuntimeStateError::Io(format!("blocking test release failed: {error}"))
                                .into()
                        })
                })
                .await
        });
        entered_rx.await.map_err(|error| {
            RuntimeStateError::Io(format!("blocking test did not start: {error}"))
        })?;
        tokio::time::timeout(Duration::from_millis(250), async {
            for _ in 0..64 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| RuntimeStateError::Io("SQLite stalled the Tokio runtime".to_string()))?;
        release_tx.send(()).map_err(|error| {
            RuntimeStateError::Io(format!("blocking test release failed: {error}"))
        })?;
        operation.await.map_err(|error| {
            RuntimeStateError::Io(format!("blocking test join failed: {error}"))
        })??;
        let _ = std::fs::remove_file(path);
        Ok(())
    }
}
