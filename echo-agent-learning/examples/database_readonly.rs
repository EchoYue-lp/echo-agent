//! 使用框架公开数据库工具查询明确给定的测试连接，无需模型或 API Key。
//!
//! 先设置 ECHO_DATABASE_URL，再运行：
//! cargo run -p echo-agent-learning --example database_readonly --features database --locked
//! 示例只执行 SELECT，不会创建数据库或修改用户表；连接信息不打印。

use echo_agent::tools::database::{ListTablesTool, SqlQueryTool};
use echo_agent::tools::{Tool, ToolContext, ToolParameters};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let connection_url = std::env::var("ECHO_DATABASE_URL")
        .map_err(|_| std::io::Error::other("请先设置明确的 ECHO_DATABASE_URL 测试连接"))?;
    let tables = ListTablesTool
        .execute(ToolParameters::from([(
            "connection_url".to_string(),
            serde_json::json!(connection_url),
        )]))
        .await?;
    if !tables.success {
        return Err(std::io::Error::other(tables.output).into());
    }
    let query = SqlQueryTool
        .execute_with_context(
            ToolParameters::from([
                (
                    "connection_url".to_string(),
                    serde_json::json!(connection_url),
                ),
                (
                    "query".to_string(),
                    serde_json::json!("SELECT 1 AS database_tool_ready"),
                ),
            ]),
            &ToolContext::default(),
        )
        .await?;
    if !query.success {
        return Err(std::io::Error::other(query.output).into());
    }
    println!(
        "{}",
        serde_json::json!({"tables": tables.data, "query": query.data})
    );
    Ok(())
}
