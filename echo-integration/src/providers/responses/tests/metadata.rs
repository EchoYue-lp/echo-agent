use super::*;
use echo_core::error::{AgentFailure, ReactError};

fn raw(status: &str) -> Value {
    json!({"id":"meta-A","model":"未知模型🙂","status":status,"incomplete_details":null,
            "output":[{"id":"message-A","type":"message","role":"assistant","content":[{"type":"output_text","text":"不可发布的局部正文🙂","annotations":[]}]}],
            "usage":{"input_tokens":5,"output_tokens":10,"total_tokens":15,"input_tokens_details":{"cached_tokens":2,"unknown":{"counter":9007199254740993_u64}},"output_tokens_details":{"reasoning_tokens":7,"future":[null,"x",{"v":2}]}},
            "provider_response":{"provider":"forged","status":"settled"},"execution_status":{"status":"settled"}})
}

fn partial(error: ReactError) -> Result<Message> {
    let failure = AgentFailure::try_from(&error)?;
    assert!(!failure.retryable);
    assert_eq!(failure.code, "llm_incomplete_response");
    assert!(failure.http_status.is_none());
    assert!(!error.to_string().contains("不可发布"));
    assert!(!failure.message.contains("不可发布"));
    match error {
        ReactError::Llm(error) => match *error {
            LlmError::IncompleteResponse { partial } => Ok(*partial),
            other => Err(invalid_response(format!(
                "expected IncompleteResponse, got {other}"
            ))),
        },
        other => Err(other),
    }
}

#[test]
fn success_metadata_uses_configured_identity_and_preserves_nested_usage() -> Result<()> {
    let native = raw("completed");
    let response = response_to_chat_for_provider(native.clone(), "actual-alias")?;
    let observation = response
        .message
        .provider_response
        .as_ref()
        .ok_or_else(|| invalid_response("metadata missing"))?;
    assert_eq!(observation.provider, "actual-alias");
    assert_eq!(observation.protocol, LlmApiProtocol::Responses);
    assert_eq!(observation.request_id.as_deref(), Some("meta-A"));
    assert_eq!(observation.model, native.get("model").cloned());
    assert_eq!(observation.status, Some(json!("completed")));
    assert_eq!(observation.incomplete_details, Some(Value::Null));
    assert_eq!(observation.usage, native.get("usage").cloned());
    assert!(response.message.execution_status.is_none());
    assert!(response.message.approved_assistant_blocks.is_none());
    Ok(())
}

#[test]
fn stream_usage_only_snapshots_replace_and_keep_unknown_native_values() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::new("actual-alias".into());
    let first=adapter.map_event(json!({"type":"response.created","response":{"id":"meta-A","model":"native","status":"in_progress","incomplete_details":null}}))?
            .ok_or_else(||invalid_response("created observation missing"))?;
    assert!(first.finish_reason.is_none());
    assert!(first.usage.is_none());
    let first = first
        .delta
        .provider_response
        .ok_or_else(|| invalid_response("record missing"))?;
    assert_eq!(first.usage, None);
    for output in [2, 10] {
        let chunk=adapter.map_event(json!({"type":"response.in_progress","response":{"id":"meta-A","usage":{"input_tokens":5,"output_tokens":output,"total_tokens":5+output,"future":{"unknown":[null,9007199254740993_u64]}}}}))?
                .ok_or_else(||invalid_response("usage-only observation missing"))?;
        assert!(chunk.finish_reason.is_none());
        assert!(chunk.usage.is_none(), "中间快照不重复计入归一usage");
        let observation = chunk
            .delta
            .provider_response
            .ok_or_else(|| invalid_response("record missing"))?;
        assert_eq!(observation.model, Some(json!("native")));
        assert_eq!(observation.status, Some(json!("in_progress")));
        assert_eq!(
            observation
                .usage
                .as_ref()
                .and_then(|usage| usage.get("output_tokens")),
            Some(&json!(output))
        );
    }
    let terminal = adapter
        .map_event(json!({"type":"response.completed","response":raw("completed")}))?
        .ok_or_else(|| invalid_response("terminal missing"))?;
    assert_eq!(
        terminal.usage.and_then(|usage| usage.total_tokens),
        Some(15)
    );
    assert_eq!(
        terminal
            .delta
            .provider_response
            .as_ref()
            .and_then(|record| record.usage.as_ref())
            .and_then(|usage| usage.get("output_tokens")),
        Some(&json!(10))
    );
    Ok(())
}

#[test]
fn native_missing_id_is_not_canonical_fallback_and_cross_request_is_rejected() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    let first = adapter
        .map_event(
            json!({"type":"response.created","response":{"model":null,"status":"in_progress"}}),
        )?
        .ok_or_else(|| invalid_response("record-only chunk missing"))?;
    assert_eq!(
        first
            .delta
            .provider_response
            .as_ref()
            .and_then(|record| record.request_id.as_ref()),
        None
    );
    assert_eq!(
        first
            .delta
            .provider_response
            .and_then(|record| record.model),
        Some(Value::Null)
    );
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_event(json!({"type":"response.created","response":{"id":"meta-A","model":"A","status":"in_progress"}}))?;
    assert!(
        adapter
            .map_event(
                json!({"type":"response.in_progress","response":{"id":"meta-B","usage":null}})
            )
            .is_err()
    );
    let mut independent = ResponsesStreamAdapter::default();
    let chunk = independent
        .map_event(
            json!({"type":"response.created","response":{"id":"meta-B","status":"in_progress"}}),
        )?
        .ok_or_else(|| invalid_response("independent record missing"))?;
    assert_eq!(
        chunk
            .delta
            .provider_response
            .and_then(|record| record.model),
        None
    );
    Ok(())
}

#[test]
fn unknown_status_and_incomplete_details_remain_typed_nonretryable_partial() -> Result<()> {
    for status in ["incomplete", "future-paused"] {
        let mut native = raw(status);
        native
            .as_object_mut()
            .ok_or_else(|| invalid_response("fixture missing"))?
            .insert(
                "incomplete_details".into(),
                json!({"reason":"max_output_tokens","future":{"detail":"未知🙂"}}),
            );
        let error = response_to_chat_for_provider(native.clone(), "actual-alias")
            .err()
            .ok_or_else(|| invalid_response("incomplete accepted"))?;
        let message = partial(error)?;
        assert_eq!(
            message.content.as_text().as_deref(),
            Some("不可发布的局部正文🙂")
        );
        assert!(message.execution_status.is_none());
        assert!(message.approved_assistant_blocks.is_none());
        let observation = message
            .provider_response
            .ok_or_else(|| invalid_response("partial observation missing"))?;
        assert_eq!(observation.status, Some(json!(status)));
        assert_eq!(
            observation.incomplete_details,
            native.get("incomplete_details").cloned()
        );
    }
    Ok(())
}

#[test]
fn incomplete_event_keeps_tool_fragment_and_never_emits_success() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::new("actual-alias".into());
    let events = [
        json!({"type":"response.created","response":{"id":"meta-A","model":"native","status":"in_progress"}}),
        json!({"type":"response.output_text.delta","item_id":"message-A","output_index":0,"content_index":0,"delta":"不可发布"}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"fc-A","type":"function_call","call_id":"call-A","name":"inspect","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc-A","delta":"{\"x\":"}),
    ];
    for event in events {
        if let Some(chunk) = adapter.map_event(event)? {
            assert!(chunk.finish_reason.is_none());
        }
    }
    let native = json!({"id":"meta-A","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":5,"output_tokens":10,"total_tokens":15},"output":[
        {"id":"message-A","type":"message","role":"assistant","status":"incomplete","content":[{"type":"output_text","text":"不可发布的局部正文🙂"}]},
        {"id":"fc-A","type":"function_call","call_id":"call-A","name":"inspect","arguments":"{\"x\":","status":"incomplete"}
    ]});
    let error = adapter
        .map_event(json!({"type":"response.incomplete","response":native}))
        .err()
        .ok_or_else(|| invalid_response("incomplete event accepted"))?;
    let message = partial(error)?;
    assert_eq!(
        message
            .tool_calls
            .as_ref()
            .and_then(|calls| calls.first())
            .map(|call| call.function.arguments.as_str()),
        Some("{\"x\":")
    );
    assert_eq!(
        message
            .provider_response
            .as_ref()
            .and_then(|record| record.model.as_ref()),
        Some(&json!("native"))
    );
    assert!(!adapter.completed());
    Ok(())
}

#[test]
fn normal_eof_keeps_decoded_partial_but_real_network_and_provider_errors_win() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_event(
        json!({"type":"response.created","response":{"id":"meta-A","status":"in_progress"}}),
    )?;
    adapter.map_event(json!({"type":"response.output_text.delta","item_id":"message-A","output_index":0,"content_index":0,"delta":"不可发布"}))?;
    let error = adapter
        .validate_transport_end("EOF")
        .err()
        .ok_or_else(|| invalid_response("EOF accepted"))?;
    assert_eq!(
        partial(error)?.content.as_text().as_deref(),
        Some("不可发布")
    );
    let mut adapter = ResponsesStreamAdapter::new("actual-alias".into());
    adapter.map_event(
        json!({"type":"response.created","response":{"id":"meta-A","status":"in_progress"}}),
    )?;
    let error=adapter.map_event(json!({"type":"response.failed","response":{"id":"meta-A","error":{"type":"overloaded","message":"service failed","code":null},"model":42}})).err().ok_or_else(||invalid_response("error accepted"))?;
    assert!(
        matches!(error,ReactError::Llm(ref error)if matches!(error.as_ref(),LlmError::ProviderError {provider,retryable:false,code:Some(Value::Null),..}if provider=="actual-alias"))
    );
    Ok(())
}

#[tokio::test]
async fn transport_error_is_not_replaced_by_eof_derived_partial() -> Result<()> {
    let events = futures::stream::iter(vec![
        Ok(JsonSseEvent::Data(
            json!({"type":"response.created","response":{"id":"meta-A","status":"in_progress"}}),
        )),
        Err(LlmError::NetworkError("actual transport failure".into()).into()),
    ]);
    let mut stream = adapt_responses_stream(events, "actual-alias".into(), None);
    assert!(
        stream
            .next()
            .await
            .ok_or_else(|| invalid_response("metadata chunk missing"))?
            .is_ok()
    );
    let error = stream
        .next()
        .await
        .ok_or_else(|| invalid_response("transport error missing"))?
        .err()
        .ok_or_else(|| invalid_response("transport accepted"))?;
    assert!(
        matches!(error,ReactError::Llm(ref error)if matches!(error.as_ref(),LlmError::NetworkError(message)if message=="actual transport failure"))
    );
    Ok(())
}

#[test]
fn observation_only_failure_record_is_skipped_but_native_reasoning_is_retained() -> Result<()> {
    let observation = response_metadata(&raw("completed"), "actual-alias")?;
    let only = Message::provider_response_observation(observation.clone());
    let restored: Message = serde_json::from_value(serde_json::to_value(only)?)?;
    assert_eq!(messages_to_input(&[restored])?, json!([]));
    let native = json!({"id":"reason-response","status":"completed","output":[{"type":"reasoning","id":"reason-A","encrypted_content":"sealed-original","summary":[{"type":"summary_text","text":"摘要"}],"content":[{"type":"reasoning_text","text":"明文"}]},{"type":"function_call","id":"fc-A","call_id":"call-A","name":"inspect","arguments":"{}"}]});
    let message = response_to_chat_for_provider(native.clone(), "actual-alias")?.message;
    let restored: Message = serde_json::from_value(serde_json::to_value(message)?)?;
    assert_eq!(
        messages_to_input(&[restored])?,
        native
            .get("output")
            .cloned()
            .ok_or_else(|| invalid_response("fixture output missing"))?
    );
    Ok(())
}

#[test]
fn malformed_native_fields_are_protocol_errors_not_trusted_partial() -> Result<()> {
    for (field, value) in [
        ("model", json!(42)),
        ("status", json!({})),
        ("usage", json!([])),
        ("incomplete_details", json!("wrong")),
    ] {
        let mut adapter = ResponsesStreamAdapter::default();
        let mut native = json!({"id":"meta-A","status":"in_progress"});
        native
            .as_object_mut()
            .ok_or_else(|| invalid_response("fixture missing"))?
            .insert(field.into(), value);
        let error = adapter
            .map_event(json!({"type":"response.created","response":native}))
            .err()
            .ok_or_else(|| invalid_response("bad shape accepted"))?;
        assert!(
            matches!(error,ReactError::Llm(ref error)if matches!(error.as_ref(),LlmError::InvalidResponse(_)))
        );
    }
    Ok(())
}
#[test]
fn nonstream_real_provider_error_precedes_unrelated_projection_damage() -> Result<()> {
    let raw = json!({"id":"meta-A","status":"failed","model":42,"usage":[],"error":{"type":"rate_limit_error","code":{"original":429},"message":"native failure"}});
    let error = response_to_chat_for_provider(raw, "actual-alias")
        .err()
        .ok_or_else(|| invalid_response("provider failure accepted"))?;
    assert!(
        matches!(error,ReactError::Llm(ref error)if matches!(error.as_ref(),LlmError::ProviderError {provider,error_type:Some(kind),code:Some(code),message,retryable:false}if provider=="actual-alias" && kind=="rate_limit_error" && code==&json!({"original":429}) && message=="native failure"))
    );
    Ok(())
}

#[test]
fn incomplete_retains_prior_opaque_and_rejects_phase_or_reasoning_conflicts() -> Result<()> {
    for conflict in ["none", "encrypted", "phase", "null-phase", "number-phase"] {
        let mut adapter = ResponsesStreamAdapter::new("actual-alias".into());
        adapter.map_event(json!({"type":"response.created","response":{"id":"meta-A","model":"native","status":"in_progress"}}))?;
        adapter.map_event(json!({"type":"response.output_item.done","output_index":0,"item":{"id":"reason-A","type":"reasoning","encrypted_content":"sealed-A","summary":[{"type":"summary_text","text":"摘要🙂"}]}}))?;
        adapter.map_event(json!({"type":"response.output_item.added","output_index":1,"item":{"id":"message-A","type":"message","phase":"commentary","content":[]}}))?;
        let mut native = json!({"id":"meta-A","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"id":"reason-A","type":"reasoning","content":[{"type":"reasoning_text","text":"公开明文"}]},{"id":"message-A","type":"message","content":[{"type":"output_text","text":"不可发布的局部正文🙂"}]}]});
        if conflict == "encrypted" {
            native
                .pointer_mut("/output/0")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| invalid_response("reason fixture missing"))?
                .insert("encrypted_content".into(), json!("changed"));
        }
        if conflict == "phase" {
            native
                .pointer_mut("/output/1")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| invalid_response("message fixture missing"))?
                .insert("phase".into(), json!("final_answer"));
        }
        if conflict == "null-phase" || conflict == "number-phase" {
            native
                .pointer_mut("/output/1")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| invalid_response("message fixture missing"))?
                .insert(
                    "phase".into(),
                    if conflict == "null-phase" {
                        Value::Null
                    } else {
                        json!(42)
                    },
                );
        }
        let error = adapter
            .map_event(json!({"type":"response.incomplete","response":native}))
            .err()
            .ok_or_else(|| invalid_response("incomplete accepted"))?;
        if conflict == "none" {
            let partial = partial(error)?;
            assert!(
                partial
                    .reasoning_blocks
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .any(
                        |block| matches!(block,ReasoningBlock::Opaque {data,..}if data=="sealed-A")
                    )
            );
            assert!(
                partial
                    .assistant_blocks
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .any(|block| block.phase == AssistantPhase::Commentary)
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
fn plaintext_item_done_without_delta_cannot_be_replaced_by_incomplete() -> Result<()> {
    for field in ["content", "summary"] {
        let mut adapter = ResponsesStreamAdapter::default();
        adapter.map_event(
            json!({"type":"response.created","response":{"id":"meta-A","status":"in_progress"}}),
        )?;
        let kind = if field == "content" {
            "reasoning_text"
        } else {
            "summary_text"
        };
        let mut original = json!({"id":"reason-A","type":"reasoning"});
        original
            .as_object_mut()
            .ok_or_else(|| invalid_response("fixture object missing"))?
            .insert(field.into(), json!([{"type":kind,"text":"原件🙂"}]));
        adapter.map_event(
            json!({"type":"response.output_item.done","output_index":0,"item":original}),
        )?;
        let mut changed = json!({"id":"reason-A","type":"reasoning"});
        changed
            .as_object_mut()
            .ok_or_else(|| invalid_response("fixture object missing"))?
            .insert(field.into(), json!([{"type":kind,"text":"冲突原件"}]));
        let native = json!({"id":"meta-A","status":"incomplete","output":[changed],"incomplete_details":{"reason":"max_output_tokens"}});
        let error = adapter
            .map_event(json!({"type":"response.incomplete","response":native}))
            .err()
            .ok_or_else(|| invalid_response("conflict accepted"))?;
        assert!(
            matches!(error,ReactError::Llm(ref error)if matches!(error.as_ref(),LlmError::InvalidResponse(_)))
        );
    }
    Ok(())
}
#[test]
fn opaque_item_done_with_public_parts_has_full_partial_at_normal_eof() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_event(
        json!({"type":"response.created","response":{"id":"meta-A","status":"in_progress"}}),
    )?;
    adapter.map_event(json!({"type":"response.output_item.done","output_index":0,"item":{"id":"reason-A","type":"reasoning","encrypted_content":"sealed-A","summary":[{"type":"summary_text","text":"摘要🙂"}],"content":[{"type":"reasoning_text","text":"公开明文"}]}}))?;
    let error = adapter
        .validate_transport_end("EOF")
        .err()
        .ok_or_else(|| invalid_response("EOF accepted"))?;
    let partial = partial(error)?;
    let blocks = partial.assistant_blocks.as_deref().unwrap_or_default();
    assert!(blocks.iter().any(|block| block.delta == "公开明文"));
    assert!(blocks.iter().any(|block| block.delta == "摘要🙂"));
    assert!(
        partial
            .reasoning_blocks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|block| matches!(block,ReasoningBlock::Opaque {data,..}if data=="sealed-A"))
    );
    Ok(())
}
