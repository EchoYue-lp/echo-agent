//! 仅adapter flags完整控制；真实publisher→HTTP由根consumer控制，不能以手工None冒充。

use super::*;
use serde_json::Value;

fn invalid(reason: impl Into<String>) -> LlmError {
    LlmError::InvalidResponse(reason.into())
}

fn tool_request(flag: Option<bool>) -> ChatRequest {
    let mut assistant = Message::assistant(String::new());
    assistant.tool_calls = Some(vec![ToolCall {
        provider_source: None,
        id: "call-original".into(),
        call_type: "function".into(),
        function: FunctionCall {
            name: "lookup".into(),
            arguments: "{}".into(),
        },
    }]);
    let mut result = Message::tool_result(
        "call-original".into(),
        "lookup".into(),
        "实际结果中文😀".into(),
    );
    result.tool_result_is_error = flag;
    ChatRequest::new(vec![Message::user("request".into()), assistant, result])
}

#[test]
fn tool_result_default_native_false_true_and_canonical_unknown_are_distinct() -> Result<()> {
    let native = AnthropicClient::new("fixture-only", "claude-sonnet-4-5");
    for flag in [None, Some(false), Some(true)] {
        let request = tool_request(flag);
        let before = serde_json::to_value(request.messages.last())
            .map_err(|error| invalid(error.to_string()))?;
        let wire = serde_json::to_value(native.convert_request(&request)?)
            .map_err(|error| invalid(error.to_string()))?;
        assert_eq!(
            wire.pointer("/messages/2/content/0/is_error").cloned(),
            flag.map(Value::Bool)
        );
        assert_eq!(
            serde_json::to_value(request.messages.last())
                .map_err(|error| invalid(error.to_string()))?,
            before
        );
    }
    Ok(())
}
