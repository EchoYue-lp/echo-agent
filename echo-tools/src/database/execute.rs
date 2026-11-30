//! Thin native-driver SQL execution; no cross-engine commit state machine.

use super::parameters::{self, SqlParameter};
use echo_core::error::Result;
use echo_core::tools::artifact::{ToolOutputArtifactIdentity, persist_tool_output};
use echo_core::tools::permission::ToolPermission;
use echo_core::tools::{
    Tool, ToolContext, ToolFailure, ToolFailureCategory, ToolParameters, ToolResult, ToolRiskLevel,
    ToolSideEffect,
};
use echo_core::utils::blocking::{
    BlockingFileOperationError, BlockingFileOperationKey, BlockingFileOperationScope,
    run_keyed_file_operation,
};
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Statement {
    pub sql: String,
    #[serde(default)]
    pub parameters: Vec<SqlParameter>,
}

/// Native statement results, plus the ordinary error that stopped this call.
#[derive(Default)]
pub(super) struct BatchOutput {
    pub statements: Vec<Value>,
    pub error: Option<String>,
}

pub struct SqlExecuteTool;
impl Tool for SqlExecuteTool {
    fn name(&self) -> &str {
        "sql_execute"
    }
    fn description(&self) -> &str {
        "Execute database SQL with typed parameters and optional native transactions. MySQL DDL follows native implicit-commit rules. Failed writes are not automatically replayed."
    }
    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::Dangerous
    }
    fn permissions(&self) -> Vec<ToolPermission> {
        vec![ToolPermission::Write, ToolPermission::Network]
    }
    fn allows_parallel_batch_execution(&self) -> bool {
        false
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
        "connection_url":{"type":"string"},"transaction":{"type":"boolean","default":true},
        "statements":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"object","properties":{
            "sql":{"type":"string"},"parameters":parameters::schema()
        },"required":["sql"],"additionalProperties":false}}
    },"required":["connection_url","statements"]})
    }
    fn execute_with_context<'a>(
        &'a self,
        args: ToolParameters,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        Box::pin(async move {
            let (url, statements, transaction) = match parse(&args) {
                Ok(value) => value,
                Err(error) => return Ok(ToolResult::invalid_arguments(error.to_string())),
            };
            let output = match run(&url, statements, transaction, ctx).await {
                Ok(output) => output,
                Err(error) => {
                    return Ok(ToolResult::error(super::redact_database_error(
                        &url,
                        &error.to_string(),
                    )));
                }
            };
            let mut data = json!({"statements":output.statements,"transaction":transaction});
            if url.starts_with("mysql://") && transaction {
                data["notice"] = json!(
                    "Native MySQL transaction semantics apply; DDL and nontransactional tables may commit independently."
                );
            }
            if let Some(error) = output.error.as_ref() {
                data["error"] = json!(super::redact_database_error(&url, error));
            }
            let mut result = ToolResult::success_json(data);
            result.truncated = result
                .data
                .as_ref()
                .and_then(|v| v.get("statements"))
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items
                        .iter()
                        .any(|v| v.get("truncated").and_then(Value::as_bool) == Some(true))
                });
            if let Some(error) = output.error {
                result.success = false;
                result.error = Some(format!(
                    "{}; earlier operations may have taken effect. Check the database before retrying.",
                    super::redact_database_error(&url, &error)
                ));
                result.failure = Some(
                    ToolFailure::new(ToolFailureCategory::PartialSideEffect)
                        .with_side_effect(ToolSideEffect::Possible),
                );
            }
            if let Some(config) = ctx.output_artifacts.clone() {
                match persist_tool_output(
                    config,
                    ToolOutputArtifactIdentity::from_context(ctx, "sql_execute"),
                    &result.output,
                ) {
                    Ok(artifact) => result.artifact = artifact,
                    Err(_) => {
                        result
                            .metadata
                            .insert("artifact_status".into(), "write_failed".into());
                    }
                }
            }
            Ok(result)
        })
    }
}

fn parse(args: &ToolParameters) -> Result<(String, Vec<Statement>, bool)> {
    let url = args
        .get("connection_url")
        .and_then(Value::as_str)
        .ok_or_else(|| parameters::invalid("connection_url is required"))?;
    super::validate_db_url(url)?;
    let transaction = match args.get("transaction") {
        None => true,
        Some(Value::Bool(value)) => *value,
        _ => return Err(parameters::invalid("transaction must be a boolean")),
    };
    let statements: Vec<Statement> = serde_json::from_value(
        args.get("statements").cloned().unwrap_or(Value::Null),
    )
    .map_err(|_| parameters::invalid("Expected statements with sql and typed parameters"))?;
    if statements.is_empty() || statements.len() > 32 {
        return Err(parameters::invalid("Provide between 1 and 32 statements"));
    }
    for statement in &statements {
        if statement.sql.trim().is_empty() {
            return Err(parameters::invalid("SQL statement must not be empty"));
        }
        parameters::parse(Some(&serde_json::to_value(&statement.parameters)?))?;
        if transaction {
            let words =
                super::sql_words(&statement.sql, url.starts_with("postgres")).map_err(|_| {
                    parameters::invalid("Cannot inspect managed SQL transaction boundary")
                })?;
            if words.first().is_some_and(|word| {
                matches!(
                    word.as_str(),
                    "BEGIN"
                        | "START"
                        | "COMMIT"
                        | "END"
                        | "ROLLBACK"
                        | "ABORT"
                        | "SAVEPOINT"
                        | "RELEASE"
                        | "PREPARE"
                )
            }) || words.first().is_some_and(|word| word == "SET")
                && words
                    .iter()
                    .any(|word| matches!(word.as_str(), "AUTOCOMMIT" | "TRANSACTION"))
            {
                return Err(parameters::invalid(
                    "This call manages the transaction; use transaction=false for SQL transaction commands",
                ));
            }
        }
    }
    Ok((url.to_string(), statements, transaction))
}

async fn run(
    url: &str,
    statements: Vec<Statement>,
    transaction: bool,
    ctx: &ToolContext,
) -> Result<BatchOutput> {
    if !url.starts_with("sqlite://") {
        return super::drivers::execute_remote(url, statements, transaction, ctx).await;
    }
    let target = super::drivers::sqlite_target(url)?;
    let path = if target.memory {
        std::path::PathBuf::from(std::path::MAIN_SEPARATOR_STR)
    } else {
        tokio::fs::canonicalize(&target.path).await?
    };
    let lease = super::sandbox::lease_target(&path, ctx).await?;
    let context = ctx.clone();
    match run_keyed_file_operation(
        BlockingFileOperationKey::new(
            "database-sqlite",
            path,
            BlockingFileOperationScope::Entity("connection".into()),
        ),
        move || {
            let _lease = lease;
            sqlite(target, &statements, transaction, &context)
        },
    )
    .await
    {
        Ok(result) => result,
        Err(BlockingFileOperationError::Join(_) | BlockingFileOperationError::OwnerClosed) => {
            Ok(BatchOutput {
                error: Some(
                    "Database operation owner ended; verify the database before retrying".into(),
                ),
                ..Default::default()
            })
        }
        Err(error) => Err(parameters::invalid(&error.to_string())),
    }
}

fn sqlite(
    target: super::drivers::SqliteTarget,
    statements: &[Statement],
    transaction: bool,
    ctx: &ToolContext,
) -> Result<BatchOutput> {
    #[cfg(test)]
    let _completion = super::tests::park_sqlite_operation(&target.path)?;
    let mut connection = target.open(true)?;
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(super::drivers::sqlite_error)?;
    let cancel = ctx.cancel.clone();
    connection
        .progress_handler(
            1000,
            Some(move || cancel.as_ref().is_some_and(|token| token.is_cancelled())),
        )
        .map_err(super::drivers::sqlite_error)?;
    if transaction {
        let transaction = connection
            .transaction()
            .map_err(super::drivers::sqlite_error)?;
        let mut output = sqlite_statements(&transaction, statements, ctx);
        if output.error.is_none() {
            if let Err(error) = transaction.commit() {
                output.error = Some(error.to_string());
            }
        } else {
            let _ = transaction.rollback();
        }
        Ok(output)
    } else {
        Ok(sqlite_statements(&connection, statements, ctx))
    }
}

fn sqlite_statements(
    connection: &rusqlite::Connection,
    statements: &[Statement],
    ctx: &ToolContext,
) -> BatchOutput {
    let mut output = BatchOutput::default();
    for (index, statement) in statements.iter().enumerate() {
        if ctx
            .cancel
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
        {
            output.error = Some("SQL execution cancelled".into());
            break;
        }
        match sqlite_statement(connection, statement) {
            Ok(mut value) => {
                value["index"] = json!(index);
                output.statements.push(value);
            }
            Err(error) => {
                output.error = Some(error.to_string());
                break;
            }
        }
    }
    output
}

fn sqlite_statement(connection: &rusqlite::Connection, statement: &Statement) -> Result<Value> {
    let parameters = statement
        .parameters
        .iter()
        .map(SqlParameter::sqlite)
        .collect::<Result<Vec<_>>>()?;
    let mut prepared = connection
        .prepare(&statement.sql)
        .map_err(super::drivers::sqlite_error)?;
    let readonly = prepared.readonly();
    let columns: Vec<String> = prepared.column_names().map(String::from).collect();
    let mut cursor = prepared
        .query(rusqlite::params_from_iter(parameters))
        .map_err(super::drivers::sqlite_error)?;
    let mut rows = Vec::new();
    let mut bytes = 0usize;
    let mut truncated = false;
    while let Some(row) = cursor.next().map_err(super::drivers::sqlite_error)? {
        if rows.len() >= 100 || bytes >= 262144 {
            truncated = true;
            continue;
        }
        let values = columns
            .iter()
            .enumerate()
            .map(|(index, name)| super::drivers::decode_sqlite_cell(row, index, name))
            .collect::<Result<Vec<_>>>()?;
        let encoded = serde_json::to_vec(&values)?;
        bytes = bytes.saturating_add(encoded.len());
        if bytes > 262144 {
            truncated = true;
        } else {
            rows.push(values);
        }
    }
    let words = super::sql_words(&statement.sql, false).unwrap_or_default();
    let affected = words
        .first()
        .filter(|word| {
            matches!(word.as_str(), "INSERT" | "UPDATE" | "DELETE" | "REPLACE")
                || word.as_str() == "WITH" && !readonly
        })
        .map(|_| connection.changes());
    Ok(json!({"columns":columns,"rows":rows,"rows_affected":affected,"truncated":truncated}))
}
