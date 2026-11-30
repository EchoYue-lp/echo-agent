#![cfg(feature = "database")]

use echo_core::error::Result;
use echo_core::tools::artifact::{ToolOutputArtifactConfig, cleanup_tool_output_scope};
use echo_core::tools::{Tool, ToolContext, ToolParameters, ToolRegistrar, ToolResult};
use serde_json::{Value, json};

#[path = "support/remote_transaction_cases.rs"]
mod remote_transaction_cases;

#[derive(Default)]
struct Pack(Vec<Box<dyn Tool>>);
impl ToolRegistrar for Pack {
    fn register(&mut self, tool: Box<dyn Tool>) {
        self.0.push(tool);
    }
}
async fn call(name: &str, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let mut pack = Pack::default();
    echo_tools::register_all_tools(&mut pack);
    let tool = pack
        .0
        .into_iter()
        .find(|tool| tool.name() == name)
        .ok_or_else(|| std::io::Error::other(format!("standard tool unavailable: {name}")))?;
    let parameters: ToolParameters = serde_json::from_value(args)?;
    tool.execute_with_context(parameters, ctx).await
}
fn data(result: ToolResult) -> Value {
    result.data.unwrap_or(Value::Null)
}
fn succeeded(result: ToolResult) -> Value {
    assert!(result.success, "{result:?}");
    data(result)
}
fn failed(result: ToolResult) -> Value {
    assert!(!result.success, "{result:?}");
    data(result)
}

#[tokio::test]
async fn owned_database_development_round_trip_and_cleanup() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ctx = ToolContext {
        conversation_id: Some("database-dev".into()),
        run_id: Some("task-a".into()),
        output_artifacts: Some(ToolOutputArtifactConfig::new(
            dir.path().join("artifacts"),
            "task",
        )),
        ..Default::default()
    };
    let created = succeeded(call("database_sandbox", json!({"action":"create"}), &ctx).await?);
    let url = &created["connection_url"];
    let id = &created["sandbox_id"];
    let report=succeeded(call("sql_execute",json!({"connection_url":url,"statements":[
        {"sql":"CREATE TABLE echo_agent_sample(id INTEGER PRIMARY KEY,label TEXT UNIQUE,payload BLOB)"},
        {"sql":"INSERT INTO echo_agent_sample VALUES(?,?,?)","parameters":[{"type":"integer","value":1},{"type":"text","value":"中文🙂'; DROP TABLE ignored;"},{"type":"binary","value":"AP8="}]}
    ]}),&ctx).await?);
    assert_eq!(report["statements"][1]["rows_affected"], 1);
    let query=succeeded(call("sql_query",json!({"connection_url":url,"query":"SELECT label,payload FROM echo_agent_sample WHERE id=?","parameters":[{"type":"integer","value":1}]}),&ctx).await?);
    assert_eq!(
        query["rows"][0],
        json!(["中文🙂'; DROP TABLE ignored;",{"type":"binary","encoding":"base64","data":"AP8="}])
    );
    failed(call("sql_execute",json!({"connection_url":url,"statements":[{"sql":"UPDATE echo_agent_sample SET label='changed' WHERE id=1"},{"sql":"INSERT INTO echo_agent_sample VALUES(1,'duplicate',NULL)"}]}),&ctx).await?);
    let query = succeeded(
        call(
            "sql_query",
            json!({"connection_url":url,"query":"SELECT label FROM echo_agent_sample"}),
            &ctx,
        )
        .await?,
    );
    assert_eq!(query["rows"][0][0], "中文🙂'; DROP TABLE ignored;");
    assert!(
        cleanup_tool_output_scope(
            ctx.output_artifacts
                .as_ref()
                .ok_or_else(|| std::io::Error::other("config"))?,
            "database-dev",
            Some("task-a")
        )
        .is_err()
    );
    succeeded(
        call(
            "sql_query",
            json!({"connection_url":url,"query":"SELECT 1"}),
            &ctx,
        )
        .await?,
    );
    let mut other = ctx.clone();
    other.run_id = Some("task-b".into());
    failed(
        call(
            "database_sandbox",
            json!({"action":"cleanup","sandbox_id":id}),
            &other,
        )
        .await?,
    );
    succeeded(
        call(
            "database_sandbox",
            json!({"action":"cleanup","sandbox_id":id}),
            &ctx,
        )
        .await?,
    );
    failed(
        call(
            "sql_query",
            json!({"connection_url":url,"query":"SELECT 1"}),
            &ctx,
        )
        .await?,
    );
    Ok(())
}

#[tokio::test]
async fn execution_preserves_completed_results_and_native_batch_boundaries() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("user.sqlite");
    let connection = rusqlite::Connection::open(&path).map_err(std::io::Error::other)?;
    connection
        .execute_batch("CREATE TABLE echo_agent_sample(id INTEGER PRIMARY KEY)")
        .map_err(std::io::Error::other)?;
    drop(connection);
    let ctx = ToolContext::default();
    let url = format!("sqlite://{}", path.display());
    let partial=failed(call("sql_execute",json!({"connection_url":url,"transaction":false,"statements":[{"sql":"INSERT INTO echo_agent_sample VALUES(1)"},{"sql":"INSERT INTO echo_agent_sample VALUES(1)"},{"sql":"INSERT INTO echo_agent_sample VALUES(2)"}]}),&ctx).await?);
    assert_eq!(partial["statements"].as_array().map(Vec::len), Some(1));
    let actual = succeeded(
        call(
            "sql_query",
            json!({"connection_url":url,"query":"SELECT id FROM echo_agent_sample"}),
            &ctx,
        )
        .await?,
    );
    assert_eq!(actual["rows"], json!([[1]]));
    let temporary=succeeded(call("sql_execute",json!({"connection_url":"sqlite://:memory:","statements":[{"sql":"CREATE TEMP TABLE echo_agent_temp_sample(label TEXT)"},{"sql":"INSERT INTO echo_agent_temp_sample VALUES('a;b')"},{"sql":"SELECT label FROM echo_agent_temp_sample"}]}),&ctx).await?);
    assert_eq!(temporary["statements"][2]["rows"][0][0], "a;b");
    failed(call("sql_execute",json!({"connection_url":url,"statements":[{"sql":"INSERT INTO echo_agent_sample VALUES(2); INSERT INTO echo_agent_sample VALUES(3)"}]}),&ctx).await?);
    let actual = succeeded(
        call(
            "sql_query",
            json!({"connection_url":url,"query":"SELECT id FROM echo_agent_sample"}),
            &ctx,
        )
        .await?,
    );
    assert_eq!(actual["rows"], json!([[1]]));
    failed(call("sql_execute",json!({"connection_url":format!("sqlite://{}",dir.path().join("missing.sqlite").display()),"statements":[{"sql":"CREATE TABLE echo_agent_accidental(id INTEGER)"}]}),&ctx).await?);
    assert!(!dir.path().join("missing.sqlite").exists());
    Ok(())
}

#[tokio::test]
async fn sqlite_batch_enforces_foreign_keys_and_owns_transaction_control() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("foreign-keys.sqlite");
    drop(rusqlite::Connection::open(&path).map_err(std::io::Error::other)?);
    let url = format!("sqlite://{}", path.display());
    let ctx = ToolContext::default();
    failed(call("sql_execute",json!({"connection_url":url,"statements":[{"sql":"CREATE TABLE echo_agent_fk_parent(id INTEGER PRIMARY KEY)"},{"sql":"CREATE TABLE echo_agent_fk_child(parent_id INTEGER REFERENCES echo_agent_fk_parent(id))"},{"sql":"INSERT INTO echo_agent_fk_child VALUES(17)"}]}),&ctx).await?);
    let actual=succeeded(call("sql_query",json!({"connection_url":url,"query":"SELECT name FROM sqlite_master WHERE type='table'"}),&ctx).await?);
    assert_eq!(actual["rows"], json!([]));
    failed(call("sql_execute",json!({"connection_url":url,"statements":[{"sql":"BEGIN"},{"sql":"CREATE TABLE echo_agent_unsettled(id INTEGER)"}]}),&ctx).await?);
    Ok(())
}

async fn remote_contract(environment: &str, mysql: bool) -> Result<()> {
    let url = std::env::var(environment).map_err(std::io::Error::other)?;
    let ctx = ToolContext::default();
    let blob = if mysql { "BLOB" } else { "BYTEA" };
    succeeded(call("sql_execute",json!({"connection_url":url,"transaction":false,"statements":[{"sql":"DROP TABLE IF EXISTS echo_agent_database_development"},{"sql":format!("CREATE TABLE echo_agent_database_development(id BIGINT PRIMARY KEY,label TEXT,payload {blob},optional BIGINT)")}]}),&ctx).await?);
    let placeholders = if mysql { "?,?,?,?" } else { "$1,$2,$3,$4" };
    let inserted=succeeded(call("sql_execute",json!({"connection_url":url,"statements":[{"sql":format!("INSERT INTO echo_agent_database_development VALUES({placeholders})"),"parameters":[{"type":"integer","value":1},{"type":"text","value":"中文🙂'; DROP TABLE ignored;"},{"type":"binary","value":"AP8="},{"type":"null"}]}]}),&ctx).await?);
    assert_eq!(inserted["statements"][0]["rows_affected"], 1);
    let read=succeeded(call("sql_query",json!({"connection_url":url,"query":"SELECT label,payload,optional FROM echo_agent_database_development"}),&ctx).await?);
    assert_eq!(
        read["rows"][0],
        json!(["中文🙂'; DROP TABLE ignored;",{"type":"binary","encoding":"base64","data":"AP8="},null])
    );
    failed(call("sql_execute",json!({"connection_url":url,"statements":[{"sql":"INSERT INTO echo_agent_database_development(id) VALUES(2)"},{"sql":"INSERT INTO echo_agent_database_development(id) VALUES(1)"}]}),&ctx).await?);
    let actual=succeeded(call("sql_query",json!({"connection_url":url,"query":"SELECT id FROM echo_agent_database_development ORDER BY id"}),&ctx).await?);
    assert_eq!(actual["rows"], json!([[1]]));
    if mysql {
        succeeded(
            call(
                "sql_execute",
                json!({"connection_url":url,"statements":[
                    {"sql":"CREATE TABLE echo_agent_dollar_identifier(`$x$` BIGINT)"},
                    {"sql":"INSERT INTO echo_agent_dollar_identifier(`$x$`) VALUES(7)"}
                ]}),
                &ctx,
            )
            .await?,
        );
        let dollar=succeeded(call("sql_query",json!({"connection_url":url,"query":"SELECT $x$ FROM echo_agent_dollar_identifier"}),&ctx).await?);
        assert_eq!(dollar["rows"], json!([[7]]));
        let native_ddl=succeeded(call("sql_execute",json!({"connection_url":url,"statements":[{"sql":"INSERT INTO echo_agent_database_development(id) VALUES(3)"},{"sql":"CREATE TABLE echo_agent_native_ddl(id INTEGER)"}]}),&ctx).await?);
        assert!(native_ddl["notice"].is_string());
        let partial=failed(call("sql_execute",json!({"connection_url":url,"transaction":false,"statements":[{"sql":"CREATE TABLE echo_agent_partial_ddl(id INTEGER)"},{"sql":"definitely invalid SQL"}]}),&ctx).await?);
        assert_eq!(partial["statements"].as_array().map(Vec::len), Some(1));
        succeeded(
            call(
                "sql_query",
                json!({"connection_url":url,"query":"SELECT * FROM echo_agent_partial_ddl"}),
                &ctx,
            )
            .await?,
        );
    } else {
        succeeded(call("sql_query",json!({"connection_url":url,"query":"SELECT id FROM echo_agent_database_development WHERE id=$1","parameters":[{"type":"null"}]}),&ctx).await?);
    }
    remote_transaction_cases::verify_native_transactions(&url, mysql, &ctx).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires task-owned MySQL fixture"]
async fn mysql_development_contract() -> Result<()> {
    remote_contract("ECHO_DATABASE_TEST_MYSQL_URL", true).await
}
#[tokio::test]
#[ignore = "requires task-owned PostgreSQL fixture"]
async fn postgres_development_contract() -> Result<()> {
    remote_contract("ECHO_DATABASE_TEST_POSTGRES_URL", false).await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and a task-owned COMMIT response loss proxy"]
async fn postgres_unknown_commit_contract() -> Result<()> {
    let direct = std::env::var("ECHO_DATABASE_TEST_POSTGRES_URL").map_err(std::io::Error::other)?;
    let fault =
        std::env::var("ECHO_DATABASE_TEST_POSTGRES_FAULT_URL").map_err(std::io::Error::other)?;
    let ctx = ToolContext::default();
    succeeded(call("sql_execute",json!({"connection_url":direct,"statements":[{"sql":"CREATE TABLE echo_agent_database_commit_fault(id INTEGER PRIMARY KEY)"}]}),&ctx).await?);
    let result=call("sql_execute",json!({"connection_url":fault,"statements":[{"sql":"INSERT INTO echo_agent_database_commit_fault VALUES(1)"}]}),&ctx).await?;
    assert!(!result.success, "{result:?}");
    let failure = result
        .failure
        .ok_or_else(|| std::io::Error::other("missing failure facts"))?;
    assert_eq!(
        failure.side_effect,
        echo_core::tools::ToolSideEffect::Possible
    );
    assert!(!failure.allows_automatic_retry());
    let actual=succeeded(call("sql_query",json!({"connection_url":direct,"query":"SELECT id FROM echo_agent_database_commit_fault"}),&ctx).await?);
    assert_eq!(actual["rows"], json!([[1]]));
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL; regression for the ABORT alias"]
async fn postgres_managed_transaction_rejects_abort() -> Result<()> {
    let url = std::env::var("ECHO_DATABASE_TEST_POSTGRES_URL").map_err(std::io::Error::other)?;
    let ctx = ToolContext::default();
    succeeded(call("sql_execute",json!({"connection_url":url,"statements":[{"sql":"CREATE TABLE echo_agent_abort_guard(id INTEGER PRIMARY KEY)"}]}),&ctx).await?);
    failed(call("sql_execute",json!({"connection_url":url,"statements":[{"sql":"INSERT INTO echo_agent_abort_guard VALUES(1)"},{"sql":"ABORT"},{"sql":"INSERT INTO echo_agent_abort_guard VALUES(2)"}]}),&ctx).await?);
    let actual=succeeded(call("sql_query",json!({"connection_url":url,"query":"SELECT id FROM echo_agent_abort_guard ORDER BY id"}),&ctx).await?);
    assert_eq!(actual["rows"], json!([]));
    Ok(())
}
