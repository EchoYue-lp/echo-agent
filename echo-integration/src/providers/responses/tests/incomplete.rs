use super::*;
use echo_core::error::ReactError;

fn native(status: Option<Value>) -> Value {
    let mut response = json!({"id":"status-response","model":"native-model","incomplete_details":{"reason":"limit","future":{"raw":null}},"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5,"future":{"nested":[null,"未知🙂"]}},"output":[{"type":"message","id":"message-A","role":"assistant","content":[{"type":"output_text","text":"局部原文🙂","annotations":[]}]}]});
    if let Some(value) = status
        && let Some(object) = response.as_object_mut()
    {
        object.insert("status".into(), value);
    }
    response
}

fn assert_partial(error: ReactError, raw: &Value) -> Result<()> {
    let message = match error {
        ReactError::Llm(error) => match *error {
            LlmError::IncompleteResponse { partial } => *partial,
            other => return Err(invalid_response(format!("expected D2, got {other}"))),
        },
        other => return Err(other),
    };
    let saved = serde_json::to_value(&message)?;
    let observation = saved
        .get("provider_response")
        .ok_or_else(|| invalid_response("observation missing"))?;
    for key in ["model", "status", "incomplete_details", "usage"] {
        assert_eq!(
            observation.get(key),
            raw.get(key),
            "原字段presence/value保持:{key}"
        );
    }
    assert_eq!(message.content.as_text().as_deref(), Some("局部原文🙂"));
    assert!(message.execution_status.is_none());
    assert!(message.approved_assistant_blocks.is_none());
    Ok(())
}

#[test]
fn nullable_or_absent_status_is_nonstream_incomplete_with_original_presence() -> Result<()> {
    for status in [None, Some(Value::Null)] {
        let raw = native(status);
        let error = response_to_chat_for_provider(raw.clone(), "actual-provider")
            .err()
            .ok_or_else(|| invalid_response("nullable status became success"))?;
        assert_partial(error, &raw)?;
    }
    Ok(())
}

#[test]
fn nullable_status_in_incomplete_or_completed_event_never_produces_success() -> Result<()> {
    for status in [None, Some(Value::Null)] {
        for event_type in ["response.incomplete", "response.completed"] {
            let raw = native(status.clone());
            let mut adapter = ResponsesStreamAdapter::default();
            let error = adapter
                .map_event(json!({"type":event_type,"response":raw.clone()}))
                .err()
                .ok_or_else(|| invalid_response("nullable stream status became success"))?;
            assert!(!adapter.completed());
            assert_partial(error, &raw)?;
        }
    }
    Ok(())
}

#[test]
fn status_wrong_types_remain_protocol_damage_and_real_error_keeps_priority() -> Result<()> {
    for status in [json!(42), json!({}), json!([])] {
        let raw = native(Some(status));
        let error = response_to_chat_for_provider(raw.clone(), "actual-provider")
            .err()
            .ok_or_else(|| invalid_response("bad status accepted"))?;
        assert!(
            matches!(error,ReactError::Llm(ref error)if matches!(error.as_ref(),LlmError::InvalidResponse(_)))
        );
        let mut with_error = raw;
        with_error
            .as_object_mut()
            .ok_or_else(|| invalid_response("fixture missing"))?
            .insert(
                "error".into(),
                json!({"type":"native_error","message":"first error","code":null}),
            );
        let error = response_to_chat_for_provider(with_error, "actual-provider")
            .err()
            .ok_or_else(|| invalid_response("provider error accepted"))?;
        assert!(
            matches!(error,ReactError::Llm(ref error)if matches!(error.as_ref(),LlmError::ProviderError {retryable:false,error_type:Some(kind),code:Some(Value::Null),..}if kind=="native_error"))
        );
    }
    Ok(())
}
#[test]
fn nullable_completed_with_prior_opaque_or_closed_text_uses_same_partial_validation() -> Result<()>
{
    for present in [false, true] {
        let mut adapter = ResponsesStreamAdapter::default();
        adapter.map_event(json!({"type":"response.created","response":{"id":"status-response","status":"in_progress"}}))?;
        adapter.map_event(json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"reason-A","encrypted_content":"sealed-original","summary":[],"content":[{"type":"reasoning_text","text":"原文🙂"}]}}))?;
        let mut raw = json!({"id":"status-response","output":[{"type":"reasoning","id":"reason-A","content":[{"type":"reasoning_text","text":"原文🙂"}]}]});
        if present {
            raw.as_object_mut()
                .ok_or_else(|| invalid_response("fixture missing"))?
                .insert("status".into(), Value::Null);
        }
        let error = adapter
            .map_event(json!({"type":"response.completed","response":raw}))
            .err()
            .ok_or_else(|| invalid_response("nullable accepted"))?;
        let message = match error {
            ReactError::Llm(error) => match *error {
                LlmError::IncompleteResponse { partial } => *partial,
                other => return Err(invalid_response(format!("expected D2 got {other}"))),
            },
            other => return Err(other),
        };
        assert!(message.reasoning_blocks.as_deref().unwrap_or_default().iter().any(|block|matches!(block,ReasoningBlock::Opaque {data,..}if data=="sealed-original")));
        let mut adapter = ResponsesStreamAdapter::default();
        adapter.map_event(json!({"type":"response.created","response":{"id":"status-response","status":"in_progress"}}))?;
        adapter.map_event(json!({"type":"response.output_text.done","item_id":"message-A","output_index":0,"content_index":0,"text":"原文🙂"}))?;
        let mut raw = native(None);
        if present {
            raw.as_object_mut()
                .ok_or_else(|| invalid_response("fixture missing"))?
                .insert("status".into(), Value::Null);
        }
        let error = adapter
            .map_event(json!({"type":"response.completed","response":raw}))
            .err()
            .ok_or_else(|| invalid_response("text conflict accepted"))?;
        assert!(
            matches!(error,ReactError::Llm(ref error)if matches!(error.as_ref(),LlmError::InvalidResponse(_)))
        );
    }
    Ok(())
}
