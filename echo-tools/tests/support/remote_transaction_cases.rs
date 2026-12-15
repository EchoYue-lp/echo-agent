use super::{call, failed, succeeded};
use echo_core::error::Result;
use echo_core::tools::{ToolContext, ToolFailureCategory, ToolResult, ToolSideEffect};
use serde_json::{Value, json};

fn partial_result(result: ToolResult, transaction: bool, completed: usize) -> Result<Value> {
    let failure = result
        .failure
        .as_ref()
        .ok_or_else(|| std::io::Error::other("missing native SQL failure facts"))?;
    assert_eq!(failure.category, ToolFailureCategory::PartialSideEffect);
    assert_eq!(failure.side_effect, ToolSideEffect::Possible);
    assert!(!failure.allows_automatic_retry());
    assert!(
        result.error.as_ref().is_some_and(|error| !error.is_empty()),
        "{result:?}"
    );
    let report = failed(result);
    assert_eq!(report["transaction"], transaction);
    assert_eq!(
        report["statements"].as_array().map(Vec::len),
        Some(completed)
    );
    assert!(
        report["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "{report:?}"
    );
    Ok(report)
}

pub(super) async fn verify_native_transactions(
    url: &str,
    mysql: bool,
    ctx: &ToolContext,
) -> Result<()> {
    // 只使用原远程测试传入的隔离 schema；保留表供同一 fixture 的失败诊断。
    succeeded(
        call(
            "sql_execute",
            json!({"connection_url":url,"transaction":false,"statements":[
                {"sql":"CREATE TABLE echo_agent_transaction_rows(id BIGINT PRIMARY KEY,label TEXT)"}
            ]}),
            ctx,
        )
        .await?,
    );
    let placeholders = if mysql { "?,?" } else { "$1,$2" };
    let insert = format!("INSERT INTO echo_agent_transaction_rows VALUES({placeholders})");
    let committed = succeeded(
        call(
            "sql_execute",
            json!({"connection_url":url,"transaction":true,"statements":[
                {"sql":insert,"parameters":[{"type":"integer","value":1},{"type":"text","value":"committed-first"}]},
                {"sql":insert,"parameters":[{"type":"integer","value":2},{"type":"text","value":"committed-second"}]}
            ]}),
            ctx,
        )
        .await?,
    );
    assert_eq!(committed["transaction"], true);
    assert_eq!(committed["statements"].as_array().map(Vec::len), Some(2));
    assert_eq!(committed["statements"][0]["index"], 0);
    assert_eq!(committed["statements"][0]["rows_affected"], 1);
    assert_eq!(committed["statements"][1]["index"], 1);
    assert_eq!(committed["statements"][1]["rows_affected"], 1);
    // 独立工具调用创建另一连接，验证已提交数据而非事务内的可见结果。
    let actual = succeeded(
        call(
            "sql_query",
            json!({"connection_url":url,"query":"SELECT id,label FROM echo_agent_transaction_rows ORDER BY id"}),
            ctx,
        )
        .await?,
    );
    assert_eq!(
        actual["rows"],
        json!([[1, "committed-first"], [2, "committed-second"]])
    );

    let partial = partial_result(
        call(
            "sql_execute",
            json!({"connection_url":url,"transaction":false,"statements":[
                {"sql":insert,"parameters":[{"type":"integer","value":3},{"type":"text","value":"partial-first"}]},
                {"sql":insert,"parameters":[{"type":"integer","value":1},{"type":"text","value":"duplicate"}]},
                {"sql":insert,"parameters":[{"type":"integer","value":4},{"type":"text","value":"must-not-execute"}]}
            ]}),
            ctx,
        )
        .await?,
        false,
        1,
    )?;
    assert_eq!(partial["statements"][0]["index"], 0);
    assert_eq!(partial["statements"][0]["rows_affected"], 1);
    let actual = succeeded(
        call(
            "sql_query",
            json!({"connection_url":url,"query":"SELECT id,label FROM echo_agent_transaction_rows ORDER BY id"}),
            ctx,
        )
        .await?,
    );
    assert_eq!(
        actual["rows"],
        json!([
            [1, "committed-first"],
            [2, "committed-second"],
            [3, "partial-first"]
        ])
    );

    let native_ddl = partial_result(
        call(
            "sql_execute",
            json!({"connection_url":url,"transaction":true,"statements":[
                {"sql":insert,"parameters":[{"type":"integer","value":5},{"type":"text","value":"before-ddl"}]},
                {"sql":"CREATE TABLE echo_agent_transaction_ddl(id BIGINT PRIMARY KEY)"},
                {"sql":"definitely invalid SQL"}
            ]}),
            ctx,
        )
        .await?,
        true,
        2,
    )?;
    assert_eq!(native_ddl["statements"][0]["index"], 0);
    assert_eq!(native_ddl["statements"][0]["rows_affected"], 1);
    assert_eq!(native_ddl["statements"][1]["index"], 1);
    assert!(native_ddl["statements"][1]["rows_affected"].is_null());
    let schema = if mysql {
        "DATABASE()"
    } else {
        "current_schema()"
    };
    let ddl = succeeded(
        call(
            "sql_query",
            json!({"connection_url":url,"query":format!("SELECT table_name FROM information_schema.tables WHERE table_schema={schema} AND table_name='echo_agent_transaction_ddl'")}),
            ctx,
        )
        .await?,
    );
    let actual = succeeded(
        call(
            "sql_query",
            json!({"connection_url":url,"query":"SELECT id,label FROM echo_agent_transaction_rows ORDER BY id"}),
            ctx,
        )
        .await?,
    );
    // 失败前缀描述已执行语句；持久效果由各引擎的真实 DDL 事务语义决定。
    if mysql {
        assert!(native_ddl["notice"].is_string());
        assert_eq!(ddl["rows"], json!([["echo_agent_transaction_ddl"]]));
        assert_eq!(
            actual["rows"],
            json!([
                [1, "committed-first"],
                [2, "committed-second"],
                [3, "partial-first"],
                [5, "before-ddl"]
            ])
        );
    } else {
        assert_eq!(ddl["rows"], json!([]));
        assert_eq!(
            actual["rows"],
            json!([
                [1, "committed-first"],
                [2, "committed-second"],
                [3, "partial-first"]
            ])
        );
    }
    Ok(())
}
