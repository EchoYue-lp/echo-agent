use super::*;
#[test]
fn explicit_history_breakpoints_cover_native_and_tool_assistants() -> Result<()> {
    use echo_core::llm::cache::{BreakpointTarget, CacheHints};
    use echo_core::llm::types::{FunctionCall, ToolCall};
    let client = AnthropicClient::new("synthetic", "claude-sonnet-4-5");
    let native = client
        .convert_response(AnthropicResponse(serde_json::json!({
            "id":"native-source", "content":[
                {"type":"thinking","thinking":"signed reasoning","signature":"signature"},
                {"type":"text","text":"native answer"}
            ], "stop_reason":"end_turn"
        })))?
        .message;
    let mut with_tools = Message::assistant_with_tools(vec![ToolCall {
        id: "call".into(),
        call_type: "function".into(),
        provider_source: None,
        function: FunctionCall {
            name: "lookup".into(),
            arguments: "{}".into(),
        },
    }]);
    with_tools.content = MessageContent::Text("tool preamble".into());
    for (assistant, result) in [
        (native, None),
        (
            with_tools,
            Some(Message::tool_result(
                "call".into(),
                "lookup".into(),
                "result".into(),
            )),
        ),
    ] {
        let mut messages = vec![
            Message::system("fixed".into()),
            Message::user("question".into()),
            assistant,
        ];
        messages.extend(result);
        let request = ChatRequest {
            messages,
            cache_hints: Some(CacheHints {
                breakpoints: vec![BreakpointTarget::HistoryIndex(1)],
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = serde_json::to_value(client.convert_request(&request)?)?;
        let assistant = body
            .pointer("/messages/1")
            .ok_or_else(|| LlmError::InvalidResponse("missing mapped assistant".into()))?;
        assert!(
            assistant.to_string().contains("cache_control"),
            "explicit source assistant breakpoint must survive conversion"
        );
    }
    Ok(())
}
#[test]
fn coalesced_tool_results_do_not_move_breakpoint_to_dynamic_tail() -> Result<()> {
    use echo_core::llm::types::{FunctionCall, ToolCall};
    let client = AnthropicClient::new("synthetic", "claude-sonnet-4-5");
    let calls = (0..4)
        .map(|index| ToolCall {
            id: format!("call-{index}"),
            call_type: "function".into(),
            provider_source: None,
            function: FunctionCall {
                name: "lookup".into(),
                arguments: "{}".into(),
            },
        })
        .collect();
    let mut messages = vec![
        Message::system("fixed".into()),
        Message::user("question".into()),
        Message::assistant_with_tools(calls),
    ];
    for index in 0..4 {
        messages.push(Message::tool_result(
            format!("call-{index}"),
            "lookup".into(),
            "result".into(),
        ));
    }
    messages.push(Message::assistant("answer".into()));
    messages.push(Message::user(
            "<echo-agent-context-projection-v2>\nmarker=\"facts\"\nplacement=tail\nversion=\"2\"\n\nnew facts".into(),
        ));
    let request = ChatRequest::new(messages);
    let body = serde_json::to_value(client.convert_request(&request)?)?;
    let messages = body
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| LlmError::InvalidResponse("missing wire messages".into()))?;
    assert_eq!(messages.len(), 5, "four tool results must coalesce");
    let tail = messages
        .last()
        .ok_or_else(|| LlmError::InvalidResponse("missing dynamic tail".into()))?;
    assert!(
        !tail.to_string().contains("cache_control"),
        "breakpoints must precede dynamic facts"
    );
    assert!(
        messages
            .iter()
            .take(4)
            .any(|message| message.to_string().contains("cache_control"))
    );
    Ok(())
}
#[test]
fn three_growing_prompts_keep_wire_prefix() -> Result<()> {
    let client = AnthropicClient::new("synthetic", "claude-sonnet-4-5");
    crate::providers::assert_cache_wire_growth(|request| {
        serde_json::to_value(client.convert_request(request)?).map_err(Into::into)
    })
}
