use super::*;
use echo_core::error::ReactError;

fn partial(error: ReactError) -> Result<Message> {
    match error {
        ReactError::Llm(error) => match *error {
            LlmError::IncompleteResponse { partial } => Ok(*partial),
            other => Err(invalid_response(format!("expected partial, got {other}"))),
        },
        other => Err(other),
    }
}

fn response() -> Value {
    json!({"id":"real-response","status":"completed","output":[
        {"type":"message","id":"message-A","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"正文🙂","annotations":[]}]},
        {"type":"reasoning","id":"reason-A","encrypted_content":"sealed-A","summary":[{"type":"summary_text","text":"摘要🙂"}],"content":[{"type":"reasoning_text","text":"公开原文"}]},
        {"type":"function_call","id":"fc-A","call_id":"call-A","name":"inspect","arguments":"{\"x\":1}"}
    ]})
}

fn before_created() -> [Value; 3] {
    [
        json!({"type":"response.output_text.delta","item_id":"message-A","output_index":0,"content_index":0,"delta":"正文"}),
        json!({"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","id":"fc-A","call_id":"call-A","name":"inspect","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"fc-A","output_index":2,"delta":"{\"x\":"}),
    ]
}

#[test]
fn before_created_eof_keeps_unknown_native_source_without_generated_id() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    for event in before_created() {
        if let Some(chunk) = adapter.map_event(event)? {
            for block in chunk.delta.assistant_blocks.as_deref().unwrap_or_default() {
                assert!(block.provider_source.is_none(), "内部fallback不是服务原ID");
                assert!(!block.request_id.is_empty(), "canonical内部身份仍稳定");
            }
            assert!(chunk.finish_reason.is_none());
        }
    }
    let message = partial(
        adapter
            .validate_transport_end("EOF")
            .err()
            .ok_or_else(|| invalid_response("EOF accepted"))?,
    )?;
    assert!(
        message
            .provider_response
            .as_ref()
            .and_then(|record| record.request_id.as_ref())
            .is_none()
    );
    assert!(
        message
            .assistant_blocks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .all(|block| block.provider_source.is_none())
    );
    let tool = message
        .tool_calls
        .as_ref()
        .and_then(|tools| tools.first())
        .ok_or_else(|| invalid_response("partial tool missing"))?;
    let source = tool
        .provider_source
        .as_ref()
        .ok_or_else(|| invalid_response("partial tool coordinates missing"))?;
    assert!(source.request_id.is_empty());
    assert_eq!(source.output_index, 2);
    assert_eq!(tool.id, "call-A");
    assert_eq!(tool.function.arguments, "{\"x\":");
    Ok(())
}

fn replay_late_id(boundary: &str) -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    let mut blocks = Vec::new();
    let mut deltas = Vec::new();
    let mut text = String::new();
    let mut finishes = 0;
    for event in before_created() {
        if let Some(chunk) = adapter.map_event(event)? {
            text.push_str(chunk.delta.content.as_deref().unwrap_or_default());
            blocks.extend(chunk.delta.assistant_blocks.unwrap_or_default());
            deltas.extend(chunk.delta.tool_calls.unwrap_or_default());
        }
    }
    let canonical = blocks
        .first()
        .map(|block| block.request_id.clone())
        .ok_or_else(|| invalid_response("early block missing"))?;
    if boundary != "completed"
        && let Some(chunk) = adapter.map_event(
            json!({"type":boundary,"response":{"id":"real-response","status":"in_progress"}}),
        )?
    {
        assert!(chunk.finish_reason.is_none());
        assert!(chunk.delta.content.is_none());
        blocks.extend(chunk.delta.assistant_blocks.unwrap_or_default());
        deltas.extend(chunk.delta.tool_calls.unwrap_or_default());
    }
    if let Some(chunk) =
        adapter.map_event(json!({"type":"response.completed","response":response()}))?
    {
        finishes += usize::from(chunk.finish_reason.is_some());
        text.push_str(chunk.delta.content.as_deref().unwrap_or_default());
        blocks.extend(chunk.delta.assistant_blocks.unwrap_or_default());
        deltas.extend(chunk.delta.tool_calls.unwrap_or_default());
    }
    adapter.validate_transport_end("EOF")?;
    assert_eq!(finishes, 1);
    assert_eq!(text, "正文🙂");
    assert!(
        blocks.iter().all(|block| block.request_id == canonical),
        "late nativeID不能改既发canonical身份"
    );
    assert!(
        blocks
            .iter()
            .filter_map(|block| block.provider_source.as_ref())
            .all(|source| source.request_id == "real-response")
    );
    let names = deltas
        .iter()
        .filter_map(|delta| delta.function.as_ref().and_then(|f| f.name.as_deref()))
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["inspect"]);
    let args = deltas
        .iter()
        .filter_map(|delta| delta.function.as_ref().and_then(|f| f.arguments.as_deref()))
        .collect::<String>();
    assert_eq!(args, "{\"x\":1}");
    let tool_source = deltas
        .iter()
        .filter_map(|delta| delta.provider_source.as_ref())
        .next_back()
        .cloned()
        .ok_or_else(|| invalid_response("bound tool source missing"))?;
    assert_eq!(tool_source.request_id, "real-response");
    let mut message = Message::assistant(text);
    message.assistant_blocks = Some(blocks);
    message.tool_calls = Some(vec![ToolCall {
        provider_source: Some(tool_source),
        id: "call-A".into(),
        call_type: "function".into(),
        function: FunctionCall {
            name: "inspect".into(),
            arguments: args,
        },
    }]);
    let restored: Message = serde_json::from_value(serde_json::to_value(message)?)?;
    // 原生ID绑定与replay前缀是独立因果；完整下一请求由单列replay组覆盖。
    assert!(
        restored
            .assistant_blocks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|block| block
                .provider_source
                .as_ref()
                .is_some_and(|source| source.request_id == "real-response"))
    );
    Ok(())
}

#[test]
fn late_created_inprogress_or_completed_binds_all_coordinates_without_repeating_payload()
-> Result<()> {
    for boundary in ["response.created", "response.in_progress", "completed"] {
        replay_late_id(boundary)?;
    }
    Ok(())
}

#[test]
fn missing_native_id_success_is_protocol_error_in_both_modes() -> Result<()> {
    for id in [None, Some(json!(""))] {
        let mut raw = response();
        let object = raw
            .as_object_mut()
            .ok_or_else(|| invalid_response("fixture missing"))?;
        object.remove("id");
        if let Some(id) = id {
            object.insert("id".into(), id);
        }
        let error = response_to_chat(raw.clone())
            .err()
            .ok_or_else(|| invalid_response("missing native ID accepted"))?;
        assert!(
            matches!(error,ReactError::Llm(ref error)if matches!(error.as_ref(),LlmError::InvalidResponse(_))),
            "完整成功缺ID应是协议损坏，不是D2"
        );
        let mut adapter = ResponsesStreamAdapter::default();
        let error = adapter
            .map_event(json!({"type":"response.completed","response":raw}))
            .err()
            .ok_or_else(|| invalid_response("missing native ID accepted"))?;
        assert!(
            matches!(error,ReactError::Llm(ref error)if matches!(error.as_ref(),LlmError::InvalidResponse(_))),
            "流式成功缺ID保持协议错误"
        );
    }
    Ok(())
}

#[test]
fn metadata_only_eof_stays_incomplete_with_no_generated_native_identity() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    let chunk = adapter
        .map_event(
            json!({"type":"response.created","response":{"model":"native","status":"in_progress"}}),
        )?
        .ok_or_else(|| invalid_response("metadata chunk missing"))?;
    assert!(chunk.finish_reason.is_none());
    assert_eq!(
        chunk
            .delta
            .provider_response
            .as_ref()
            .and_then(|record| record.request_id.as_ref()),
        None
    );
    let message = partial(
        adapter
            .validate_transport_end("EOF")
            .err()
            .ok_or_else(|| invalid_response("EOF accepted"))?,
    )?;
    assert_eq!(
        message
            .provider_response
            .and_then(|record| record.request_id),
        None
    );
    assert!(message.tool_calls.is_none());
    Ok(())
}

#[test]
fn late_id_then_eof_backfills_partial_assistant_and_tool_coordinates() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    for event in before_created() {
        adapter.map_event(event)?;
    }
    adapter.map_event(json!({"type":"response.in_progress","response":{"id":"real-response","status":"in_progress"}}))?;
    let message = partial(
        adapter
            .validate_transport_end("EOF")
            .err()
            .ok_or_else(|| invalid_response("EOF accepted"))?,
    )?;
    assert_eq!(message.content.as_text().as_deref(), Some("正文"));
    let blocks = message
        .assistant_blocks
        .as_deref()
        .ok_or_else(|| invalid_response("partial blocks missing"))?;
    assert!(!blocks.is_empty(), "不能以空集合all()冒充Source回填通过");
    let tools = message
        .tool_calls
        .as_deref()
        .ok_or_else(|| invalid_response("partial tools missing"))?;
    assert_eq!(tools.len(), 1);
    let tool = tools
        .first()
        .ok_or_else(|| invalid_response("partial tool missing"))?;
    assert_eq!(tool.id, "call-A");
    assert_eq!(tool.function.name, "inspect");
    assert_eq!(tool.function.arguments, "{\"x\":");
    assert_eq!(
        tool.provider_source
            .as_ref()
            .map(|source| source.output_index),
        Some(2)
    );
    assert!(
        message
            .assistant_blocks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .all(|block| block
                .provider_source
                .as_ref()
                .is_some_and(|source| source.request_id == "real-response"))
    );
    assert!(
        message
            .tool_calls
            .as_deref()
            .unwrap_or_default()
            .iter()
            .all(|tool| tool
                .provider_source
                .as_ref()
                .is_some_and(|source| source.request_id == "real-response"))
    );
    Ok(())
}

#[test]
fn stream_item_identity_diagnostic_preserves_original_rejection() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_native_event(json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"original-item","role":"assistant","content":[]}}))?;
    let error = adapter
            .map_native_event(json!({"type":"response.output_text.delta","output_index":0,"item_id":"different-item","content_index":0,"delta":"不应进入诊断的正文"}))
            .err()
            .ok_or_else(|| invalid_response("changed output identity unexpectedly accepted"))?;
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("event=response.output_text.delta"));
    assert!(diagnostic.contains("output_index=0, id_changed=true"));
    assert!(diagnostic.contains("previous_type=message, current_type=message"));
    assert!(!diagnostic.contains("不应进入诊断的正文"));
    assert!(!diagnostic.contains("original-item"));
    assert!(!diagnostic.contains("different-item"));
    assert_eq!(
        adapter.observed_item(0).map(|item| item.0.as_str()),
        Some("original-item")
    );
    Ok(())
}

#[test]
fn known_native_id_change_rejects_without_overwriting_first_identity() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_event(
        json!({"type":"response.created","response":{"id":"first","status":"in_progress"}}),
    )?;
    adapter.map_event(json!({"type":"response.output_text.delta","item_id":"message-A","output_index":0,"content_index":0,"delta":"正文"}))?;
    let mut next = response();
    next.as_object_mut()
        .ok_or_else(|| invalid_response("fixture missing"))?
        .insert("id".into(), json!("other"));
    assert!(
        adapter
            .map_event(json!({"type":"response.completed","response":next}))
            .is_err()
    );
    let message = partial(
        adapter
            .validate_transport_end("EOF")
            .err()
            .ok_or_else(|| invalid_response("EOF accepted"))?,
    )?;
    assert_eq!(
        message
            .provider_response
            .and_then(|record| record.request_id),
        Some("first".into())
    );
    Ok(())
}

#[test]
fn nonstream_incomplete_without_native_id_keeps_only_existing_tool_unknown_exception() -> Result<()>
{
    let mut native = response();
    let object = native
        .as_object_mut()
        .ok_or_else(|| invalid_response("fixture missing"))?;
    object.remove("id");
    object.insert("status".into(), json!("incomplete"));
    let error = response_to_chat(native)
        .err()
        .ok_or_else(|| invalid_response("incomplete accepted"))?;
    let message = partial(error)?;
    assert_eq!(
        message
            .provider_response
            .as_ref()
            .and_then(|record| record.request_id.as_ref()),
        None
    );
    assert!(
        message
            .assistant_blocks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .all(|block| block.provider_source.is_none())
    );
    assert!(
        message
            .tool_calls
            .as_deref()
            .unwrap_or_default()
            .iter()
            .all(|tool| tool
                .provider_source
                .as_ref()
                .is_some_and(|source| source.request_id.is_empty()))
    );
    Ok(())
}

#[test]
fn known_native_id_keeps_opaque_public_parts_and_tool_replay_order() -> Result<()> {
    let raw = response();
    let message = response_to_chat(raw.clone())?.message;
    assert!(
        message
            .assistant_blocks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .all(|block| block
                .provider_source
                .as_ref()
                .is_some_and(|source| source.request_id == "real-response"))
    );
    let restored: Message = serde_json::from_value(serde_json::to_value(message)?)?;
    assert_eq!(
        messages_to_input(&[restored])?,
        raw.get("output")
            .cloned()
            .ok_or_else(|| invalid_response("fixture output missing"))?
    );
    Ok(())
}
#[test]
fn before_created_item_done_late_incomplete_id_validates_original_text() -> Result<()> {
    for text in ["原文🙂", "冲突"] {
        let mut adapter = ResponsesStreamAdapter::default();
        adapter.map_event(json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"reason-A","content":[{"type":"reasoning_text","text":"原文🙂"}]}}))?;
        let raw = json!({"id":"late-real","status":"incomplete","output":[{"type":"reasoning","id":"reason-A","content":[{"type":"reasoning_text","text":text}]}]});
        let error = adapter
            .map_event(json!({"type":"response.incomplete","response":raw}))
            .err()
            .ok_or_else(|| invalid_response("incomplete accepted"))?;
        if text == "原文🙂" {
            let message = partial(error)?;
            assert_eq!(
                message
                    .provider_response
                    .and_then(|record| record.request_id),
                Some("late-real".into())
            );
        } else {
            assert!(
                matches!(error,ReactError::Llm(ref error)if matches!(error.as_ref(),LlmError::InvalidResponse(_)))
            );
        }
    }
    Ok(())
}
#[test]
fn known_native_id_is_retained_when_incomplete_omits_outer_id() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_event(
        json!({"type":"response.created","response":{"id":"known-real","status":"in_progress"}}),
    )?;
    let native = json!({"status":"incomplete","output":[{"type":"message","id":"message-A","role":"assistant","content":[{"type":"output_text","text":"已收正文🙂","annotations":[]}]},{"type":"function_call","id":"fc-A","call_id":"call-A","name":"inspect","arguments":"{\"x\":"}]});
    let error = adapter
        .map_event(json!({"type":"response.incomplete","response":native}))
        .err()
        .ok_or_else(|| invalid_response("incomplete accepted"))?;
    let message = partial(error)?;
    assert_eq!(message.content.as_text().as_deref(), Some("已收正文🙂"));
    assert_eq!(
        message
            .provider_response
            .as_ref()
            .and_then(|record| record.request_id.as_deref()),
        Some("known-real")
    );
    let blocks = message
        .assistant_blocks
        .as_deref()
        .ok_or_else(|| invalid_response("partial blocks missing"))?;
    assert!(!blocks.is_empty());
    assert!(blocks.iter().all(|block| {
        block
            .provider_source
            .as_ref()
            .is_some_and(|source| source.request_id == "known-real")
    }));
    let tool = message
        .tool_calls
        .as_ref()
        .and_then(|calls| calls.first())
        .ok_or_else(|| invalid_response("partial tool missing"))?;
    assert_eq!(
        tool.provider_source
            .as_ref()
            .map(|source| source.request_id.as_str()),
        Some("known-real")
    );
    assert_eq!(tool.id, "call-A");
    assert_eq!(tool.function.arguments, "{\"x\":");
    Ok(())
}
