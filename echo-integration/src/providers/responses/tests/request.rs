use super::*;
use echo_core::llm::types::{FunctionSpec, ImageUrl};

fn config(provider: &str, model: &str) -> LlmConfig {
    LlmConfig {
        provider_name: Some(provider.into()),
        model: model.into(),
        api_protocol: LlmApiProtocol::Responses,
        base_url: "https://api.example.test/v1/responses".into(),
        api_key: "fixture-key".into(),
        input_modalities: echo_core::llm::ModelInputModality::all_supported(),
        thinking_protocol: ThinkingProtocol::OpenaiReasoningEffort,
        timeouts: echo_core::llm::LlmTimeouts::default(),
    }
}

fn tool(strict: Option<bool>) -> ToolDefinition {
    ToolDefinition {
        tool_type: "function".into(),
        function: FunctionSpec {
            name: "inspect".into(),
            description: "Inspect".into(),
            parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
            strict,
        },
    }
}

#[test]
fn responses_cross_origin_history() -> Result<()> {
    let cfg = config("next-provider", "different-model");

    let next = ResponsesClient::new(cfg)?;
    let response = json!({"id":"resp_A","model":"gpt-5","status":"completed","output":[
      {"type":"reasoning","id":"rs_A","summary":[{"type":"summary_text","text":"local-only"}],"encrypted_content":"synthetic-opaque"},
      {"type":"message","id":"msg_A","role":"assistant","status":"completed","content":[{"type":"output_text","text":"answer","annotations":[]}]}]});
    let mut msg = response_to_chat_for_provider(response, "previous-provider")?.message;
    let record = msg
        .provider_response
        .as_mut()
        .ok_or_else(|| invalid_response("missing observed source"))?;
    record.replay.endpoint = Some(crate::providers::native_message::endpoint_fingerprint(
        &next.config.base_url,
    ));
    let mut same_config = next.config.clone();
    same_config.provider_name = Some("previous-provider".into());
    let same = ResponsesClient::new(same_config.clone())?;
    same_config.base_url = "https://other.example/v1/responses".into();
    let other_endpoint = ResponsesClient::new(same_config)?;
    let req = ChatRequest::new(vec![msg, Message::user("next".into())]);
    for stream in [true, false] {
        for client in [&next, &other_endpoint] {
            let body = client.request_body(&req, stream)?;
            assert_eq!(body.pointer("/input/0/content"), Some(&json!("answer")));
            assert!(body.pointer("/input/0/id").is_none());
            for private in ["synthetic-opaque", "local-only", "rs_A"] {
                assert!(!body.to_string().contains(private));
            }
        }
        let original = same.request_body(&req, stream)?;
        assert_eq!(
            original.pointer("/input/0/encrypted_content"),
            Some(&json!("synthetic-opaque"))
        );
        assert_eq!(
            original.pointer("/input/0/summary/0/text"),
            Some(&json!("local-only"))
        );
    }
    Ok(())
}

#[test]
fn typed_choice_and_strict_are_separate_from_final_schema() -> Result<()> {
    let client = ResponsesClient::new(config("openai", "gpt-test"))?;
    for strict in [None, Some(false), Some(true)] {
        for choice in [
            ToolChoice::Auto,
            ToolChoice::None,
            ToolChoice::Required,
            ToolChoice::function("inspect"),
        ] {
            for stream in [false, true] {
                let body = client.request_body(
                    &ChatRequest {
                        tools: Some(vec![tool(strict)]),
                        tool_choice: Some(choice.clone()),
                        response_format: Some(ResponseFormat::json_schema(
                            "answer",
                            json!({"type":"object"}),
                        )),
                        max_tokens: Some(512),
                        ..Default::default()
                    },
                    stream,
                )?;
                assert_eq!(
                    body.pointer("/tools/0/strict").and_then(Value::as_bool),
                    Some(strict.unwrap_or(false))
                );
                assert_eq!(
                    body.pointer("/text/format/strict").and_then(Value::as_bool),
                    Some(true)
                );
                let expected = match choice {
                    ToolChoice::Function { .. } => json!({"type":"function","name":"inspect"}),
                    _ => choice.to_openai_value(),
                };
                assert_eq!(body.get("tool_choice"), Some(&expected));
                assert_eq!(body.get("max_output_tokens"), Some(&json!(512)));
            }
        }
    }
    Ok(())
}

#[test]
fn explicit_invalid_tool_choices_fail_but_none_without_tools_is_valid() -> Result<()> {
    let client = ResponsesClient::new(config("openai", "gpt-test"))?;
    for choice in [
        ToolChoice::Required,
        ToolChoice::function(""),
        ToolChoice::function("missing"),
    ] {
        assert!(
            client
                .request_body(
                    &ChatRequest {
                        tool_choice: Some(choice),
                        ..Default::default()
                    },
                    false
                )
                .is_err()
        );
    }
    assert_eq!(
        client
            .request_body(
                &ChatRequest {
                    tool_choice: Some(ToolChoice::None),
                    ..Default::default()
                },
                false
            )?
            .get("tool_choice"),
        Some(&json!("none"))
    );
    Ok(())
}

#[test]
fn explicit_thinking_temperature_and_budget_never_silently_drop() -> Result<()> {
    let client = ResponsesClient::new(config("openai", "gpt-5.6-sol"))?;
    assert!(
        client
            .request_body(
                &ChatRequest {
                    thinking: Some(ThinkingConfig::BudgetTokens(1000)),
                    ..Default::default()
                },
                false
            )
            .is_err()
    );
    assert!(
        client
            .request_body(
                &ChatRequest {
                    thinking: Some(ThinkingConfig::Level(ThinkingLevel::Medium)),
                    temperature: Some(0.5),
                    ..Default::default()
                },
                false
            )
            .is_err()
    );
    let body = client.request_body(
        &ChatRequest {
            thinking: Some(ThinkingConfig::Level(ThinkingLevel::Medium)),
            ..Default::default()
        },
        false,
    )?;
    assert_eq!(body.pointer("/reasoning/effort"), Some(&json!("medium")));
    assert_eq!(body.pointer("/reasoning/summary"), Some(&json!("auto")));
    Ok(())
}

#[test]
fn canonical_error_observation_survives_storage_without_vendor_pseudo_field() -> Result<()> {
    let message = Message::tool_result("call".into(), "inspect".into(), "error body".into())
        .with_tool_result_is_error(true);
    let restored: Message = serde_json::from_value(serde_json::to_value(message)?)?;
    assert_eq!(restored.tool_result_is_error, Some(true));
    let native = messages_to_input(&[restored])?;
    assert_eq!(native.pointer("/0/output"), Some(&json!("error body")));
    assert!(native.pointer("/0/tool_result_is_error").is_none());
    assert!(native.pointer("/0/is_error").is_none());
    Ok(())
}

#[test]
fn malformed_media_and_default_text_are_explicit() -> Result<()> {
    let client = ResponsesClient::new(config("openai", "gpt-test"))?;
    let body = client.request_body(
        &ChatRequest {
            response_format: Some(ResponseFormat::Text),
            temperature: Some(0.25),
            ..Default::default()
        },
        false,
    )?;
    assert!(body.get("text").is_none());
    assert_eq!(body.get("temperature"), Some(&json!(0.25)));
    let message = Message::user_multimodal(vec![ContentPart::ImageUrl {
        image_url: ImageUrl {
            url: "https://example.test/a".into(),
            detail: Some("invented".into()),
        },
    }]);
    assert!(
        client
            .request_body(&ChatRequest::new(vec![message]), false)
            .is_err()
    );
    let message = Message::user_multimodal(vec![ContentPart::File {
        name: "a.pdf".into(),
        content: "%%%".into(),
    }]);
    assert!(
        client
            .request_body(&ChatRequest::new(vec![message]), false)
            .is_err()
    );
    Ok(())
}

#[test]
fn responses_replay_keeps_status_and_citations() -> Result<()> {
    let client = ResponsesClient::new(config("openai", "gpt-4o"))?;
    let original = json!({"type":"message","id":"msg_1","role":"assistant","status":"completed","phase":"commentary","content":[{"type":"output_text","text":"abc","annotations":[{"type":"url_citation","start_index":0,"end_index":3,"url":"https://example.org","title":"test"}]}]});
    let raw = json!({"id":"resp_1","status":"completed","model":"gpt-4o","output":[original,{"type":"function_call","id":"fc","name":"inspect","call_id":"c1","arguments":"{}","status":"completed"}]});
    let mut msg = response_to_chat_for_provider(raw.clone(), "openai")?.message;
    msg.provider_response
        .as_mut()
        .ok_or_else(|| invalid_response("missing observation"))?
        .replay
        .endpoint = Some(crate::providers::native_message::endpoint_fingerprint(
        &client.config.base_url,
    ));
    let msg: Message = serde_json::from_value(serde_json::to_value(msg)?)?;
    let req = ChatRequest::new(vec![
        msg,
        Message::tool_result("c1".into(), "inspect".into(), "result".into()),
    ]);
    let body = client.request_body(&req, true)?;
    assert_eq!(body.pointer("/input/0"), Some(&original));
    assert_eq!(body.pointer("/input/1/status"), Some(&json!("completed")));
    let mut adapter = ResponsesStreamAdapter::default();
    let terminal = adapter
        .map_event(json!({"type":"response.completed","response":raw}))?
        .ok_or_else(|| invalid_response("missing terminal"))?;
    let streaming = Message {
        role: Role::Assistant,
        assistant_blocks: terminal.delta.assistant_blocks,
        provider_response: terminal.delta.provider_response,
        ..Default::default()
    };
    assert_eq!(
        messages_to_input(&[streaming])?.pointer("/0"),
        Some(&original)
    );
    Ok(())
}

#[test]
fn responses_does_not_fabricate_item_id() -> Result<()> {
    let raw = json!({"id":"resp_1","status":"completed","model":"gpt-4o","output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"abc","annotations":[]}]}]});
    assert!(response_to_chat_for_provider(raw.clone(), "openai").is_err());
    assert!(
        ResponsesStreamAdapter::default()
            .map_event(json!({"type":"response.completed","response":raw}))
            .is_err()
    );
    Ok(())
}

#[test]
fn disabled_responses_uses_reasoning_none() -> echo_core::error::Result<()> {
    let config = crate::providers::LlmConfig::for_provider(
        "openai",
        "https://example.invalid",
        "key",
        "gpt-5.6-sol",
        echo_core::llm::LlmApiProtocol::Responses,
    )?;
    let client = crate::providers::ResponsesClient::new(config)?;
    let body = client.request_body(
        &echo_core::llm::ChatRequest {
            thinking: Some(ThinkingConfig::Disabled),
            ..Default::default()
        },
        false,
    )?;
    assert_eq!(
        body.pointer("/reasoning/effort"),
        Some(&serde_json::json!("none"))
    );
    assert!(body.get("thinking").is_none());
    Ok(())
}

#[test]
fn deepseek_responses_uses_only_reasoning_effort() -> Result<()> {
    for model in ["deepseek-flash", "deepseek-v4-pro"] {
        let client = ResponsesClient::new(config("deepseek", model))?;
        for (level, expected) in [
            (ThinkingLevel::None, "none"),
            (ThinkingLevel::Low, "low"),
            (ThinkingLevel::High, "high"),
            (ThinkingLevel::Xhigh, "high"),
            (ThinkingLevel::Max, "max"),
        ] {
            for stream in [false, true] {
                let body = client.request_body(
                    &ChatRequest {
                        thinking: Some(ThinkingConfig::Level(level)),
                        ..Default::default()
                    },
                    stream,
                )?;
                assert_eq!(body.get("reasoning"), Some(&json!({"effort":expected})));
                assert!(body.get("thinking").is_none() && body.get("reasoning_effort").is_none());
            }
        }
    }
    Ok(())
}
