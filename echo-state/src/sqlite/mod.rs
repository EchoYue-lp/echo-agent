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
pub mod execution;
mod schema;
pub mod tool_execution;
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
pub use execution::{EXECUTION_DDL, SqliteExecutionStore, ensure_execution_schema};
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

/// 宿主编译时选定的表名。只有静态标识符参与 SQL 模板，行值仍由参数绑定。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SqliteTableName(&'static str);

impl SqliteTableName {
    /// 绑定表名，不接受 SQL 片段。特殊字符在输出时以 SQLite 标识符规则转义。
    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }

    /// 仅在静态 DDL 或查询常量中按完整标识符绑定，避免前缀冲突和级联替换。
    pub fn bind(template: &'static str, names: &[(&'static str, Self)]) -> String {
        use std::fmt::Write;
        let mut sql = String::with_capacity(template.len());
        let mut remaining = template;
        while let Some((start, _)) = remaining.match_indices("echo_agent_").next() {
            let (prefix, tail) = remaining.split_at(start);
            sql.push_str(prefix);
            let end = tail
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(tail.len());
            let (token, rest) = tail.split_at(end);
            if let Some((_, name)) = names.iter().find(|(symbol, _)| *symbol == token) {
                let _ = write!(sql, "{name}");
            } else {
                sql.push_str(token);
            }
            remaining = rest;
        }
        sql.push_str(remaining);
        sql
    }
}

impl std::fmt::Display for SqliteTableName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self
            .0
            .starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && self
                .0
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            f.write_str(self.0)
        } else {
            write!(f, "\"{}\"", self.0.replace('"', "\"\""))
        }
    }
}
