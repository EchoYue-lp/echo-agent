use super::*;

#[test]
fn protocol_endpoint_resolution_supports_one_root_with_multiple_protocols()
-> std::result::Result<(), String> {
    let root = "https://gateway.example/api/v1?tenant=eko";
    assert_eq!(
        resolve_protocol_endpoint(root, LlmApiProtocol::Responses)
            .map_err(|error| error.to_string())?,
        "https://gateway.example/api/v1/responses?tenant=eko"
    );
    assert_eq!(
        resolve_protocol_endpoint(root, LlmApiProtocol::ChatCompletions)
            .map_err(|error| error.to_string())?,
        "https://gateway.example/api/v1/chat/completions?tenant=eko"
    );
    assert_eq!(
        resolve_protocol_endpoint(root, LlmApiProtocol::Anthropic)
            .map_err(|error| error.to_string())?,
        "https://gateway.example/api/v1/messages?tenant=eko"
    );
    Ok(())
}

#[test]
fn provider_config_defaults_to_text_and_preserves_explicit_capabilities()
-> std::result::Result<(), String> {
    let text = LlmConfig::for_provider(
        "custom",
        "https://gateway.example/v1",
        "",
        "text-model",
        LlmApiProtocol::ChatCompletions,
    )
    .map_err(|error| error.to_string())?;
    assert_eq!(text.input_modalities, ModelInputModality::text_only());
    assert_eq!(text.timeouts, LlmTimeouts::default());

    let timeouts =
        LlmTimeouts::default().with_first_chunk_timeout(std::time::Duration::from_secs(15));
    let multimodal = text
        .with_input_modalities(vec![
            ModelInputModality::Image,
            ModelInputModality::Audio,
            ModelInputModality::Video,
        ])
        .with_timeouts(timeouts);
    assert_eq!(
        multimodal.input_modalities,
        ModelInputModality::all_supported()
    );
    assert_eq!(multimodal.timeouts, timeouts);
    Ok(())
}

#[test]
fn provider_config_resolves_thinking_without_user_fields() -> std::result::Result<(), String> {
    let config = LlmConfig::for_provider(
        "openai",
        "https://api.openai.com/v1",
        "test-key",
        "gpt-5.6-sol",
        LlmApiProtocol::Responses,
    )
    .map_err(|error| error.to_string())?;
    assert_eq!(
        config.thinking_protocol,
        ThinkingProtocol::OpenaiReasoningEffort
    );
    Ok(())
}

#[test]
fn serialized_model_facts_drive_thinking_and_reject_stale_budget_facts()
-> std::result::Result<(), String> {
    let now = SystemTime::now();
    let fresh = ModelFactSet::new(
        ModelFactMetadata::new(
            ModelFactSource::ExactModel,
            "provider:/models/future-model",
            "etag-v2",
            now,
            now.checked_add(std::time::Duration::from_secs(60)),
            ModelFactConfidence::from_percent_saturating(90),
        ),
        None,
        ModelProfileOverride {
            context_window: Some(64_000),
            thinking_protocol: Some(ThinkingProtocol::ModelManaged),
            ..Default::default()
        },
    );
    let config = LlmConfig::for_provider(
        "custom",
        "https://gateway.example/v1",
        "test-key",
        "future-model",
        LlmApiProtocol::ChatCompletions,
    )
    .map_err(|error| error.to_string())?
    .with_exact_model_facts(fresh);
    let encoded = serde_json::to_string(&config).map_err(|error| error.to_string())?;
    let decoded =
        serde_json::from_str::<SourcedLlmConfig>(&encoded).map_err(|error| error.to_string())?;
    let resolved = decoded.resolve_model_profile_at(now);
    assert_eq!(resolved.profile.context_window, Some(64_000));
    assert_eq!(
        resolved.profile.thinking_protocol,
        ThinkingProtocol::ModelManaged
    );
    assert!(resolved.applied_facts.iter().any(|metadata| {
        metadata.source == ModelFactSource::ExactModel && metadata.version == "etag-v2"
    }));

    let stale = ModelFactSet::new(
        ModelFactMetadata::new(
            ModelFactSource::ExactModel,
            "provider:/models/future-model",
            "etag-v1",
            SystemTime::UNIX_EPOCH,
            Some(SystemTime::UNIX_EPOCH),
            ModelFactConfidence::VERIFIED,
        ),
        None,
        ModelProfileOverride {
            context_window: Some(1_000_000),
            thinking_protocol: Some(ThinkingProtocol::ModelManaged),
            ..Default::default()
        },
    );
    let stale_resolution = decoded
        .with_exact_model_facts(stale)
        .resolve_model_profile_at(now);
    assert_eq!(stale_resolution.profile.context_window, None);
    assert_eq!(
        stale_resolution.profile.thinking_protocol,
        ThinkingProtocol::None
    );
    assert!(
        stale_resolution
            .ignored_stale_facts
            .iter()
            .any(|metadata| metadata.version == "etag-v1")
    );
    Ok(())
}

#[test]
fn legacy_serialized_config_defaults_missing_fact_inputs() -> std::result::Result<(), String> {
    let decoded = serde_json::from_value::<LlmConfig>(serde_json::json!({
        "provider_name": "openai",
        "api_protocol": "responses",
        "base_url": "https://api.openai.com/v1/responses",
        "api_key": "test-key",
        "model": "gpt-5",
        "input_modalities": ["text"],
        "thinking_protocol": "openai_reasoning_effort",
        "timeouts": {}
    }))
    .map_err(|error| error.to_string())?;
    let resolution = decoded.resolve_model_profile_at(SystemTime::now());
    assert!(resolution.profile.capabilities.structured_output);
    assert!(resolution.applied_facts.iter().any(|metadata| {
        metadata.source == ModelFactSource::ProviderAdapter
            && metadata.provenance.contains("Responses")
    }));
    Ok(())
}

#[test]
fn partial_provider_facts_preserve_current_adapter_protocol() -> std::result::Result<(), String> {
    let now = SystemTime::now();
    let sourced = LlmConfig::for_provider(
        "custom",
        "https://gateway.example/v1",
        "test-key",
        "future-model",
        LlmApiProtocol::ChatCompletions,
    )
    .map_err(|error| error.to_string())?
    .with_provider_facts(ModelFactSet::new(
        ModelFactMetadata::new(
            ModelFactSource::ProviderAdapter,
            "provider:/models",
            "provider-v2",
            now,
            None,
            ModelFactConfidence::VERIFIED,
        ),
        None,
        ModelProfileOverride {
            max_output_tokens: Some(4_096),
            ..Default::default()
        },
    ));
    let resolution = sourced.resolve_model_profile_at(now);
    assert_eq!(resolution.profile.max_output_tokens, Some(4_096));
    assert!(resolution.profile.capabilities.streaming_tool_calls);
    assert!(!resolution.profile.capabilities.named_sse_events);

    let client = sourced.build_client().map_err(|error| error.to_string())?;
    assert_eq!(
        client.protocol_capabilities(),
        ProviderCapabilityOverride::openai_chat_protocol()
    );
    Ok(())
}

#[test]
fn anthropic_adapter_capabilities_survive_custom_provider_label() -> std::result::Result<(), String>
{
    let config = LlmConfig::for_provider(
        "private-anthropic-gateway",
        "https://gateway.example/v1/messages",
        "test-key",
        "claude-test",
        LlmApiProtocol::Anthropic,
    )
    .map_err(|error| error.to_string())?;
    let client = config.build_client().map_err(|error| error.to_string())?;
    let capabilities = client.capabilities();

    assert!(capabilities.image_input);
    assert!(capabilities.tool_support);
    assert!(capabilities.supports_parallel_tool_calls);
    assert!(!capabilities.structured_output);
    assert_eq!(capabilities.tokenizer_name, Some("claude"));
    Ok(())
}

#[test]
fn text_only_model_rejects_image_audio_and_video() {
    let mut image = Message::user(String::new());
    image.content = MessageContent::Parts(vec![ContentPart::ImageUrl {
        image_url: echo_core::llm::types::ImageUrl {
            url: "data:image/png;base64,AA==".to_string(),
            detail: None,
        },
    }]);
    assert!(
        validate_model_input_modalities("text-model", &ModelInputModality::text_only(), &[image],)
            .is_err()
    );

    for (name, modality) in [("meeting.mp3", "audio"), ("demo.mp4", "video")] {
        let mut message = Message::user(String::new());
        message.content = MessageContent::Parts(vec![ContentPart::File {
            name: name.to_string(),
            content: String::new(),
        }]);
        let error = validate_model_input_modalities(
            "text-model",
            &ModelInputModality::text_only(),
            &[message],
        )
        .err()
        .map(|value| value.to_string())
        .unwrap_or_default();
        assert!(error.contains(modality));
    }
}
