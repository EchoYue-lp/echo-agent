//! Database SQL tools
//!
//! Provides read-only queries through rusqlite and concrete SQLx drivers:
//! - sql_query: execute read-only SQL queries
//! - list_tables: list all tables in the database
//! - describe_table: view table structure

use base64::Engine;
use futures::future::BoxFuture;
use serde_json::Value;
use sha2::{Digest, Sha256};

mod drivers;
mod execute;
mod parameters;
mod sandbox;

pub use execute::SqlExecuteTool;
pub use sandbox::DatabaseSandboxTool;

use parameters::SqlParameter;

use echo_core::error::{Result, ToolError};
use echo_core::tools::artifact::{
    ToolOutputArtifactIdentity, ToolOutputArtifactRef, persist_tool_output,
};
use echo_core::tools::pagination::{PageInfo, PageRequest};
use echo_core::tools::permission::ToolPermission;
use echo_core::tools::{Tool, ToolParameters, ToolResult, ToolRiskLevel};

const DEFAULT_SQL_PAGE_ROWS: usize = 50;
const MAX_SQL_PAGE_ROWS: usize = 100;
const MAX_INLINE_COLUMN_CHARS: usize = 80;
const MAX_INLINE_CELL_CHARS: usize = 512;

// ── SQL Query (read-only) ─────────────────────────────────────────────────────────

pub struct SqlQueryTool;

impl Tool for SqlQueryTool {
    fn name(&self) -> &str {
        "sql_query"
    }

    fn permissions(&self) -> Vec<ToolPermission> {
        vec![ToolPermission::Network]
    }

    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::ReadOnly
    }

    fn description(&self) -> &str {
        "Execute read-only SQL queries (SELECT only). Supports SQLite, MySQL, PostgreSQL. \
         Connection URL format: sqlite://path.db, mysql://user:pass@host/db, postgresql://user:pass@host/db"
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "connection_url": {
                    "type": "string",
                    "description": "Database connection URL (sqlite:///path.db | mysql://user:pass@host/db | postgresql://user:pass@host/db)"
                },
                "parameters": parameters::schema(),
                "query": {
                    "type": "string",
                    "description": "SQL query to execute (only SELECT / SHOW / DESCRIBE / EXPLAIN allowed)"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_SQL_PAGE_ROWS,
                    "description": "Maximum rows per page (default 50)"
                },
                "cursor": {
                    "type": "string",
                    "description": "Opaque cursor from page.next_cursor; reuse only with identical parameters"
                }
            },
            "required": ["connection_url", "query"]
        })
    }

    fn execute_with_context<'a>(
        &'a self,
        parameters: ToolParameters,
        ctx: &'a echo_core::tools::ToolContext,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        Box::pin(async move {
            let conn_url = parameters
                .get("connection_url")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::MissingParameter("connection_url".to_string()))?;

            // Validate connection URL scheme
            validate_db_url(conn_url)?;

            let query = parameters
                .get("query")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::MissingParameter("query".to_string()))?;
            let page_request = match PageRequest::from_parameters(
                &parameters,
                DEFAULT_SQL_PAGE_ROWS,
                MAX_SQL_PAGE_ROWS,
            ) {
                Ok(request) => request,
                Err(error) => return Ok(ToolResult::invalid_arguments(error.to_string())),
            };

            if let Err(error) = validate_readonly_query(query, conn_url.starts_with("postgres")) {
                return Ok(ToolResult::error(error));
            }

            let bound = match parameters::parse(parameters.get("parameters")) {
                Ok(bound) => bound,
                Err(error) => return Ok(ToolResult::invalid_arguments(error.to_string())),
            };
            match execute_readonly_page_parameters(conn_url, query, &bound, &page_request, ctx)
                .await
            {
                Ok(data) => {
                    let full_data = serde_json::json!({
                        "columns": data.columns,
                        "rows": data.rows,
                        "page": &data.page_info,
                    });
                    sql_page_result(ctx, full_data, data.page_info)
                }
                Err(e) => Ok(ToolResult::error(format!(
                    "Query failed: {}",
                    redact_database_error(conn_url, &e.to_string())
                ))),
            }
        })
    }
}

/// Minimal token inspection for policy, never a SQL parser or an execution splitter.
/// Native prepare and read-only connections/transactions remain authoritative.
fn sql_words(
    query: &str,
    postgres_dollar_strings: bool,
) -> std::result::Result<Vec<String>, String> {
    let mut chars = query.chars().peekable();
    let mut words = Vec::new();
    while let Some(c) = chars.next() {
        if c == '-' && chars.peek() == Some(&'-') || c == '#' {
            if c == '-' {
                chars.next();
            }
            for c in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
        } else if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            if matches!(chars.peek(), Some('!' | '+')) {
                return Err(
                    "Executable SQL comment directives are not supported in this policy".into(),
                );
            }
            let mut depth = 1usize;
            while let Some(c) = chars.next() {
                if c == '/' && chars.peek() == Some(&'*') {
                    return Err("Nested SQL block comments are not supported by this policy".into());
                }
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    depth = depth.saturating_sub(1);
                }
                if depth == 0 {
                    break;
                }
            }
            if depth != 0 {
                return Err("Unterminated SQL comment".into());
            }
        } else if c == '$' && postgres_dollar_strings {
            let mut probe = chars.clone();
            let mut delimiter = String::from("$");
            let mut closed = false;
            for next in probe.by_ref() {
                if next == '$' {
                    delimiter.push(next);
                    closed = true;
                    break;
                }
                if delimiter == "$" && !next.is_ascii_alphabetic() && next != '_' {
                    break;
                }
                if !next.is_ascii_alphanumeric() && next != '_' {
                    break;
                }
                delimiter.push(next);
            }
            if closed {
                chars = probe;
                let remaining: String = chars.clone().collect();
                let end = remaining
                    .find(&delimiter)
                    .ok_or("Unterminated SQL dollar string")?;
                let prefix = remaining
                    .get(..end)
                    .ok_or("Invalid SQL dollar string boundary")?;
                for _ in 0..prefix
                    .chars()
                    .count()
                    .saturating_add(delimiter.chars().count())
                {
                    chars.next();
                }
            }
        } else if matches!(c, '\'' | '"' | '`' | '[') {
            let end = if c == '[' { ']' } else { c };
            let mut closed = false;
            let mut identifier = String::new();
            while let Some(next) = chars.next() {
                if next == '\\' {
                    if let Some(escaped) = chars.next() {
                        identifier.push(escaped);
                    }
                } else if next == end {
                    if chars.peek() == Some(&end) {
                        chars.next();
                        identifier.push(end);
                    } else {
                        closed = true;
                        break;
                    }
                } else {
                    identifier.push(next);
                }
            }
            if !closed {
                return Err("Unterminated SQL string or identifier".into());
            }
            let identifier = identifier.to_ascii_uppercase();
            if c != '\''
                && (restricted_read_function(&identifier)
                    || chars.clone().find(|c| !c.is_whitespace()) == Some('('))
            {
                words.push(format!("FUNCTION:{identifier}"));
            }
        } else if c.is_alphabetic() || c == '_' {
            let mut word = String::from(c);
            while chars
                .peek()
                .is_some_and(|c| c.is_alphanumeric() || *c == '_')
            {
                if let Some(c) = chars.next() {
                    word.push(c);
                }
            }
            let word = word.to_ascii_uppercase();
            if !words.is_empty() && chars.clone().find(|c| !c.is_whitespace()) == Some('(') {
                words.push(format!("FUNCTION:{word}"));
            } else {
                words.push(word);
            }
        }
    }
    Ok(words)
}

fn restricted_read_function(name: &str) -> bool {
    let name = name.strip_prefix("FUNCTION:").unwrap_or(name);
    name.starts_with("DBLINK")
        || matches!(
            name,
            "LOAD_FILE"
                | "LOAD_EXTENSION"
                | "LO_IMPORT"
                | "LO_EXPORT"
                | "PG_TERMINATE_BACKEND"
                | "PG_CANCEL_BACKEND"
                | "PG_RELOAD_CONF"
                | "PG_WRITE_FILE"
        )
}

fn readonly_statement_family(words: &[String]) -> bool {
    words.first().is_some_and(|word| {
        matches!(
            word.as_str(),
            "SELECT" | "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN" | "WITH"
        )
    })
}

fn validate_readonly_query(
    query: &str,
    postgres_dollar_strings: bool,
) -> std::result::Result<(), String> {
    let words = sql_words(query, postgres_dollar_strings)?;
    if !readonly_statement_family(&words) {
        return Err("Only read-only query statements are allowed".into());
    }
    const MUTATING: &[&str] = &[
        "INSERT",
        "UPDATE",
        "DELETE",
        "DROP",
        "ALTER",
        "CREATE",
        "TRUNCATE",
        "GRANT",
        "REVOKE",
        "REPLACE",
        "EXECUTE",
        "EXEC",
        "OUTFILE",
        "DUMPFILE",
        "LOAD_FILE",
        "DBLINK",
        "LO_IMPORT",
        "PG_TERMINATE_BACKEND",
        "PG_CANCEL_BACKEND",
        "PG_RELOAD_CONF",
        "COPY",
        "PRAGMA",
        "COMMIT",
        "ROLLBACK",
        "SET",
        "CALL",
        "DO",
    ];
    if words
        .iter()
        .any(|word| MUTATING.contains(&word.as_str()) || restricted_read_function(word))
    {
        return Err("Query contains an operation outside the read-only contract".into());
    }
    Ok(())
}

// ── List tables ───────────────────────────────────────────────────────────────────

pub struct ListTablesTool;

impl Tool for ListTablesTool {
    fn name(&self) -> &str {
        "list_tables"
    }

    fn permissions(&self) -> Vec<ToolPermission> {
        vec![ToolPermission::Network]
    }

    fn description(&self) -> &str {
        "List all tables in the database. Supports SQLite, MySQL, PostgreSQL."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "connection_url": {
                    "type": "string",
                    "description": "Database connection URL"
                }
            },
            "required": ["connection_url"]
        })
    }

    fn execute_with_context<'a>(
        &'a self,
        parameters: ToolParameters,
        ctx: &'a echo_core::tools::ToolContext,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        Box::pin(async move {
            let conn_url = parameters
                .get("connection_url")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::MissingParameter("connection_url".to_string()))?;

            // Validate connection URL scheme
            validate_db_url(conn_url)?;

            // Choose appropriate query based on database type
            let query = if conn_url.starts_with("sqlite") {
                "SELECT name AS table_name FROM sqlite_master WHERE type='table' ORDER BY name"
            } else if conn_url.starts_with("mysql") {
                "SELECT TABLE_NAME AS table_name FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME"
            } else {
                // PostgreSQL and others
                "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' ORDER BY table_name"
            };

            match execute_readonly_query(conn_url, query, ctx).await {
                Ok(data) => Ok(ToolResult::success_json(data.into_json())),
                Err(e) => Ok(ToolResult::error(format!(
                    "List tables failed: {}",
                    redact_database_error(conn_url, &e.to_string())
                ))),
            }
        })
    }
}

// ── Describe table structure ───────────────────────────────────────────────────────────────

pub struct DescribeTableTool;

impl Tool for DescribeTableTool {
    fn name(&self) -> &str {
        "describe_table"
    }

    fn permissions(&self) -> Vec<ToolPermission> {
        vec![ToolPermission::Network]
    }

    fn description(&self) -> &str {
        "View the structure of a specified table (column names, types, nullable). Supports SQLite, MySQL, PostgreSQL."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "connection_url": {
                    "type": "string",
                    "description": "Database connection URL"
                },
                "table_name": {
                    "type": "string",
                    "description": "Table name to view"
                }
            },
            "required": ["connection_url", "table_name"]
        })
    }

    fn execute_with_context<'a>(
        &'a self,
        parameters: ToolParameters,
        ctx: &'a echo_core::tools::ToolContext,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        Box::pin(async move {
            let conn_url = parameters
                .get("connection_url")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::MissingParameter("connection_url".to_string()))?;

            // Validate connection URL scheme
            validate_db_url(conn_url)?;

            let table_name = parameters
                .get("table_name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::MissingParameter("table_name".to_string()))?;

            // Validate table name: only allow alphanumeric, underscore, dot (for schema.table)
            if !table_name
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
            {
                return Ok(ToolResult::error(format!(
                    "Invalid table name '{}': only alphanumeric, underscore, and dot characters allowed",
                    table_name
                )));
            }

            // Choose appropriate query based on database type
            let query = if conn_url.starts_with("sqlite") {
                format!("PRAGMA table_info('{}')", table_name.replace('\'', "''"))
            } else if conn_url.starts_with("mysql") {
                format!(
                    "SELECT COLUMN_NAME, DATA_TYPE, IS_NULLABLE, COLUMN_DEFAULT \
                     FROM information_schema.COLUMNS \
                     WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{}' \
                     ORDER BY ORDINAL_POSITION",
                    table_name.replace('\'', "''")
                )
            } else {
                // PostgreSQL
                format!(
                    "SELECT column_name, data_type, is_nullable, column_default \
                     FROM information_schema.columns \
                     WHERE table_name = '{}' \
                     ORDER BY ordinal_position",
                    table_name.replace('\'', "''")
                )
            };

            match execute_readonly_query(conn_url, &query, ctx).await {
                Ok(data) => Ok(ToolResult::success_json(data.into_json())),
                Err(e) => Ok(ToolResult::error(format!(
                    "Describe table failed: {}",
                    redact_database_error(conn_url, &e.to_string())
                ))),
            }
        })
    }
}

// ── Helper ───────────────────────────────────────────────────────────────────

fn redact_database_error(url: &str, message: &str) -> String {
    let mut redacted = message.replace(url, "[database target]");
    if let Ok(parsed) = url::Url::parse(url) {
        for secret in [Some(parsed.username()), parsed.password()]
            .into_iter()
            .flatten()
            .filter(|value| !value.is_empty())
        {
            redacted = redacted.replace(secret, "[redacted]");
            if let Ok(decoded) = urlencoding::decode(secret) {
                redacted = redacted.replace(decoded.as_ref(), "[redacted]");
            }
        }
    }
    redacted
}

/// Validate database connection URL scheme using proper parsing.
///
/// Only allows `sqlite://`, `mysql://`, `postgresql://`, and `postgres://` schemes.
/// For SQLite, also validates that the path doesn't contain suspicious patterns.
fn validate_db_url(url_str: &str) -> Result<()> {
    let (scheme, path) = url_str
        .split_once("://")
        .ok_or_else(|| ToolError::InvalidParameter {
            name: "connection_url".to_string(),
            message: "Invalid URL format: missing '://'".to_string(),
        })?;

    match scheme {
        "sqlite" | "mysql" | "postgresql" | "postgres" => {}
        _ => {
            return Err(ToolError::InvalidParameter {
                name: "connection_url".to_string(),
                message: format!(
                    "Unsupported database scheme '{}'. Use sqlite://, mysql://, or postgresql://",
                    scheme
                ),
            }
            .into());
        }
    }

    // For SQLite, validate the path doesn't contain suspicious patterns
    if scheme == "sqlite" {
        // Strip leading slash for relative paths (sqlite:///path vs sqlite://:memory:)
        let path = path.strip_prefix('/').unwrap_or(path);
        if path.contains('\0') || path.contains('\n') || path.contains('\r') {
            return Err(ToolError::InvalidParameter {
                name: "connection_url".to_string(),
                message: "SQLite path contains invalid characters".to_string(),
            }
            .into());
        }
    }

    Ok(())
}

/// Execute a read-only query and return structured JSON.
///
/// Defense-in-depth: wraps non-SQLite queries in an explicit READ ONLY transaction,
/// so the database itself rejects any mutation attempt (not just our keyword filter).
struct DbRows {
    columns: Vec<String>,
    rows: Vec<Vec<serde_json::Value>>,
}

struct DbPage {
    columns: Vec<String>,
    rows: Vec<Vec<serde_json::Value>>,
    page_info: PageInfo,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SqlCursor {
    version: u8,
    fingerprint: String,
    offset: usize,
    limit: usize,
}

fn sql_query_fingerprint(conn_url: &str, query: &str, bound: &[SqlParameter]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(conn_url.as_bytes());
    hasher.update([0]);
    hasher.update(query.as_bytes());
    if !bound.is_empty() {
        hasher.update([0]);
        // The enum contains only JSON-representable values validated before admission.
        for value in bound {
            hasher.update(serde_json::to_vec(value).unwrap_or_default());
            hasher.update([0]);
        }
    }
    format!("{:x}", hasher.finalize())
}

fn decode_sql_cursor(
    request: &PageRequest,
    conn_url: &str,
    query: &str,
    bound: &[SqlParameter],
) -> Result<usize> {
    let Some(cursor) = request.cursor.as_deref() else {
        return Ok(0);
    };
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|error| ToolError::InvalidParameter {
            name: "cursor".to_string(),
            message: format!("invalid SQL cursor encoding: {error}"),
        })?;
    let decoded: SqlCursor =
        serde_json::from_slice(&bytes).map_err(|error| ToolError::InvalidParameter {
            name: "cursor".to_string(),
            message: format!("invalid SQL cursor payload: {error}"),
        })?;
    if decoded.version != 1
        || decoded.limit != request.limit
        || decoded.fingerprint != sql_query_fingerprint(conn_url, query, bound)
    {
        return Err(ToolError::InvalidParameter {
            name: "cursor".to_string(),
            message: "SQL cursor does not match this query and limit".to_string(),
        }
        .into());
    }
    Ok(decoded.offset)
}

fn encode_sql_cursor(cursor: &SqlCursor) -> Result<String> {
    let bytes = serde_json::to_vec(cursor).map_err(|error| ToolError::ExecutionFailed {
        tool: "sql_query".to_string(),
        message: format!("failed to encode SQL cursor: {error}"),
    })?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

#[cfg(test)]
async fn execute_readonly_page(
    conn_url: &str,
    query: &str,
    request: &PageRequest,
    ctx: &echo_core::tools::ToolContext,
) -> Result<DbPage> {
    execute_readonly_page_parameters(conn_url, query, &[], request, ctx).await
}

async fn execute_readonly_page_parameters(
    conn_url: &str,
    query: &str,
    bound: &[SqlParameter],
    request: &PageRequest,
    ctx: &echo_core::tools::ToolContext,
) -> Result<DbPage> {
    let offset = decode_sql_cursor(request, conn_url, query, bound)?;
    let rows = drivers::read_parameters(
        conn_url,
        query,
        bound,
        offset,
        Some(request.limit.saturating_add(1)),
        ctx,
    )
    .await?;
    build_db_page(rows, request, offset, conn_url, query, bound)
}

fn build_db_page(
    mut formatted: DbRows,
    request: &PageRequest,
    offset: usize,
    conn_url: &str,
    query: &str,
    bound: &[SqlParameter],
) -> Result<DbPage> {
    let has_more = formatted.rows.len() > request.limit;
    if has_more {
        formatted.rows.truncate(request.limit);
    }
    let next_offset = offset.saturating_add(formatted.rows.len());
    let next_cursor = if has_more {
        Some(encode_sql_cursor(&SqlCursor {
            version: 1,
            fingerprint: sql_query_fingerprint(conn_url, query, bound),
            offset: next_offset,
            limit: request.limit,
        })?)
    } else {
        None
    };
    Ok(DbPage {
        columns: formatted.columns,
        rows: formatted.rows,
        page_info: PageInfo {
            next_cursor,
            truncated: has_more,
            total_known: false,
            total: None,
            returned: next_offset.saturating_sub(offset),
        },
    })
}

impl DbRows {
    fn into_json(self) -> serde_json::Value {
        let total_rows = self.rows.len();
        serde_json::json!({
            "columns": self.columns,
            "rows": self.rows,
            "total_rows": total_rows,
        })
    }
}

async fn execute_readonly_query(
    conn_url: &str,
    query: &str,
    ctx: &echo_core::tools::ToolContext,
) -> Result<DbRows> {
    drivers::read(conn_url, query, 0, None, ctx).await
}

fn sql_page_result(
    ctx: &echo_core::tools::ToolContext,
    full_data: serde_json::Value,
    page_info: echo_core::tools::pagination::PageInfo,
) -> Result<ToolResult> {
    let full_output =
        serde_json::to_string(&full_data).map_err(|error| ToolError::ExecutionFailed {
            tool: "sql_query".to_string(),
            message: format!("Failed to serialize query page: {error}"),
        })?;
    let mut artifact_error = None;
    let artifact = match ctx.output_artifacts.clone() {
        Some(config) => match persist_tool_output(
            config,
            ToolOutputArtifactIdentity::from_context(ctx, "sql_query"),
            &full_output,
        ) {
            Ok(artifact) => artifact,
            Err(error) => {
                tracing::warn!(%error, "sql_query output artifact write failed");
                artifact_error = Some(error.to_string());
                None
            }
        },
        None => None,
    };

    let visible_data = if artifact.is_some() {
        project_sql_data(&full_data)
    } else {
        full_data
    };
    let mut result = ToolResult::success_json(visible_data);
    if let Some(artifact) = artifact {
        apply_sql_artifact(artifact, full_output.len(), &mut result);
    } else if let Some(error) = artifact_error {
        result
            .metadata
            .insert("artifact_status".to_string(), "write_failed".to_string());
        result.metadata.insert("artifact_error".to_string(), error);
    }
    page_info.apply_to(&mut result);
    Ok(result)
}

fn project_sql_data(data: &serde_json::Value) -> serde_json::Value {
    let columns = data
        .get("columns")
        .and_then(Value::as_array)
        .map(|columns| {
            columns
                .iter()
                .map(|column| match column.as_str() {
                    Some(column) => Value::String(char_preview(column, MAX_INLINE_COLUMN_CHARS)),
                    None => column.clone(),
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let rows = data
        .get("rows")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    Value::Array(
                        row.as_array()
                            .map(|cells| {
                                cells
                                    .iter()
                                    .map(|cell| match cell.as_str() {
                                        Some(cell) => {
                                            Value::String(char_preview(cell, MAX_INLINE_CELL_CHARS))
                                        }
                                        None => cell.clone(),
                                    })
                                    .collect()
                            })
                            .unwrap_or_default(),
                    )
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    serde_json::json!({
        "columns": columns,
        "rows": rows,
        "page": data.get("page").cloned().unwrap_or(Value::Null),
        "complete_page": "stored in artifact metadata",
    })
}

fn char_preview(value: &str, max_chars: usize) -> String {
    let mut preview: String = value.chars().take(max_chars).collect();
    if value.chars().count() > max_chars {
        preview.push_str("...");
    }
    preview
}

fn apply_sql_artifact(
    artifact: ToolOutputArtifactRef,
    original_bytes: usize,
    result: &mut ToolResult,
) {
    result.artifact = Some(artifact);
    result
        .metadata
        .insert("output_handling".to_string(), "spilled".to_string());
    result
        .metadata
        .insert("original_bytes".to_string(), original_bytes.to_string());
    result.metadata.insert(
        "returned_bytes".to_string(),
        result.output.len().to_string(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_core::error::ReactError;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};

    #[tokio::test]
    async fn parameterized_query_binds_values_and_cursor_identity() -> Result<()> {
        let directory = tempfile::tempdir().map_err(ReactError::from)?;
        let path = directory.path().join("parameters.sqlite");
        drop(rusqlite::Connection::open(&path).map_err(database_test_error)?);
        let mut parameters = ToolParameters::from([
            (
                "connection_url".into(),
                serde_json::json!(format!("sqlite://{}", path.display())),
            ),
            (
                "query".into(),
                serde_json::json!("SELECT ? AS value UNION ALL SELECT ?"),
            ),
            (
                "parameters".into(),
                serde_json::json!([
                    {"type":"text","value":"中文🙂'; DELETE FROM records;"},
                    {"type":"integer","value":9223372036854775807_i64}
                ]),
            ),
            ("limit".into(), serde_json::json!(1)),
        ]);
        let first = SqlQueryTool.execute(parameters.clone()).await?;
        assert!(first.success, "{}", first.output);
        let data = first
            .data
            .ok_or_else(|| ReactError::Other("query data missing".into()))?;
        assert_eq!(
            data["rows"][0][0],
            serde_json::json!("中文🙂'; DELETE FROM records;")
        );
        let cursor = data["page"]["next_cursor"].clone();
        assert!(cursor.is_string());
        parameters.insert("cursor".into(), cursor);
        let second = SqlQueryTool.execute(parameters.clone()).await?;
        assert!(second.success, "{}", second.output);
        assert_eq!(
            second
                .data
                .as_ref()
                .and_then(|v| v.get("rows"))
                .and_then(|v| v.get(0))
                .and_then(|v| v.get(0)),
            Some(&serde_json::json!(i64::MAX))
        );
        parameters.insert(
            "parameters".into(),
            serde_json::json!([{"type":"text","value":"different"},{"type":"integer","value":1}]),
        );
        assert!(!SqlQueryTool.execute(parameters).await?.success);
        Ok(())
    }

    #[tokio::test]
    async fn query_accepts_keyword_literals_and_comments_but_rejects_mutation() -> Result<()> {
        let directory = tempfile::tempdir().map_err(ReactError::from)?;
        let path = directory.path().join("readonly.sqlite");
        let connection = rusqlite::Connection::open(&path).map_err(database_test_error)?;
        connection
            .execute_batch("CREATE TABLE records(id INTEGER)")
            .map_err(database_test_error)?;
        drop(connection);
        for (query, success) in [
            ("/* UPDATE */ SELECT 'DROP; INSERT' AS \"DELETE\"", true),
            ("-- CREATE\n SELECT 7", true),
            (
                "WITH changed AS (DELETE FROM records RETURNING id) SELECT * FROM changed",
                false,
            ),
            ("SELECT 1; DELETE FROM records", false),
        ] {
            let result = SqlQueryTool
                .execute(ToolParameters::from([
                    (
                        "connection_url".into(),
                        serde_json::json!(format!("sqlite://{}", path.display())),
                    ),
                    ("query".into(), serde_json::json!(query)),
                ]))
                .await?;
            assert_eq!(result.success, success, "{query}: {}", result.output);
        }
        Ok(())
    }

    // Direct fixture calls use an empty context; public tool calls below carry
    // their actual invocation resources through the production implementation.
    async fn execute_readonly_query(url: &str, query: &str) -> Result<DbRows> {
        super::execute_readonly_query(url, query, &echo_core::tools::ToolContext::default()).await
    }

    async fn execute_readonly_page(url: &str, query: &str, page: &PageRequest) -> Result<DbPage> {
        super::execute_readonly_page(url, query, page, &echo_core::tools::ToolContext::default())
            .await
    }

    struct ReadBarrier {
        entered: tokio::sync::Notify,
        finished: tokio::sync::Notify,
        released: Mutex<bool>,
        condition: Condvar,
    }

    fn read_barriers() -> &'static Mutex<std::collections::HashMap<PathBuf, Arc<ReadBarrier>>> {
        static BARRIERS: OnceLock<Mutex<std::collections::HashMap<PathBuf, Arc<ReadBarrier>>>> =
            OnceLock::new();
        BARRIERS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
    }

    pub(super) struct ReadCompletion(Arc<ReadBarrier>);

    impl Drop for ReadCompletion {
        fn drop(&mut self) {
            self.0.finished.notify_one();
        }
    }

    pub(super) fn park_sqlite_operation(path: &Path) -> Result<Option<ReadCompletion>> {
        let barrier = read_barriers()
            .lock()
            .map_err(|_| ReactError::Other("read barrier registry poisoned".to_string()))?
            .get(path)
            .cloned();
        let Some(barrier) = barrier else {
            return Ok(None);
        };
        barrier.entered.notify_one();
        let release = barrier
            .released
            .lock()
            .map_err(|_| ReactError::Other("read barrier poisoned".to_string()))?;
        let _released = barrier
            .condition
            .wait_while(release, |ready| !*ready)
            .map_err(|_| ReactError::Other("read barrier wait poisoned".to_string()))?;
        drop(_released);
        Ok(Some(ReadCompletion(barrier)))
    }

    struct ReadRegistration {
        path: PathBuf,
        barrier: Arc<ReadBarrier>,
    }

    impl Drop for ReadRegistration {
        fn drop(&mut self) {
            if let Ok(mut ready) = self.barrier.released.lock() {
                *ready = true;
            }
            self.barrier.condition.notify_all();
            if let Ok(mut barriers) = read_barriers().lock() {
                barriers.remove(&self.path);
            }
        }
    }

    #[tokio::test]
    async fn sandbox_cleanup_waits_for_cancelled_call_physical_settlement() -> Result<()> {
        use echo_core::tools::{ToolContext, artifact::ToolOutputArtifactConfig};
        let directory = tempfile::tempdir().map_err(ReactError::from)?;
        let ctx = ToolContext {
            conversation_id: Some("lease-test".into()),
            run_id: Some("task".into()),
            output_artifacts: Some(ToolOutputArtifactConfig::new(
                directory.path().join("artifacts"),
                "task",
            )),
            ..Default::default()
        };
        let created = DatabaseSandboxTool
            .execute_with_context(
                ToolParameters::from([("action".into(), serde_json::json!("create"))]),
                &ctx,
            )
            .await?;
        assert!(created.success, "{created:?}");
        let created = created
            .data
            .ok_or_else(|| ReactError::Other("sandbox data missing".into()))?;
        let url = created
            .get("connection_url")
            .and_then(Value::as_str)
            .ok_or_else(|| ReactError::Other("sandbox URL missing".into()))?
            .to_string();
        let path = drivers::sqlite_target(&url)?.path;
        let id = created
            .get("sandbox_id")
            .cloned()
            .ok_or_else(|| ReactError::Other("sandbox identity missing".into()))?;
        let barrier = Arc::new(ReadBarrier {
            entered: tokio::sync::Notify::new(),
            finished: tokio::sync::Notify::new(),
            released: Mutex::new(false),
            condition: Condvar::new(),
        });
        read_barriers()
            .lock()
            .map_err(|_| ReactError::Other("barrier lock".into()))?
            .insert(path.clone(), barrier.clone());
        let registration = ReadRegistration {
            path: path.clone(),
            barrier: barrier.clone(),
        };
        let read_ctx = ctx.clone();
        let query_url = url.clone();
        let read = tokio::spawn(async move {
            SqlQueryTool
                .execute_with_context(
                    ToolParameters::from([
                        ("connection_url".into(), serde_json::json!(query_url)),
                        ("query".into(), serde_json::json!("SELECT 1")),
                    ]),
                    &read_ctx,
                )
                .await
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            barrier.entered.notified(),
        )
        .await
        .map_err(|e| ReactError::Other(e.to_string()))?;
        read.abort();
        let mut cleanup = tokio::spawn(async move {
            DatabaseSandboxTool
                .execute_with_context(
                    ToolParameters::from([
                        ("action".into(), serde_json::json!("cleanup")),
                        ("sandbox_id".into(), id),
                    ]),
                    &ctx,
                )
                .await
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut cleanup)
                .await
                .is_err()
        );
        assert!(path.exists());
        drop(registration);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), cleanup)
            .await
            .map_err(|e| ReactError::Other(e.to_string()))?
            .map_err(|e| ReactError::Other(e.to_string()))??;
        assert!(result.success, "{result:?}");
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_review_regression_url_options() -> Result<()> {
        for url in [
            "sqlite://?mode=memory",
            "sqlite://?mode=memory&cache=private",
            "sqlite://:memory:?cache=shared",
            "sqlite://?%6dode=memory",
        ] {
            let result = execute_readonly_query(url, "SELECT 1 AS value").await?;
            assert_eq!(result.rows, vec![vec![serde_json::json!(1)]]);
        }
        let directory = tempfile::tempdir().map_err(ReactError::from)?;
        let path = directory.path().join("查询 ?# .sqlite");
        drop(rusqlite::Connection::open(&path).map_err(database_test_error)?);
        let encoded = urlencoding::encode(&path.to_string_lossy()).into_owned();
        let vfs = if cfg!(windows) { "win32" } else { "unix" };
        let url = format!("sqlite://{encoded}?immutable=true&vfs={vfs}&cache=private");
        let result = execute_readonly_query(&url, "SELECT 1 AS value").await?;
        assert_eq!(result.rows, vec![vec![serde_json::json!(1)]]);
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_review_regression_owner_retains_resource_guards() -> Result<()> {
        use echo_core::tools::{InvocationResourceGuard, ToolContext};
        use std::sync::atomic::{AtomicBool, Ordering};
        struct ResourceProbe(Arc<AtomicBool>, Arc<tokio::sync::Notify>);
        impl Drop for ResourceProbe {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
                self.1.notify_one();
            }
        }
        for tool in [
            Box::new(SqlQueryTool) as Box<dyn Tool>,
            Box::new(ListTablesTool),
            Box::new(DescribeTableTool),
            Box::new(SqlExecuteTool),
        ] {
            let directory = tempfile::tempdir().map_err(ReactError::from)?;
            let path = directory.path().join("lease.sqlite");
            let connection = rusqlite::Connection::open(&path).map_err(database_test_error)?;
            connection
                .execute_batch("CREATE TABLE samples(id INTEGER)")
                .map_err(database_test_error)?;
            drop(connection);
            let barrier = Arc::new(ReadBarrier {
                entered: tokio::sync::Notify::new(),
                finished: tokio::sync::Notify::new(),
                released: Mutex::new(false),
                condition: Condvar::new(),
            });
            read_barriers()
                .lock()
                .map_err(|_| ReactError::Other("read barrier registry poisoned".into()))?
                .insert(path.clone(), barrier.clone());
            let registration = ReadRegistration {
                path: path.clone(),
                barrier: barrier.clone(),
            };
            let dropped = Arc::new(AtomicBool::new(false));
            let drop_notice = Arc::new(tokio::sync::Notify::new());
            let context = ToolContext {
                resource_guards: vec![InvocationResourceGuard::new(ResourceProbe(
                    dropped.clone(),
                    drop_notice.clone(),
                ))],
                ..ToolContext::default()
            };
            let parameters = ToolParameters::from([
                (
                    "connection_url".into(),
                    serde_json::json!(format!("sqlite://{}", path.display())),
                ),
                ("query".into(), serde_json::json!("SELECT 1")),
                (
                    "statements".into(),
                    serde_json::json!([{ "sql":"INSERT INTO samples VALUES(1)" }]),
                ),
                ("table_name".into(), serde_json::json!("samples")),
            ]);
            let name = tool.name().to_string();
            let caller =
                tokio::spawn(async move { tool.execute_with_context(parameters, &context).await });
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                barrier.entered.notified(),
            )
            .await
            .map_err(|error| ReactError::Other(error.to_string()))?;
            caller.abort();
            let _cancelled = caller.await;
            let retained = !dropped.load(Ordering::SeqCst);
            *barrier
                .released
                .lock()
                .map_err(|_| ReactError::Other("read barrier poisoned".into()))? = true;
            barrier.condition.notify_all();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                barrier.finished.notified(),
            )
            .await
            .map_err(|error| ReactError::Other(error.to_string()))?;
            if !dropped.load(Ordering::SeqCst) {
                tokio::time::timeout(std::time::Duration::from_secs(5), drop_notice.notified())
                    .await
                    .map_err(|error| ReactError::Other(error.to_string()))?;
            }
            drop(registration);
            if name == "sql_execute" {
                let connection = rusqlite::Connection::open(&path).map_err(database_test_error)?;
                let committed: i64 = connection
                    .query_row("SELECT COUNT(*) FROM samples", [], |row| row.get(0))
                    .map_err(database_test_error)?;
                assert_eq!(
                    committed, 1,
                    "physical write must settle after the caller is dropped"
                );
            }
            assert!(
                retained,
                "{name}: invocation resource released before physical operation settled"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_describe_preserves_pragma_values_and_database_bytes() -> Result<()> {
        let directory = tempfile::tempdir().map_err(ReactError::from)?;
        let database = directory.path().join("schema.sqlite");
        let url = format!("sqlite://{}?mode=rwc", database.display());
        let connection = rusqlite::Connection::open(&database).map_err(database_test_error)?;
        connection.execute_batch(
            "CREATE TABLE records (id INTEGER PRIMARY KEY, label TEXT NOT NULL, quantity INTEGER DEFAULT 7, note TEXT)",
        ).map_err(database_test_error)?;
        drop(connection);
        let before = std::fs::read(&database).map_err(ReactError::from)?;
        let parameters = ToolParameters::from([
            ("connection_url".to_string(), serde_json::json!(url)),
            ("table_name".to_string(), serde_json::json!("records")),
        ]);
        let result = DescribeTableTool.execute(parameters).await?;
        assert!(result.success, "{}", result.output);
        let data: Value = serde_json::from_str(&result.output)
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert_eq!(
            data,
            serde_json::json!({
                "columns": ["cid", "name", "type", "notnull", "dflt_value", "pk"],
                "rows": [
                    [0, "id", "INTEGER", 0, null, 1],
                    [1, "label", "TEXT", 1, null, 0],
                    [2, "quantity", "INTEGER", 0, "7", 0],
                    [3, "note", "TEXT", 0, null, 0],
                ],
                "total_rows": 4,
            })
        );
        assert_eq!(before, std::fs::read(&database).map_err(ReactError::from)?);
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_expression_cells_use_each_rows_runtime_type() -> Result<()> {
        let directory = tempfile::tempdir().map_err(ReactError::from)?;
        let url = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("dynamic.sqlite").display()
        );
        let connection = rusqlite::Connection::open(directory.path().join("dynamic.sqlite"))
            .map_err(database_test_error)?;
        drop(connection);
        let query = "SELECT NULL AS changing UNION ALL SELECT 9223372036854775807 UNION ALL SELECT -9223372036854775808 UNION ALL SELECT 1.25 UNION ALL SELECT '中文🙂' UNION ALL SELECT X'00FF'";
        let data = execute_readonly_query(&url, query).await?;
        assert_eq!(data.columns, vec!["changing"]);
        assert_eq!(
            data.rows,
            vec![
                vec![Value::Null],
                vec![serde_json::json!(i64::MAX)],
                vec![serde_json::json!(i64::MIN)],
                vec![serde_json::json!(1.25)],
                vec![serde_json::json!("中文🙂")],
                vec![serde_json::json!({"type":"binary", "encoding":"base64", "data":"AP8="})],
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn database_json_reports_missing_cells_instead_of_default_null() -> Result<()> {
        let connection = rusqlite::Connection::open_in_memory().map_err(database_test_error)?;
        let mut statement = connection
            .prepare("SELECT NULL AS cell")
            .map_err(database_test_error)?;
        let mut rows = statement.query([]).map_err(database_test_error)?;
        let row = rows
            .next()
            .map_err(database_test_error)?
            .ok_or_else(|| ReactError::Other("missing test row".to_string()))?;
        // The concrete driver must report a missing cell, not invent SQL NULL.
        let error = drivers::decode_sqlite_cell(row, 1, "cell")
            .err()
            .ok_or_else(|| {
                ReactError::Other("missing SQLite cell must fail decoding".to_string())
            })?;
        assert!(
            matches!(&error, ReactError::Tool(inner) if matches!(inner.as_ref(), ToolError::ExecutionFailed { .. }))
        );
        assert!(error.to_string().contains("cell"));
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_non_finite_number_is_an_explicit_decode_error() -> Result<()> {
        let directory = tempfile::tempdir().map_err(ReactError::from)?;
        let url = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("infinity.sqlite").display()
        );
        let connection = rusqlite::Connection::open(directory.path().join("infinity.sqlite"))
            .map_err(database_test_error)?;
        drop(connection);
        let error = execute_readonly_query(&url, "SELECT 1e999 AS overflowing")
            .await
            .err()
            .ok_or_else(|| {
                ReactError::Other("infinite number must not become JSON null".to_string())
            })?;
        assert!(
            matches!(&error, ReactError::Tool(inner) if matches!(inner.as_ref(), ToolError::ExecutionFailed { .. }))
        );
        assert!(error.to_string().contains("overflowing"));
        Ok(())
    }

    fn database_test_error(error: rusqlite::Error) -> ToolError {
        ToolError::ExecutionFailed {
            tool: "database-test".to_string(),
            message: error.to_string(),
        }
    }

    #[tokio::test]
    async fn sqlite_page_is_bounded_and_preserves_typed_cells() -> Result<()> {
        let directory = tempfile::tempdir().map_err(ReactError::from)?;
        let database = directory.path().join("typed.sqlite");
        let url = format!("sqlite://{}?mode=rwc", database.display());
        let connection = rusqlite::Connection::open(&database).map_err(database_test_error)?;
        connection.execute_batch(
            "CREATE TABLE samples (id INTEGER, flag INTEGER, score REAL, label TEXT, payload BLOB, optional INTEGER)",
        ).map_err(database_test_error)?;
        for id in 1_i64..=5_i64 {
            connection.execute(
                "INSERT INTO samples (id, flag, score, label, payload, optional) VALUES (?, ?, ?, ?, ?, ?)",
                rusqlite::params![
                    id,
                    id % 2 == 0,
                    id as f64 + 0.5,
                    format!("row-{id}"),
                    vec![u8::try_from(id).unwrap_or_default(), 255],
                    (id != 1).then_some(id),
                ],
            ).map_err(database_test_error)?;
        }
        drop(connection);

        let first_request = PageRequest {
            limit: 2,
            cursor: None,
        };
        let first = execute_readonly_page(
            &url,
            "SELECT id, flag, score, label, payload, optional FROM samples ORDER BY id",
            &first_request,
        )
        .await?;
        assert_eq!(first.rows.len(), 2);
        assert_eq!(
            first.rows.first().and_then(|row| row.first()),
            Some(&serde_json::json!(1))
        );
        assert_eq!(
            first.rows.first().and_then(|row| row.get(5)),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(
            first
                .rows
                .first()
                .and_then(|row| row.get(4))
                .and_then(|value| value.get("encoding")),
            Some(&serde_json::json!("base64"))
        );
        let cursor = first.page_info.next_cursor.ok_or_else(|| {
            ReactError::Other("first SQL page did not return a cursor".to_string())
        })?;

        let second = execute_readonly_page(
            &url,
            "SELECT id, flag, score, label, payload, optional FROM samples ORDER BY id",
            &PageRequest {
                limit: 2,
                cursor: Some(cursor),
            },
        )
        .await?;
        assert_eq!(second.rows.len(), 2);
        assert_eq!(
            second.rows.first().and_then(|row| row.first()),
            Some(&serde_json::json!(3))
        );
        assert!(second.page_info.next_cursor.is_some());
        assert!(!second.page_info.total_known);
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_page_does_not_decode_the_unreturned_lookahead() -> Result<()> {
        let directory = tempfile::tempdir().map_err(ReactError::from)?;
        let path = directory.path().join("lookahead.sqlite");
        let connection = rusqlite::Connection::open(&path).map_err(database_test_error)?;
        drop(connection);
        let page = execute_readonly_page(
            &format!("sqlite://{}", path.display()),
            "SELECT 1 AS value UNION ALL SELECT 1e999",
            &PageRequest {
                limit: 1,
                cursor: None,
            },
        )
        .await?;
        assert_eq!(page.rows, vec![vec![serde_json::json!(1)]]);
        assert!(page.page_info.next_cursor.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_query_never_creates_a_missing_user_database() -> Result<()> {
        let directory = tempfile::tempdir().map_err(ReactError::from)?;
        let path = directory.path().join("missing.sqlite");
        let url = format!("sqlite://{}?mode=rwc", path.display());
        assert!(execute_readonly_query(&url, "SELECT 1").await.is_err());
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_driver_rejects_mutation_even_without_keyword_filter() -> Result<()> {
        let directory = tempfile::tempdir().map_err(ReactError::from)?;
        let path = directory.path().join("readonly.sqlite");
        let connection = rusqlite::Connection::open(&path).map_err(database_test_error)?;
        connection
            .execute_batch("CREATE TABLE samples (id INTEGER); INSERT INTO samples VALUES (1)")
            .map_err(database_test_error)?;
        drop(connection);
        let before = std::fs::read(&path).map_err(ReactError::from)?;
        let url = format!("sqlite://{}", path.display());
        assert!(
            execute_readonly_query(&url, "DELETE FROM samples")
                .await
                .is_err()
        );
        assert_eq!(before, std::fs::read(&path).map_err(ReactError::from)?);
        Ok(())
    }

    #[test]
    fn writable_sql_never_qualifies_as_read_only() {
        use echo_core::tools::Tool;

        assert_eq!(SqlQueryTool.risk_level(), ToolRiskLevel::ReadOnly);
        assert!(validate_readonly_query("SELECT * FROM samples", true).is_ok());
        assert!(validate_readonly_query("UPDATE samples SET flag = true", true).is_err());
        assert!(
            validate_readonly_query(
                "WITH changed AS (DELETE FROM samples RETURNING id) SELECT * FROM changed",
                true
            )
            .is_err()
        );
    }

    #[test]
    fn readonly_policy_distinguishes_literals_from_external_effect_functions() {
        for query in [
            "SELECT 'dblink_exec' AS label",
            "SELECT $$DROP TABLE x$$ AS label",
            "SELECT $tag$UPDATE x$tag$ AS label",
            "SELECT REPLACE('create','c','C')",
        ] {
            assert!(validate_readonly_query(query, true).is_ok(), "{query}");
        }
        for query in [
            "SELECT dblink_exec('target','DELETE FROM x')",
            "SELECT dblink_exec /* comment */ ('target','SELECT 1')",
            "SELECT \"dblink_exec\" /* comment */ ('target','SELECT 1')",
            "SELECT public.\"dblink_exec\"('target','DELETE FROM x')",
            "SELECT \"pg_terminate_backend\"(1)",
            "SELECT load_extension('plugin')",
        ] {
            assert!(validate_readonly_query(query, true).is_err(), "{query}");
        }
    }

    #[test]
    fn readonly_mysql_dollar_identifiers_do_not_hide_mutations() {
        assert!(validate_readonly_query("SELECT $x$ FROM records", false).is_ok());
        assert!(
            validate_readonly_query(
                "SELECT $x$ FROM records INTO OUTFILE '/task/export.txt' /* $x$ */",
                false
            )
            .is_err()
        );
        assert!(validate_readonly_query("SELECT $x$DROP TABLE records$x$ AS label", true).is_ok());
    }

    #[test]
    fn readonly_policy_rejects_ambiguous_nested_comments() {
        assert!(
            validate_readonly_query(
                "SELECT 1 /* outer /* inner */ INTO OUTFILE '/task-owned/export.txt' -- */",
                true
            )
            .is_err()
        );
    }

    async fn assert_live_driver_contract(environment: &str) -> Result<()> {
        let url = std::env::var(environment).map_err(|_| {
            ReactError::Other(format!("isolated test target {environment} is required"))
        })?;
        let result = SqlQueryTool
            .execute_with_context(
                ToolParameters::from([
                    ("connection_url".to_string(), serde_json::json!(url)),
                    (
                        "query".to_string(),
                        serde_json::json!("SELECT id, label FROM driver_contract ORDER BY id"),
                    ),
                    ("limit".to_string(), serde_json::json!(1)),
                ]),
                &echo_core::tools::ToolContext::default(),
            )
            .await?;
        assert!(result.success, "{}", result.output);
        // Paginated output includes the existing model-visible [page] trailer;
        // the structured data field is the original JSON contract.
        let data = result
            .data
            .as_ref()
            .ok_or_else(|| ReactError::Other("query omitted structured data".to_string()))?;
        assert_eq!(data.get("rows"), Some(&serde_json::json!([[1, "中文🙂"]])));
        assert!(
            data.pointer("/page/next_cursor")
                .is_some_and(Value::is_string)
        );
        let tables = ListTablesTool
            .execute(ToolParameters::from([(
                "connection_url".to_string(),
                serde_json::json!(url),
            )]))
            .await?;
        assert!(tables.success, "{}", tables.output);
        assert!(tables.output.contains("driver_contract"));
        let description = DescribeTableTool
            .execute(ToolParameters::from([
                ("connection_url".to_string(), serde_json::json!(url)),
                (
                    "table_name".to_string(),
                    serde_json::json!("driver_contract"),
                ),
            ]))
            .await?;
        assert!(description.success, "{}", description.output);
        assert!(description.output.contains("label"));
        // MySQL DDL can implicitly end a read-only transaction. The shared
        // query path must reject it before it reaches the native connection.
        let error = execute_readonly_query(&url, "CREATE TABLE mutation_must_fail (id INTEGER)")
            .await
            .err()
            .ok_or_else(|| ReactError::Other("read-only transaction accepted DDL".to_string()))?;
        assert!(
            error
                .to_string()
                .to_lowercase()
                .replace('-', " ")
                .contains("read only"),
            "{error}"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires an explicitly supplied isolated MySQL test database"]
    async fn mysql_concrete_driver_contract() -> Result<()> {
        assert_live_driver_contract("ECHO_DATABASE_TEST_MYSQL_URL").await
    }

    #[tokio::test]
    #[ignore = "requires an explicitly supplied isolated PostgreSQL test database"]
    async fn postgres_concrete_driver_contract() -> Result<()> {
        assert_live_driver_contract("ECHO_DATABASE_TEST_POSTGRES_URL").await
    }
}
