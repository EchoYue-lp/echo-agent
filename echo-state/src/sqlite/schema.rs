//! Target SQLite schema for the shared persistence format.
//!
//! The DDL is transcribed from
//! `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/chapters/01-数据库表设计.md`.
//! The application crate declares its own business tables and projections.
//!
//! This is a *new format*. A database written by the previous file/`SqliteConversationStore`
//! layout is rejected explicitly instead of being silently reinterpreted: the old
//! `message` table has different columns, and `CREATE TABLE IF NOT EXISTS` would
//! otherwise leave the stale shape in place.

use echo_core::error::{MemoryError, Result};
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::db::DatabaseKind;
use crate::util::memory_io_error;

/// Current on-disk format version (`database_metadata.format_version`).
pub const FORMAT_VERSION: i64 = 10;

/// Number of tables this module owns. Used by tests and by startup diagnostics.
pub const FRAMEWORK_TABLE_COUNT: usize = 29;

/// Number of tables in [`SchemaScope::Core`] (business tables, no journal).
pub const FRAMEWORK_CORE_TABLE_COUNT: usize = FRAMEWORK_TABLE_COUNT - 6;

/// An application-owned schema sharing the Framework's SQLite owner and content pool.
pub struct SqliteApplicationSchema {
    version: i64,
    create: fn(&rusqlite::Transaction<'_>, DatabaseKind) -> Result<()>,
    validate: fn(&Connection, DatabaseKind) -> Result<()>,
    validate_snapshot: fn(&Connection, DatabaseKind) -> Result<()>,
}

impl SqliteApplicationSchema {
    /// Register the DDL, read-only schema check and backup-specific data check.
    /// The owner writes its identity in the same transaction as the DDL.
    pub const fn new(
        version: i64,
        create: fn(&rusqlite::Transaction<'_>, DatabaseKind) -> Result<()>,
        validate: fn(&Connection, DatabaseKind) -> Result<()>,
        validate_snapshot: fn(&Connection, DatabaseKind) -> Result<()>,
    ) -> Self {
        Self {
            version,
            create,
            validate,
            validate_snapshot,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum OwnerSchema {
    Framework(SchemaScope),
    Application(&'static SqliteApplicationSchema),
}

impl OwnerSchema {
    pub(super) fn core(self) -> Self {
        match self {
            Self::Framework(_) => Self::Framework(SchemaScope::Core),
            application => application,
        }
    }

    pub(super) fn same_format(self, other: Self) -> bool {
        match (self, other) {
            (Self::Framework(_), Self::Framework(_)) => true,
            (Self::Application(left), Self::Application(right)) => std::ptr::eq(left, right),
            _ => false,
        }
    }

    pub(super) fn inspect(
        self,
        connection: &Connection,
        kind: DatabaseKind,
        generation: &str,
        workspace: Option<&str>,
    ) -> Result<Option<String>> {
        match self {
            Self::Framework(scope) => {
                inspect_existing_schema(connection, kind, generation, workspace, scope)
            }
            Self::Application(format) => {
                if format.version <= 0 || format.version == FORMAT_VERSION {
                    return Err(MemoryError::Unsupported(
                        "invalid application SQLite format version".into(),
                    )
                    .into());
                }
                let id = inspect_schema_identity(
                    connection,
                    kind,
                    generation,
                    workspace,
                    format.version,
                )?;
                if id.is_some() {
                    connection.prepare("SELECT content_id,codec,payload,byte_length,sha256 FROM echo_agent_content_blob LIMIT 0")
                        .map_err(|error| memory_io_error("verify application content pool", error))?;
                    connection.prepare("SELECT content_id,window_index,byte_length,sha256 FROM echo_agent_content_hash_window LIMIT 0")
                        .map_err(|error| memory_io_error("verify application content windows", error))?;
                    connection.prepare("SELECT scope_id,key,semantic_revision,present,tip_operation_id FROM echo_agent_memory_kv_head LIMIT 0")
                        .map_err(|error| memory_io_error("verify application memory KV head", error))?;
                    (format.validate)(connection, kind)?;
                }
                Ok(id)
            }
        }
    }

    pub(super) fn initialize(
        self,
        connection: &Connection,
        kind: DatabaseKind,
        generation: &str,
        workspace: Option<&str>,
    ) -> Result<String> {
        match self {
            Self::Framework(scope) => {
                ensure_scoped_schema(connection, kind, generation, workspace, scope)
            }
            Self::Application(format) => {
                if let Some(id) = self.inspect(connection, kind, generation, workspace)? {
                    return Ok(id);
                }
                let transaction = connection
                    .unchecked_transaction()
                    .map_err(|error| memory_io_error("begin application SQLite schema", error))?;
                for table in TABLES.iter().filter(|table| {
                    matches!(
                        table.name,
                        "echo_agent_database_metadata"
                            | "echo_agent_content_blob"
                            | "echo_agent_content_hash_window"
                            | "echo_agent_memory_kv_head"
                    )
                }) {
                    transaction.execute_batch(table.sql).map_err(|error| {
                        memory_io_error("create shared SQLite application tables", error)
                    })?;
                }
                (format.create)(&transaction, kind)?;
                let id = insert_schema_identity(
                    &transaction,
                    kind,
                    generation,
                    workspace,
                    format.version,
                )?;
                (format.validate)(&transaction, kind)?;
                transaction
                    .commit()
                    .map_err(|error| memory_io_error("commit application SQLite schema", error))?;
                Ok(id)
            }
        }
    }

    pub(super) fn validate_snapshot(
        self,
        connection: &Connection,
        kind: DatabaseKind,
    ) -> Result<()> {
        if let Self::Application(format) = self {
            (format.validate_snapshot)(connection, kind)?;
        }
        Ok(())
    }
}

struct TableDefinition {
    name: &'static str,
    shared: bool,
    sql: &'static str,
}
const TABLES: &[TableDefinition] = &[
    TableDefinition {
        name: "echo_agent_database_metadata",
        shared: true,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_database_metadata (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    database_id TEXT NOT NULL UNIQUE,
    database_kind TEXT NOT NULL CHECK (database_kind IN ('workspace', 'user')),
    format_version INTEGER NOT NULL CHECK (format_version > 0),
    product_data_generation TEXT NOT NULL,
    workspace_id TEXT,
    created_at TEXT NOT NULL,
    CHECK ((database_kind = 'workspace' AND workspace_id IS NOT NULL)
        OR (database_kind = 'user' AND workspace_id IS NULL))
);
"#,
    },
    TableDefinition {
        name: "echo_agent_memory_kv_head",
        shared: true,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_memory_kv_head (
    scope_id TEXT NOT NULL,
    key TEXT NOT NULL,
    semantic_revision BLOB NOT NULL CHECK (typeof(semantic_revision) = 'blob' AND length(semantic_revision) = 8),
    present INTEGER NOT NULL CHECK (present IN (0, 1)),
    tip_operation_id TEXT CHECK (tip_operation_id IS NULL OR length(tip_operation_id) > 0),
    PRIMARY KEY (scope_id, key)
);
"#,
    },
    TableDefinition {
        name: "echo_agent_content_blob",
        shared: true,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_content_blob (
    content_id TEXT PRIMARY KEY,
    codec TEXT NOT NULL,
    payload BLOB NOT NULL,
    byte_length INTEGER NOT NULL CHECK (byte_length >= 0),
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    CHECK (byte_length = length(payload))
);
CREATE INDEX IF NOT EXISTS idx_content_dedup ON echo_agent_content_blob(codec, sha256, byte_length);
"#,
    },
    TableDefinition {
        name: "echo_agent_content_hash_window",
        shared: true,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_content_hash_window (
    content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id) ON DELETE CASCADE,
    window_index INTEGER NOT NULL CHECK (window_index >= 0),
    byte_length INTEGER NOT NULL CHECK (byte_length BETWEEN 1 AND 65536),
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    PRIMARY KEY (content_id, window_index)
);
"#,
    },
    TableDefinition {
        name: "echo_agent_metadata_node",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_metadata_node (
    root_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id) ON DELETE CASCADE,
    node_key BLOB NOT NULL CHECK (length(node_key) = 32),
    path TEXT NOT NULL,
    parent_key BLOB CHECK (length(parent_key) = 32),
    position INTEGER NOT NULL CHECK (position >= 0),
    item_name TEXT,
    node_kind TEXT NOT NULL CHECK (node_kind IN ('object','array','json','text','native','projection')),
    child_count INTEGER CHECK (child_count >= 0),
    value_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    logical_pointer TEXT,
    PRIMARY KEY (root_content_id, node_key),
    UNIQUE (root_content_id, path),
    UNIQUE (root_content_id, parent_key, position),
    FOREIGN KEY (root_content_id, parent_key) REFERENCES echo_agent_metadata_node(root_content_id, node_key),
    CHECK ((path = '') = (parent_key IS NULL)),
    CHECK ((node_kind IN ('object','array')) = (child_count IS NOT NULL)),
    CHECK ((node_kind IN ('json','text')) = (value_content_id IS NOT NULL)),
    CHECK ((node_kind IN ('native','projection')) = (logical_pointer IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS idx_metadata_value_locator
    ON echo_agent_metadata_node(path, value_content_id, root_content_id);
"#,
    },
    TableDefinition {
        name: "echo_agent_model_output_source",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_model_output_source (
    source_id TEXT PRIMARY KEY,
    request_id TEXT NOT NULL,
    block_id TEXT NOT NULL,
    provider TEXT,
    native_source_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    native_source_coordinates_id TEXT REFERENCES echo_agent_content_blob(content_id),
    CHECK ((native_source_content_id IS NULL) = (native_source_coordinates_id IS NULL))
);
CREATE INDEX IF NOT EXISTS idx_output_source_request ON echo_agent_model_output_source(request_id, block_id);
"#,
    },
    TableDefinition {
        name: "echo_agent_output_delta",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_output_delta (
    delta_id TEXT PRIMARY KEY,
    source_id TEXT NOT NULL REFERENCES echo_agent_model_output_source(source_id),
    sequence BLOB NOT NULL CHECK (typeof(sequence) = 'blob' AND length(sequence) = 8),
    phase TEXT NOT NULL CHECK (phase IN
        ('reasoning', 'commentary', 'partial_answer', 'final_answer', 'unknown')),
    delta_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    complete INTEGER NOT NULL CHECK (complete IN (0, 1)),
    reasoning_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    record_digest BLOB NOT NULL CHECK (length(record_digest) = 32),
    canonical_publication_digest BLOB NOT NULL CHECK (length(canonical_publication_digest) = 32),
    transformed_from_delta_id TEXT REFERENCES echo_agent_output_delta(delta_id)
);
CREATE INDEX IF NOT EXISTS idx_delta_source_order ON echo_agent_output_delta(source_id, sequence);
CREATE INDEX IF NOT EXISTS idx_delta_dedup ON echo_agent_output_delta(source_id, sequence, record_digest);
"#,
    },
    TableDefinition {
        name: "echo_agent_message_version",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_message_version (
    version_id TEXT PRIMARY KEY,
    message_digest BLOB NOT NULL CHECK (length(message_digest) = 32),
    role TEXT NOT NULL,
    content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    tool_calls_count INTEGER CHECK (tool_calls_count >= 0),
    participant_name TEXT,
    tool_call_id TEXT,
    tool_result_is_error INTEGER CHECK (tool_result_is_error IN (0, 1)),
    provider_response_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    provider_response_coordinates_id TEXT REFERENCES echo_agent_content_blob(content_id),
    reasoning_text_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    reasoning_blocks_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    execution_status_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    execution_coordinates_id TEXT REFERENCES echo_agent_content_blob(content_id),
    raw_blocks_present INTEGER NOT NULL CHECK (raw_blocks_present IN (0, 1)),
    approved_blocks_present INTEGER NOT NULL CHECK (approved_blocks_present IN (0, 1)),
    origin_version_id TEXT REFERENCES echo_agent_message_version(version_id),
    created_at TEXT NOT NULL,
    CHECK ((execution_status_content_id IS NULL) = (execution_coordinates_id IS NULL)),
    CHECK ((provider_response_content_id IS NULL) = (provider_response_coordinates_id IS NULL))
);
CREATE INDEX IF NOT EXISTS idx_message_version_digest ON echo_agent_message_version(message_digest);
"#,
    },
    TableDefinition {
        name: "echo_agent_message_tool_call",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_message_tool_call (
    version_id TEXT NOT NULL REFERENCES echo_agent_message_version(version_id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    call_id TEXT NOT NULL,
    call_type TEXT NOT NULL,
    function_name TEXT NOT NULL,
    arguments_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    arguments_canonical_sha256 BLOB CHECK (arguments_canonical_sha256 IS NULL OR length(arguments_canonical_sha256) = 32),
    provider_source_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    provider_source_coordinates_id TEXT REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (version_id, position),
    CHECK ((provider_source_content_id IS NULL) = (provider_source_coordinates_id IS NULL))
);
CREATE TRIGGER IF NOT EXISTS validate_tool_call_presence BEFORE INSERT ON echo_agent_message_tool_call
BEGIN
    SELECT CASE WHEN NOT EXISTS (
        SELECT 1 FROM echo_agent_message_version v WHERE v.version_id = NEW.version_id
        AND v.tool_calls_count IS NOT NULL AND NEW.position < v.tool_calls_count
    ) THEN RAISE(ABORT, 'tool call header conflicts with count/presence') END;
END;
"#,
    },
    TableDefinition {
        name: "echo_agent_message_block_ref",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_message_block_ref (
    version_id TEXT NOT NULL REFERENCES echo_agent_message_version(version_id),
    view_kind TEXT NOT NULL CHECK (view_kind IN ('raw', 'approved')),
    position INTEGER NOT NULL CHECK (position >= 0),
    delta_id TEXT NOT NULL REFERENCES echo_agent_output_delta(delta_id),
    PRIMARY KEY (version_id, view_kind, position)
);
CREATE INDEX IF NOT EXISTS idx_block_ref_delta ON echo_agent_message_block_ref(delta_id);

CREATE TRIGGER IF NOT EXISTS validate_block_ref_presence BEFORE INSERT ON echo_agent_message_block_ref
BEGIN
    SELECT CASE WHEN NOT EXISTS (
        SELECT 1 FROM echo_agent_message_version v WHERE v.version_id = NEW.version_id
        AND ((NEW.view_kind = 'raw' AND v.raw_blocks_present = 1)
          OR (NEW.view_kind = 'approved' AND v.approved_blocks_present = 1))
    ) THEN RAISE(ABORT, 'block reference conflicts with presence') END;
END;
"#,
    },
    TableDefinition {
        name: "echo_agent_conversation",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_conversation (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL UNIQUE,
    user_id TEXT NOT NULL DEFAULT 'default',
    agent_type TEXT,
    title TEXT,
    summary TEXT,
    history_generation TEXT NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    compressed_before_id INTEGER,
    created_at TEXT NOT NULL DEFAULT (datetime('now','localtime')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now','localtime'))
);
CREATE INDEX IF NOT EXISTS idx_conv_user ON echo_agent_conversation(user_id);
CREATE INDEX IF NOT EXISTS idx_conv_updated ON echo_agent_conversation(updated_at DESC, conversation_id DESC);
"#,
    },
    TableDefinition {
        name: "echo_agent_message",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_message (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    canonical_ordinal INTEGER NOT NULL CHECK (typeof(canonical_ordinal)='integer' AND canonical_ordinal>=0),
    role TEXT NOT NULL,
    content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    attachments_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    tool_calls_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    tool_result_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    native_version_id TEXT REFERENCES echo_agent_message_version(version_id),
    native_envelope_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    display_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    internal_display INTEGER NOT NULL DEFAULT 0 CHECK (internal_display IN (0, 1)),
    created_at TEXT NOT NULL,
    UNIQUE (id, conversation_id)
);
CREATE INDEX IF NOT EXISTS idx_msg_conv ON echo_agent_message(conversation_id, id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_message_canonical ON echo_agent_message(conversation_id,canonical_ordinal);

"#,
    },
    TableDefinition {
        name: "echo_agent_conversation_projection",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_conversation_projection (
    conversation_id TEXT PRIMARY KEY REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    epoch INTEGER NOT NULL CHECK (epoch > 0),
    revision INTEGER NOT NULL CHECK (revision > 0),
    lifecycle TEXT NOT NULL CHECK (lifecycle IN ('live', 'deleted')),
    retention_floor_epoch INTEGER NOT NULL CHECK (retention_floor_epoch >= 0),
    CHECK (retention_floor_epoch <= epoch)
);
"#,
    },
    TableDefinition {
        name: "echo_agent_transcript_projection_receipt",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_transcript_projection_receipt (
    operation_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    epoch INTEGER NOT NULL CHECK (epoch > 0),
    payload_digest TEXT NOT NULL,
    receipt_json TEXT NOT NULL,
    PRIMARY KEY (conversation_id, operation_id)
);
CREATE INDEX IF NOT EXISTS idx_projection_receipt_owner
    ON echo_agent_transcript_projection_receipt(conversation_id, epoch);
"#,
    },
    TableDefinition {
        name: "echo_agent_transcript_projection_ordinal",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_transcript_projection_ordinal (
    conversation_id TEXT NOT NULL REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    generation_id TEXT NOT NULL,
    epoch INTEGER NOT NULL CHECK (epoch > 0),
    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
    digest TEXT NOT NULL,
    message_id INTEGER,
    PRIMARY KEY (conversation_id, generation_id, ordinal),
    FOREIGN KEY (message_id, conversation_id) REFERENCES echo_agent_message(id, conversation_id)
);
CREATE INDEX IF NOT EXISTS idx_projection_ordinal_message ON echo_agent_transcript_projection_ordinal(message_id);
"#,
    },
    TableDefinition {
        name: "echo_agent_managed_import_locator",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_managed_import_locator (
    conversation_id TEXT PRIMARY KEY REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    locator_json TEXT NOT NULL
);
"#,
    },
    TableDefinition {
        name: "echo_agent_managed_conversation_delete_receipt",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_managed_conversation_delete_receipt (
    operation_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    deleted_epoch INTEGER NOT NULL CHECK (deleted_epoch > 0),
    payload_digest TEXT NOT NULL,
    receipt_json TEXT NOT NULL,
    PRIMARY KEY (conversation_id, operation_id)
);
CREATE INDEX IF NOT EXISTS idx_managed_delete_epoch
    ON echo_agent_managed_conversation_delete_receipt(conversation_id, deleted_epoch);
"#,
    },
    TableDefinition {
        name: "echo_agent_runtime_state_authorities",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_runtime_state_authorities (
    scope_id TEXT PRIMARY KEY,
    authority_json TEXT NOT NULL,
    current_retirement_json TEXT,
    completed_retirements_json TEXT NOT NULL
);
"#,
    },
    TableDefinition {
        name: "echo_agent_runtime_state_versions",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_runtime_state_versions (
    runtime_state_id TEXT PRIMARY KEY,
    scope_id TEXT NOT NULL REFERENCES echo_agent_runtime_state_authorities(scope_id),
    state_version_json TEXT NOT NULL,
    state_revision BLOB NOT NULL
        CHECK (typeof(state_revision) = 'blob' AND length(state_revision) = 8),
    conversation_epoch INTEGER CHECK (conversation_epoch > 0),
    scope_revision TEXT NOT NULL,
    scope_lifecycle_json TEXT NOT NULL,
    cas_expected_state_version_json TEXT,
    cas_expected_scope_revision TEXT,
    transcript_ack_proof_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_runtime_state_versions_scope ON echo_agent_runtime_state_versions(scope_id, runtime_state_id);
"#,
    },
    TableDefinition {
        name: "echo_agent_agent_checkpoints",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_agent_checkpoints (
    conversation_id TEXT PRIMARY KEY REFERENCES echo_agent_runtime_state_versions(runtime_state_id) ON DELETE CASCADE,
    checkpoint_revision BLOB NOT NULL
        CHECK (typeof(checkpoint_revision) = 'blob' AND length(checkpoint_revision) = 8),
    payload_schema_version INTEGER NOT NULL CHECK (payload_schema_version > 0),
    active_skills_json TEXT NOT NULL,
    blocked_reason TEXT,
    working_dir TEXT,
    transcript_cursor_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    pending_projection_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    timestamp TEXT NOT NULL
);
"#,
    },
    TableDefinition {
        name: "echo_agent_checkpoint_message_ref",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_checkpoint_message_ref (
    runtime_state_id TEXT NOT NULL REFERENCES echo_agent_agent_checkpoints(conversation_id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    version_id TEXT NOT NULL REFERENCES echo_agent_message_version(version_id),
    PRIMARY KEY (runtime_state_id, position)
);
CREATE INDEX IF NOT EXISTS idx_checkpoint_ref_version ON echo_agent_checkpoint_message_ref(version_id);
"#,
    },
    TableDefinition {
        name: "echo_agent_journal_stream",
        shared: true,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_journal_stream (
    stream_id TEXT PRIMARY KEY,
    namespace TEXT NOT NULL,
    journal_identity TEXT NOT NULL UNIQUE,
    binding_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    last_sequence BLOB NOT NULL
        CHECK (typeof(last_sequence) = 'blob' AND length(last_sequence) = 8),
    retained_floor BLOB NOT NULL
        CHECK (typeof(retained_floor) = 'blob' AND length(retained_floor) = 8),
    created_at TEXT NOT NULL,
    UNIQUE (stream_id, journal_identity)
);
"#,
    },
    TableDefinition {
        name: "echo_agent_journal_batch",
        shared: true,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_journal_batch (
    stream_id TEXT NOT NULL REFERENCES echo_agent_journal_stream(stream_id),
    batch_id TEXT NOT NULL,
    payload_digest TEXT NOT NULL,
    first_sequence BLOB NOT NULL
        CHECK (typeof(first_sequence) = 'blob' AND length(first_sequence) = 8),
    last_sequence BLOB NOT NULL
        CHECK (typeof(last_sequence) = 'blob' AND length(last_sequence) = 8),
    event_count INTEGER NOT NULL CHECK (event_count > 0),
    receipt_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    committed_at TEXT NOT NULL,
    PRIMARY KEY (stream_id, batch_id),
    UNIQUE (stream_id, first_sequence),
    CHECK (last_sequence >= first_sequence)
);
"#,
    },
    TableDefinition {
        name: "echo_agent_journal_event",
        shared: true,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_journal_event (
    stream_id TEXT NOT NULL,
    sequence BLOB NOT NULL
        CHECK (typeof(sequence) = 'blob' AND length(sequence) = 8),
    batch_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    timestamp TEXT NOT NULL,
    PRIMARY KEY (stream_id, sequence),
    FOREIGN KEY (stream_id, batch_id) REFERENCES echo_agent_journal_batch(stream_id, batch_id)
);
CREATE INDEX IF NOT EXISTS idx_event_batch ON echo_agent_journal_event(stream_id, batch_id, sequence);
"#,
    },
    TableDefinition {
        name: "echo_agent_read_projection",
        shared: true,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_read_projection (
    stream_id TEXT NOT NULL,
    journal_identity TEXT NOT NULL,
    projection_kind TEXT NOT NULL,
    owner_key TEXT NOT NULL,
    schema_version INTEGER NOT NULL CHECK (schema_version > 0),
    through_sequence BLOB NOT NULL
        CHECK (typeof(through_sequence) = 'blob' AND length(through_sequence) = 8),
    state_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (stream_id, projection_kind, owner_key),
    FOREIGN KEY (stream_id, journal_identity)
        REFERENCES echo_agent_journal_stream(stream_id, journal_identity)
);
"#,
    },
    TableDefinition {
        name: "echo_agent_read_projection_item",
        shared: true,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_read_projection_item (
    stream_id TEXT NOT NULL,
    journal_identity TEXT NOT NULL,
    projection_kind TEXT NOT NULL,
    owner_key TEXT NOT NULL,
    source_sequence BLOB NOT NULL
        CHECK (typeof(source_sequence) = 'blob' AND length(source_sequence) = 8),
    item_position INTEGER NOT NULL CHECK (item_position >= 0),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (stream_id, projection_kind, owner_key, source_sequence, item_position),
    FOREIGN KEY (stream_id, journal_identity)
        REFERENCES echo_agent_journal_stream(stream_id, journal_identity)
);
"#,
    },
    TableDefinition {
        name: "echo_agent_retention_pin",
        shared: true,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_retention_pin (
    stream_id TEXT NOT NULL REFERENCES echo_agent_journal_stream(stream_id),
    pin_id TEXT NOT NULL,
    holder_kind TEXT NOT NULL,
    holder_id TEXT NOT NULL,
    minimum_sequence BLOB NOT NULL
        CHECK (typeof(minimum_sequence) = 'blob' AND length(minimum_sequence) = 8),
    payload_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (stream_id, pin_id)
);
CREATE INDEX IF NOT EXISTS idx_pin_minimum ON echo_agent_retention_pin(stream_id, minimum_sequence);
"#,
    },
    TableDefinition {
        name: "echo_agent_external_asset",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_external_asset (
    asset_id TEXT PRIMARY KEY,
    relative_path TEXT NOT NULL,
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    byte_length INTEGER NOT NULL CHECK (byte_length >= 0),
    mime_type TEXT,
    ownership_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL
);
"#,
    },
    TableDefinition {
        name: "echo_agent_message_asset_ref",
        shared: false,
        sql: r#"
CREATE TABLE IF NOT EXISTS echo_agent_message_asset_ref (
    version_id TEXT NOT NULL REFERENCES echo_agent_message_version(version_id),
    position INTEGER NOT NULL CHECK (position >= 0),
    asset_id TEXT NOT NULL REFERENCES echo_agent_external_asset(asset_id),
    PRIMARY KEY (version_id, position)
);
CREATE INDEX IF NOT EXISTS idx_message_asset ON echo_agent_message_asset_ref(asset_id);
"#,
    },
];

/// Which framework tables an owner initialises.
///
/// The generic event journal is an independent optional capability: a caller
/// that only needs content, conversations and typed runtime recovery must not
/// get journal tables, and an app that never builds a journal must not create
/// them "just in case". [`SchemaScope::Full`] keeps the historical behaviour
/// (core plus journal) for journal consumers and framework tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaScope {
    /// Content, conversation/transcript, runtime authority and assets.
    Core,
    /// Core plus the optional generic journal/read-projection tables.
    Full,
}

/// Tables that belong to the optional generic journal adapters.
const JOURNAL_TABLES: &[&str] = &[
    "echo_agent_journal_stream",
    "echo_agent_journal_batch",
    "echo_agent_journal_event",
    "echo_agent_read_projection",
    "echo_agent_read_projection_item",
    "echo_agent_retention_pin",
];

fn table_in_scope(table: &TableDefinition, kind: DatabaseKind, scope: SchemaScope) -> bool {
    (kind == DatabaseKind::Workspace || table.shared)
        && (scope == SchemaScope::Full || !JOURNAL_TABLES.contains(&table.name))
}

/// Create a fresh schema, or verify an existing supported format before
/// reconciling rebuildable indexes. Unknown/legacy databases are never adopted.
///
/// This is the full framework schema (core plus the optional journal tables).
pub fn ensure_schema(
    connection: &Connection,
    kind: DatabaseKind,
    product_data_generation: &str,
    workspace_id: Option<&str>,
) -> Result<String> {
    ensure_scoped_schema(
        connection,
        kind,
        product_data_generation,
        workspace_id,
        SchemaScope::Full,
    )
}

/// Create/verify only the business tables Echo needs.
///
/// Application business tables are owned by the application and created after
/// this call; the generic journal tables are deliberately absent so an Echo
/// database never depends on, or accidentally resurrects, the file/journal
/// route.
pub fn ensure_core_schema(
    connection: &Connection,
    kind: DatabaseKind,
    product_data_generation: &str,
    workspace_id: Option<&str>,
) -> Result<String> {
    ensure_scoped_schema(
        connection,
        kind,
        product_data_generation,
        workspace_id,
        SchemaScope::Core,
    )
}

fn ensure_scoped_schema(
    connection: &Connection,
    kind: DatabaseKind,
    product_data_generation: &str,
    workspace_id: Option<&str>,
    scope: SchemaScope,
) -> Result<String> {
    if let Some(id) = inspect_existing_schema(
        connection,
        kind,
        product_data_generation,
        workspace_id,
        scope,
    )? {
        create_tables(connection, kind, scope)?;
        return Ok(id);
    }
    let transaction = connection
        .unchecked_transaction()
        .map_err(|e| memory_io_error("failed to begin schema creation", e))?;
    create_tables(&transaction, kind, scope)?;
    let id = insert_schema_identity(
        &transaction,
        kind,
        product_data_generation,
        workspace_id,
        FORMAT_VERSION,
    )?;
    transaction
        .commit()
        .map_err(|e| memory_io_error("failed to commit schema creation", e))?;
    Ok(id)
}

/// Read-only inspection before journal mode/header settings can change a file.
pub(crate) fn inspect_existing_schema(
    connection: &Connection,
    kind: DatabaseKind,
    product_data_generation: &str,
    workspace_id: Option<&str>,
    scope: SchemaScope,
) -> Result<Option<String>> {
    let Some(id) = inspect_schema_identity(
        connection,
        kind,
        product_data_generation,
        workspace_id,
        FORMAT_VERSION,
    )?
    else {
        return Ok(None);
    };
    for table in TABLES
        .iter()
        .filter(|table| table_in_scope(table, kind, scope))
    {
        if !table_exists(connection, table.name)? {
            return Err(MemoryError::Unsupported(format!(
                "initialized SQLite format is missing {}",
                table.name
            ))
            .into());
        }
    }
    connection.prepare("SELECT scope_id,key,semantic_revision,present,tip_operation_id FROM echo_agent_memory_kv_head LIMIT 0")
        .map_err(|error| memory_io_error("verify required memory KV head shape", error))?;
    if kind == DatabaseKind::Workspace {
        verify_message_shape(connection)?;
        if table_exists(connection, "echo_agent_runtime_state_scopes")?
            || column_exists(connection, "echo_agent_model_output_source", "source_key")?
        {
            return Err(MemoryError::Unsupported(
                "SQLite database still has retired runtime scope or output source storage".into(),
            )
            .into());
        }
    }
    Ok(Some(id))
}

fn inspect_schema_identity(
    connection: &Connection,
    kind: DatabaseKind,
    product_data_generation: &str,
    workspace_id: Option<&str>,
    expected_version: i64,
) -> Result<Option<String>> {
    validate_scope(kind, workspace_id)?;
    if !table_exists(connection, "echo_agent_database_metadata")? {
        reject_legacy_format(connection)?;
        return Ok(None);
    }
    reject_unprefixed_tables(connection)?;
    let recorded=connection.query_row("SELECT database_id,database_kind,product_data_generation,workspace_id,format_version FROM echo_agent_database_metadata WHERE singleton=1",[],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,String>(2)?,row.get::<_,Option<String>>(3)?,row.get::<_,i64>(4)?))).optional().map_err(|e|memory_io_error("failed to read database identity",e))?;
    let (id, recorded_kind, generation, workspace, version) = recorded.ok_or_else(|| {
        MemoryError::SerializationError("initialized SQLite database has no identity".into())
    })?;
    if version != expected_version {
        return Err(MemoryError::Unsupported(format!(
            "unsupported SQLite format version {version}; expected {expected_version}"
        ))
        .into());
    }
    if DatabaseKind::parse(&recorded_kind)? != kind
        || generation != product_data_generation
        || workspace.as_deref() != workspace_id
    {
        return Err(MemoryError::Unsupported(
            "SQLite scope, workspace or product generation does not match this owner".into(),
        )
        .into());
    }
    if id.trim().is_empty() {
        return Err(
            MemoryError::Unsupported("SQLite database has an empty identity".into()).into(),
        );
    }
    Ok(Some(id))
}

fn insert_schema_identity(
    connection: &Connection,
    kind: DatabaseKind,
    product_data_generation: &str,
    workspace_id: Option<&str>,
    version: i64,
) -> Result<String> {
    let id = format!("db-{}", Uuid::new_v4());
    connection.execute("INSERT INTO echo_agent_database_metadata(singleton,database_id,database_kind,format_version,product_data_generation,workspace_id,created_at) VALUES(1,?1,?2,?3,?4,?5,?6)",params![id,kind.as_str(),version,product_data_generation,workspace_id,now_timestamp()]).map_err(|e|memory_io_error("failed to record database identity",e))?;
    Ok(id)
}

fn create_tables(connection: &Connection, kind: DatabaseKind, scope: SchemaScope) -> Result<()> {
    for table in TABLES
        .iter()
        .filter(|table| table_in_scope(table, kind, scope))
    {
        connection
            .execute_batch(table.sql)
            .map_err(|e| memory_io_error("failed to create/reconcile SQLite schema", e))?;
    }
    Ok(())
}

/// Create the optional generic journal tables in an existing core database.
///
/// Only journal adapters call this; ordinary business stores never do, so an
/// Echo database opened with [`SchemaScope::Core`] stays journal-free while a
/// framework journal consumer can still opt in on the same file.
pub fn ensure_journal_schema(connection: &Connection, kind: DatabaseKind) -> Result<()> {
    for table in TABLES
        .iter()
        .filter(|table| JOURNAL_TABLES.contains(&table.name))
        .filter(|table| kind == DatabaseKind::Workspace || table.shared)
    {
        connection
            .execute_batch(table.sql)
            .map_err(|e| memory_io_error("failed to create optional journal schema", e))?;
    }
    Ok(())
}

fn reject_unprefixed_tables(connection: &Connection) -> Result<()> {
    let mut query = connection
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'")
        .map_err(|e| memory_io_error("failed to inspect database tables", e))?;
    let names = query
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| memory_io_error("failed to inspect database tables", e))?;
    for name in names {
        let name = name.map_err(|e| memory_io_error("failed to inspect database table", e))?;
        if !["echo_agent_", "echo_exec_", "echo_product_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            return Err(MemoryError::Unsupported("SQLite database contains an unsupported table; use a fresh current-format scope; existing data preserved".into()).into());
        }
    }
    Ok(())
}

fn validate_scope(kind: DatabaseKind, workspace_id: Option<&str>) -> Result<()> {
    match (kind, workspace_id) {
        (DatabaseKind::Workspace, Some(value)) if !value.is_empty() => Ok(()),
        (DatabaseKind::Workspace, _) => Err(MemoryError::Unsupported(
            "a workspace SQLite database requires a non-empty workspace id".to_string(),
        )
        .into()),
        (DatabaseKind::User, None) => Ok(()),
        (DatabaseKind::User, Some(_)) => Err(MemoryError::Unsupported(
            "a user-scope SQLite database must not carry a workspace id".to_string(),
        )
        .into()),
    }
}

fn table_exists(connection: &Connection, table: &str) -> Result<bool> {
    let found = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |_| Ok(()),
        )
        .optional()
        .map_err(|error| memory_io_error("failed to inspect SQLite schema", error))?;
    Ok(found.is_some())
}

fn column_exists(connection: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut statement = connection
        .prepare("SELECT name FROM pragma_table_info(?1)")
        .map_err(|error| memory_io_error("failed to prepare column inspection", error))?;
    let mut rows = statement
        .query(params![table])
        .map_err(|error| memory_io_error("failed to inspect table columns", error))?;
    while let Some(row) = rows
        .next()
        .map_err(|error| memory_io_error("failed to read table columns", error))?
    {
        let name: String = row
            .get(0)
            .map_err(|error| memory_io_error("failed to read column name", error))?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Reject the previous on-disk layout instead of silently reusing it.
fn reject_legacy_format(connection: &Connection) -> Result<()> {
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| memory_io_error("failed to inspect existing SQLite tables", e))?;
    if count != 0 {
        return Err(MemoryError::Unsupported("existing SQLite layout is unsupported; use a fresh current-format scope; existing tables preserved".into()).into());
    }
    Ok(())
}

/// Guard against a database that claims the new identity but kept old columns.
fn verify_message_shape(connection: &Connection) -> Result<()> {
    if !column_exists(connection, "echo_agent_message", "content_id")?
        || !column_exists(connection, "echo_agent_message", "display_content_id")?
        || !column_exists(connection, "echo_agent_message", "internal_display")?
    {
        return Err(MemoryError::Unsupported(
            "SQLite database has a message table without the shared content reference \
             columns; it cannot be reused by the current format"
                .to_string(),
        )
        .into());
    }
    Ok(())
}

fn now_timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> Result<SqliteDatabase> {
        SqliteDatabase::open_in_memory(DatabaseKind::Workspace, "generation-1", Some("ws-1"))
    }

    use super::super::db::SqliteDatabase;

    #[test]
    fn fresh_format_excludes_legacy_adoption() -> Result<()> {
        let database = open()?;
        database.read_blocking(None, |connection| {
            let version:i64=connection.query_row("SELECT format_version FROM echo_agent_database_metadata",[],|row|row.get(0))
                .map_err(|error|memory_io_error("read format",error))?;
            let adoption:i64=connection.query_row("SELECT count(*) FROM sqlite_schema WHERE type='table' AND name='echo_agent_adoption_receipt'",[],|row|row.get(0))
                .map_err(|error|memory_io_error("read legacy table",error))?;
            assert_eq!(version,FORMAT_VERSION);
            assert_eq!(adoption,0);
            Ok(())
        })
    }

    #[test]
    fn schema_creates_the_framework_table_set() -> Result<()> {
        let database = open()?;
        let tables: Vec<String> = database.read_blocking(None, |connection| {
            let mut statement = connection
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .map_err(|error| memory_io_error("prepare failed", error))?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|error| memory_io_error("query failed", error))?;
            let mut names = Vec::new();
            for row in rows {
                let name = row.map_err(|error| memory_io_error("row failed", error))?;
                if !name.starts_with("sqlite_") {
                    names.push(name);
                }
            }
            Ok(names)
        })?;
        assert_eq!(tables.len(), FRAMEWORK_TABLE_COUNT, "tables: {tables:?}");
        assert!(
            tables.iter().all(|table| table.starts_with("echo_agent_")),
            "unprefixed tables: {tables:?}"
        );
        Ok(())
    }

    #[test]
    fn user_scope_contains_only_the_ten_shared_tables() -> Result<()> {
        let database = SqliteDatabase::open_in_memory(DatabaseKind::User, "generation-1", None)?;
        database.read_blocking(None,|connection| {
            let count:i64=connection.query_row("SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'",[],|row|row.get(0)).map_err(|error|memory_io_error("schema count failed",error))?;
            assert_eq!(count,10);
            Ok(())
        })
    }

    #[test]
    fn missing_key_head_is_rejected_before_payload_reads_for_both_kinds_and_scopes() -> Result<()> {
        for kind in [DatabaseKind::Workspace, DatabaseKind::User] {
            for core in [false, true] {
                let workspace = (kind == DatabaseKind::Workspace).then_some("head-workspace");
                let database = if core {
                    SqliteDatabase::open_in_memory_core(kind, "head-format", workspace)?
                } else {
                    SqliteDatabase::open_in_memory(kind, "head-format", workspace)?
                };
                database.transaction_blocking(None, |connection| {
                    super::super::put_text(connection, "body")?;
                    connection
                        .execute(
                            "UPDATE echo_agent_content_blob SET payload=?1",
                            [b"bad!".as_slice()],
                        )
                        .map_err(|error| {
                            memory_io_error(
                                "damage irrelevant payload before missing-head check",
                                error,
                            )
                        })?;
                    connection
                        .execute_batch("DROP TABLE echo_agent_memory_kv_head")
                        .map_err(|error| {
                            memory_io_error("remove required current head table", error)
                        })?;
                    Ok(())
                })?;
                let error = database
                    .read_blocking(None, |connection| {
                        if core {
                            ensure_core_schema(connection, kind, "head-format", workspace)
                        } else {
                            ensure_schema(connection, kind, "head-format", workspace)
                        }
                    })
                    .err()
                    .ok_or_else(|| {
                        MemoryError::SerializationError(
                            "missing current key head was accepted".into(),
                        )
                    })?;
                assert!(
                    error
                        .to_string()
                        .contains("missing echo_agent_memory_kv_head"),
                    "kind={kind:?}, core={core}: {error}"
                );
                database.read_blocking(None, |connection| {
                    assert!(
                        !table_exists(connection, "echo_agent_memory_kv_head")?,
                        "required authority must not be recreated"
                    );
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    #[test]
    fn unsupported_format_version_is_rejected_before_reconciliation() -> Result<()> {
        let database = open()?;
        database.read_blocking(None, |connection| {
            connection
                .execute(
                    "UPDATE echo_agent_database_metadata SET format_version=?1",
                    params![FORMAT_VERSION + 1],
                )
                .map_err(|error| memory_io_error("format setup failed", error))?;
            assert!(
                ensure_schema(
                    connection,
                    DatabaseKind::Workspace,
                    "generation-1",
                    Some("ws-1")
                )
                .is_err()
            );
            Ok(())
        })
    }

    #[test]
    fn prior_formats_are_rejected_without_rewriting_their_bytes() -> Result<()> {
        let directory =
            std::env::temp_dir().join(format!("echo-format-two-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory)
            .map_err(|e| memory_io_error("prepare old format fixture", e))?;
        for prior_format in [2_i64, 3, 4, 5, 6, 7, 8] {
            let path = directory.join(format!("state-{prior_format}.sqlite"));
            let database = SqliteDatabase::open_workspace(&path, "format-test", "workspace")?;
            database.transaction_blocking(None, move |connection| {
                connection
                    .execute(
                        "UPDATE echo_agent_database_metadata SET format_version=?1",
                        [prior_format],
                    )
                    .map_err(|e| memory_io_error("set fixture format", e))?;
                Ok(())
            })?;
            drop(database);
            let original = std::fs::read(&path)
                .map_err(|e| memory_io_error("read fixture before rejection", e))?;
            assert!(SqliteDatabase::open_workspace(&path, "format-test", "workspace").is_err());
            assert_eq!(
                std::fs::read(&path).map_err(|e| memory_io_error("read rejected fixture", e))?,
                original
            );
        }
        Ok(())
    }

    #[test]
    fn runtime_only_legacy_database_is_preserved_and_rejected() -> Result<()> {
        let connection =
            Connection::open_in_memory().map_err(|error| memory_io_error("open failed", error))?;
        connection.execute_batch("CREATE TABLE agent_checkpoints(conversation_id TEXT PRIMARY KEY,messages_json TEXT NOT NULL); INSERT INTO agent_checkpoints VALUES('legacy','[]');").map_err(|error|memory_io_error("legacy setup failed",error))?;
        assert!(
            ensure_schema(
                &connection,
                DatabaseKind::Workspace,
                "generation-1",
                Some("ws")
            )
            .is_err()
        );
        let payload: String = connection
            .query_row(
                "SELECT messages_json FROM agent_checkpoints WHERE conversation_id='legacy'",
                [],
                |row| row.get(0),
            )
            .map_err(|error| memory_io_error("legacy read failed", error))?;
        assert_eq!(payload, "[]");
        assert!(!table_exists(&connection, "echo_agent_database_metadata")?);
        Ok(())
    }

    #[test]
    fn foreign_keys_are_clean_after_creation() -> Result<()> {
        let database = open()?;
        database.read_blocking(None, |connection| {
            let mut statement = connection
                .prepare("PRAGMA foreign_key_check")
                .map_err(|error| memory_io_error("prepare failed", error))?;
            let mut rows = statement
                .query([])
                .map_err(|error| memory_io_error("query failed", error))?;
            assert!(
                rows.next()
                    .map_err(|error| memory_io_error("row failed", error))?
                    .is_none(),
                "fresh schema must not contain foreign key violations"
            );
            Ok(())
        })
    }

    #[test]
    fn user_scope_rejects_a_workspace_id() {
        let error = SqliteDatabase::open_in_memory(DatabaseKind::User, "generation-1", Some("ws"));
        assert!(error.is_err(), "user scope must not carry a workspace id");
    }

    #[test]
    fn legacy_layout_is_rejected() -> Result<()> {
        let connection =
            Connection::open_in_memory().map_err(|error| memory_io_error("open failed", error))?;
        connection
            .execute_batch(
                "CREATE TABLE conversation (id INTEGER PRIMARY KEY, conversation_id TEXT);
                 CREATE TABLE message (id INTEGER PRIMARY KEY, conversation_id TEXT);",
            )
            .map_err(|error| memory_io_error("legacy schema failed", error))?;
        let error = ensure_schema(
            &connection,
            DatabaseKind::Workspace,
            "generation-1",
            Some("ws"),
        );
        assert!(
            error.is_err(),
            "legacy tables must not be reinterpreted as the shared format"
        );
        Ok(())
    }
}
