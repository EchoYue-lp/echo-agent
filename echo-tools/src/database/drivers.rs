//! Concrete database adapters. SQLx's optional SQLite driver must not enter
//! this graph: all SQLite consumers share the same rusqlite native binding.

use std::path::PathBuf;
use std::sync::Mutex;

use base64::Engine;
use echo_core::error::{Result, ToolError};
use echo_core::utils::blocking::{
    BlockingFileOperationKey, BlockingFileOperationScope, run_keyed_file_operation,
};
use futures::StreamExt;
use rusqlite::{Connection, OpenFlags, types::ValueRef as SqliteValueRef};
use serde_json::Value;
use sqlx::{Column, Row, TypeInfo, ValueRef};

use super::{DbRows, SqlParameter};

fn database_error(message: impl Into<String>) -> echo_core::error::ReactError {
    ToolError::ExecutionFailed {
        tool: "database".to_string(),
        message: message.into(),
    }
    .into()
}

/// Paged calls reserve the last `take` slot for an unmaterialized lookahead.
/// The page builder removes that sentinel before returning the visible rows.
pub(super) async fn read(
    connection_url: &str,
    query: &str,
    offset: usize,
    take: Option<usize>,
    context: &echo_core::tools::ToolContext,
) -> Result<DbRows> {
    read_parameters(connection_url, query, &[], offset, take, context).await
}

pub(super) async fn read_parameters(
    connection_url: &str,
    query: &str,
    parameters: &[SqlParameter],
    offset: usize,
    take: Option<usize>,
    context: &echo_core::tools::ToolContext,
) -> Result<DbRows> {
    super::validate_db_url(connection_url)?;
    if connection_url.starts_with("sqlite://") {
        let guards = context.resource_guards.clone();
        let target = sqlite_target(connection_url)?;
        let identity = if target.memory {
            PathBuf::from(std::path::MAIN_SEPARATOR_STR)
        } else {
            tokio::fs::canonicalize(&target.path)
                .await
                .map_err(|error| database_error(format!("Cannot open SQLite target: {error}")))?
        };
        let lease = super::sandbox::lease_target(&identity, context).await?;
        let key = BlockingFileOperationKey::new(
            "database-sqlite",
            identity,
            BlockingFileOperationScope::Entity("connection".to_string()),
        );
        let query = query.to_string();
        let parameters = parameters.to_vec();
        // The original blocking owner retains the connection and operation
        // until settlement even when the caller drops its result receiver.
        run_keyed_file_operation(key, move || {
            let _resource_guards = guards;
            let _sandbox_lease = lease;
            #[cfg(test)]
            let _read_completion = super::tests::park_sqlite_operation(&target.path)?;
            read_sqlite(target, &query, &parameters, offset, take)
        })
        .await
        .map_err(|error| database_error(error.to_string()))?
    } else if connection_url.starts_with("mysql://") {
        read_mysql(connection_url, query, parameters, offset, take).await
    } else {
        read_postgres(connection_url, query, parameters, offset, take).await
    }
}

pub(super) struct SqliteTarget {
    pub(super) path: PathBuf,
    uri: String,
    pub(super) memory: bool,
    requested_readonly: bool,
    shared_cache: bool,
    vfs: Option<String>,
}

pub(super) fn sqlite_target(connection_url: &str) -> Result<SqliteTarget> {
    let value = connection_url
        .strip_prefix("sqlite://")
        .ok_or_else(|| database_error("Invalid SQLite URL"))?;
    let (path, options) = value.split_once('?').unwrap_or((value, ""));
    let path = urlencoding::decode(path)
        .map_err(|error| database_error(format!("Invalid SQLite path encoding: {error}")))?;
    let path = path
        .strip_prefix("file://localhost/")
        .map(|path| format!("/{path}"))
        .unwrap_or_else(|| path.strip_prefix("file:").unwrap_or(&path).to_string());
    let mut memory = path == ":memory:";
    let mut shared_cache = memory;
    let mut immutable = false;
    let mut requested_readonly = false;
    let mut vfs = None;
    for (name, value) in url::form_urlencoded::parse(options.as_bytes()) {
        match (name.as_ref(), value.as_ref()) {
            // Query tools never create a missing user file, even if the URL
            // historically requested rwc. Creation belongs to explicit writes.
            ("mode", "ro") => requested_readonly = true,
            ("mode", "rw" | "rwc") => {}
            ("mode", "memory") => {
                memory = true;
                shared_cache = true;
            }
            ("cache", "shared") => shared_cache = true,
            ("cache", "private") => shared_cache = false,
            ("immutable", "true" | "1") => immutable = true,
            ("immutable", "false" | "0") => immutable = false,
            ("vfs", value) => vfs = Some(value.to_string()),
            _ => {
                return Err(database_error(format!(
                    "Unsupported SQLite query connection option: {name}"
                )));
            }
        }
    }
    if path.is_empty() && !memory {
        return Err(database_error("SQLite target path is empty"));
    }
    // SQLx gives unnamed memory databases a distinct per-connection identity.
    // Keep that isolation while preserving explicitly named shared memory URLs.
    let path = if memory && (path.is_empty() || path == ":memory:") {
        static MEMORY_IDS: Mutex<u64> = Mutex::new(0);
        let mut previous = MEMORY_IDS
            .lock()
            .map_err(|_| database_error("SQLite memory identity lock poisoned"))?;
        let id = previous
            .checked_add(1)
            .ok_or_else(|| database_error("SQLite memory identity space exhausted"))?;
        *previous = id;
        format!("echo-database-memory-{id}")
    } else {
        path
    };
    let uri = format!(
        "file:{}?mode={}&cache={}&immutable={}",
        urlencoding::encode(&path),
        if memory { "memory" } else { "ro" },
        if shared_cache { "shared" } else { "private" },
        if immutable { "1" } else { "0" },
    );
    Ok(SqliteTarget {
        path: PathBuf::from(path),
        uri,
        memory,
        shared_cache,
        requested_readonly: requested_readonly || immutable,
        vfs,
    })
}

pub(super) fn sqlite_error(error: rusqlite::Error) -> echo_core::error::ReactError {
    database_error(error.to_string())
}

impl SqliteTarget {
    pub(super) fn open(&self, write: bool) -> Result<Connection> {
        if write && self.requested_readonly {
            return Err(database_error("SQLite URL requires read-only access"));
        }
        let access = if self.memory {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        } else if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let cache = if self.shared_cache {
            OpenFlags::SQLITE_OPEN_SHARED_CACHE
        } else {
            OpenFlags::SQLITE_OPEN_PRIVATE_CACHE
        };
        let flags = access | cache | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let uri = if write && !self.memory {
            self.uri.replace("?mode=ro&", "?mode=rw&")
        } else {
            self.uri.clone()
        };
        match self.vfs.as_deref() {
            Some(vfs) => Connection::open_with_flags_and_vfs(&uri, flags, vfs),
            None => Connection::open_with_flags(&uri, flags),
        }
        .map_err(sqlite_error)
    }
}

fn read_sqlite(
    target: SqliteTarget,
    query: &str,
    parameters: &[SqlParameter],
    offset: usize,
    take: Option<usize>,
) -> Result<DbRows> {
    let connection = target.open(false)?;
    connection
        .pragma_update(None, "query_only", true)
        .map_err(|error| database_error(format!("Cannot set SQLite query-only mode: {error}")))?;
    let mut statement = connection
        .prepare(query)
        .map_err(|error| database_error(format!("SQLite query preparation failed: {error}")))?;
    if !statement.readonly() {
        return Err(database_error("SQLite query is not read-only"));
    }
    let columns: Vec<String> = statement.column_names().map(String::from).collect();
    let parameters = parameters
        .iter()
        .map(SqlParameter::sqlite)
        .collect::<Result<Vec<_>>>()?;
    let mut cursor = statement
        .query(rusqlite::params_from_iter(parameters))
        .map_err(|error| database_error(format!("SQLite query failed: {error}")))?;
    let mut result = DbRows {
        columns: Vec::new(),
        rows: Vec::new(),
    };
    let mut seen = 0usize;
    while let Some(row) = cursor
        .next()
        .map_err(|error| database_error(format!("SQLite row read failed: {error}")))?
    {
        if seen < offset {
            seen = seen.saturating_add(1);
            continue;
        }
        if take.is_some_and(|limit| result.rows.len() >= limit) {
            break;
        }
        if take.is_some_and(|limit| result.rows.len().saturating_add(1) == limit) {
            result.rows.push(Vec::new());
            break;
        }
        let values = columns
            .iter()
            .enumerate()
            .map(|(index, name)| decode_sqlite_cell(row, index, name))
            .collect::<Result<Vec<_>>>()?;
        result.rows.push(values);
    }
    if !result.rows.is_empty() {
        result.columns = columns;
    }
    Ok(result)
}

pub(super) fn decode_sqlite_cell(
    row: &rusqlite::Row<'_>,
    index: usize,
    name: &str,
) -> Result<Value> {
    let value = row
        .get_ref(index)
        .map_err(|error| database_error(format!("Failed to inspect column '{name}': {error}")))?;
    match value {
        SqliteValueRef::Null => Ok(Value::Null),
        SqliteValueRef::Integer(value) => Ok(serde_json::json!(value)),
        SqliteValueRef::Real(value) => finite_number(value, name),
        SqliteValueRef::Text(bytes) => std::str::from_utf8(bytes)
            .map(|value| Value::String(value.to_string()))
            .map_err(|error| database_error(format!("Invalid text in column '{name}': {error}"))),
        SqliteValueRef::Blob(bytes) => Ok(binary_value(bytes)),
    }
}

fn finite_number(value: f64, name: &str) -> Result<Value> {
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .ok_or_else(|| {
            database_error(format!(
                "Failed to decode column '{name}': non-finite number cannot be represented in JSON"
            ))
        })
}

fn binary_value(bytes: &[u8]) -> Value {
    serde_json::json!({
        "type": "binary",
        "encoding": "base64",
        "data": base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

// Keep one row/result implementation while instantiating native SQLx types.
// In particular, no AnyPool/AnyRow feature can reintroduce sqlx-sqlite.
macro_rules! remote_decoder {
    ($function:ident, $row:ty) => {
        fn $function(row: &$row, index: usize, name: &str) -> Result<Value> {
            let raw = row.try_get_raw(index).map_err(|error| {
                database_error(format!("Failed to inspect column '{name}': {error}"))
            })?;
            if raw.is_null() {
                return Ok(Value::Null);
            }
            let info = raw.type_info();
            let kind = info.name();
            let error = |error: sqlx::Error| {
                database_error(format!(
                    "Failed to decode column '{name}' as {kind}: {error}"
                ))
            };
            match kind {
                "BOOL" | "BOOLEAN" => row
                    .try_get::<bool, _>(index)
                    .map(Value::Bool)
                    .map_err(error),
                "INT2" | "TINYINT" | "SMALLINT" => row
                    .try_get::<i16, _>(index)
                    .map(|v| serde_json::json!(v))
                    .map_err(error),
                "INT4" | "INT" | "INTEGER" | "MEDIUMINT" => row
                    .try_get::<i32, _>(index)
                    .map(|v| serde_json::json!(v))
                    .map_err(error),
                "INT8" | "BIGINT" => row
                    .try_get::<i64, _>(index)
                    .map(|v| serde_json::json!(v))
                    .map_err(error),
                "FLOAT4" | "FLOAT" | "REAL" => finite_number(
                    f64::from(row.try_get::<f32, _>(index).map_err(error)?),
                    name,
                ),
                "FLOAT8" | "DOUBLE" => {
                    finite_number(row.try_get::<f64, _>(index).map_err(error)?, name)
                }
                "TEXT" | "VARCHAR" | "CHAR" | "BPCHAR" | "NAME" | "TINYTEXT" | "MEDIUMTEXT"
                | "LONGTEXT" => row
                    .try_get::<String, _>(index)
                    .map(Value::String)
                    .map_err(error),
                "BYTEA" | "BINARY" | "VARBINARY" | "BLOB" | "TINYBLOB" | "MEDIUMBLOB"
                | "LONGBLOB" => row
                    .try_get::<Vec<u8>, _>(index)
                    .map(|v| binary_value(&v))
                    .map_err(error),
                _ => Err(database_error(format!(
                    "Unsupported SQL type {kind} for column '{name}'"
                ))),
            }
        }
    };
}

remote_decoder!(decode_mysql_signed, sqlx::mysql::MySqlRow);
remote_decoder!(decode_postgres, sqlx::postgres::PgRow);

fn decode_mysql(row: &sqlx::mysql::MySqlRow, index: usize, name: &str) -> Result<Value> {
    let raw = row
        .try_get_raw(index)
        .map_err(|error| database_error(format!("Failed to inspect column '{name}': {error}")))?;
    if !raw.is_null() && raw.type_info().name().ends_with("UNSIGNED") {
        return row
            .try_get::<u64, _>(index)
            .map(|value| serde_json::json!(value))
            .map_err(|error| database_error(format!("Failed to decode column '{name}': {error}")));
    }
    decode_mysql_signed(row, index, name)
}

macro_rules! remote_reader {
    ($function:ident, $options:ty, $decode:ident, $postgres_dollar_strings:expr) => {
        async fn $function(
            url: &str,
            query: &str,
            parameters: &[SqlParameter],
            offset: usize,
            take: Option<usize>,
        ) -> Result<DbRows> {
            // 本机只读工具也必须防止意外修改用户数据库：MySQL DDL 会隐式
            // 提交事务，不能仅靠 READ ONLY 拦截。复用原查询语句族分类。
            let words =
                super::sql_words(query, $postgres_dollar_strings).map_err(database_error)?;
            if !super::readonly_statement_family(&words) {
                return Err(database_error(
                    "Only read-only query statement families are permitted",
                ));
            }
            let pool = <$options>::new()
                .max_connections(1)
                .connect(url)
                .await
                .map_err(|error| database_error(format!("Database connection failed: {error}")))?;
            // The native transaction guard rolls back on caller cancellation.
            // Starting directly in READ ONLY also works on MySQL, unlike SET
            // TRANSACTION issued after a transaction has already begun.
            let transaction = pool.begin_with("START TRANSACTION READ ONLY").await;
            let mut transaction = match transaction {
                Ok(transaction) => transaction,
                Err(error) => {
                    pool.close().await;
                    return Err(database_error(format!(
                        "Cannot begin read-only transaction: {error}"
                    )));
                }
            };
            let outcome: Result<DbRows> = async {
                // 语句已通过只读检查，参数继续通过驱动绑定。
                let mut prepared = sqlx::query(sqlx::AssertSqlSafe(query));
                for parameter in parameters {
                    prepared = match parameter {
                        SqlParameter::Null => prepared.bind(super::parameters::SqlNull),
                        SqlParameter::Bool(value) => prepared.bind(*value),
                        SqlParameter::Integer(value) => prepared.bind(*value),
                        SqlParameter::Real(value) => prepared.bind(*value),
                        SqlParameter::Text(value) => prepared.bind(value.as_str()),
                        SqlParameter::Binary(_) => prepared.bind(parameter.binary()?),
                    };
                }
                let mut rows = prepared.fetch(&mut *transaction);
                let mut result = DbRows {
                    columns: Vec::new(),
                    rows: Vec::new(),
                };
                let mut seen = 0usize;
                while let Some(row) = rows.next().await {
                    let row = row.map_err(|error| {
                        database_error(format!("Query execution failed: {error}"))
                    })?;
                    if seen < offset {
                        seen = seen.saturating_add(1);
                        continue;
                    }
                    if take.is_some_and(|limit| result.rows.len() >= limit) {
                        break;
                    }
                    if take.is_some_and(|limit| result.rows.len().saturating_add(1) == limit) {
                        result.rows.push(Vec::new());
                        break;
                    }
                    let columns: Vec<String> = row
                        .columns()
                        .iter()
                        .map(|column| column.name().to_string())
                        .collect();
                    let values = columns
                        .iter()
                        .enumerate()
                        .map(|(index, name)| $decode(&row, index, name))
                        .collect::<Result<Vec<_>>>()?;
                    if result.columns.is_empty() {
                        result.columns = columns;
                    }
                    result.rows.push(values);
                    if take.is_some_and(|limit| result.rows.len() >= limit) {
                        break;
                    }
                }
                Ok(result)
            }
            .await;
            let rollback = transaction.rollback().await;
            pool.close().await;
            match outcome {
                Err(error) => Err(error),
                Ok(result) => {
                    rollback.map_err(|error| {
                        database_error(format!("Cannot close read-only transaction: {error}"))
                    })?;
                    Ok(result)
                }
            }
        }
    };
}

remote_reader!(
    read_mysql,
    sqlx::mysql::MySqlPoolOptions,
    decode_mysql,
    false
);
remote_reader!(
    read_postgres,
    sqlx::postgres::PgPoolOptions,
    decode_postgres,
    true
);

/// One native connection per call. Cancellation and connection disposal use the
/// existing runtime/driver paths; no separate commit ownership protocol.
pub(super) async fn execute_remote(
    url: &str,
    statements: Vec<super::execute::Statement>,
    transaction: bool,
    ctx: &echo_core::tools::ToolContext,
) -> Result<super::execute::BatchOutput> {
    if url.starts_with("mysql://") {
        execute_mysql(url, &statements, transaction, ctx).await
    } else {
        execute_postgres(url, &statements, transaction, ctx).await
    }
}

macro_rules! remote_executor {
    ($execute:ident,$batch:ident,$connection:ty,$decode:ident,$postgres_dollar_strings:expr)=>{
        async fn $execute(url:&str,statements:&[super::execute::Statement],transaction:bool,ctx:&echo_core::tools::ToolContext)->Result<super::execute::BatchOutput> {
            use sqlx::Connection;
            let mut connection=<$connection>::connect(url).await.map_err(|e|database_error(format!("Database connection failed: {e}")))?;
            if transaction {
                let mut transaction=connection.begin().await.map_err(|e|database_error(e.to_string()))?;
                let mut output=$batch(&mut transaction,statements,ctx).await;
                if output.error.is_none(){if let Err(error)=transaction.commit().await{output.error=Some(error.to_string());}}
                else{let _=transaction.rollback().await;}
                Ok(output)
            }else{Ok($batch(&mut connection,statements,ctx).await)}
        }
        async fn $batch(connection:&mut $connection,statements:&[super::execute::Statement],ctx:&echo_core::tools::ToolContext)->super::execute::BatchOutput {
            use futures::TryStreamExt;
            let mut output=super::execute::BatchOutput::default();
            for (index,statement) in statements.iter().enumerate() {
                if ctx.cancel.as_ref().is_some_and(|token|token.is_cancelled()){output.error=Some("SQL execution cancelled".into());break;}
                let outcome:Result<Value>=async {
                    // 执行调用方已授权的完整语句，禁止将参数插入 SQL。
                    let mut query=sqlx::query(sqlx::AssertSqlSafe(statement.sql.as_str()));
                    for parameter in &statement.parameters {
                        query=match parameter {
                            SqlParameter::Null=>query.bind(super::parameters::SqlNull),
                            SqlParameter::Bool(v)=>query.bind(*v),SqlParameter::Integer(v)=>query.bind(*v),SqlParameter::Real(v)=>query.bind(*v),
                            SqlParameter::Text(v)=>query.bind(v.as_str()),SqlParameter::Binary(_)=>query.bind(parameter.binary()?),
                        };
                    }
                    let mut stream=sqlx::Executor::fetch_many(&mut *connection,query);
                    let mut rows=Vec::new();let mut columns=Vec::new();let mut affected=0u64;let mut bytes=0usize;let mut truncated=false;
                    while let Some(item)=stream.try_next().await.map_err(|e|database_error(e.to_string()))? {
                        match item {
                            sqlx::Either::Left(done)=>affected=affected.saturating_add(done.rows_affected()),
                            sqlx::Either::Right(row)=>{
                                if columns.is_empty(){columns=row.columns().iter().map(|c|c.name().to_string()).collect::<Vec<_>>();}
                                if rows.len()>=100 || bytes>=262144{truncated=true;continue;}
                                let cells=columns.iter().enumerate().map(|(i,n)|$decode(&row,i,n)).collect::<Result<Vec<_>>>()?;
                                bytes=bytes.saturating_add(serde_json::to_vec(&cells)?.len());
                                if bytes>262144{truncated=true;}else{rows.push(cells);}
                            },
                        }
                    }
                    let words=super::sql_words(&statement.sql,$postgres_dollar_strings).unwrap_or_default();
                    let rows_affected=words.first().filter(|w|matches!(w.as_str(),"INSERT"|"UPDATE"|"DELETE"|"REPLACE")).map(|_|affected);
                    Ok(serde_json::json!({"index":index,"columns":columns,"rows":rows,"rows_affected":rows_affected,"truncated":truncated}))
                }.await;
                match outcome {Ok(value)=>output.statements.push(value),Err(error)=>{output.error=Some(error.to_string());break;}}
            }
            output
        }
    };
}

remote_executor!(
    execute_mysql,
    execute_mysql_statements,
    sqlx::MySqlConnection,
    decode_mysql,
    false
);
remote_executor!(
    execute_postgres,
    execute_postgres_statements,
    sqlx::PgConnection,
    decode_postgres,
    true
);
