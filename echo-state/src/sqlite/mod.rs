//! Shared SQLite persistence foundation.
//!
//! This module is the single supported entry point for the new on-disk format.
//! It provides:
//!
//! - [`SqliteDatabase`]: one connection/write owner per normalized database root,
//!   with WAL + `synchronous=FULL` + `foreign_keys=ON` and deadline-bounded lock
//!   waiting;
//! - [`ensure_schema`]: the target schema plus database identity binding, which
//!   rejects the previous layout instead of reinterpreting it;
//! - [`store_message`] / [`load_message`]: immutable message versions whose raw
//!   and approved block views reference the same `output_delta` rows, so an
//!   identical approved array no longer duplicates the whole body.
//!
//! The app-owned GUI/task projection tables are intentionally absent: they are
//! product policy and live in the application crate.

mod backup;
mod content;
mod content_inventory;
mod db;
mod schema;
pub(crate) mod transcript;

pub use backup::SqliteBackupReceipt;
pub use content::{
    CODEC_JSON, CODEC_MESSAGE_CONTENT, CODEC_PROVIDER_SOURCE, CODEC_TEXT,
    CONTENT_HASH_WINDOW_BYTES, StoredMessageVersion, decode_sequence, encode_sequence, get_content,
    load_message, put_content, put_json, put_text, read_verified_content_range, store_message,
};
pub use content_inventory::{
    CONTENT_HASH_WINDOW_REFERENCE, CodecSummary, ContentFault, ContentFaultKind,
    ContentInventoryAudit, ContentInventoryScope, ContentMetadata, ContentPoolCheck,
    ContentReferenceAction, ContentReferenceColumn, ContentRoots, ContentView, ContentVisitScope,
    ContentVisitStats, ContentVisitor, FRAMEWORK_WORKSPACE_CORE_CONTENT_REFERENCE_COLUMNS,
    FRAMEWORK_WORKSPACE_FULL_CONTENT_REFERENCE_COLUMNS, ForeignKeyCheck, ForeignKeyViolation,
    InventoryStats, MAX_INVENTORY_SAMPLES, ObservedContentReference, ReferenceColumnsCheck,
    VerifiedContent, VerifiedSnapshot, visit, visit_content,
};
pub use db::{DatabaseKind, SqliteDatabase};
pub use schema::{
    FORMAT_VERSION, FRAMEWORK_CORE_TABLE_COUNT, FRAMEWORK_TABLE_COUNT, SchemaScope,
    SqliteApplicationSchema, ensure_core_schema, ensure_journal_schema, ensure_schema,
};

pub use transcript::{
    SqliteTranscriptMessageRef, load_transcript_message_ref, store_transcript_message_ref,
};

/// SQLite driver re-export for framework crates that implement their own
/// stores on top of the shared persistence foundation.
pub use rusqlite;
