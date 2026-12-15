use super::*;

fn full_response() -> Value {
    json!({"id":"meta-response-A","model":"model-native-未知🙂","status":"completed","incomplete_details":null,
            "output":[
                {"type":"reasoning","id":"reason-A","encrypted_content":"sealed-original","summary":[{"type":"summary_text","text":"同文🙂"}],"content":[{"type":"reasoning_text","text":"同文🙂"}]},
                {"type":"message","id":"message-A","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"完成🙂","annotations":[]}]}
            ],
            "usage":{"input_tokens":5,"output_tokens":10,"total_tokens":15,"input_tokens_details":{"cached_tokens":2,"native_unknown":{"counter":9007199254740993_u64}},"output_tokens_details":{"reasoning_tokens":7,"native_array":[null,"未知",{"count":3}]}},
            "provider_response":{"status":"forged","request_id":"other"}})
}

#[test]
fn nonstream_native_observation_reaches_message_serde_without_vendor_spoof() -> Result<()> {
    let raw = full_response();
    let message = response_to_chat(raw.clone())?.message;
    let saved = serde_json::to_value(&message)?;
    let observed = saved
        .get("provider_response")
        .ok_or_else(|| invalid_response("native response observation missing from Message"))?;
    for field in ["model", "status", "incomplete_details", "usage"] {
        assert_eq!(
            observed.get(field),
            raw.get(field),
            "原字段{field}保留，不能从服务同名扩展读取"
        );
    }
    let restored: Message = serde_json::from_value(saved.clone())?;
    assert_eq!(
        serde_json::to_value(restored)?.get("provider_response"),
        Some(observed)
    );
    Ok(())
}

#[test]
fn message_observation_keeps_missing_and_explicit_null_distinct() -> Result<()> {
    for present in [false, true] {
        let mut raw = full_response();
        let object = raw
            .as_object_mut()
            .ok_or_else(|| invalid_response("fixture object missing"))?;
        object.remove("model");
        object.remove("incomplete_details");
        if present {
            object.insert("model".into(), Value::Null);
            object.insert("incomplete_details".into(), Value::Null);
        }
        let saved = serde_json::to_value(response_to_chat(raw)?.message)?;
        let observed = saved
            .get("provider_response")
            .ok_or_else(|| invalid_response("native response observation missing"))?;
        assert_eq!(observed.get("model").is_some(), present);
        assert_eq!(observed.get("incomplete_details").is_some(), present);
        if present {
            assert_eq!(observed.get("model"), Some(&Value::Null));
        }
    }
    Ok(())
}

#[test]
fn native_metadata_only_event_is_transport_observation_without_success() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    let chunk=adapter.map_event(json!({"type":"response.created","response":{"id":"meta-A","status":"in_progress","model":"native-model"}}))?
            .ok_or_else(||invalid_response("metadata-only native boundary disappeared"))?;
    assert!(chunk.finish_reason.is_none());
    assert!(chunk.delta.content.is_none());
    assert!(chunk.delta.reasoning_content.is_none());
    assert!(
        adapter.validate_transport_end("EOF").is_err(),
        "观察本身不授完成"
    );
    Ok(())
}

#[test]
fn request_identity_cannot_change_between_observations_without_text() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_event(json!({"type":"response.created","response":{"id":"meta-A","model":"A","status":"in_progress"}}))?;
    assert!(adapter.map_event(json!({"type":"response.created","response":{"id":"meta-B","model":"B","status":"in_progress"}})).is_err());
    Ok(())
}

#[test]
fn stored_observation_is_not_model_history_and_reasoning_is_replayed() -> Result<()> {
    let raw = full_response();
    let message = response_to_chat(raw.clone())?.message;
    let stored = serde_json::to_value(message)?;
    assert!(
        stored.get("provider_response").is_some(),
        "先证存储保真，避免剥除断言空过"
    );
    let restored: Message = serde_json::from_value(stored)?;
    let input = messages_to_input(&[restored])?;
    assert_eq!(
        input,
        raw.get("output")
            .cloned()
            .ok_or_else(|| invalid_response("fixture output missing"))?
    );
    assert!(input.as_array().is_some_and(|items| {
        items
            .iter()
            .all(|item| item.get("provider_response").is_none())
    }));
    Ok(())
}
