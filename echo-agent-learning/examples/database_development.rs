//! cargo run -p echo-agent-learning --example database_development --features database --locked
//! 无需模型或数据库服务；只操作本示例独占的临时资源。

use echo_agent::tools::database::{DatabaseSandboxTool, SqlExecuteTool, SqlQueryTool};
use echo_agent::tools::{Tool, ToolContext, ToolParameters, artifact::ToolOutputArtifactConfig};
use serde_json::{Value, json};

fn arguments(value: Value) -> Result<ToolParameters, serde_json::Error> {
    serde_json::from_value(value)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let ctx = ToolContext {
        conversation_id: Some("database-example".into()),
        run_id: Some(uuid::Uuid::new_v4().to_string()),
        output_artifacts: Some(ToolOutputArtifactConfig::new(
            root.path().join("artifacts"),
            "example",
        )),
        ..Default::default()
    };
    let created = DatabaseSandboxTool
        .execute_with_context(arguments(json!({"action":"create"}))?, &ctx)
        .await?;
    let resource = created.data.ok_or_else(|| {
        std::io::Error::other(
            created
                .error
                .unwrap_or("No database resource returned".into()),
        )
    })?;
    let url = resource
        .get("connection_url")
        .ok_or_else(|| std::io::Error::other("No database URL"))?;
    let id = resource
        .get("sandbox_id")
        .ok_or_else(|| std::io::Error::other("No sandbox identity"))?;
    let executed=SqlExecuteTool.execute_with_context(arguments(json!({"connection_url":url,"statements":[
        {"sql":"CREATE TABLE echo_agent_example(id INTEGER PRIMARY KEY,label TEXT)"},
        {"sql":"INSERT INTO echo_agent_example VALUES(?,?)","parameters":[{"type":"integer","value":1},{"type":"text","value":"中文🙂"}]}
    ]}))?,&ctx).await?;
    if !executed.success {
        let path = root.keep();
        return Err(std::io::Error::other(format!(
            "{}; failure sample preserved at {}",
            executed.error.unwrap_or_default(),
            path.display()
        ))
        .into());
    }
    let query=SqlQueryTool.execute_with_context(arguments(json!({"connection_url":url,"query":"SELECT label FROM echo_agent_example WHERE id=?","parameters":[{"type":"integer","value":1}]}))?,&ctx).await?;
    if !query.success {
        let path = root.keep();
        return Err(std::io::Error::other(format!(
            "{}; failure sample preserved at {}",
            query.error.unwrap_or_default(),
            path.display()
        ))
        .into());
    }
    println!("{}", json!({"status":"completed","query":query.data}));
    let cleanup = DatabaseSandboxTool
        .execute_with_context(
            arguments(json!({"action":"cleanup","sandbox_id":id}))?,
            &ctx,
        )
        .await?;
    if !cleanup.success {
        let path = root.keep();
        return Err(std::io::Error::other(format!(
            "{}; cleanup sample preserved at {}",
            cleanup.error.unwrap_or_default(),
            path.display()
        ))
        .into());
    }
    Ok(())
}
