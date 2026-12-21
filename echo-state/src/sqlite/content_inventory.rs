//! Read-only content-pool inventory primitives (08c).
//!
//! The module exposes a scope-bound, read-only snapshot over one opened SQLite
//! owner plus the verifications an inventory needs before it may classify a
//! content row as a cleanup candidate:
//!
//! - `VerifiedSnapshot`: an identity-bound read snapshot. `with_content_inventory_snapshot`
//!   opens its own `DEFERRED` read transaction with `query_only=ON` and
//!   `data_version` change detection; `VerifiedSnapshot::from_transaction` reuses
//!   a caller-owned read transaction (the 08b same-snapshot path) without
//!   opening a second connection or changing any PRAGMA;
//! - `verify_content`: length, whole-body SHA-256 and every `content_hash_window`
//!   row for every `echo_agent_content_blob` row, reported as counts/sizes plus a
//!   bounded fault sample (never payload bytes);
//! - `validate_foreign_keys` and `validate_content_reference_columns`: the
//!   generic `PRAGMA foreign_key_check`, the actual content-foreign-key set
//!   compared with the registered set (including `on_delete`), and the direct
//!   root set collected with one query per table (never one probe per block per
//!   column);
//! - `visit` / `visit_content` and the `ContentVisitor` trait: a deterministic
//!   traversal that hands every verified content row to a visitor as a borrowed
//!   `ContentView`.
//!
//! There is **no production deletion entry** in this module: the disposable-copy
//! cleanup experiment lives under `#[cfg(test)]` only. The module never writes,
//! never opens a second connection and never exposes a connection outside the
//! snapshot's borrow.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use echo_core::error::{MemoryError, ReactError, Result};
use rusqlite::{Connection, Transaction, params};
use sha2::{Digest, Sha256};

use super::content::get_content;
use super::db::{DatabaseKind, SqliteDatabase};
use crate::util::memory_io_error;

/// Maximum number of fault / violation samples kept in a report.
pub const MAX_INVENTORY_SAMPLES: usize = 8;

/// Expected persistent coordinate and format of the database a snapshot reads.
///
/// Every field is compared against the same-named value in
/// `echo_agent_database_metadata` (and the owner handle, when available) before
/// any content row is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentInventoryScope {
    pub database_id: String,
    pub database_kind: DatabaseKind,
    pub workspace_id: Option<String>,
    pub product_data_generation: String,
    pub format_version: i64,
}

impl ContentInventoryScope {
    /// Read the observed coordinate from the metadata row through the owner.
    ///
    /// This is a short read for tests and diagnostics; production callers build
    /// the expected scope from their own persistent coordinate and pass it to
    /// `with_content_inventory_snapshot`/`from_transaction`.
    pub fn observe(database: &SqliteDatabase) -> Result<Self> {
        database.read_blocking(None, read_metadata_scope)
    }

    /// Build a scope from the application layer's string-shaped coordinate.
    ///
    /// `database_kind` accepts exactly the on-disk spellings `"workspace"` and
    /// `"user"`.
    pub fn new(
        database_id: String,
        product_data_generation: String,
        workspace_id: Option<String>,
        database_kind: &str,
        format_version: i64,
    ) -> Result<Self> {
        Ok(Self {
            database_id,
            database_kind: DatabaseKind::parse(database_kind)?,
            workspace_id,
            product_data_generation,
            format_version,
        })
    }
}

/// The `scope` parameter name used by the C10 visitor call shape.
pub type ContentVisitScope = ContentInventoryScope;

/// Delete action an expected content foreign key may declare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContentReferenceAction {
    NoAction,
    Cascade,
}

impl ContentReferenceAction {
    fn sql_text(self) -> &'static str {
        match self {
            Self::NoAction => "NO ACTION",
            Self::Cascade => "CASCADE",
        }
    }
}

/// One registered content foreign-key column and its expected delete action.
///
/// The application format 11 registers its 32 business columns at the
/// application layer (all `NoAction`); the framework format 10 registries are
/// provided as constants below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContentReferenceColumn {
    pub table: &'static str,
    pub column: &'static str,
    pub on_delete: ContentReferenceAction,
}

impl ContentReferenceColumn {
    pub const fn new(
        table: &'static str,
        column: &'static str,
        on_delete: ContentReferenceAction,
    ) -> Self {
        Self {
            table,
            column,
            on_delete,
        }
    }
}

/// The integrity-window foreign key every current format carries. It is not a
/// business root: it is excluded from `content_roots` but included by
/// `validate_content_reference_columns`.
pub const CONTENT_HASH_WINDOW_REFERENCE: ContentReferenceColumn = ContentReferenceColumn::new(
    "echo_agent_content_hash_window",
    "content_id",
    ContentReferenceAction::Cascade,
);

/// Framework format 10, workspace + `SchemaScope::Core`: 25 business columns.
pub const FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS: &[ContentReferenceColumn] = &[
    ContentReferenceColumn::new(
        "echo_agent_agent_checkpoints",
        "pending_projection_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_agent_checkpoints",
        "transcript_cursor_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_external_asset",
        "ownership_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message",
        "attachments_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message",
        "content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message",
        "display_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message",
        "native_envelope_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message",
        "tool_calls_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message",
        "tool_result_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_tool_call",
        "arguments_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_tool_call",
        "provider_source_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_tool_call",
        "provider_source_coordinates_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "execution_coordinates_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "execution_status_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "provider_response_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "provider_response_coordinates_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "reasoning_blocks_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "reasoning_text_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_metadata_node",
        "root_content_id",
        ContentReferenceAction::Cascade,
    ),
    ContentReferenceColumn::new(
        "echo_agent_metadata_node",
        "value_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_model_output_source",
        "native_source_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_model_output_source",
        "native_source_coordinates_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_output_delta",
        "delta_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_output_delta",
        "reasoning_content_id",
        ContentReferenceAction::NoAction,
    ),
];

/// Framework format 10, workspace + `SchemaScope::Full`: 31 business columns.
pub const FRAMEWORK_WORKSPACE_FULL_CONTENT_REFERENCE_COLUMNS: &[ContentReferenceColumn] = &[
    ContentReferenceColumn::new(
        "echo_agent_agent_checkpoints",
        "pending_projection_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_agent_checkpoints",
        "transcript_cursor_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_external_asset",
        "ownership_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_journal_batch",
        "receipt_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_journal_event",
        "payload_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_journal_stream",
        "binding_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message",
        "attachments_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message",
        "content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message",
        "display_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message",
        "native_envelope_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message",
        "tool_calls_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message",
        "tool_result_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_tool_call",
        "arguments_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_tool_call",
        "provider_source_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_tool_call",
        "provider_source_coordinates_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "execution_coordinates_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "execution_status_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "provider_response_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "provider_response_coordinates_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "reasoning_blocks_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_message_version",
        "reasoning_text_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_metadata_node",
        "root_content_id",
        ContentReferenceAction::Cascade,
    ),
    ContentReferenceColumn::new(
        "echo_agent_metadata_node",
        "value_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_model_output_source",
        "native_source_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_model_output_source",
        "native_source_coordinates_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_output_delta",
        "delta_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_output_delta",
        "reasoning_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_read_projection",
        "state_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_read_projection_item",
        "payload_content_id",
        ContentReferenceAction::NoAction,
    ),
    ContentReferenceColumn::new(
        "echo_agent_retention_pin",
        "payload_content_id",
        ContentReferenceAction::NoAction,
    ),
];

/// Metadata of one immutable content row (no payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentMetadata {
    pub content_id: String,
    pub codec: String,
    pub byte_length: u64,
    pub sha256: [u8; 32],
}

/// One fully verified content row (used by `read_content`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedContent {
    pub content_id: String,
    pub codec: String,
    pub byte_length: u64,
    pub sha256: [u8; 32],
    pub payload: Vec<u8>,
}

/// Aggregated counts for one codec.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CodecSummary {
    pub rows: u64,
    pub bytes: u64,
}

/// Fault category reported by `verify_content` (no payload is ever included).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentFaultKind {
    Length,
    Digest,
    HashWindow,
    Read,
}

/// A bounded fault sample: opaque content id, category and error text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentFault {
    pub content_id: String,
    pub kind: ContentFaultKind,
    pub detail: String,
}

/// Whole-pool verification report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContentPoolCheck {
    pub content_rows: u64,
    pub total_bytes: u64,
    pub by_codec: BTreeMap<String, CodecSummary>,
    pub fault_count: u64,
    pub faults: Vec<ContentFault>,
}

impl ContentPoolCheck {
    pub fn is_clean(&self) -> bool {
        self.fault_count == 0
    }
}

/// One content foreign key observed in the live schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedContentReference {
    pub table: String,
    pub column: String,
    pub target_column: String,
    pub on_delete: String,
}

/// Result of comparing the live content foreign-key set with the registered one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReferenceColumnsCheck {
    pub actual: Vec<ObservedContentReference>,
    pub unregistered: Vec<String>,
    pub missing: Vec<String>,
    pub action_mismatch: Vec<String>,
    pub target_mismatch: Vec<String>,
}

impl ReferenceColumnsCheck {
    pub fn is_clean(&self) -> bool {
        self.unregistered.is_empty()
            && self.missing.is_empty()
            && self.action_mismatch.is_empty()
            && self.target_mismatch.is_empty()
    }
}

/// One row returned by `PRAGMA foreign_key_check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyViolation {
    pub table: String,
    pub rowid: i64,
    pub parent: String,
    pub constraint: i64,
}

/// Bounded `PRAGMA foreign_key_check` report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForeignKeyCheck {
    pub violation_count: u64,
    pub samples: Vec<ForeignKeyViolation>,
}

impl ForeignKeyCheck {
    pub fn is_clean(&self) -> bool {
        self.violation_count == 0
    }
}

/// Direct content roots from the registered business foreign-key columns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContentRoots {
    /// Distinct content ids referenced by any business content foreign key.
    pub roots: BTreeSet<String>,
    /// `"table.column"` -> number of non-NULL referencing cells.
    pub by_column: BTreeMap<String, u64>,
    pub total_references: u64,
    /// Tables with at least one business content foreign-key column (the
    /// hash-window-only table is not counted).
    pub scanned_tables: u64,
    /// Business content foreign-key columns (hash window not counted).
    pub scanned_columns: u64,
}

/// Combined gate report returned by `VerifiedSnapshot::audit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentInventoryAudit {
    pub content: ContentPoolCheck,
    pub foreign_keys: ForeignKeyCheck,
    pub reference_columns: ReferenceColumnsCheck,
    pub roots: ContentRoots,
}

impl ContentInventoryAudit {
    /// True only when content verification, foreign-key integrity and the
    /// reference-column registry are all clean. Domain pins / unknown codecs
    /// remain the caller's (08b) responsibility.
    pub fn is_clean(&self) -> bool {
        self.content.is_clean() && self.foreign_keys.is_clean() && self.reference_columns.is_clean()
    }
}

/// Borrowed, fully verified view handed to a `ContentVisitor`.
pub struct ContentView<'a> {
    pub content_id: &'a str,
    pub codec: &'a str,
    pub byte_length: u64,
    pub sha256: &'a [u8; 32],
    pub payload: &'a [u8],
}

/// Caller-provided accumulator for `visit` / `visit_content`.
pub trait ContentVisitor {
    fn visit(&mut self, item: ContentView<'_>) -> Result<()>;
}

/// Per-codec visit statistics (the C10 `sizes` contribution).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContentVisitStats {
    pub visited: u64,
    pub bytes: u64,
}

/// Whole-pool visit statistics (all codecs).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InventoryStats {
    pub visited: u64,
    pub bytes: u64,
    pub by_codec: BTreeMap<String, CodecSummary>,
}

/// A scope-bound, read-only snapshot of one content pool.
///
/// Obtain it through `SqliteDatabase::with_content_inventory_snapshot` (the
/// snapshot owns a deferred read transaction and `query_only=ON`) or through
/// `VerifiedSnapshot::from_transaction` (the caller owns the read transaction,
/// e.g. 08b's domain-row enumeration). The borrow cannot outlive its scope.
pub struct VerifiedSnapshot<'a> {
    connection: &'a Connection,
    scope: ContentInventoryScope,
    owner_instance: String,
}

impl<'a> VerifiedSnapshot<'a> {
    /// Build a snapshot inside a caller-owned read transaction.
    ///
    /// This is the 08b same-snapshot path: it does not open a connection or a
    /// transaction, does not change any PRAGMA and does not read
    /// `PRAGMA data_version` (the caller compares it before/after). It only
    /// binds the metadata identity. The caller is responsible for the schema
    /// check (`SchemaDrift`) and for keeping the transaction read-only.
    pub fn from_transaction(
        transaction: &'a Transaction<'_>,
        expected: &ContentInventoryScope,
    ) -> Result<Self> {
        let connection: &Connection = transaction;
        if connection.is_autocommit() {
            return Err(MemoryError::Unsupported(
                "content inventory snapshot requires an open read transaction".into(),
            )
            .into());
        }
        let observed = read_metadata_scope(connection)?;
        compare_scope(expected, &observed)?;
        let owner_instance =
            owner_instance_of(&main_database_file(connection)?, &observed.database_id);
        Ok(Self {
            connection,
            scope: observed,
            owner_instance,
        })
    }

    /// The verified persistent coordinate this snapshot is bound to.
    pub fn scope(&self) -> &ContentInventoryScope {
        &self.scope
    }

    /// Physical owner discriminator: `SHA-256(main_file ‖ 0 ‖ database_id)`
    /// first 16 bytes as lowercase hex. A copy with the same `database_id` has a
    /// different `main_file` (and therefore a different value). `main_file` is
    /// the `PRAGMA database_list` path for `main` (empty for in-memory DBs).
    pub fn owner_instance(&self) -> &str {
        &self.owner_instance
    }

    /// The read-only connection backing this snapshot.
    ///
    /// `with_content_inventory_snapshot` has `PRAGMA query_only=ON` set; the
    /// `from_transaction` path borrows the caller's read transaction. A borrowed
    /// connection must never outlive the snapshot scope.
    pub fn connection(&self) -> &Connection {
        self.connection
    }

    /// Metadata of every content row, ordered by `content_id`.
    pub fn content_metadata(&self) -> Result<Vec<ContentMetadata>> {
        read_content_metadata(self.connection)
    }

    /// Read one content row, verifying recorded length, whole-body SHA-256 and
    /// every hash window before returning its bytes.
    pub fn read_content(&self, content_id: &str) -> Result<Option<VerifiedContent>> {
        let Some((codec, payload)) = get_content(self.connection, content_id)? else {
            return Ok(None);
        };
        let byte_length = u64::try_from(payload.len())
            .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        let sha256: [u8; 32] = Sha256::digest(&payload).into();
        Ok(Some(VerifiedContent {
            content_id: content_id.to_string(),
            codec,
            byte_length,
            sha256,
            payload,
        }))
    }

    /// Verify every content row in the pool: recorded length, whole-body
    /// SHA-256 and every `content_hash_window` row. Faults are counted in full
    /// and sampled (at most [`MAX_INVENTORY_SAMPLES`]); payload bytes are never
    /// included in the report.
    pub fn verify_content(&self) -> Result<ContentPoolCheck> {
        let metadata = read_content_metadata(self.connection)?;
        let mut by_codec: BTreeMap<String, CodecSummary> = BTreeMap::new();
        let mut total_bytes: u64 = 0;
        for item in &metadata {
            let summary = by_codec.entry(item.codec.clone()).or_default();
            summary.rows = summary.rows.saturating_add(1);
            summary.bytes = summary.bytes.saturating_add(item.byte_length);
            total_bytes = total_bytes.saturating_add(item.byte_length);
        }

        let mut fault_count: u64 = 0;
        let mut faults: Vec<ContentFault> = Vec::new();
        for item in &metadata {
            match get_content(self.connection, &item.content_id) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    fault_count = fault_count.saturating_add(1);
                    push_content_fault(
                        &mut faults,
                        &item.content_id,
                        ContentFaultKind::Read,
                        "content row disappeared during pool verification".to_string(),
                    );
                }
                Err(error) => {
                    fault_count = fault_count.saturating_add(1);
                    push_content_fault(
                        &mut faults,
                        &item.content_id,
                        classify_content_fault(&error),
                        error.to_string(),
                    );
                }
            }
        }

        let content_rows = u64::try_from(metadata.len())
            .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        Ok(ContentPoolCheck {
            content_rows,
            total_bytes,
            by_codec,
            fault_count,
            faults,
        })
    }

    /// The content foreign keys actually declared by the live schema.
    pub fn observed_content_reference_columns(&self) -> Result<Vec<ObservedContentReference>> {
        observed_content_reference_columns(self.connection)
    }

    /// Compare the live content foreign-key set with the registered business
    /// columns plus [`CONTENT_HASH_WINDOW_REFERENCE`]. Reports unregistered and
    /// missing columns, `on_delete` mismatches and mistargeted references.
    pub fn validate_content_reference_columns(
        &self,
        registered_business_columns: &[ContentReferenceColumn],
    ) -> Result<ReferenceColumnsCheck> {
        validate_content_reference_columns(self.connection, registered_business_columns)
    }

    /// Run `PRAGMA foreign_key_check` over the whole snapshot.
    pub fn validate_foreign_keys(&self) -> Result<ForeignKeyCheck> {
        validate_foreign_keys(self.connection)
    }

    /// Collect the direct content roots from every business content foreign key
    /// column, one query per table. `echo_agent_content_hash_window` is an
    /// integrity child, not a root.
    pub fn content_roots(&self) -> Result<ContentRoots> {
        content_roots(self.connection)
    }

    /// One full gate pass: content verification, foreign-key check, registry
    /// comparison and direct-root collection.
    pub fn audit(
        &self,
        registered_business_columns: &[ContentReferenceColumn],
    ) -> Result<ContentInventoryAudit> {
        let content = self.verify_content()?;
        let foreign_keys = self.validate_foreign_keys()?;
        let reference_columns =
            self.validate_content_reference_columns(registered_business_columns)?;
        let roots = self.content_roots()?;
        Ok(ContentInventoryAudit {
            content,
            foreign_keys,
            reference_columns,
            roots,
        })
    }

    /// Visit the verified content rows whose stored codec is `codec`, ordered by
    /// `content_id`. Each content row is visited exactly once. Unknown codecs are
    /// not filtered out: pass the stored codec string and its rows are visited
    /// like any other.
    pub fn visit_codec(
        &self,
        codec: &str,
        visitor: &mut dyn ContentVisitor,
    ) -> Result<ContentVisitStats> {
        let metadata = read_content_metadata(self.connection)?;
        let selected: Vec<ContentMetadata> = metadata
            .into_iter()
            .filter(|item| item.codec == codec)
            .collect();
        let (visited, bytes, _) = visit_metadata(self.connection, &selected, visitor)?;
        Ok(ContentVisitStats { visited, bytes })
    }

    /// Visit every verified content row, ordered by `(codec, content_id)`.
    pub fn visit_content(&self, visitor: &mut dyn ContentVisitor) -> Result<InventoryStats> {
        let mut metadata = read_content_metadata(self.connection)?;
        metadata.sort_by(|left, right| {
            left.codec
                .cmp(&right.codec)
                .then_with(|| left.content_id.cmp(&right.content_id))
        });
        let (visited, bytes, by_codec) = visit_metadata(self.connection, &metadata, visitor)?;
        Ok(InventoryStats {
            visited,
            bytes,
            by_codec,
        })
    }
}

impl SqliteDatabase {
    /// Open a scope-bound read-only content snapshot on this owner.
    ///
    /// The snapshot is a `DEFERRED` read transaction (the first SELECT anchors
    /// it) with `PRAGMA query_only=ON`; it never commits and is rolled back on
    /// exit. When `PRAGMA data_version` differs before and after the callback,
    /// another connection committed during the scan and the callback result is
    /// discarded with an error.
    ///
    /// This is the standalone 08c inventory/test entry. A caller that already
    /// owns a read transaction (08b) uses `VerifiedSnapshot::from_transaction`
    /// instead. Must not be called from inside another `read_blocking` closure
    /// (the owner's connection mutex is not reentrant).
    pub fn with_content_inventory_snapshot<T>(
        &self,
        expected: &ContentInventoryScope,
        operation: impl FnOnce(&VerifiedSnapshot<'_>) -> Result<T>,
    ) -> Result<T> {
        check_handle_scope(self, expected)?;

        self.read_blocking(None, |connection| {
            let before = read_data_version(connection)?;
            let transaction = connection
                .unchecked_transaction()
                .map_err(|error| memory_io_error("begin content inventory read snapshot", error))?;
            let query_only = QueryOnlyGuard::enable(connection)?;

            let result = (|| -> Result<T> {
                let observed = read_metadata_scope(&transaction)?;
                compare_scope(expected, &observed)?;

                let identity = self.schema().inspect(
                    &transaction,
                    observed.database_kind,
                    &observed.product_data_generation,
                    observed.workspace_id.as_deref(),
                )?;
                if identity.as_deref() != Some(observed.database_id.as_str()) {
                    return Err(scope_mismatch("database_id"));
                }

                let owner_instance =
                    owner_instance_of(&main_database_file(&transaction)?, &observed.database_id);
                let snapshot = VerifiedSnapshot {
                    connection: &transaction,
                    scope: observed,
                    owner_instance,
                };
                operation(&snapshot)
            })();

            // Restore the connection mode and close the read transaction even
            // when the callback failed. No read snapshot ever commits.
            drop(query_only);
            let rollback = transaction.rollback();
            let after = read_data_version(connection)?;

            let result = result?;
            rollback.map_err(|error| {
                memory_io_error("finish content inventory read snapshot", error)
            })?;
            if after != before {
                return Err(MemoryError::Unsupported(
                    "content inventory snapshot changed during scan (concurrent writer)".into(),
                )
                .into());
            }
            Ok(result)
        })
    }
}

/// C10 visitor entry: visit the verified content rows whose stored codec is
/// `codec`, exactly once each, in `content_id` order.
///
/// `scope` must equal `snapshot.scope()` field by field; otherwise an error is
/// returned before any content is visited.
pub fn visit(
    snapshot: &VerifiedSnapshot<'_>,
    scope: &ContentInventoryScope,
    codec: &str,
    visitor: &mut dyn ContentVisitor,
) -> Result<ContentVisitStats> {
    compare_scope(scope, snapshot.scope())?;
    snapshot.visit_codec(codec, visitor)
}

/// All-codec convenience entry: visit every verified content row in
/// `(codec, content_id)` order.
pub fn visit_content(
    snapshot: &VerifiedSnapshot<'_>,
    visitor: &mut dyn ContentVisitor,
) -> Result<InventoryStats> {
    snapshot.visit_content(visitor)
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn read_metadata_scope(connection: &Connection) -> Result<ContentInventoryScope> {
    let (database_id, database_kind, product_data_generation, workspace_id, format_version): (
        String,
        String,
        String,
        Option<String>,
        i64,
    ) = connection
        .query_row(
            "SELECT database_id,database_kind,product_data_generation,workspace_id,format_version \
             FROM echo_agent_database_metadata WHERE singleton=1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .map_err(|error| memory_io_error("read content inventory database metadata", error))?;
    Ok(ContentInventoryScope {
        database_id,
        database_kind: DatabaseKind::parse(&database_kind)?,
        workspace_id,
        product_data_generation,
        format_version,
    })
}

fn compare_scope(expected: &ContentInventoryScope, observed: &ContentInventoryScope) -> Result<()> {
    if expected.database_id != observed.database_id {
        return Err(scope_mismatch("database_id"));
    }
    if expected.database_kind != observed.database_kind {
        return Err(scope_mismatch("database_kind"));
    }
    if expected.workspace_id != observed.workspace_id {
        return Err(scope_mismatch("workspace_id"));
    }
    if expected.product_data_generation != observed.product_data_generation {
        return Err(scope_mismatch("product_data_generation"));
    }
    if expected.format_version != observed.format_version {
        return Err(scope_mismatch("format_version"));
    }
    Ok(())
}

fn check_handle_scope(database: &SqliteDatabase, expected: &ContentInventoryScope) -> Result<()> {
    if database.database_id() != expected.database_id {
        return Err(scope_mismatch("database_id"));
    }
    if database.kind() != expected.database_kind {
        return Err(scope_mismatch("database_kind"));
    }
    if database.workspace_id() != expected.workspace_id.as_deref() {
        return Err(scope_mismatch("workspace_id"));
    }
    if database.product_data_generation() != expected.product_data_generation {
        return Err(scope_mismatch("product_data_generation"));
    }
    Ok(())
}

fn scope_mismatch(field: &str) -> ReactError {
    MemoryError::Unsupported(format!("content inventory scope mismatch: {field}")).into()
}

fn read_data_version(connection: &Connection) -> Result<i64> {
    let version: i64 = connection
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .map_err(|error| memory_io_error("read SQLite data_version", error))?;
    Ok(version)
}

fn read_query_only(connection: &Connection) -> Result<i64> {
    let mode: i64 = connection
        .query_row("PRAGMA query_only", [], |row| row.get(0))
        .map_err(|error| memory_io_error("read SQLite query_only mode", error))?;
    Ok(mode)
}

/// Temporarily force `PRAGMA query_only=ON` and restore the previous value on
/// drop, including unwinding.
struct QueryOnlyGuard<'a> {
    connection: &'a Connection,
    previous: i64,
}

impl<'a> QueryOnlyGuard<'a> {
    fn enable(connection: &'a Connection) -> Result<Self> {
        let previous = read_query_only(connection)?;
        connection
            .execute_batch("PRAGMA query_only=ON")
            .map_err(|error| memory_io_error("enable content inventory read-only mode", error))?;
        Ok(Self {
            connection,
            previous,
        })
    }
}

impl Drop for QueryOnlyGuard<'_> {
    fn drop(&mut self) {
        let value = if self.previous == 0 { "OFF" } else { "ON" };
        if let Err(error) = self
            .connection
            .execute_batch(&format!("PRAGMA query_only={value}"))
        {
            tracing::warn!(%error, "failed to restore SQLite query_only after content inventory");
        }
    }
}

fn main_database_file(connection: &Connection) -> Result<String> {
    let mut statement = connection
        .prepare("PRAGMA database_list")
        .map_err(|error| memory_io_error("prepare SQLite database_list", error))?;
    let mut rows = statement
        .query([])
        .map_err(|error| memory_io_error("query SQLite database_list", error))?;
    while let Some(row) = rows
        .next()
        .map_err(|error| memory_io_error("read SQLite database_list row", error))?
    {
        let name: String = row
            .get(1)
            .map_err(|error| memory_io_error("read SQLite database_list name", error))?;
        if name == "main" {
            let file: String = row
                .get(2)
                .map_err(|error| memory_io_error("read SQLite database_list file", error))?;
            return Ok(file);
        }
    }
    Err(MemoryError::SerializationError("SQLite database_list has no main database".into()).into())
}

fn owner_instance_of(database_file: &str, database_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(database_file.as_bytes());
    hasher.update([0u8]);
    hasher.update(database_id.as_bytes());
    let digest = hasher.finalize();
    let mut output = String::with_capacity(32);
    for byte in &digest[..16] {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn read_content_metadata(connection: &Connection) -> Result<Vec<ContentMetadata>> {
    let mut statement = connection
        .prepare(
            "SELECT content_id, codec, byte_length, sha256 FROM echo_agent_content_blob \
             ORDER BY content_id",
        )
        .map_err(|error| memory_io_error("prepare content metadata scan", error))?;
    let mut rows = statement
        .query([])
        .map_err(|error| memory_io_error("query content metadata", error))?;
    let mut metadata: Vec<ContentMetadata> = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| memory_io_error("read content metadata row", error))?
    {
        let content_id: String = row
            .get(0)
            .map_err(|error| memory_io_error("read content metadata id", error))?;
        let codec: String = row
            .get(1)
            .map_err(|error| memory_io_error("read content metadata codec", error))?;
        let recorded_length: i64 = row
            .get(2)
            .map_err(|error| memory_io_error("read content metadata length", error))?;
        let digest: Vec<u8> = row
            .get(3)
            .map_err(|error| memory_io_error("read content metadata digest", error))?;
        let byte_length = u64::try_from(recorded_length).map_err(|error| {
            MemoryError::SerializationError(format!(
                "content {content_id} has an invalid recorded byte length: {error}"
            ))
        })?;
        let sha256: [u8; 32] = digest.as_slice().try_into().map_err(|_| {
            MemoryError::SerializationError(format!(
                "content {content_id} has an invalid recorded sha256 length: {}",
                digest.len()
            ))
        })?;
        metadata.push(ContentMetadata {
            content_id,
            codec,
            byte_length,
            sha256,
        });
    }
    Ok(metadata)
}

fn push_content_fault(
    faults: &mut Vec<ContentFault>,
    content_id: &str,
    kind: ContentFaultKind,
    detail: String,
) {
    if faults.len() < MAX_INVENTORY_SAMPLES {
        faults.push(ContentFault {
            content_id: content_id.to_string(),
            kind,
            detail,
        });
    }
}

fn classify_content_fault(error: &ReactError) -> ContentFaultKind {
    let message = error.to_string();
    if message.contains("byte length") {
        ContentFaultKind::Length
    } else if message.contains("SHA-256") {
        ContentFaultKind::Digest
    } else if message.contains("hash-window") || message.contains("hash window") {
        ContentFaultKind::HashWindow
    } else {
        ContentFaultKind::Read
    }
}

fn observed_content_reference_columns(
    connection: &Connection,
) -> Result<Vec<ObservedContentReference>> {
    let mut table_statement = connection
        .prepare(
            "SELECT name FROM sqlite_schema \
             WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .map_err(|error| {
            memory_io_error("prepare SQLite table list for content inventory", error)
        })?;
    let table_names: Vec<String> = {
        let mut rows = table_statement
            .query([])
            .map_err(|error| memory_io_error("query SQLite table list", error))?;
        let mut names = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|error| memory_io_error("read SQLite table name", error))?
        {
            names.push(
                row.get(0)
                    .map_err(|error| memory_io_error("decode SQLite table name", error))?,
            );
        }
        names
    };

    let mut references: Vec<ObservedContentReference> = Vec::new();
    for table in &table_names {
        let mut statement = connection
            .prepare(
                "SELECT \"from\",\"to\",on_delete FROM pragma_foreign_key_list(?1) \
                 WHERE \"table\"='echo_agent_content_blob' ORDER BY \"from\"",
            )
            .map_err(|error| memory_io_error("prepare content foreign key enumeration", error))?;
        let mut rows = statement
            .query(params![table.as_str()])
            .map_err(|error| memory_io_error("query content foreign key enumeration", error))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| memory_io_error("read content foreign key row", error))?
        {
            let column: String = row
                .get(0)
                .map_err(|error| memory_io_error("decode content foreign key column", error))?;
            let target_column: String = row
                .get(1)
                .map_err(|error| memory_io_error("decode content foreign key target", error))?;
            let on_delete: String = row
                .get(2)
                .map_err(|error| memory_io_error("decode content foreign key action", error))?;
            references.push(ObservedContentReference {
                table: table.clone(),
                column,
                target_column,
                on_delete,
            });
        }
    }
    references.sort_by(|left, right| {
        left.table
            .cmp(&right.table)
            .then_with(|| left.column.cmp(&right.column))
    });
    Ok(references)
}

fn is_content_hash_window_reference(reference: &ObservedContentReference) -> bool {
    reference.table == CONTENT_HASH_WINDOW_REFERENCE.table
        && reference.column == CONTENT_HASH_WINDOW_REFERENCE.column
}

fn validate_content_reference_columns(
    connection: &Connection,
    registered_business_columns: &[ContentReferenceColumn],
) -> Result<ReferenceColumnsCheck> {
    let actual = observed_content_reference_columns(connection)?;

    let mut expected: BTreeMap<(String, String), ContentReferenceAction> = BTreeMap::new();
    for column in registered_business_columns {
        expected.insert(
            (column.table.to_string(), column.column.to_string()),
            column.on_delete,
        );
    }
    expected.insert(
        (
            CONTENT_HASH_WINDOW_REFERENCE.table.to_string(),
            CONTENT_HASH_WINDOW_REFERENCE.column.to_string(),
        ),
        CONTENT_HASH_WINDOW_REFERENCE.on_delete,
    );

    let mut actual_by_column: BTreeMap<(String, String), &ObservedContentReference> =
        BTreeMap::new();
    for reference in &actual {
        actual_by_column.insert(
            (reference.table.clone(), reference.column.clone()),
            reference,
        );
    }

    let mut unregistered: BTreeSet<String> = BTreeSet::new();
    let mut missing: BTreeSet<String> = BTreeSet::new();
    let mut action_mismatch: BTreeSet<String> = BTreeSet::new();
    let mut target_mismatch: BTreeSet<String> = BTreeSet::new();

    for (key, reference) in &actual_by_column {
        match expected.get(key) {
            None => {
                unregistered.insert(format!("{}.{}", key.0, key.1));
            }
            Some(action) => {
                if reference.on_delete != action.sql_text() {
                    action_mismatch.insert(format!(
                        "{}.{}: expected {}, actual {}",
                        key.0,
                        key.1,
                        action.sql_text(),
                        reference.on_delete
                    ));
                }
                if reference.target_column != "content_id" {
                    target_mismatch.insert(format!(
                        "{}.{}: targets {} instead of content_id",
                        key.0, key.1, reference.target_column
                    ));
                }
            }
        }
    }
    for key in expected.keys() {
        if !actual_by_column.contains_key(key) {
            missing.insert(format!("{}.{}", key.0, key.1));
        }
    }

    Ok(ReferenceColumnsCheck {
        actual,
        unregistered: unregistered.into_iter().collect(),
        missing: missing.into_iter().collect(),
        action_mismatch: action_mismatch.into_iter().collect(),
        target_mismatch: target_mismatch.into_iter().collect(),
    })
}

fn validate_foreign_keys(connection: &Connection) -> Result<ForeignKeyCheck> {
    let mut statement = connection
        .prepare("PRAGMA foreign_key_check")
        .map_err(|error| memory_io_error("prepare SQLite foreign key check", error))?;
    let mut rows = statement
        .query([])
        .map_err(|error| memory_io_error("query SQLite foreign key check", error))?;
    let mut violation_count: u64 = 0;
    let mut samples: Vec<ForeignKeyViolation> = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| memory_io_error("read SQLite foreign key violation", error))?
    {
        violation_count = violation_count.saturating_add(1);
        if samples.len() < MAX_INVENTORY_SAMPLES {
            let table: String = row
                .get(0)
                .map_err(|error| memory_io_error("read foreign key violation table", error))?;
            let rowid: i64 = row
                .get(1)
                .map_err(|error| memory_io_error("read foreign key violation rowid", error))?;
            let parent: String = row
                .get(2)
                .map_err(|error| memory_io_error("read foreign key violation parent", error))?;
            let constraint: i64 = row
                .get(3)
                .map_err(|error| memory_io_error("read foreign key violation constraint", error))?;
            samples.push(ForeignKeyViolation {
                table,
                rowid,
                parent,
                constraint,
            });
        }
    }
    Ok(ForeignKeyCheck {
        violation_count,
        samples,
    })
}

fn content_roots(connection: &Connection) -> Result<ContentRoots> {
    let observed = observed_content_reference_columns(connection)?;
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for reference in &observed {
        if is_content_hash_window_reference(reference) {
            continue;
        }
        groups
            .entry(reference.table.clone())
            .or_default()
            .push(reference.column.clone());
    }
    for columns in groups.values_mut() {
        columns.sort();
    }

    let mut roots: BTreeSet<String> = BTreeSet::new();
    let mut by_column: BTreeMap<String, u64> = BTreeMap::new();
    let mut total_references: u64 = 0;
    let mut scanned_tables: u64 = 0;
    let mut scanned_columns: u64 = 0;

    for (table, columns) in &groups {
        let select_list = columns
            .iter()
            .map(|column| quote_identifier(column))
            .collect::<Vec<_>>()
            .join(", ");
        let null_filter = columns
            .iter()
            .map(|column| format!("{} IS NOT NULL", quote_identifier(column)))
            .collect::<Vec<_>>()
            .join(" OR ");
        let sql = format!(
            "SELECT {select_list} FROM {} WHERE {null_filter}",
            quote_identifier(table)
        );
        let mut statement = connection
            .prepare(&sql)
            .map_err(|error| memory_io_error("prepare content root scan", error))?;
        let mut rows = statement
            .query([])
            .map_err(|error| memory_io_error("query content root scan", error))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| memory_io_error("read content root row", error))?
        {
            for (index, column) in columns.iter().enumerate() {
                let value: Option<String> = row
                    .get(index)
                    .map_err(|error| memory_io_error("read content root value", error))?;
                if let Some(content_id) = value {
                    roots.insert(content_id);
                    let reference_key = format!("{table}.{column}");
                    let count = by_column.entry(reference_key).or_insert(0);
                    *count = count.saturating_add(1);
                    total_references = total_references.saturating_add(1);
                }
            }
        }
        scanned_tables = scanned_tables.saturating_add(1);
        scanned_columns = scanned_columns.saturating_add(
            u64::try_from(columns.len())
                .map_err(|error| MemoryError::Unsupported(error.to_string()))?,
        );
    }

    Ok(ContentRoots {
        roots,
        by_column,
        total_references,
        scanned_tables,
        scanned_columns,
    })
}

fn quote_identifier(identifier: &str) -> String {
    let mut quoted = String::with_capacity(identifier.len() + 2);
    quoted.push('"');
    for character in identifier.chars() {
        if character == '"' {
            quoted.push('"');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

fn visit_metadata(
    connection: &Connection,
    metadata: &[ContentMetadata],
    visitor: &mut dyn ContentVisitor,
) -> Result<(u64, u64, BTreeMap<String, CodecSummary>)> {
    let mut visited: u64 = 0;
    let mut bytes: u64 = 0;
    let mut by_codec: BTreeMap<String, CodecSummary> = BTreeMap::new();
    for item in metadata {
        let Some((codec, payload)) = get_content(connection, &item.content_id)? else {
            return Err(MemoryError::SerializationError(format!(
                "content {} disappeared during snapshot visit",
                item.content_id
            ))
            .into());
        };
        if codec != item.codec {
            return Err(MemoryError::SerializationError(format!(
                "content {} codec changed inside one snapshot",
                item.content_id
            ))
            .into());
        }
        let view = ContentView {
            content_id: item.content_id.as_str(),
            codec: item.codec.as_str(),
            byte_length: item.byte_length,
            sha256: &item.sha256,
            payload: &payload,
        };
        visitor.visit(view)?;
        visited = visited.saturating_add(1);
        bytes = bytes.saturating_add(item.byte_length);
        let summary = by_codec.entry(item.codec.clone()).or_default();
        summary.rows = summary.rows.saturating_add(1);
        summary.bytes = summary.bytes.saturating_add(item.byte_length);
    }
    Ok((visited, bytes, by_codec))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use rusqlite::{params, params_from_iter};

    use crate::sqlite::FORMAT_VERSION;
    use crate::sqlite::SqliteBackupReceipt;
    use crate::sqlite::content::{
        CODEC_JSON, CODEC_TEXT, CONTENT_HASH_WINDOW_BYTES, put_content, put_json, put_text,
    };

    const TEST_WORKSPACE: &str = "ws-1";
    const TEST_GENERATION: &str = "generation-1";

    struct TestRoot {
        path: PathBuf,
    }

    impl TestRoot {
        fn new(label: &str) -> Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "echo-content-inventory-{label}-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir(&path)
                .map_err(|error| memory_io_error("create content inventory test root", error))?;
            Ok(Self { path })
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.path) {
                eprintln!(
                    "failed to remove content inventory test root {}: {error}",
                    self.path.display()
                );
            }
        }
    }

    fn open_workspace(root: &TestRoot, name: &str) -> Result<SqliteDatabase> {
        SqliteDatabase::open_workspace_core(root.path().join(name), TEST_GENERATION, TEST_WORKSPACE)
    }

    fn open_full_workspace(root: &TestRoot, name: &str) -> Result<SqliteDatabase> {
        SqliteDatabase::open_workspace(root.path().join(name), TEST_GENERATION, TEST_WORKSPACE)
    }

    fn insert_asset_root(connection: &Connection, asset_id: &str, content_id: &str) -> Result<()> {
        connection
            .execute(
                "INSERT INTO echo_agent_external_asset \
                 (asset_id, relative_path, sha256, byte_length, mime_type, ownership_content_id, created_at) \
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6)",
                params![
                    asset_id,
                    format!("assets/{asset_id}"),
                    vec![0u8; 32],
                    0i64,
                    content_id,
                    "2026-12-19T00:00:00Z"
                ],
            )
            .map_err(|error| memory_io_error("insert external asset root", error))?;
        Ok(())
    }

    fn insert_metadata_root(
        connection: &Connection,
        root_content_id: &str,
        node_key: [u8; 32],
    ) -> Result<()> {
        connection
            .execute(
                "INSERT INTO echo_agent_metadata_node \
                 (root_content_id, node_key, path, parent_key, position, item_name, node_kind, child_count, value_content_id, logical_pointer) \
                 VALUES (?1, ?2, '', NULL, 0, NULL, 'object', 0, NULL, NULL)",
                params![root_content_id, node_key.as_slice()],
            )
            .map_err(|error| memory_io_error("insert metadata root node", error))?;
        Ok(())
    }

    fn insert_metadata_json_child(
        connection: &Connection,
        root_content_id: &str,
        node_key: [u8; 32],
        parent_key: [u8; 32],
        value_content_id: &str,
    ) -> Result<()> {
        connection
            .execute(
                "INSERT INTO echo_agent_metadata_node \
                 (root_content_id, node_key, path, parent_key, position, item_name, node_kind, child_count, value_content_id, logical_pointer) \
                 VALUES (?1, ?2, '$.value', ?3, 0, 'value', 'json', NULL, ?4, NULL)",
                params![
                    root_content_id,
                    node_key.as_slice(),
                    parent_key.as_slice(),
                    value_content_id
                ],
            )
            .map_err(|error| memory_io_error("insert metadata json child", error))?;
        Ok(())
    }

    fn window_rows(connection: &Connection, content_id: &str) -> Result<i64> {
        let count = connection
            .query_row(
                "SELECT COUNT(*) FROM echo_agent_content_hash_window WHERE content_id=?1",
                [content_id],
                |row| row.get(0),
            )
            .map_err(|error| memory_io_error("count content hash windows", error))?;
        Ok(count)
    }

    fn table_row_counts(connection: &Connection) -> Result<BTreeMap<String, i64>> {
        let mut statement = connection
            .prepare(
                "SELECT name FROM sqlite_schema WHERE type='table' \
                 AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .map_err(|error| memory_io_error("prepare table row count scan", error))?;
        let names: Vec<String> = {
            let mut rows = statement
                .query([])
                .map_err(|error| memory_io_error("query table row count scan", error))?;
            let mut names = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|error| memory_io_error("read table row count name", error))?
            {
                names.push(
                    row.get(0)
                        .map_err(|error| memory_io_error("decode table row count name", error))?,
                );
            }
            names
        };
        let mut counts = BTreeMap::new();
        for name in names {
            let sql = format!("SELECT COUNT(*) FROM {}", quote_identifier(&name));
            let count: i64 = connection
                .query_row(&sql, [], |row| row.get(0))
                .map_err(|error| memory_io_error("count table rows", error))?;
            counts.insert(name, count);
        }
        Ok(counts)
    }

    #[derive(Default)]
    struct RecordingVisitor {
        seen: Vec<(String, String, usize, [u8; 32])>,
    }

    impl ContentVisitor for RecordingVisitor {
        fn visit(&mut self, item: ContentView<'_>) -> Result<()> {
            self.seen.push((
                item.content_id.to_string(),
                item.codec.to_string(),
                item.payload.len(),
                *item.sha256,
            ));
            Ok(())
        }
    }

    #[test]
    fn snapshot_binds_scope_and_rejects_identity_mismatch() -> Result<()> {
        let root = TestRoot::new("scope")?;
        let database = open_workspace(&root, "source.sqlite")?;
        let content_id = database.transaction_blocking(None, |connection| {
            put_text(connection, "scope bound content")
        })?;
        let scope = ContentInventoryScope::observe(&database)?;
        assert_eq!(scope.format_version, FORMAT_VERSION);
        assert_eq!(scope.database_kind, DatabaseKind::Workspace);
        assert_eq!(scope.workspace_id.as_deref(), Some(TEST_WORKSPACE));

        let seen = database.with_content_inventory_snapshot(&scope, |snapshot| {
            assert_eq!(snapshot.scope(), &scope);
            assert_eq!(snapshot.content_metadata()?.len(), 1);
            assert!(snapshot.read_content(&content_id)?.is_some());
            Ok(snapshot.owner_instance().to_string())
        })?;
        assert!(!seen.is_empty());

        let other = open_workspace(&root, "other.sqlite")?;
        let other_content =
            other.transaction_blocking(None, |connection| put_text(connection, "elsewhere"))?;
        database.with_content_inventory_snapshot(&scope, |snapshot| {
            assert!(snapshot.read_content(&other_content)?.is_none());
            Ok(())
        })?;

        let mut bad = scope.clone();
        bad.database_id = "content:other-database".to_string();
        let error = database
            .with_content_inventory_snapshot(&bad, |_| Ok(()))
            .err()
            .ok_or_else(|| {
                MemoryError::SerializationError("mismatched database_id accepted".into())
            })?;
        assert!(
            error.to_string().contains("scope mismatch: database_id"),
            "{error}"
        );

        let mut bad = scope.clone();
        bad.database_kind = DatabaseKind::User;
        let error = database
            .with_content_inventory_snapshot(&bad, |_| Ok(()))
            .err()
            .ok_or_else(|| {
                MemoryError::SerializationError("mismatched database_kind accepted".into())
            })?;
        assert!(
            error.to_string().contains("scope mismatch: database_kind"),
            "{error}"
        );

        let mut bad = scope.clone();
        bad.workspace_id = Some("other-workspace".to_string());
        let error = database
            .with_content_inventory_snapshot(&bad, |_| Ok(()))
            .err()
            .ok_or_else(|| {
                MemoryError::SerializationError("mismatched workspace_id accepted".into())
            })?;
        assert!(
            error.to_string().contains("scope mismatch: workspace_id"),
            "{error}"
        );

        let mut bad = scope.clone();
        bad.product_data_generation = "other-generation".to_string();
        let error = database
            .with_content_inventory_snapshot(&bad, |_| Ok(()))
            .err()
            .ok_or_else(|| {
                MemoryError::SerializationError(
                    "mismatched product_data_generation accepted".into(),
                )
            })?;
        assert!(
            error
                .to_string()
                .contains("scope mismatch: product_data_generation"),
            "{error}"
        );

        let mut bad = scope.clone();
        bad.format_version = FORMAT_VERSION + 1;
        let error = database
            .with_content_inventory_snapshot(&bad, |_| Ok(()))
            .err()
            .ok_or_else(|| {
                MemoryError::SerializationError("mismatched format_version accepted".into())
            })?;
        assert!(
            error.to_string().contains("scope mismatch: format_version"),
            "{error}"
        );

        let count: i64 = database.read_blocking(None, |connection| {
            let count = connection
                .query_row("SELECT COUNT(*) FROM echo_agent_content_blob", [], |row| {
                    row.get(0)
                })
                .map_err(|error| {
                    memory_io_error("count contents after rejected snapshots", error)
                })?;
            Ok(count)
        })?;
        assert_eq!(count, 1);
        Ok(())
    }

    #[test]
    fn snapshot_is_read_only_and_restores_the_connection() -> Result<()> {
        let root = TestRoot::new("readonly")?;
        let database = open_workspace(&root, "source.sqlite")?;
        let content_id =
            database.transaction_blocking(None, |connection| put_text(connection, "read only"))?;
        let scope = ContentInventoryScope::observe(&database)?;

        database.with_content_inventory_snapshot(&scope, |snapshot| {
            let connection = snapshot.connection();
            assert!(!connection.is_autocommit());
            assert!(
                connection
                    .execute("DELETE FROM echo_agent_content_blob", [])
                    .is_err()
            );
            let read_only: i64 = connection
                .query_row("PRAGMA query_only", [], |row| row.get(0))
                .map_err(|error| memory_io_error("query query_only inside snapshot", error))?;
            assert_eq!(read_only, 1);
            assert!(snapshot.read_content(&content_id)?.is_some());
            Ok(())
        })?;

        let added = database
            .transaction_blocking(None, |connection| put_text(connection, "after snapshot"))?;
        assert_ne!(added, content_id);

        let failed: Result<()> = database.with_content_inventory_snapshot(&scope, |_| {
            Err(MemoryError::SerializationError("deliberate callback failure".into()).into())
        });
        assert!(failed.is_err());
        let write_after_failure = database.transaction_blocking(None, |connection| {
            put_text(connection, "after failed snapshot")
        })?;
        assert!(!write_after_failure.is_empty());
        Ok(())
    }

    #[test]
    fn snapshot_reports_concurrent_commit_and_discards_result() -> Result<()> {
        let root = TestRoot::new("dataversion")?;
        let database = open_workspace(&root, "source.sqlite")?;
        let content_id =
            database.transaction_blocking(None, |connection| put_text(connection, "initial"))?;
        let scope = ContentInventoryScope::observe(&database)?;
        let path = root.path().join("source.sqlite");

        let outcome: Result<&'static str> =
            database.with_content_inventory_snapshot(&scope, |snapshot| {
                assert_eq!(snapshot.content_metadata()?.len(), 1);
                let other = Connection::open(&path).map_err(|error| {
                    memory_io_error("open second connection for concurrent commit", error)
                })?;
                let payload = b"concurrent writer content";
                let digest = Sha256::digest(payload);
                other
                    .execute(
                        "INSERT INTO echo_agent_content_blob \
                         (content_id, codec, payload, byte_length, sha256) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            "content:concurrent-fixture",
                            CODEC_TEXT,
                            payload.as_slice(),
                            i64::try_from(payload.len())
                                .map_err(|error| { MemoryError::Unsupported(error.to_string()) })?,
                            digest.as_slice()
                        ],
                    )
                    .map_err(|error| memory_io_error("commit concurrent content row", error))?;
                // The snapshot is isolated from the other connection's commit.
                assert_eq!(snapshot.content_metadata()?.len(), 1);
                Ok("result-must-be-discarded")
            });
        let error = outcome.err().ok_or_else(|| {
            MemoryError::SerializationError("concurrent commit was not reported".into())
        })?;
        assert!(error.to_string().contains("snapshot changed"), "{error}");

        let answer = database.with_content_inventory_snapshot(&scope, |snapshot| {
            assert_eq!(snapshot.content_metadata()?.len(), 2);
            Ok("stable")
        })?;
        assert_eq!(answer, "stable");
        let still_there = database.read_blocking(None, |connection| {
            get_content(connection, &content_id).map(|value| value.is_some())
        })?;
        assert!(still_there);
        Ok(())
    }

    #[test]
    fn content_verification_counts_short_and_windowed_blobs() -> Result<()> {
        let root = TestRoot::new("verify")?;
        let database = open_workspace(&root, "source.sqlite")?;
        let scope = ContentInventoryScope::observe(&database)?;

        let (empty_id, boundary_id, over_id, multi_id, json_id) =
            database.transaction_blocking(None, |connection| {
                let empty_id = put_content(connection, CODEC_TEXT, b"")?;
                let boundary_id = put_content(
                    connection,
                    CODEC_TEXT,
                    &vec![b'a'; CONTENT_HASH_WINDOW_BYTES],
                )?;
                let over_id = put_content(
                    connection,
                    CODEC_TEXT,
                    &vec![b'b'; CONTENT_HASH_WINDOW_BYTES + 1],
                )?;
                let multi_id = put_content(
                    connection,
                    CODEC_TEXT,
                    &vec![b'c'; CONTENT_HASH_WINDOW_BYTES * 2 + 7],
                )?;
                let json_id = put_json(connection, CODEC_JSON, &serde_json::json!({"k": 1}))?;
                Ok((empty_id, boundary_id, over_id, multi_id, json_id))
            })?;

        database.with_content_inventory_snapshot(&scope, |snapshot| {
            let check = snapshot.verify_content()?;
            assert!(check.is_clean(), "{check:?}");
            assert_eq!(check.content_rows, 5);
            assert_eq!(check.by_codec.len(), 2);
            let text_summary = check
                .by_codec
                .get(CODEC_TEXT)
                .ok_or_else(|| MemoryError::SerializationError("missing text summary".into()))?;
            assert_eq!(text_summary.rows, 4);
            let expected_text_bytes = u64::try_from(CONTENT_HASH_WINDOW_BYTES * 4 + 8)
                .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
            assert_eq!(text_summary.bytes, expected_text_bytes);
            let json_summary = check
                .by_codec
                .get(CODEC_JSON)
                .ok_or_else(|| MemoryError::SerializationError("missing json summary".into()))?;
            assert_eq!(json_summary.rows, 1);
            let metadata = snapshot.content_metadata()?;
            let expected_total: u64 = metadata.iter().map(|item| item.byte_length).sum();
            assert_eq!(check.total_bytes, expected_total);
            assert_eq!(
                window_rows(snapshot.connection(), &empty_id)?,
                0,
                "empty content must not carry hash windows"
            );
            assert_eq!(
                window_rows(snapshot.connection(), &boundary_id)?,
                0,
                "exactly 65536 bytes must not carry hash windows"
            );
            assert_eq!(window_rows(snapshot.connection(), &over_id)?, 2);
            assert_eq!(window_rows(snapshot.connection(), &multi_id)?, 3);
            assert!(snapshot.read_content(&boundary_id)?.is_some());
            assert!(snapshot.read_content(&multi_id)?.is_some());
            assert!(snapshot.read_content(&json_id)?.is_some());
            let second = snapshot.verify_content()?;
            assert_eq!(check, second);
            let audit = snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)?;
            assert!(audit.is_clean(), "{audit:?}");
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn content_faults_report_length_digest_and_windows() -> Result<()> {
        let root = TestRoot::new("faults")?;
        let database = open_workspace(&root, "source.sqlite")?;
        let scope = ContentInventoryScope::observe(&database)?;

        let (digest_id, length_id, window_digest_id, window_missing_id) =
            database.transaction_blocking(None, |connection| {
                let digest_id = put_text(connection, "short")?;
                connection
                    .execute(
                        "UPDATE echo_agent_content_blob SET payload=?1 WHERE content_id=?2",
                        params![b"shorT".as_slice(), digest_id.as_str()],
                    )
                    .map_err(|error| memory_io_error("inject digest fault", error))?;

                let length_id = put_text(connection, "中文🚀")?;
                connection
                    .execute_batch("PRAGMA ignore_check_constraints=ON")
                    .map_err(|error| memory_io_error("enable length fault fixture", error))?;
                let length_update = connection.execute(
                    "UPDATE echo_agent_content_blob SET byte_length=byte_length+1 WHERE content_id=?1",
                    [length_id.as_str()],
                );
                connection
                    .execute_batch("PRAGMA ignore_check_constraints=OFF")
                    .map_err(|error| memory_io_error("restore length constraints", error))?;
                length_update.map_err(|error| memory_io_error("inject length fault", error))?;

                let window_digest_id = put_content(
                    connection,
                    CODEC_TEXT,
                    &vec![b'x'; CONTENT_HASH_WINDOW_BYTES + 1],
                )?;
                connection
                    .execute(
                        "UPDATE echo_agent_content_hash_window SET sha256=zeroblob(32) \
                         WHERE content_id=?1 AND window_index=0",
                        [window_digest_id.as_str()],
                    )
                    .map_err(|error| memory_io_error("inject hash window digest fault", error))?;

                let window_missing_id = put_content(
                    connection,
                    CODEC_TEXT,
                    &vec![b'y'; CONTENT_HASH_WINDOW_BYTES + 1],
                )?;
                connection
                    .execute(
                        "DELETE FROM echo_agent_content_hash_window \
                         WHERE content_id=?1 AND window_index=0",
                        [window_missing_id.as_str()],
                    )
                    .map_err(|error| memory_io_error("inject missing hash window fault", error))?;

                Ok((
                    digest_id,
                    length_id,
                    window_digest_id,
                    window_missing_id,
                ))
            })?;

        database.with_content_inventory_snapshot(&scope, |snapshot| {
            let check = snapshot.verify_content()?;
            assert_eq!(check.content_rows, 4);
            assert_eq!(check.fault_count, 4);
            assert_eq!(check.faults.len(), 4);
            assert!(!check.is_clean());
            assert_eq!(
                check
                    .faults
                    .iter()
                    .filter(|fault| fault.kind == ContentFaultKind::Digest)
                    .count(),
                1
            );
            assert_eq!(
                check
                    .faults
                    .iter()
                    .filter(|fault| fault.kind == ContentFaultKind::Length)
                    .count(),
                1
            );
            assert_eq!(
                check
                    .faults
                    .iter()
                    .filter(|fault| fault.kind == ContentFaultKind::HashWindow)
                    .count(),
                2
            );
            let faulty_ids: BTreeSet<&str> = check
                .faults
                .iter()
                .map(|fault| fault.content_id.as_str())
                .collect();
            let expected_ids: BTreeSet<&str> = [
                digest_id.as_str(),
                length_id.as_str(),
                window_digest_id.as_str(),
                window_missing_id.as_str(),
            ]
            .into_iter()
            .collect();
            assert_eq!(faulty_ids, expected_ids);
            let debug = format!("{check:?}");
            assert!(
                !debug.contains("shorT"),
                "report must not contain payload bytes"
            );
            assert!(
                !debug.contains("中文"),
                "report must not contain payload bytes"
            );

            assert!(snapshot.read_content(&digest_id).is_err());
            assert!(snapshot.read_content(&length_id).is_err());
            assert!(snapshot.read_content(&window_digest_id).is_err());
            assert!(snapshot.read_content(&window_missing_id).is_err());

            let audit = snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)?;
            assert!(!audit.is_clean());
            assert_eq!(audit.content.fault_count, 4);
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn foreign_key_check_reports_dangling_content_reference() -> Result<()> {
        let root = TestRoot::new("fk")?;
        let database = open_workspace(&root, "source.sqlite")?;
        let scope = ContentInventoryScope::observe(&database)?;
        let path = root.path().join("source.sqlite");

        // The raw connection's default enforcement is build-dependent (this build
        // defaults foreign_keys=ON), so turn it OFF explicitly on this throwaway
        // fixture connection to model an on-disk dangling content reference without
        // weakening the owner connection's enforcement.
        let raw = Connection::open(&path)
            .map_err(|error| memory_io_error("open raw fixture connection", error))?;
        raw.execute_batch("PRAGMA foreign_keys=OFF")
            .map_err(|error| {
                memory_io_error("disable foreign keys on raw fixture connection", error)
            })?;
        let foreign_keys: i64 = raw
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .map_err(|error| memory_io_error("read raw fixture foreign_keys mode", error))?;
        assert_eq!(foreign_keys, 0);
        raw.execute(
            "INSERT INTO echo_agent_external_asset \
             (asset_id, relative_path, sha256, byte_length, mime_type, ownership_content_id, created_at) \
             VALUES ('dangling', 'dangling', ?1, 0, NULL, 'content:missing', '2026-12-19T00:00:00Z')",
            params![vec![0u8; 32]],
        )
        .map_err(|error| memory_io_error("insert dangling content reference fixture", error))?;
        let inserted: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM echo_agent_external_asset WHERE asset_id='dangling'",
                [],
                |row| row.get(0),
            )
            .map_err(|error| memory_io_error("confirm dangling fixture row was inserted", error))?;
        assert_eq!(inserted, 1);
        drop(raw);

        database.with_content_inventory_snapshot(&scope, |snapshot| {
            let check = snapshot.validate_foreign_keys()?;
            assert_eq!(check.violation_count, 1);
            assert_eq!(check.samples.len(), 1);
            assert_eq!(check.samples[0].table, "echo_agent_external_asset");
            assert_eq!(check.samples[0].parent, "echo_agent_content_blob");
            assert!(!check.is_clean());

            let audit = snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)?;
            assert!(!audit.is_clean());
            assert_eq!(audit.foreign_keys.violation_count, 1);
            assert!(audit.content.is_clean());
            assert!(audit.reference_columns.is_clean());
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn reference_column_registry_checks_actual_set_and_delete_actions() -> Result<()> {
        let root = TestRoot::new("registry")?;
        let database = open_workspace(&root, "source.sqlite")?;
        let scope = ContentInventoryScope::observe(&database)?;

        database.with_content_inventory_snapshot(&scope, |snapshot| {
            let check = snapshot.validate_content_reference_columns(
                FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS,
            )?;
            assert!(check.is_clean(), "{check:?}");
            assert_eq!(check.actual.len(), 26);
            Ok(())
        })?;

        let mut expected_with_missing = FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS.to_vec();
        expected_with_missing.push(ContentReferenceColumn::new(
            "echo_agent_absent",
            "content_id",
            ContentReferenceAction::NoAction,
        ));
        database.with_content_inventory_snapshot(&scope, |snapshot| {
            let check = snapshot.validate_content_reference_columns(&expected_with_missing)?;
            assert!(!check.is_clean());
            assert_eq!(
                check.missing,
                vec!["echo_agent_absent.content_id".to_string()]
            );
            assert!(check.unregistered.is_empty());
            Ok(())
        })?;

        let mut wrong_action = FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS.to_vec();
        if let Some(entry) = wrong_action.iter_mut().find(|column| {
            column.table == "echo_agent_external_asset" && column.column == "ownership_content_id"
        }) {
            entry.on_delete = ContentReferenceAction::Cascade;
        }
        database.with_content_inventory_snapshot(&scope, |snapshot| {
            let check = snapshot.validate_content_reference_columns(&wrong_action)?;
            assert!(!check.is_clean());
            assert!(!check.action_mismatch.is_empty());
            Ok(())
        })?;

        database.transaction_blocking(None, |connection| {
            connection
                .execute_batch(
                    "CREATE TABLE echo_agent_rogue \
                     (id INTEGER PRIMARY KEY, content_id TEXT REFERENCES echo_agent_content_blob(content_id))",
                )
                .map_err(|error| memory_io_error("create rogue content table", error))?;
            Ok(())
        })?;
        database.with_content_inventory_snapshot(&scope, |snapshot| {
            let check = snapshot.validate_content_reference_columns(
                FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS,
            )?;
            assert!(!check.is_clean());
            assert!(
                check
                    .unregistered
                    .contains(&"echo_agent_rogue.content_id".to_string())
            );
            Ok(())
        })?;

        let full = open_full_workspace(&root, "full.sqlite")?;
        let full_scope = ContentInventoryScope::observe(&full)?;
        full.with_content_inventory_snapshot(&full_scope, |snapshot| {
            let check = snapshot.validate_content_reference_columns(
                FRAMEWORK_WORKSPACE_FULL_CONTENT_REFERENCE_COLUMNS,
            )?;
            assert!(check.is_clean(), "{check:?}");
            assert_eq!(check.actual.len(), 32);
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn content_roots_collect_direct_references_once_per_table() -> Result<()> {
        let root = TestRoot::new("roots")?;
        let database = open_workspace(&root, "source.sqlite")?;
        let scope = ContentInventoryScope::observe(&database)?;
        let mut shared_id = String::new();
        let mut single_id = String::new();
        let mut node_root_id = String::new();
        let mut node_value_id = String::new();
        let mut candidate_id = String::new();

        database.transaction_blocking(None, |connection| {
            shared_id = put_text(connection, "shared root")?;
            single_id = put_text(connection, "single root")?;
            node_root_id = put_text(connection, "node root")?;
            node_value_id = put_text(connection, "node value")?;
            candidate_id = put_text(connection, "unreferenced candidate")?;

            insert_asset_root(connection, "asset-shared-a", &shared_id)?;
            insert_asset_root(connection, "asset-shared-b", &shared_id)?;
            insert_asset_root(connection, "asset-single", &single_id)?;

            let mut node_key = [0u8; 32];
            node_key[0] = 1;
            insert_metadata_root(connection, &node_root_id, node_key)?;
            let mut child_key = [0u8; 32];
            child_key[0] = 2;
            insert_metadata_json_child(
                connection,
                &node_root_id,
                child_key,
                node_key,
                &node_value_id,
            )?;
            Ok(())
        })?;

        database.with_content_inventory_snapshot(&scope, |snapshot| {
            let roots = snapshot.content_roots()?;
            let expected: BTreeSet<String> = [
                shared_id.clone(),
                single_id.clone(),
                node_root_id.clone(),
                node_value_id.clone(),
            ]
            .into_iter()
            .collect();
            assert_eq!(roots.roots, expected);
            // Both metadata_node rows carry the same root_content_id (the root node
            // and its json child), so that column contributes two referencing cells:
            // 3 external_asset + 2 metadata_node.root_content_id + 1 metadata_node.value_content_id.
            let metadata_root_cells: i64 = snapshot
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM echo_agent_metadata_node WHERE root_content_id=?1",
                    [node_root_id.as_str()],
                    |row| row.get(0),
                )
                .map_err(|error| memory_io_error("count metadata root cells", error))?;
            assert_eq!(metadata_root_cells, 2);
            assert_eq!(roots.total_references, 6);
            assert_eq!(
                roots
                    .by_column
                    .get("echo_agent_external_asset.ownership_content_id"),
                Some(&3u64)
            );
            assert_eq!(
                roots
                    .by_column
                    .get("echo_agent_metadata_node.root_content_id"),
                Some(&2u64)
            );
            assert_eq!(
                roots
                    .by_column
                    .get("echo_agent_metadata_node.value_content_id"),
                Some(&1u64)
            );
            assert_eq!(
                roots.by_column.values().copied().sum::<u64>(),
                roots.total_references
            );
            assert_eq!(roots.scanned_tables, 8);
            assert_eq!(roots.scanned_columns, 25);
            assert!(!roots.roots.contains(&candidate_id));
            assert!(
                !roots
                    .by_column
                    .keys()
                    .any(|key| key.starts_with("echo_agent_content_hash_window"))
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn visit_content_is_verified_and_deterministic() -> Result<()> {
        let root = TestRoot::new("visit")?;
        let database = open_workspace(&root, "source.sqlite")?;
        let scope = ContentInventoryScope::observe(&database)?;
        let (text_one, text_two, json_id, unknown_id) =
            database.transaction_blocking(None, |connection| {
                let text_one = put_text(connection, "alpha")?;
                let text_two = put_text(connection, "beta")?;
                let json_id = put_json(connection, CODEC_JSON, &serde_json::json!({"value": 1}))?;
                let unknown_id =
                    put_content(connection, "application/x-echo-unknown-v1", b"opaque bytes")?;
                Ok((text_one, text_two, json_id, unknown_id))
            })?;

        database.with_content_inventory_snapshot(&scope, |snapshot| {
            let mut first = RecordingVisitor::default();
            let stats = visit_content(snapshot, &mut first)?;
            assert_eq!(stats.visited, 4);
            assert_eq!(first.seen.len(), 4);
            assert_eq!(stats.by_codec.len(), 3);
            assert!(first.seen.iter().any(|(id, _, _, _)| id == &json_id));

            let mut second = RecordingVisitor::default();
            let stats_two = visit_content(snapshot, &mut second)?;
            assert_eq!(stats, stats_two);
            assert_eq!(first.seen, second.seen);

            let ordering: Vec<(String, String)> = first
                .seen
                .iter()
                .map(|(id, codec, _, _)| (codec.to_string(), id.to_string()))
                .collect();
            let mut sorted = ordering.clone();
            sorted.sort();
            assert_eq!(ordering, sorted);

            let mut unknown = RecordingVisitor::default();
            let unknown_stats = visit(
                snapshot,
                &scope,
                "application/x-echo-unknown-v1",
                &mut unknown,
            )?;
            assert_eq!(unknown_stats.visited, 1);
            assert_eq!(unknown.seen.len(), 1);
            assert_eq!(unknown.seen[0].0, unknown_id);
            assert_eq!(unknown.seen[0].1, "application/x-echo-unknown-v1");

            let mut text = RecordingVisitor::default();
            let text_stats = visit(snapshot, &scope, CODEC_TEXT, &mut text)?;
            assert_eq!(text_stats.visited, 2);
            assert_eq!(text.seen.len(), 2);
            assert!(text.seen.iter().all(|(_, codec, _, _)| codec == CODEC_TEXT));
            let mut visited_ids: Vec<&str> =
                text.seen.iter().map(|(id, _, _, _)| id.as_str()).collect();
            visited_ids.sort_unstable();
            let mut expected_ids = vec![text_one.as_str(), text_two.as_str()];
            expected_ids.sort_unstable();
            assert_eq!(visited_ids, expected_ids);

            let mut wrong_scope = scope.clone();
            wrong_scope.format_version = FORMAT_VERSION + 1;
            let mut no_visits = RecordingVisitor::default();
            let error = visit(snapshot, &wrong_scope, CODEC_TEXT, &mut no_visits)
                .err()
                .ok_or_else(|| {
                    MemoryError::SerializationError("visit accepted mismatched scope".into())
                })?;
            assert!(error.to_string().contains("scope mismatch"), "{error}");
            assert!(no_visits.seen.is_empty());
            Ok(())
        })?;

        let damaged = open_workspace(&root, "damaged.sqlite")?;
        let damaged_scope = ContentInventoryScope::observe(&damaged)?;
        damaged.transaction_blocking(None, |connection| {
            let id = put_text(connection, "will be damaged")?;
            connection
                .execute(
                    "UPDATE echo_agent_content_blob SET payload=?1 WHERE content_id=?2",
                    params![b"will be damageD".as_slice(), id.as_str()],
                )
                .map_err(|error| memory_io_error("inject visit fault fixture", error))?;
            Ok(())
        })?;
        let damaged_result = damaged.with_content_inventory_snapshot(&damaged_scope, |snapshot| {
            let mut visitor = RecordingVisitor::default();
            visit_content(snapshot, &mut visitor)
        });
        assert!(damaged_result.is_err());
        Ok(())
    }

    #[test]
    fn from_transaction_uses_the_callers_existing_snapshot() -> Result<()> {
        let root = TestRoot::new("fromtx")?;
        let database = open_workspace(&root, "source.sqlite")?;
        let content_id = database
            .transaction_blocking(None, |connection| put_text(connection, "same snapshot"))?;
        let scope = ContentInventoryScope::observe(&database)?;

        let via_with = database.with_content_inventory_snapshot(&scope, |snapshot| {
            snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)
        })?;

        let via_transaction = database.read_blocking(None, |connection| {
            let transaction = connection
                .unchecked_transaction()
                .map_err(|error| memory_io_error("begin caller read transaction", error))?;
            let (audit, visited) = {
                let snapshot = VerifiedSnapshot::from_transaction(&transaction, &scope)?;
                assert_eq!(snapshot.scope(), &scope);
                assert!(!snapshot.connection().is_autocommit());
                let audit = snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)?;
                let mut visitor = RecordingVisitor::default();
                let stats = visit_content(&snapshot, &mut visitor)?;
                assert_eq!(stats.visited, 1);
                (audit, visitor.seen)
            };
            transaction
                .commit()
                .map_err(|error| memory_io_error("commit caller read transaction", error))?;
            Ok((audit, visited))
        })?;
        assert_eq!(via_with, via_transaction.0);
        assert_eq!(via_transaction.1.len(), 1);
        assert_eq!(via_transaction.1[0].0, content_id);

        let mut bad = scope.clone();
        bad.database_id = "content:wrong".to_string();
        let wrong = database.read_blocking(None, |connection| {
            let transaction = connection
                .unchecked_transaction()
                .map_err(|error| memory_io_error("begin caller read transaction", error))?;
            {
                let attempt = VerifiedSnapshot::from_transaction(&transaction, &bad);
                assert!(attempt.is_err());
            }
            transaction
                .rollback()
                .map_err(|error| memory_io_error("rollback caller read transaction", error))?;
            Ok(())
        });
        assert!(wrong.is_ok());
        Ok(())
    }

    #[test]
    fn independent_scans_of_the_same_snapshot_agree() -> Result<()> {
        let root = TestRoot::new("scans")?;
        let database = open_workspace(&root, "source.sqlite")?;
        let scope = ContentInventoryScope::observe(&database)?;
        database.transaction_blocking(None, |connection| {
            let root_id = put_text(connection, "root content")?;
            insert_asset_root(connection, "asset-root", &root_id)?;
            put_text(connection, "candidate content")?;
            Ok(())
        })?;

        let first = database.with_content_inventory_snapshot(&scope, |snapshot| {
            snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)
        })?;
        let second = database.with_content_inventory_snapshot(&scope, |snapshot| {
            let one = snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)?;
            let two = snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)?;
            assert_eq!(one, two);
            Ok(two)
        })?;
        assert_eq!(first, second);
        assert!(first.is_clean(), "{first:?}");
        assert_eq!(first.content.content_rows, 2);
        assert_eq!(first.roots.roots.len(), 1);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Disposable-copy cleanup experiment (`#[cfg(test)]` only; no production
    // delete entry). Framework format 10 workspace/core synthetic databases.
    // -----------------------------------------------------------------------

    const CLEANUP_BATCH_SIZE: usize = 32;
    const CLEANUP_CANDIDATES: usize = 96;
    const CLEANUP_ROOTS: usize = 416;
    const CLEANUP_BATCH_REJECTED: &str = "cleanup batch rejected: ";

    #[derive(Debug, Default)]
    struct CostLedger {
        statements: u64,
        transactions: u64,
    }

    #[derive(Debug, Default, PartialEq, Eq)]
    struct CleanupRun {
        deleted: u64,
        committed_batches: u64,
        blocked: Option<String>,
    }

    fn build_cleanup_source(root: &TestRoot) -> Result<(SqliteDatabase, Vec<String>, Vec<String>)> {
        let database = open_workspace(root, "source.sqlite")?;
        let mut candidates: Vec<String> = Vec::with_capacity(CLEANUP_CANDIDATES);
        let mut roots: Vec<String> = Vec::with_capacity(CLEANUP_ROOTS);
        database.transaction_blocking(None, |connection| {
            for index in 0..CLEANUP_CANDIDATES {
                let payload: Vec<u8> = if index % 24 == 0 {
                    let mut payload = format!("candidate-long-{index}").into_bytes();
                    payload.resize(CONTENT_HASH_WINDOW_BYTES + 1, b'c');
                    payload
                } else {
                    format!("candidate-{index}").into_bytes()
                };
                let content_id = put_content(connection, CODEC_TEXT, &payload)?;
                candidates.push(content_id);
            }
            for index in 0..CLEANUP_ROOTS {
                let content_id = put_text(connection, &format!("root-{index}"))?;
                roots.push(content_id.clone());
                insert_asset_root(connection, &format!("asset-{index}"), &content_id)?;
            }
            insert_asset_root(connection, "asset-shared", &roots[0])?;
            Ok(())
        })?;
        Ok((database, candidates, roots))
    }

    fn cleanup_preflight(
        copy: &SqliteDatabase,
        scope: &ContentInventoryScope,
        candidates: &[String],
    ) -> Result<Option<&'static str>> {
        copy.with_content_inventory_snapshot(scope, |snapshot| {
            let audit = snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)?;
            if !audit.is_clean() {
                return Ok(Some("audit_not_clean"));
            }
            let metadata = snapshot.content_metadata()?;
            let known: BTreeSet<String> =
                metadata.into_iter().map(|item| item.content_id).collect();
            let mut unique: BTreeSet<&str> = BTreeSet::new();
            for candidate in candidates {
                if candidate.is_empty() || !known.contains(candidate) {
                    return Ok(Some("candidate_missing"));
                }
                if !unique.insert(candidate.as_str()) {
                    return Ok(Some("candidate_duplicate"));
                }
                if audit.roots.roots.contains(candidate) {
                    return Ok(Some("candidate_is_root"));
                }
            }
            Ok(None)
        })
    }

    fn business_content_references(
        copy: &SqliteDatabase,
        scope: &ContentInventoryScope,
    ) -> Result<Vec<ObservedContentReference>> {
        let observed = copy.with_content_inventory_snapshot(scope, |snapshot| {
            snapshot.observed_content_reference_columns()
        })?;
        Ok(observed
            .into_iter()
            .filter(|reference| {
                !(reference.table == CONTENT_HASH_WINDOW_REFERENCE.table
                    && reference.column == CONTENT_HASH_WINDOW_REFERENCE.column)
            })
            .collect())
    }

    fn cleanup_batch_rejected(reason: String) -> ReactError {
        MemoryError::Unsupported(format!("{CLEANUP_BATCH_REJECTED}{reason}")).into()
    }

    fn cleanup_candidates_batched(
        copy: &SqliteDatabase,
        scope: &ContentInventoryScope,
        candidates: &[String],
        batch_size: usize,
        ledger: &mut CostLedger,
    ) -> Result<CleanupRun> {
        if let Some(reason) = cleanup_preflight(copy, scope, candidates)? {
            return Ok(CleanupRun {
                blocked: Some(reason.to_string()),
                ..CleanupRun::default()
            });
        }
        let business_columns = business_content_references(copy, scope)?;
        let mut run = CleanupRun::default();
        for batch in candidates.chunks(batch_size.max(1)) {
            let batch_ids: Vec<&str> = batch.iter().map(String::as_str).collect();
            let batch_len = u64::try_from(batch.len())
                .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
            ledger.transactions = ledger.transactions.saturating_add(1);
            let outcome: Result<Option<String>> = copy.transaction_blocking(None, |transaction| {
                for reference in &business_columns {
                    ledger.statements = ledger.statements.saturating_add(1);
                    let placeholders = vec!["?"; batch_ids.len()].join(",");
                    let sql = format!(
                        "SELECT 1 FROM {} WHERE {} IN ({placeholders}) LIMIT 1",
                        quote_identifier(&reference.table),
                        quote_identifier(&reference.column)
                    );
                    let mut statement = transaction.prepare(&sql).map_err(|error| {
                        memory_io_error("prepare cleanup reference guard", error)
                    })?;
                    let referenced = statement
                        .exists(params_from_iter(batch_ids.iter().copied()))
                        .map_err(|error| memory_io_error("run cleanup reference guard", error))?;
                    if referenced {
                        return Ok(Some(format!(
                            "candidate referenced by {}.{}",
                            reference.table, reference.column
                        )));
                    }
                }

                ledger.statements = ledger.statements.saturating_add(1);
                let placeholders = vec!["?"; batch_ids.len()].join(",");
                let delete_sql = format!(
                    "DELETE FROM echo_agent_content_blob WHERE content_id IN ({placeholders})"
                );
                let deleted = transaction
                    .execute(&delete_sql, params_from_iter(batch_ids.iter().copied()))
                    .map_err(|error| memory_io_error("delete cleanup candidates", error))?;
                if deleted != batch_ids.len() {
                    return Err(cleanup_batch_rejected(format!(
                        "batch deleted {deleted} of {} candidates",
                        batch_ids.len()
                    )));
                }

                ledger.statements = ledger.statements.saturating_add(1);
                let violation = transaction
                    .prepare("PRAGMA foreign_key_check")
                    .and_then(|mut statement| statement.exists([]))
                    .map_err(|error| memory_io_error("run cleanup foreign key check", error))?;
                if violation {
                    return Err(cleanup_batch_rejected(
                        "foreign key check failed after batch delete".to_string(),
                    ));
                }
                Ok(None)
            });

            match outcome {
                Ok(None) => {
                    run.deleted = run.deleted.saturating_add(batch_len);
                    run.committed_batches = run.committed_batches.saturating_add(1);
                }
                Ok(Some(reason)) => {
                    run.blocked = Some(reason);
                    break;
                }
                Err(error) => {
                    let message = error.to_string();
                    if let Some(reason) = message.split(CLEANUP_BATCH_REJECTED).nth(1) {
                        run.blocked = Some(reason.trim().to_string());
                        break;
                    }
                    return Err(error);
                }
            }
        }
        Ok(run)
    }

    fn cleanup_candidates_one_at_a_time(
        copy: &SqliteDatabase,
        scope: &ContentInventoryScope,
        candidates: &[String],
        ledger: &mut CostLedger,
    ) -> Result<CleanupRun> {
        if let Some(reason) = cleanup_preflight(copy, scope, candidates)? {
            return Ok(CleanupRun {
                blocked: Some(reason.to_string()),
                ..CleanupRun::default()
            });
        }
        let business_columns = business_content_references(copy, scope)?;
        let mut run = CleanupRun::default();
        for candidate in candidates {
            ledger.transactions = ledger.transactions.saturating_add(1);
            let outcome: Result<Option<String>> = copy.transaction_blocking(None, |transaction| {
                for reference in &business_columns {
                    ledger.statements = ledger.statements.saturating_add(1);
                    let sql = format!(
                        "SELECT 1 FROM {} WHERE {} = ?1 LIMIT 1",
                        quote_identifier(&reference.table),
                        quote_identifier(&reference.column)
                    );
                    let mut statement = transaction.prepare(&sql).map_err(|error| {
                        memory_io_error("prepare per-item reference guard", error)
                    })?;
                    let referenced = statement
                        .exists([candidate.as_str()])
                        .map_err(|error| memory_io_error("run per-item reference guard", error))?;
                    if referenced {
                        return Ok(Some(format!(
                            "candidate referenced by {}.{}",
                            reference.table, reference.column
                        )));
                    }
                }

                ledger.statements = ledger.statements.saturating_add(1);
                let deleted = transaction
                    .execute(
                        "DELETE FROM echo_agent_content_blob WHERE content_id = ?1",
                        [candidate.as_str()],
                    )
                    .map_err(|error| memory_io_error("delete one cleanup candidate", error))?;
                if deleted != 1 {
                    return Err(cleanup_batch_rejected(format!(
                        "single delete removed {deleted} rows instead of 1"
                    )));
                }

                ledger.statements = ledger.statements.saturating_add(1);
                let violation = transaction
                    .prepare("PRAGMA foreign_key_check")
                    .and_then(|mut statement| statement.exists([]))
                    .map_err(|error| memory_io_error("run per-item foreign key check", error))?;
                if violation {
                    return Err(cleanup_batch_rejected(
                        "foreign key check failed after single delete".to_string(),
                    ));
                }
                Ok(None)
            });

            match outcome {
                Ok(None) => {
                    run.deleted = run.deleted.saturating_add(1);
                    run.committed_batches = run.committed_batches.saturating_add(1);
                }
                Ok(Some(reason)) => {
                    run.blocked = Some(reason);
                    break;
                }
                Err(error) => {
                    let message = error.to_string();
                    if let Some(reason) = message.split(CLEANUP_BATCH_REJECTED).nth(1) {
                        run.blocked = Some(reason.trim().to_string());
                        break;
                    }
                    return Err(error);
                }
            }
        }
        Ok(run)
    }

    #[test]
    fn cleanup_on_disposable_copy_batches_and_reopens() -> Result<()> {
        let root = TestRoot::new("cleanup")?;
        let (source, candidates, roots) = build_cleanup_source(&root)?;
        let scope = ContentInventoryScope::observe(&source)?;
        let source_instance = source.with_content_inventory_snapshot(&scope, |snapshot| {
            Ok(snapshot.owner_instance().to_string())
        })?;
        let before_audit = source.with_content_inventory_snapshot(&scope, |snapshot| {
            snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)
        })?;
        assert!(before_audit.is_clean(), "{before_audit:?}");
        let before_counts = source.with_content_inventory_snapshot(&scope, |snapshot| {
            table_row_counts(snapshot.connection())
        })?;
        let (candidate_windows, candidate_bytes) =
            source.with_content_inventory_snapshot(&scope, |snapshot| {
                let metadata = snapshot.content_metadata()?;
                let ids: BTreeSet<&str> = candidates.iter().map(String::as_str).collect();
                let mut bytes: u64 = 0;
                for item in &metadata {
                    if ids.contains(item.content_id.as_str()) {
                        bytes = bytes.saturating_add(item.byte_length);
                    }
                }
                let mut windows: i64 = 0;
                for candidate in &candidates {
                    windows =
                        windows.saturating_add(window_rows(snapshot.connection(), candidate)?);
                }
                Ok((windows, bytes))
            })?;
        assert!(candidate_windows > 0);

        let copy_path = root.path().join("copy.sqlite");
        let receipt = source.backup_to(&copy_path)?;
        assert_eq!(receipt.database_id, source.database_id());
        drop(source);
        let source_path = root.path().join("source.sqlite");
        let source_bytes = std::fs::read(&source_path)
            .map_err(|error| memory_io_error("read source bytes before cleanup", error))?;

        let copy =
            SqliteDatabase::open_workspace_core(&copy_path, TEST_GENERATION, TEST_WORKSPACE)?;
        let copy_scope = ContentInventoryScope::observe(&copy)?;
        assert_eq!(copy_scope, scope);
        let copy_instance = copy.with_content_inventory_snapshot(&copy_scope, |snapshot| {
            Ok(snapshot.owner_instance().to_string())
        })?;
        assert_ne!(copy_instance, source_instance);

        let preflight = cleanup_preflight(&copy, &copy_scope, &candidates)?;
        assert_eq!(preflight, None);
        let mut ledger = CostLedger::default();
        let run = cleanup_candidates_batched(
            &copy,
            &copy_scope,
            &candidates,
            CLEANUP_BATCH_SIZE,
            &mut ledger,
        )?;
        let candidate_count = u64::try_from(candidates.len())
            .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        let expected_batches = u64::try_from(candidates.len().div_ceil(CLEANUP_BATCH_SIZE))
            .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        assert_eq!(run.deleted, candidate_count);
        assert_eq!(run.committed_batches, expected_batches);
        assert!(run.blocked.is_none(), "{:?}", run.blocked);
        drop(copy);

        let reopened =
            SqliteDatabase::open_workspace_core(&copy_path, TEST_GENERATION, TEST_WORKSPACE)?;
        let integrity: String = reopened.read_blocking(None, |connection| {
            let integrity = connection
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                .map_err(|error| memory_io_error("run integrity check after cleanup", error))?;
            Ok(integrity)
        })?;
        assert_eq!(integrity, "ok");

        let (after_audit, after_counts, remaining_candidate_windows) = reopened
            .with_content_inventory_snapshot(&copy_scope, |snapshot| {
                let audit = snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)?;
                assert!(audit.is_clean(), "{audit:?}");
                assert_eq!(
                    audit.content.content_rows,
                    before_audit.content.content_rows - candidate_count
                );
                assert_eq!(
                    audit.content.total_bytes,
                    before_audit.content.total_bytes - candidate_bytes
                );
                assert_eq!(audit.roots, before_audit.roots);
                assert_eq!(
                    audit.content.by_codec.len(),
                    before_audit.content.by_codec.len()
                );

                let metadata = snapshot.content_metadata()?;
                let metadata_ids: BTreeSet<&str> = metadata
                    .iter()
                    .map(|item| item.content_id.as_str())
                    .collect();
                assert!(
                    !candidates
                        .iter()
                        .any(|candidate| metadata_ids.contains(candidate.as_str()))
                );

                for root_id in &roots {
                    assert!(
                        snapshot.read_content(root_id)?.is_some(),
                        "root {root_id} missing after cleanup"
                    );
                }
                let shared = snapshot
                    .read_content(&roots[0])?
                    .ok_or_else(|| MemoryError::SerializationError("shared root missing".into()))?;
                assert_eq!(shared.payload.as_slice(), b"root-0".as_slice());

                let owner: String = snapshot
                    .connection()
                    .query_row(
                        "SELECT ownership_content_id FROM echo_agent_external_asset \
                         WHERE asset_id='asset-shared'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|error| {
                        memory_io_error("read logical asset row after cleanup", error)
                    })?;
                assert_eq!(owner, roots[0]);

                let placeholders = vec!["?"; candidates.len()].join(",");
                let window_sql = format!(
                    "SELECT COUNT(*) FROM echo_agent_content_hash_window \
                     WHERE content_id IN ({placeholders})"
                );
                let remaining_windows: i64 = snapshot
                    .connection()
                    .query_row(&window_sql, params_from_iter(candidates.iter()), |row| {
                        row.get(0)
                    })
                    .map_err(|error| memory_io_error("count leftover candidate windows", error))?;

                let counts = table_row_counts(snapshot.connection())?;
                Ok((audit, counts, remaining_windows))
            })?;
        assert_eq!(
            after_audit.content.content_rows,
            before_audit.content.content_rows - candidate_count
        );
        assert_eq!(
            remaining_candidate_windows, 0,
            "candidate windows must cascade away"
        );
        assert_eq!(after_counts.len(), before_counts.len());
        let candidate_count_i64 = i64::try_from(candidates.len())
            .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        for (table, before) in &before_counts {
            let after = after_counts
                .get(table)
                .copied()
                .ok_or_else(|| MemoryError::SerializationError(format!("missing table {table}")))?;
            if table == "echo_agent_content_blob" {
                assert_eq!(after, *before - candidate_count_i64);
            } else if table == "echo_agent_content_hash_window" {
                assert_eq!(after, *before - candidate_windows);
            } else {
                assert_eq!(after, *before, "table {table} row count changed");
            }
        }

        let deduplicated =
            reopened.transaction_blocking(None, |connection| put_text(connection, "root-0"))?;
        assert_eq!(deduplicated, roots[0]);

        let after_backup_path = root.path().join("after-cleanup.sqlite");
        let after_receipt = reopened.backup_to(&after_backup_path)?;
        assert_eq!(after_receipt.database_id, scope.database_id);
        let inspected = SqliteBackupReceipt::inspect(&after_backup_path)?;
        assert_eq!(inspected.database_id, scope.database_id);

        let original: &[u8] = b"collision-target";
        let collision_digest = Sha256::digest(original);
        reopened.transaction_blocking(None, |connection| -> Result<()> {
            let collision_payload: &[u8] = b"collision-targeX";
            connection
                .execute(
                    "INSERT INTO echo_agent_content_blob \
                     (content_id, codec, payload, byte_length, sha256) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        "content:collision-fixture",
                        CODEC_TEXT,
                        collision_payload,
                        i64::try_from(collision_payload.len())
                            .map_err(|error| MemoryError::Unsupported(error.to_string()))?,
                        collision_digest.as_slice()
                    ],
                )
                .map_err(|error| memory_io_error("insert collision fixture", error))?;
            match put_content(connection, CODEC_TEXT, original) {
                Ok(_) => Err(MemoryError::SerializationError(
                    "collision fixture was aliased instead of rejected".into(),
                )
                .into()),
                Err(error) => {
                    assert!(
                        error.to_string().contains("content digest collision"),
                        "{error}"
                    );
                    Ok(())
                }
            }
        })?;

        assert_eq!(
            std::fs::read(&source_path)
                .map_err(|error| memory_io_error("read source bytes after cleanup", error))?,
            source_bytes
        );
        let source_reopened =
            SqliteDatabase::open_workspace_core(&source_path, TEST_GENERATION, TEST_WORKSPACE)?;
        let source_audit = source_reopened.with_content_inventory_snapshot(&scope, |snapshot| {
            snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)
        })?;
        assert_eq!(source_audit, before_audit);
        Ok(())
    }

    #[test]
    fn cleanup_blocks_referenced_candidate_and_failed_verification() -> Result<()> {
        let root = TestRoot::new("blocked")?;
        let database = open_workspace(&root, "source.sqlite")?;
        let scope = ContentInventoryScope::observe(&database)?;
        let mut root_id = String::new();
        let mut candidate_id = String::new();
        let mut long_candidate_id = String::new();
        database.transaction_blocking(None, |connection| {
            root_id = put_text(connection, "referenced root")?;
            insert_asset_root(connection, "asset-root", &root_id)?;
            candidate_id = put_text(connection, "free candidate")?;
            long_candidate_id = put_content(
                connection,
                CODEC_TEXT,
                &vec![b'z'; CONTENT_HASH_WINDOW_BYTES + 1],
            )?;
            Ok(())
        })?;
        let copy_path = root.path().join("copy.sqlite");
        database.backup_to(&copy_path)?;
        drop(database);
        let copy =
            SqliteDatabase::open_workspace_core(&copy_path, TEST_GENERATION, TEST_WORKSPACE)?;

        let count_before: i64 = copy.read_blocking(None, |connection| {
            let count = connection
                .query_row("SELECT COUNT(*) FROM echo_agent_content_blob", [], |row| {
                    row.get(0)
                })
                .map_err(|error| memory_io_error("count contents before blocked cleanup", error))?;
            Ok(count)
        })?;
        let mut ledger = CostLedger::default();

        let blocked = cleanup_candidates_batched(
            &copy,
            &scope,
            &[root_id.clone(), candidate_id.clone()],
            CLEANUP_BATCH_SIZE,
            &mut ledger,
        )?;
        assert_eq!(blocked.deleted, 0);
        assert_eq!(blocked.committed_batches, 0);
        assert_eq!(blocked.blocked.as_deref(), Some("candidate_is_root"));

        let blocked = cleanup_candidates_batched(
            &copy,
            &scope,
            &[candidate_id.clone(), "content:absent".to_string()],
            CLEANUP_BATCH_SIZE,
            &mut ledger,
        )?;
        assert_eq!(blocked.deleted, 0);
        assert_eq!(blocked.blocked.as_deref(), Some("candidate_missing"));

        let blocked = cleanup_candidates_batched(
            &copy,
            &scope,
            &[candidate_id.clone(), candidate_id.clone()],
            CLEANUP_BATCH_SIZE,
            &mut ledger,
        )?;
        assert_eq!(blocked.deleted, 0);
        assert_eq!(blocked.blocked.as_deref(), Some("candidate_duplicate"));

        let count_after_blocks: i64 = copy.read_blocking(None, |connection| {
            let count = connection
                .query_row("SELECT COUNT(*) FROM echo_agent_content_blob", [], |row| {
                    row.get(0)
                })
                .map_err(|error| memory_io_error("count contents after blocked cleanup", error))?;
            Ok(count)
        })?;
        assert_eq!(count_after_blocks, count_before);

        copy.transaction_blocking(None, |connection| {
            connection
                .execute(
                    "UPDATE echo_agent_content_hash_window SET sha256=zeroblob(32) \
                     WHERE content_id=?1 AND window_index=0",
                    [long_candidate_id.as_str()],
                )
                .map_err(|error| {
                    memory_io_error("damage candidate window for blocked cleanup", error)
                })?;
            Ok(())
        })?;
        let blocked = cleanup_candidates_batched(
            &copy,
            &scope,
            &[candidate_id.clone(), long_candidate_id.clone()],
            CLEANUP_BATCH_SIZE,
            &mut ledger,
        )?;
        assert_eq!(blocked.deleted, 0);
        assert_eq!(blocked.blocked.as_deref(), Some("audit_not_clean"));

        let count_after_damage: i64 = copy.read_blocking(None, |connection| {
            let count = connection
                .query_row("SELECT COUNT(*) FROM echo_agent_content_blob", [], |row| {
                    row.get(0)
                })
                .map_err(|error| memory_io_error("count contents after damage block", error))?;
            Ok(count)
        })?;
        assert_eq!(count_after_damage, count_before);
        Ok(())
    }

    #[test]
    fn cleanup_cost_compares_full_scan_batch_and_per_item() -> Result<()> {
        let root = TestRoot::new("cost")?;
        let (source, candidates, _roots) = build_cleanup_source(&root)?;
        let scope = ContentInventoryScope::observe(&source)?;
        let full_path = root.path().join("full.sqlite");
        let batch_path = root.path().join("batch.sqlite");
        let item_path = root.path().join("item.sqlite");
        source.backup_to(&full_path)?;
        source.backup_to(&batch_path)?;
        source.backup_to(&item_path)?;
        drop(source);

        let full =
            SqliteDatabase::open_workspace_core(&full_path, TEST_GENERATION, TEST_WORKSPACE)?;
        let full_started = Instant::now();
        let audit = full.with_content_inventory_snapshot(&scope, |snapshot| {
            snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)
        })?;
        let full_elapsed = full_started.elapsed().as_nanos();
        assert!(audit.is_clean(), "{audit:?}");
        let total_blobs = u64::try_from(CLEANUP_CANDIDATES + CLEANUP_ROOTS)
            .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        assert_eq!(audit.content.content_rows, total_blobs);

        let batch =
            SqliteDatabase::open_workspace_core(&batch_path, TEST_GENERATION, TEST_WORKSPACE)?;
        let mut batch_ledger = CostLedger::default();
        let batch_started = Instant::now();
        let batch_run = cleanup_candidates_batched(
            &batch,
            &scope,
            &candidates,
            CLEANUP_BATCH_SIZE,
            &mut batch_ledger,
        )?;
        let batch_elapsed = batch_started.elapsed().as_nanos();

        let item =
            SqliteDatabase::open_workspace_core(&item_path, TEST_GENERATION, TEST_WORKSPACE)?;
        let mut item_ledger = CostLedger::default();
        let item_started = Instant::now();
        let item_run =
            cleanup_candidates_one_at_a_time(&item, &scope, &candidates, &mut item_ledger)?;
        let item_elapsed = item_started.elapsed().as_nanos();

        let candidate_count = u64::try_from(candidates.len())
            .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        let batch_count = u64::try_from(candidates.len().div_ceil(CLEANUP_BATCH_SIZE))
            .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        assert_eq!(batch_run.deleted, candidate_count);
        assert!(batch_run.blocked.is_none(), "{:?}", batch_run.blocked);
        assert_eq!(item_run.deleted, candidate_count);
        assert!(item_run.blocked.is_none(), "{:?}", item_run.blocked);
        assert_eq!(batch_ledger.transactions, batch_count);
        assert_eq!(item_ledger.transactions, candidate_count);
        assert!(
            batch_ledger.statements < item_ledger.statements,
            "batched cleanup must issue fewer statements than per-item cleanup"
        );
        assert!(batch_ledger.transactions < item_ledger.transactions);

        let batch_after = batch.with_content_inventory_snapshot(&scope, |snapshot| {
            snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)
        })?;
        let item_after = item.with_content_inventory_snapshot(&scope, |snapshot| {
            snapshot.audit(FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS)
        })?;
        assert_eq!(batch_after, item_after);
        assert!(batch_after.is_clean(), "{batch_after:?}");
        assert_eq!(
            batch_after.content.content_rows,
            u64::try_from(CLEANUP_ROOTS)
                .map_err(|error| MemoryError::Unsupported(error.to_string()))?
        );

        eprintln!(
            "content_inventory_cost full_scan rows={} scanned_columns={} scanned_tables={} elapsed_ns={full_elapsed}; \
             batched statements={} transactions={} elapsed_ns={batch_elapsed}; \
             per_item statements={} transactions={} elapsed_ns={item_elapsed}",
            audit.content.content_rows,
            audit.roots.scanned_columns,
            audit.roots.scanned_tables,
            batch_ledger.statements,
            batch_ledger.transactions,
            item_ledger.statements,
            item_ledger.transactions
        );
        Ok(())
    }
}
