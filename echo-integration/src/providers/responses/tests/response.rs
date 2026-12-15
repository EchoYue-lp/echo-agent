use super::*;

#[test]
fn reported_usage_observation_keeps_source_absence_and_reported_zero() -> Result<()> {
    let client = ResponsesClient::new(LlmConfig::for_provider(
        "usage-fixture",
        "https://example.invalid/v1/responses",
        "fixture-key",
        "fixture-model",
        echo_core::llm::LlmApiProtocol::Responses,
    )?)?;
    let mut observation: echo_core::llm::types::ProviderResponseMetadata =
        serde_json::from_value(serde_json::json!({
            "protocol":"responses", "provider":"usage-fixture", "request_id":"native-original",
            "usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0}
        }))?;
    let original = serde_json::to_value(&observation)?;
    assert_eq!(
        client
            .reported_usage(&observation, None)?
            .map(|usage| usage.effective_total_tokens()),
        Some(0)
    );
    assert_eq!(
        serde_json::to_value(&observation)?,
        original,
        "不改raw/native观察"
    );
    observation.provider = "foreign-provider".into();
    assert!(client.reported_usage(&observation, None)?.is_none());
    observation.provider = "usage-fixture".into();
    observation.usage = None;
    assert!(client.reported_usage(&observation, None)?.is_none());
    observation.usage = Some(serde_json::json!({}));
    assert!(client.reported_usage(&observation, None)?.is_none());
    observation.usage = Some(serde_json::Value::Null);
    assert!(client.reported_usage(&observation, None)?.is_none());
    Ok(())
}

use echo_core::llm::types::{FunctionSpec, ImageUrl};

fn test_config() -> LlmConfig {
    LlmConfig {
        provider_name: Some("test-provider".to_string()),
        api_protocol: echo_core::llm::LlmApiProtocol::Responses,
        base_url: "https://api.example.test/v1/responses".to_string(),
        api_key: "test-key".to_string(),
        model: "gpt-test".to_string(),
        input_modalities: echo_core::llm::ModelInputModality::all_supported(),
        thinking_protocol: echo_core::llm::ThinkingProtocol::OpenaiReasoningEffort,
        timeouts: echo_core::llm::LlmTimeouts::default(),
    }
}

#[test]
fn responses_protocol_facts_do_not_follow_the_configured_provider_label()
-> std::result::Result<(), String> {
    let custom = ResponsesClient::new(test_config()).map_err(|error| error.to_string())?;
    assert_eq!(
        custom.protocol_capabilities(),
        ProviderCapabilityOverride::openai_responses_protocol()
    );
    assert!(!custom.capabilities().structured_output);
    assert!(!custom.capabilities().tool_support);

    let mut openai_config = test_config();
    openai_config.provider_name = Some("openai".to_string());
    let openai = ResponsesClient::new(openai_config).map_err(|error| error.to_string())?;
    assert_eq!(
        openai.protocol_capabilities(),
        custom.protocol_capabilities()
    );
    assert!(openai.capabilities().structured_output);
    assert!(openai.capabilities().tool_support);
    Ok(())
}

fn is_invalid_response<T>(result: &Result<T>) -> bool {
    matches!(
        result,
        Err(echo_core::error::ReactError::Llm(error))
            if matches!(error.as_ref(), LlmError::InvalidResponse(_))
    )
}

fn is_incomplete_response<T>(result: &Result<T>) -> bool {
    matches!(result, Err(echo_core::error::ReactError::Llm(error)) if matches!(error.as_ref(), LlmError::IncompleteResponse { .. }))
}

fn required_chunk(result: Result<Option<ChatChunk>>, context: &str) -> Result<ChatChunk> {
    result?.ok_or_else(|| invalid_response(format!("{context} was dropped")))
}

fn first_tool_delta(chunk: &ChatChunk) -> Result<&DeltaToolCall> {
    chunk
        .delta
        .tool_calls
        .as_ref()
        .and_then(|calls| calls.first())
        .ok_or_else(|| invalid_response("test chunk omitted tool delta"))
}

fn tool_arguments(chunk: &ChatChunk) -> Option<&str> {
    chunk
        .delta
        .tool_calls
        .as_ref()
        .and_then(|calls| calls.first())
        .and_then(|call| call.function.as_ref())
        .and_then(|function| function.arguments.as_deref())
}

#[test]
fn request_maps_messages_tools_multimodal_and_structured_output() -> Result<()> {
    let client = ResponsesClient::new(test_config())?;
    let mut assistant = Message::assistant("checking".to_string());
    assistant.tool_calls = Some(vec![ToolCall {
        provider_source: None,
        id: "call_1".to_string(),
        call_type: "function".to_string(),
        function: FunctionCall {
            name: "lookup".to_string(),
            arguments: "{\"q\":\"rust\"}".to_string(),
        },
    }]);
    let mut image = Message::user(String::new());
    image.content = MessageContent::Parts(vec![ContentPart::ImageUrl {
        image_url: ImageUrl {
            url: "https://example.com/image.png".to_string(),
            detail: Some("high".to_string()),
        },
    }]);
    let request = ChatRequest {
        messages: vec![
            Message::system("system".to_string()),
            image,
            assistant,
            Message::tool_result(
                "call_1".to_string(),
                "lookup".to_string(),
                "result".to_string(),
            ),
        ],
        tools: Some(vec![ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionSpec {
                name: "lookup".to_string(),
                description: "Lookup".to_string(),
                parameters: json!({"type": "object"}),
                strict: None,
            },
        }]),
        response_format: Some(ResponseFormat::json_schema(
            "answer",
            json!({"type": "object"}),
        )),
        user_id: Some("cache-key".to_string()),
        ..Default::default()
    };
    let body = client.request_body(&request, false)?;
    assert_eq!(body.get("store").and_then(Value::as_bool), Some(false));
    assert_eq!(
        body.get("prompt_cache_key").and_then(Value::as_str),
        Some("cache-key")
    );
    assert_eq!(
        body.get("tools")
            .and_then(Value::as_array)
            .and_then(|tools| tools.first())
            .and_then(|tool| tool.get("name"))
            .and_then(Value::as_str),
        Some("lookup")
    );
    assert_eq!(
        body.get("text")
            .and_then(|text| text.get("format"))
            .and_then(|format| format.get("type"))
            .and_then(Value::as_str),
        Some("json_schema")
    );
    let input = body
        .get("input")
        .and_then(Value::as_array)
        .ok_or_else(|| LlmError::InvalidResponse("input was not an array".to_string()))?;
    assert!(
        input
            .iter()
            .any(|item| { item.get("type").and_then(Value::as_str) == Some("function_call") })
    );
    let function_output = input
        .iter()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("function_call_output"))
        .ok_or_else(|| {
            LlmError::InvalidResponse("function call output was not mapped".to_string())
        })?;
    assert!(function_output.get("name").is_none());
    assert!(input.iter().any(|item| {
        item.get("content")
            .and_then(Value::as_array)
            .and_then(|content| content.first())
            .and_then(|part| part.get("type"))
            .and_then(Value::as_str)
            == Some("input_image")
    }));
    Ok(())
}

#[test]
fn response_maps_text_tools_reasoning_and_usage() -> Result<()> {
    let raw = json!({
        "id": "resp_1",
        "status": "completed",
        "model": "gpt-test",
        "output": [
            {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"summary"}],"encrypted_content":"encrypted"},
            {"type":"message","id":"msg_hello","role":"assistant","status":"completed","content":[{"type":"output_text","text":"hello","annotations":[]}]},
            {"type":"function_call","id":"fc_1","call_id":"call_1","name":"lookup","arguments":"{}","status":"completed"}
        ],
        "usage": {"input_tokens":10,"output_tokens":4,"total_tokens":14,"input_tokens_details":{"cached_tokens":6,"cache_write_tokens":2},"output_tokens_details":{"reasoning_tokens":2}}
    });
    let response = response_to_chat(raw)?;
    assert_eq!(response.content().as_deref(), Some("hello"));
    assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(
        response
            .tool_calls()
            .and_then(|calls| calls.first())
            .map(|call| call.id.as_str()),
        Some("call_1")
    );
    assert_eq!(
        response.usage.as_ref().map(Usage::cached_prompt_tokens),
        Some(6)
    );
    assert_eq!(
        response
            .usage
            .as_ref()
            .and_then(|usage| usage.output_tokens_details.as_ref())
            .and_then(|details| details.reasoning_tokens),
        Some(2)
    );
    assert!(
        response
            .message
            .reasoning_blocks
            .as_ref()
            .is_some_and(|blocks| {
                matches!(blocks.first(), Some(ReasoningBlock::Opaque { id, .. }) if id == "rs_1")
            })
    );
    Ok(())
}

#[test]
fn nonstream_preserves_multiple_output_identity_order_and_phase() -> Result<()> {
    let raw: Value = serde_json::from_str(include_str!(
        "../../../../fixtures/providers/responses/multi-output.json"
    ))
    .map_err(|error| invalid_response(format!("fixture JSON was invalid: {error}")))?;
    let response = response_to_chat(raw)?;
    assert_eq!(
        response.content().as_deref(),
        Some("先检查工具。工具结果已读取。")
    );
    assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(
        response.message.reasoning_content.as_deref(),
        Some("provider summary")
    );
    assert!(
        !response
            .message
            .reasoning_content
            .as_deref()
            .is_some_and(|reasoning| reasoning.contains("先检查工具"))
    );

    let blocks = response
        .message
        .assistant_blocks
        .as_ref()
        .ok_or_else(|| invalid_response("canonical assistant blocks were omitted"))?;
    let blocks = blocks
        .iter()
        .map(serde_json::to_value)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| invalid_response(error.to_string()))?;
    assert_eq!(blocks.len(), 4);
    assert_eq!(
        blocks
            .first()
            .and_then(|block| block.get("block_id"))
            .and_then(Value::as_str),
        Some("msg_commentary:content:0")
    );
    assert_eq!(
        blocks
            .first()
            .and_then(|block| block.get("phase"))
            .and_then(Value::as_str),
        Some("commentary")
    );
    assert_eq!(
        blocks
            .get(1)
            .and_then(|block| block.get("phase"))
            .and_then(Value::as_str),
        Some("unknown")
    );
    assert_eq!(
        blocks
            .get(2)
            .and_then(|block| block.get("phase"))
            .and_then(Value::as_str),
        Some("reasoning")
    );
    assert_eq!(
        blocks
            .get(2)
            .and_then(|block| block.get("complete"))
            .and_then(Value::as_bool),
        Some(true)
    );
    Ok(())
}

#[test]
fn nonstream_empty_completed_output_is_not_success() {
    let result = response_to_chat(json!({
        "id": "resp_empty",
        "status": "completed",
        "output": []
    }));
    assert!(is_invalid_response(&result));
}

#[test]
fn stream_mixed_output_keeps_text_tool_and_reasoning_channels_distinct() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    let text = required_chunk(
        adapter.map_event(json!({
            "type":"response.output_text.delta",
            "item_id":"msg_1",
            "output_index":0,
            "content_index":0,
            "delta":"progress"
        })),
        "mixed text delta",
    )?;
    assert_eq!(text.delta.content.as_deref(), Some("progress"));
    assert!(text.delta.reasoning_content.is_none());

    let tool = required_chunk(
            adapter.map_event(json!({
                "type":"response.output_item.added",
                "output_index":1,
                "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"lookup","arguments":""}
            })),
            "mixed tool item",
        )?;
    assert!(tool.delta.content.is_none());
    assert!(tool.delta.reasoning_content.is_none());
    assert_eq!(first_tool_delta(&tool)?.id.as_deref(), Some("call_1"));

    let reasoning = required_chunk(
        adapter.map_event(json!({
            "type":"response.reasoning_text.delta",
            "item_id":"rs_1",
            "output_index":2,
            "content_index":0,
            "delta":"private"
        })),
        "mixed reasoning delta",
    )?;
    assert_eq!(
        reasoning.delta.reasoning_content.as_deref(),
        Some("private")
    );
    assert!(reasoning.delta.content.is_none());
    assert!(reasoning.delta.tool_calls.is_none());
    Ok(())
}

#[test]
fn nonstream_rejects_every_non_completed_or_missing_status() {
    for status in ["failed", "cancelled", "incomplete", "in_progress"] {
        let result = response_to_chat(json!({
            "id": "resp_1",
            "status": status,
            "output": []
        }));
        assert!(
            is_incomplete_response(&result),
            "status {status} was accepted"
        );
    }
    let missing_status = response_to_chat(json!({"id": "resp_1", "output": []}));
    assert!(is_incomplete_response(&missing_status));
}

#[test]
fn nonstream_rejects_missing_or_empty_function_identity() {
    let invalid_items = [
        json!({"type":"function_call","name":"lookup","arguments":"{}"}),
        json!({"type":"function_call","call_id":"","name":"lookup","arguments":"{}"}),
        json!({"type":"function_call","call_id":"call_1","arguments":"{}"}),
        json!({"type":"function_call","call_id":"call_1","name":"","arguments":"{}"}),
        json!({"type":"function_call","call_id":"call_1","name":"lookup"}),
        json!({"type":"function_call","call_id":"call_1","name":"lookup","arguments":""}),
    ];
    for item in invalid_items {
        let result = response_to_chat(json!({
            "id": "resp_1",
            "status": "completed",
            "output": [item]
        }));
        assert!(is_invalid_response(&result));
    }
}

#[test]
fn nonstream_rejects_missing_or_empty_opaque_reasoning_identity() {
    // 身份缺失/为空才是协议错误。
    let invalid_items = [
        json!({"type":"reasoning","encrypted_content":"encrypted"}),
        json!({"type":"reasoning","id":"","encrypted_content":"encrypted"}),
    ];
    for item in invalid_items {
        let result = response_to_chat(json!({
            "id": "resp_1",
            "status": "completed",
            "output": [item]
        }));
        assert!(is_invalid_response(&result));
    }
}

/// 兼容网关（实测 token.longshine.com 的 deepseek-v4.1-flash）在 Responses
/// 流里把推理条目写成 `encrypted_content: null`，思考文本放在 `content[].text`。
/// 这是"没有加密推理"，不是协议错误：必须转成公开推理文本并继续这一轮。
#[test]
fn reasoning_without_opaque_payload_still_accepts_public_text() -> Result<()> {
    let response = response_to_chat(json!({
        "id": "resp_1",
        "status": "completed",
        "output": [
            {
                "type": "reasoning",
                "id": "msg_1",
                "encrypted_content": null,
                "summary": [],
                "content": [{"type": "reasoning_text", "text": "先算 17*20 再加 17*3"}]
            },
            {
                "type": "message",
                "id": "msg_2",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "391"}]
            }
        ]
    }))?;
    let message = response.message;
    assert_eq!(message.content.as_text().as_deref(), Some("391"));
    assert!(
        message
            .reasoning_blocks
            .as_deref()
            .unwrap_or_default()
            .is_empty(),
        "没有不透明负载时不得伪造 Opaque 回放块"
    );
    assert_eq!(
        message.reasoning_content.as_deref(),
        Some("先算 17*20 再加 17*3")
    );
    Ok(())
}

/// 兼容网关（实测 token.longshine.com）在 `response.output_item.added`
/// 里省略 `arguments`，参数只在 delta 与 `item.done` 上出现。身份事件必须
/// 接受这种形状，否则一次工具调用会让整轮失败。
#[test]
fn function_call_added_without_arguments_is_accepted() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    let added = required_chunk(
        adapter.map_event(json!({
            "type":"response.output_item.added",
            "output_index":1,
            "item":{
                "id":"fc_1",
                "type":"function_call",
                "call_id":"call_1",
                "name":"read_file",
                "status":"in_progress"
            }
        })),
        "function_call added without arguments",
    )?;
    assert_eq!(first_tool_delta(&added)?.id.as_deref(), Some("call_1"));
    assert_eq!(
        tool_arguments(&added),
        None,
        "没有初始参数时不得发出空 delta"
    );

    let delta = required_chunk(
        adapter.map_event(json!({
            "type":"response.function_call_arguments.delta",
            "output_index":1,
            "item_id":"fc_1",
            "delta":"{\"path\":\"/etc/hostname\"}"
        })),
        "arguments delta",
    )?;
    assert_eq!(tool_arguments(&delta), Some("{\"path\":\"/etc/hostname\"}"));

    let done = adapter.map_event(json!({
        "type":"response.output_item.done",
        "output_index":1,
        "item":{
            "id":"fc_1",
            "type":"function_call",
            "call_id":"call_1",
            "name":"read_file",
            "status":"completed",
            "arguments":"{\"path\":\"/etc/hostname\"}"
        }
    }))?;
    assert!(done.is_none(), "终态参数已由 delta 补齐，不应重复发出增量");
    Ok(())
}

#[test]
fn function_argument_terminal_events_emit_only_unseen_suffix() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    let added = required_chunk(
            adapter.map_event(json!({
                "type":"response.output_item.added",
                "output_index":2,
                "item":{"id":"fc_7","type":"function_call","call_id":"call_7","name":"read","arguments":""}
            })),
            "function_call added event",
        )?;
    let added_delta = first_tool_delta(&added)?;
    assert_eq!(added_delta.index, 2);
    assert_eq!(added_delta.id.as_deref(), Some("call_7"));
    assert_eq!(
        added_delta
            .function
            .as_ref()
            .and_then(|function| function.name.as_deref()),
        Some("read")
    );
    assert_eq!(tool_arguments(&added), None);

    let delta = required_chunk(
        adapter.map_event(json!({
            "type":"response.function_call_arguments.delta",
            "item_id":"fc_7",
            "output_index":2,
            "delta":"{\"q\":"
        })),
        "function arguments delta",
    )?;
    assert_eq!(tool_arguments(&delta), Some("{\"q\":"));

    let done = required_chunk(
        adapter.map_event(json!({
            "type":"response.function_call_arguments.done",
            "item_id":"fc_7",
            "output_index":2,
            "arguments":"{\"q\":\"rust\"}"
        })),
        "function arguments done suffix",
    )?;
    assert_eq!(tool_arguments(&done), Some("\"rust\"}"));

    let item_done = adapter.map_event(json!({
            "type":"response.output_item.done",
            "output_index":2,
            "item":{"id":"fc_7","type":"function_call","call_id":"call_7","name":"read","arguments":"{\"q\":\"rust\"}"}
        }))?;
    assert!(item_done.is_none());
    Ok(())
}

#[test]
fn function_argument_terminal_event_rejects_mismatch() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    let _added = adapter.map_event(json!({
        "type":"response.output_item.added",
        "output_index":1,
        "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":""}
    }))?;
    let _delta = adapter.map_event(json!({
        "type":"response.function_call_arguments.delta",
        "item_id":"fc_1",
        "output_index":1,
        "delta":"not-json"
    }))?;
    let result = adapter.map_event(json!({
        "type":"response.function_call_arguments.done",
        "item_id":"fc_1",
        "output_index":1,
        "arguments":"{}"
    }));
    assert!(is_invalid_response(&result));
    Ok(())
}

#[test]
fn refusal_and_reasoning_terminal_events_map_without_duplication() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    let refusal_delta = required_chunk(
        adapter.map_event(json!({
            "type":"response.refusal.delta",
            "item_id":"msg_1",
            "output_index":0,
            "content_index":0,
            "delta":"can"
        })),
        "refusal delta",
    )?;
    assert_eq!(refusal_delta.delta.content.as_deref(), Some("can"));
    let refusal_done = required_chunk(
        adapter.map_event(json!({
            "type":"response.refusal.done",
            "item_id":"msg_1",
            "output_index":0,
            "content_index":0,
            "refusal":"cannot"
        })),
        "refusal done suffix",
    )?;
    assert_eq!(refusal_done.delta.content.as_deref(), Some("not"));
    let repeated_refusal_done = adapter.map_event(json!({
        "type":"response.refusal.done",
        "item_id":"msg_1",
        "output_index":0,
        "content_index":0,
        "refusal":"cannot"
    }))?;
    assert!(repeated_refusal_done.is_none());

    let reasoning_delta = required_chunk(
        adapter.map_event(json!({
            "type":"response.reasoning_text.delta",
            "item_id":"rs_1",
            "output_index":1,
            "content_index":0,
            "delta":"think"
        })),
        "reasoning text delta",
    )?;
    assert_eq!(
        reasoning_delta.delta.reasoning_content.as_deref(),
        Some("think")
    );
    let reasoning_done = required_chunk(
        adapter.map_event(json!({
            "type":"response.reasoning_text.done",
            "item_id":"rs_1",
            "output_index":1,
            "content_index":0,
            "text":"thinking"
        })),
        "reasoning text done suffix",
    )?;
    assert_eq!(
        reasoning_done.delta.reasoning_content.as_deref(),
        Some("ing")
    );
    Ok(())
}

#[test]
fn output_item_terminals_map_tool_and_opaque_reasoning() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    let tool = required_chunk(
            adapter.map_event(json!({
                "type":"response.output_item.done",
                "output_index":3,
                "item":{"id":"fc_3","type":"function_call","call_id":"call_3","name":"lookup","arguments":"{}"}
            })),
            "terminal function_call item",
        )?;
    let tool_delta = first_tool_delta(&tool)?;
    assert_eq!(tool_delta.id.as_deref(), Some("call_3"));
    assert_eq!(tool_arguments(&tool), Some("{}"));

    let reasoning = required_chunk(
            adapter.map_event(json!({
                "type":"response.output_item.done",
                "output_index":4,
                "item":{"id":"rs_4","type":"reasoning","encrypted_content":"encrypted","summary":[{"type":"summary_text","text":"summary"}]}
            })),
            "terminal reasoning item",
        )?;
    assert!(reasoning.delta.reasoning_blocks.as_ref().is_some_and(|blocks| {
            matches!(
                blocks.first(),
                Some(ReasoningBlock::Opaque { id, data, summary, .. })
                    if id == "rs_4" && data == "encrypted" && summary.first().is_some_and(|text| text == "summary")
            )
        }));

    let _partial = adapter.map_event(json!({
        "type":"response.output_text.delta",
        "item_id":"msg_5",
        "output_index":5,
        "content_index":0,
        "delta":"hel"
    }))?;
    let message_suffix = required_chunk(
        adapter.map_event(json!({
            "type":"response.output_item.done",
            "output_index":5,
            "item":{"id":"msg_5","type":"message","content":[{"type":"output_text","text":"hello"}]}
        })),
        "terminal message item suffix",
    )?;
    assert_eq!(message_suffix.delta.content.as_deref(), Some("lo"));
    let repeated_message = adapter.map_event(json!({
        "type":"response.output_item.done",
        "output_index":5,
        "item":{"id":"msg_5","type":"message","content":[{"type":"output_text","text":"hello"}]}
    }))?;
    assert!(repeated_message.is_none());

    let message_without_delta = required_chunk(
            adapter.map_event(json!({
                "type":"response.output_item.done",
                "output_index":6,
                "item":{"id":"msg_6","type":"message","content":[{"type":"refusal","refusal":"cannot comply"}]}
            })),
            "terminal message item without deltas",
        )?;
    assert_eq!(
        message_without_delta.delta.content.as_deref(),
        Some("cannot comply")
    );
    Ok(())
}

#[test]
fn stream_events_reject_missing_required_identity() {
    let invalid_events = [
        json!({
            "type":"response.output_text.delta",
            "item_id":"msg_1",
            "content_index":0,
            "delta":"text"
        }),
        json!({
            "type":"response.output_item.added",
            "output_index":0,
            "item":{"type":"function_call","call_id":"call_1","name":"read","arguments":""}
        }),
        json!({
            "type":"response.output_item.added",
            "output_index":0,
            "item":{"id":"fc_1","type":"function_call","call_id":"","name":"read","arguments":""}
        }),
        json!({
            "type":"response.output_item.added",
            "output_index":0,
            "item":{"id":"fc_1","type":"function_call","call_id":"call_1","arguments":""}
        }),
        json!({
            "type":"response.output_item.done",
            "output_index":0,
            "item":{"id":"rs_1","type":"reasoning"}
        }),
    ];
    for event in invalid_events {
        let mut adapter = ResponsesStreamAdapter::default();
        let result = adapter.map_event(event);
        assert!(is_invalid_response(&result));
    }
}

#[test]
fn terminal_events_require_completed_response_even_without_error() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    for status in ["failed", "cancelled", "incomplete", "in_progress"] {
        let result = adapter.map_event(json!({
            "type":"response.completed",
            "response":{"id":"resp_1","status":status,"output":[]}
        }));
        assert!(
            is_incomplete_response(&result),
            "status {status} was accepted"
        );
    }
    for event_type in [
        "response.failed",
        "response.cancelled",
        "response.incomplete",
    ] {
        let result = adapter.map_event(json!({
            "type":event_type,
            "response":{"id":"resp_1","status":event_type,"output":[]}
        }));
        assert!(is_incomplete_response(&result));
    }

    let terminal = required_chunk(
            adapter.map_event(json!({
                "type":"response.completed",
                "response":{"id":"resp_1","status":"completed","output":[{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"done"}]}],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}}
            })),
            "completed terminal event",
        )?;
    assert_eq!(terminal.finish_reason.as_deref(), Some("stop"));
    assert_eq!(terminal.usage.and_then(|usage| usage.total_tokens), Some(5));
    Ok(())
}

#[tokio::test]
async fn delta_then_done_without_completed_fails() -> Result<()> {
    let raw_stream = futures::stream::iter(vec![
        Ok(JsonSseEvent::Data(json!({
            "type":"response.output_text.delta",
            "item_id":"msg_1",
            "output_index":0,
            "content_index":0,
            "delta":"partial"
        }))),
        Ok(JsonSseEvent::Done),
    ]);
    let mut stream = adapt_responses_stream(raw_stream, "test-provider".into(), None);
    let first = stream
        .next()
        .await
        .ok_or_else(|| invalid_response("adapted stream omitted the text delta before [DONE]"))??;
    assert_eq!(first.delta.content.as_deref(), Some("partial"));
    let terminal = stream.next().await.ok_or_else(|| {
        invalid_response("adapted stream omitted missing-completed error at [DONE]")
    })?;
    assert!(is_incomplete_response(&terminal));
    assert!(stream.next().await.is_none());
    Ok(())
}

#[tokio::test]
async fn delta_then_eof_without_completed_fails() -> Result<()> {
    let raw_stream = futures::stream::iter(vec![Ok(JsonSseEvent::Data(json!({
        "type":"response.output_text.delta",
        "item_id":"msg_1",
        "output_index":0,
        "content_index":0,
        "delta":"partial"
    })))]);
    let mut stream = adapt_responses_stream(raw_stream, "test-provider".into(), None);
    let first = stream
        .next()
        .await
        .ok_or_else(|| invalid_response("adapted stream omitted the text delta before EOF"))??;
    assert_eq!(first.delta.content.as_deref(), Some("partial"));
    let terminal = stream
        .next()
        .await
        .ok_or_else(|| invalid_response("adapted stream omitted missing-completed error at EOF"))?;
    assert!(is_incomplete_response(&terminal));
    assert!(stream.next().await.is_none());
    Ok(())
}

#[tokio::test]
async fn completed_then_done_emits_single_finish() -> Result<()> {
    let raw_stream = futures::stream::iter(vec![
        Ok(JsonSseEvent::Data(json!({
            "type":"response.completed",
            "response":{"id":"resp_1","status":"completed","output":[{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"done"}]}]}
        }))),
        Ok(JsonSseEvent::Done),
    ]);
    let items = adapt_responses_stream(raw_stream, "test-provider".into(), None)
        .collect::<Vec<_>>()
        .await;
    assert_eq!(items.len(), 1);
    let Some(Ok(terminal)) = items.first() else {
        return Err(invalid_response(
            "completed stream did not emit one successful terminal chunk",
        ));
    };
    assert_eq!(terminal.finish_reason.as_deref(), Some("stop"));
    Ok(())
}

#[test]
fn completed_rejects_following_semantic_or_duplicate_terminal_event() -> Result<()> {
    let completed = json!({
        "type":"response.completed",
        "response":{"id":"resp_1","status":"completed","output":[{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"done"}]}]}
    });
    let mut semantic_adapter = ResponsesStreamAdapter::default();
    let _terminal = semantic_adapter.map_event(completed.clone())?;
    let semantic = semantic_adapter.map_event(json!({
        "type":"response.output_text.delta",
        "item_id":"msg_1",
        "output_index":0,
        "content_index":0,
        "delta":"late"
    }));
    assert!(is_invalid_response(&semantic));

    let mut duplicate_adapter = ResponsesStreamAdapter::default();
    let _terminal = duplicate_adapter.map_event(completed.clone())?;
    let duplicate = duplicate_adapter.map_event(completed);
    assert!(is_invalid_response(&duplicate));
    Ok(())
}
