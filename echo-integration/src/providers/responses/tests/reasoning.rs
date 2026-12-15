use super::*;
fn response() -> Value {
    json!({"id":"plain-response","status":"completed","output":[
        {"id":"plain-reason","type":"reasoning","content":[{"type":"reasoning_text","text":"公开推理🙂"}]},
        {"id":"plain-answer","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"answer"}]}]})
}
#[test]
fn neutral_content_parts_still_reject_changed_and_reused_ids() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_native_event(json!({"type":"response.content_part.added","output_index":0,"item_id":"original","content_index":0,"part":{"type":"reasoning_text","text":""}}))?;
    assert!(adapter.map_native_event(json!({"type":"response.content_part.added","output_index":0,"item_id":"changed","content_index":0,"part":{"type":"reasoning_text","text":""}})).is_err());
    assert!(adapter.map_native_event(json!({"type":"response.content_part.added","output_index":1,"item_id":"original","content_index":0,"part":{"type":"reasoning_text","text":""}})).is_err());
    adapter.map_native_event(json!({"type":"response.output_item.added","output_index":0,"item":{"id":"original","type":"reasoning","content":[]}}))?;
    assert!(adapter.map_native_event(json!({"type":"response.output_item.done","output_index":0,"item":{"id":"original","type":"message","role":"assistant","content":[]}})).is_err());
    assert_eq!(
        adapter.observed_item(0).and_then(|item| item.1.as_deref()),
        Some("reasoning")
    );
    Ok(())
}
#[test]
fn reasoning_content_part_events_keep_the_output_item_type() -> Result<()> {
    let full = response();
    let mut adapter = ResponsesStreamAdapter::default();
    let mut chunks = Vec::new();
    for event in [
        json!({"type":"response.created","response":{"id":"plain-response"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"plain-reason","type":"reasoning","content":[]}}),
        json!({"type":"response.content_part.added","output_index":0,"item_id":"plain-reason","content_index":0,"part":{"type":"reasoning_text","text":""}}),
        json!({"type":"response.reasoning_text.delta","output_index":0,"item_id":"plain-reason","content_index":0,"delta":"公开推理🙂"}),
        json!({"type":"response.content_part.done","output_index":0,"item_id":"plain-reason","content_index":0,"part":{"type":"reasoning_text","text":"公开推理🙂"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":full.pointer("/output/0").cloned().ok_or_else(||invalid_response("missing reasoning fixture"))?}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"plain-answer","type":"message","role":"assistant","content":[]}}),
        json!({"type":"response.content_part.added","output_index":1,"item_id":"plain-answer","content_index":0,"part":{"type":"output_text","text":""}}),
        json!({"type":"response.output_text.delta","output_index":1,"item_id":"plain-answer","content_index":0,"delta":"answer"}),
        json!({"type":"response.output_item.done","output_index":1,"item":full.pointer("/output/1").cloned().ok_or_else(||invalid_response("missing answer fixture"))?}),
        json!({"type":"response.completed","response":full}),
    ] {
        if let Some(chunk) = adapter.map_event(event)? {
            chunks.push(chunk);
        }
    }
    let reasoning = chunks
        .iter()
        .flat_map(|c| c.delta.assistant_blocks.iter().flatten())
        .filter(|b| b.phase == AssistantPhase::Reasoning)
        .map(|b| b.delta.as_str())
        .collect::<String>();
    assert_eq!(reasoning, "公开推理🙂");
    assert_eq!(
        chunks
            .iter()
            .filter_map(|c| c.delta.content.as_deref())
            .collect::<String>(),
        "answer"
    );
    assert_eq!(
        chunks.iter().filter(|c| c.finish_reason.is_some()).count(),
        1
    );
    adapter.validate_transport_end("EOF")?;
    Ok(())
}
#[test]
fn plaintext_reasoning_nonstream_preserves_original_content_identity_without_opaque() -> Result<()>
{
    let original = response();
    let converted = response_to_chat(original.clone())?;
    assert_eq!(
        converted.message.reasoning_content.as_deref(),
        Some("公开推理🙂")
    );
    assert!(converted.message.reasoning_blocks.is_none());
    let blocks = converted
        .message
        .assistant_blocks
        .as_deref()
        .ok_or_else(|| invalid_response("missing native blocks"))?;
    assert!(
        blocks
            .iter()
            .any(|block| block.block_id == "plain-reason:content:0"
                && block.request_id == "plain-response"
                && block.phase == AssistantPhase::Reasoning
                && block.delta == "公开推理🙂"
                && block.reasoning.is_none())
    );
    assert_eq!(converted.raw.extra, Some(original));
    Ok(())
}
#[test]
fn plaintext_reasoning_delta_item_done_and_response_complete_do_not_duplicate() -> Result<()> {
    let full = response();
    let mut adapter = ResponsesStreamAdapter::default();
    let mut chunks = Vec::new();
    for event in [
        json!({"type":"response.created","response":{"id":"plain-response"}}),
        json!({"type":"response.reasoning_text.delta","item_id":"plain-reason","output_index":0,"content_index":0,"delta":"公开"}),
        json!({"type":"response.output_item.done","output_index":0,"item":full.pointer("/output/0").cloned().ok_or_else(||invalid_response("missing fixture item"))?}),
        json!({"type":"response.completed","response":full}),
    ] {
        if let Some(chunk) = adapter.map_event(event)? {
            chunks.push(chunk);
        }
    }
    let text: String = chunks
        .iter()
        .flat_map(|chunk| chunk.delta.assistant_blocks.iter().flatten())
        .filter(|block| block.block_id == "plain-reason:content:0")
        .map(|block| block.delta.as_str())
        .collect();
    assert_eq!(text, "公开推理🙂");
    assert_eq!(
        chunks
            .iter()
            .filter(|chunk| chunk.finish_reason.is_some())
            .count(),
        1
    );
    assert!(
        chunks
            .iter()
            .all(|chunk| chunk.delta.reasoning_blocks.is_none())
    );
    adapter.validate_transport_end("EOF")?;
    Ok(())
}
#[test]
fn plaintext_reasoning_terminal_must_not_override_observed_content() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_event(json!({"type":"response.reasoning_text.delta","item_id":"plain-reason","output_index":0,"content_index":0,"delta":"原始"}))?;
    let item = json!({"id":"plain-reason","type":"reasoning","content":[{"type":"reasoning_text","text":"冲突"}]});
    assert!(
        adapter
            .map_event(json!({"type":"response.output_item.done","output_index":0,"item":item}))
            .is_err()
    );
    Ok(())
}

#[test]
fn plaintext_reasoning_full_terminal_and_prefix_have_both_public_fields_in_parity() -> Result<()> {
    for prefix in [None, Some("公开")] {
        let mut adapter = ResponsesStreamAdapter::default();
        let mut chunks = Vec::new();
        adapter.map_event(json!({"type":"response.created","response":{"id":"plain-response"}}))?;
        if let Some(prefix) = prefix
                && let Some(chunk)=adapter.map_event(json!({"type":"response.reasoning_text.delta","item_id":"plain-reason","output_index":0,"content_index":0,"delta":prefix}))? {
                chunks.push(chunk);
            }
        if let Some(chunk) =
            adapter.map_event(json!({"type":"response.completed","response":response()}))?
        {
            chunks.push(chunk);
        }
        let compat: String = chunks
            .iter()
            .filter_map(|chunk| chunk.delta.reasoning_content.as_deref())
            .collect();
        let canonical: String = chunks
            .iter()
            .flat_map(|chunk| chunk.delta.assistant_blocks.iter().flatten())
            .filter(|block| block.phase == AssistantPhase::Reasoning)
            .map(|block| block.delta.as_str())
            .collect();
        assert_eq!(compat, "公开推理🙂");
        assert_eq!(canonical, compat);
    }
    Ok(())
}

#[test]
fn plaintext_reasoning_original_items_roundtrip_to_next_request_in_stream_and_nonstream()
-> Result<()> {
    let full = response();
    let response = response_to_chat(full.clone())?;
    let restored: Message = serde_json::from_value(serde_json::to_value(response.message)?)?;
    let input = messages_to_input(&[restored])?;
    assert_eq!(
        input.pointer("/0/id").and_then(Value::as_str),
        Some("plain-reason")
    );
    assert_eq!(
        input.pointer("/0/type").and_then(Value::as_str),
        Some("reasoning")
    );
    assert_eq!(
        input.pointer("/0/content/0/type").and_then(Value::as_str),
        Some("reasoning_text")
    );
    assert_eq!(
        input.pointer("/0/content/0/text").and_then(Value::as_str),
        Some("公开推理🙂")
    );
    assert!(input.pointer("/0/encrypted_content").is_none());
    assert_eq!(
        input.pointer("/1/id").and_then(Value::as_str),
        Some("plain-answer")
    );
    let mut adapter = ResponsesStreamAdapter::default();
    let mut blocks = Vec::new();
    for event in [
        json!({"type":"response.created","response":{"id":"plain-response"}}),
        json!({"type":"response.reasoning_text.delta","item_id":"plain-reason","output_index":0,"content_index":0,"delta":"公开"}),
        json!({"type":"response.completed","response":full}),
    ] {
        if let Some(chunk) = adapter.map_event(event)? {
            blocks.extend(chunk.delta.assistant_blocks.unwrap_or_default());
        }
    }
    let mut accumulated = Message::assistant("answer".to_string());
    accumulated.provider_response = adapter.observation().cloned();
    accumulated.assistant_blocks = Some(blocks);
    let restored: Message = serde_json::from_value(serde_json::to_value(accumulated)?)?;
    let replay = messages_to_input(&[restored])?;
    assert_eq!(
        replay, input,
        "流/非流都必须保同一原item/content类型、文字与顺序"
    );
    Ok(())
}

#[test]
fn terminal_can_supply_original_encrypted_payload_after_public_reasoning_item() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_event(json!({"type":"response.created","response":{"id":"plain-response"}}))?;
    let mut full = response();
    adapter.map_event(json!({"type":"response.output_item.done","output_index":0,"item":full.pointer("/output/0").cloned().ok_or_else(||invalid_response("missing fixture item"))?}))?;
    full.pointer_mut("/output/0")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| invalid_response("missing reasoning object"))?
        .insert("encrypted_content".into(), json!("original-encrypted"));
    let terminal = adapter
        .map_event(json!({"type":"response.completed","response":full}))?
        .ok_or_else(|| invalid_response("missing terminal"))?;
    assert!(terminal.delta.reasoning_blocks.as_deref().unwrap_or_default().iter().any(|block|matches!(block,ReasoningBlock::Opaque {data,..}if data=="original-encrypted")));
    Ok(())
}
