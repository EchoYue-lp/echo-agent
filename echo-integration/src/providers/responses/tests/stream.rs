use super::*;

#[test]
fn provider_native_responses_replay_groups_content_under_original_message_id() -> Result<()> {
    let response = response_to_chat(
        json!({"id":"resp_multi_part","status":"completed","output":[{"type":"message","id":"msg_parts","phase":"commentary","content":[{"type":"output_text","text":"一"},{"type":"output_text","text":"二"}]}]}),
    )?;
    let input = messages_to_input(&[response.message])?;
    let items = input
        .as_array()
        .ok_or_else(|| invalid_response("input array missing"))?;
    assert_eq!(items.len(), 1);
    assert_eq!(
        items
            .first()
            .and_then(|i| i.get("id"))
            .and_then(Value::as_str),
        Some("msg_parts")
    );
    assert_eq!(
        items
            .first()
            .and_then(|i| i.get("content"))
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(2)
    );
    assert_eq!(
        items
            .first()
            .and_then(|i| i.get("phase"))
            .and_then(Value::as_str),
        Some("commentary")
    );
    Ok(())
}

#[test]
fn provider_native_responses_rejects_delta_after_block_done() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_event(json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"hello"}))?;
    adapter.map_event(json!({"type":"response.output_text.done","item_id":"msg_1","output_index":0,"content_index":0,"text":"hello"}))?;
    assert!(adapter.map_event(json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"late"})).is_err());
    Ok(())
}

#[test]
fn provider_native_responses_rejects_full_response_omitting_observed_tool() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_event(json!({"type":"response.output_item.added","output_index":1,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"lookup","arguments":"{}"}}))?;
    let terminal = json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[{"type":"message","id":"msg_1","content":[{"type":"output_text","text":"done"}]}]}});
    assert!(adapter.map_event(terminal).is_err());
    Ok(())
}
