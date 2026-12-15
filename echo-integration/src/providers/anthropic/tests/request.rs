use super::*;

#[test]
fn reported_usage_observation_keeps_source_absence_and_reported_zero() -> Result<()> {
    let client = AnthropicClient::new("fixture-key", "fixture-model");
    let mut observation: echo_core::llm::types::ProviderResponseMetadata =
        serde_json::from_value(serde_json::json!({
            "protocol":"anthropic", "provider":"anthropic", "request_id":"native-original",
            "usage":{"input_tokens":0,"output_tokens":0}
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
    observation.provider = "anthropic".into();
    observation.usage = None;
    assert!(client.reported_usage(&observation, None)?.is_none());
    observation.usage = Some(serde_json::json!({}));
    assert!(client.reported_usage(&observation, None)?.is_none());
    observation.usage = Some(serde_json::Value::Null);
    assert!(client.reported_usage(&observation, None)?.is_none());
    Ok(())
}

use base64::Engine as _;

fn text_message(text: &str) -> AnthropicMessage {
    AnthropicMessage {
        role: "user".to_string(),
        content: AnthropicContent::Text(text.to_string()),
    }
}

fn has_cache_control(message: &AnthropicMessage) -> bool {
    match &message.content {
        AnthropicContent::Text(_) => false,
        AnthropicContent::Blocks(blocks) => blocks.iter().any(|block| match block {
            ContentBlock::Text { cache_control, .. }
            | ContentBlock::Image { cache_control, .. }
            | ContentBlock::Document { cache_control, .. }
            | ContentBlock::ToolResult { cache_control, .. } => cache_control.is_some(),
            ContentBlock::ToolUse { .. }
            | ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. }
            | ContentBlock::Other => false,
        }),
    }
}

#[test]
fn reported_usage_observation_matches_original_merge_across_nullable_snapshots() -> Result<()> {
    let client = AnthropicClient::new("fixture-key", "fixture-model");
    let mut original = Usage::default();
    let mut previous = None;
    for raw in [
        serde_json::json!({"input_tokens":2,"output_tokens":0,"cache_read_input_tokens":5,"cache_creation_input_tokens":3}),
        serde_json::json!({"input_tokens":null,"output_tokens":7,"cache_read_input_tokens":null,"cache_creation_input_tokens":null}),
        serde_json::json!({"input_tokens":0,"output_tokens":7,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}),
    ] {
        merge_reported_anthropic_usage(&mut original, &raw, true)?;
        let metadata = serde_json::from_value(
            serde_json::json!({"protocol":"anthropic","provider":"anthropic","request_id":"native","usage":raw}),
        )?;
        let observed = client.reported_usage(&metadata, previous.as_ref())?;
        assert_eq!(
            serde_json::to_value(&observed)?,
            serde_json::to_value(Some(&original))?
        );
        previous = observed;
    }
    assert_eq!(
        previous.map(|usage| usage.effective_prompt_tokens()),
        Some(0)
    );
    Ok(())
}

#[test]
fn conversation_cache_breakpoints_skip_trailing_runtime_context() {
    let mut messages = vec![
        text_message("older turn"),
        text_message("middle turn"),
        text_message("current request"),
        text_message(&format!(
            "{}\nmarker=\"runtime\"\nplacement=tail\nversion=\"test\"\n\n[runtime_context:turn]\nvolatile cwd and memory",
            echo_core::compression::CONTEXT_PROJECTION_ENVELOPE_PREFIX
        )),
    ];

    apply_conversation_cache_breakpoints(&mut messages, 2);

    assert!(messages.get(2).is_some_and(has_cache_control));
    assert!(
        messages
            .get(3)
            .is_some_and(|message| !has_cache_control(message))
    );
}

#[test]
fn conversation_cache_breakpoints_keep_bare_runtime_prefix_as_history() {
    // 相同正文前缀不提供框架元数据，仍是可缓存历史，不能冒充 v2 Tail。
    let mut messages = vec![
        text_message("older turn"),
        text_message("middle turn"),
        text_message("current request"),
        text_message("[runtime_context:turn]\nvolatile cwd and memory"),
    ];

    apply_conversation_cache_breakpoints(&mut messages, 2);

    assert!(messages.get(2).is_some_and(has_cache_control));
    assert!(messages.get(3).is_some_and(has_cache_control));
}

// ── stage4 P4.1: cache_user_id single-source ────────────────────────────
// Anthropic uses metadata:{user_id} for prompt-cache isolation.
// Verify AnthropicClient.convert_request fills metadata when ChatRequest.user_id
// is set, and omits it entirely when None.

fn chat_request_with_user(user: Option<&str>) -> ChatRequest {
    ChatRequest {
        messages: vec![Message::user("hi".to_string())],
        user_id: user.map(str::to_string),
        ..ChatRequest::default()
    }
}

#[test]
fn claude_46_max_effort_remains_max() -> Result<()> {
    let (thinking, effort) = build_anthropic_thinking(
        "claude-opus-4-6",
        ThinkingProtocol::AnthropicEffort,
        &Some(echo_core::llm::ThinkingConfig::Level(
            echo_core::llm::ThinkingLevel::Max,
        )),
        8_192,
    )?;
    assert_eq!(effort.as_deref(), Some("max"));
    assert_eq!(thinking.map(|block| block.block_type), Some("adaptive"));
    Ok(())
}

#[test]
fn metadata_user_id_present_when_set() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let client = AnthropicClient::new("ds-xxx".to_string(), "deepseek-chat".to_string());
    let body =
        serde_json::to_value(client.convert_request(&chat_request_with_user(Some("user-7")))?)?;
    assert_eq!(
        body.pointer("/metadata/user_id")
            .and_then(serde_json::Value::as_str),
        Some("user-7")
    );
    Ok(())
}

#[test]
fn metadata_absent_when_user_id_none() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let client = AnthropicClient::new("ds-xxx".to_string(), "deepseek-chat".to_string());
    let body = serde_json::to_value(client.convert_request(&chat_request_with_user(None))?)?;
    // metadata is skip_serializing_if Option::is_none → absent (not null).
    assert!(
        body.get("metadata").is_none(),
        "metadata should be absent when user_id is None, got: {body}"
    );
    Ok(())
}

#[test]
fn multiple_system_messages_are_preserved_in_order()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let client = AnthropicClient::new("sk-test", "claude-sonnet-4-6");
    let request = ChatRequest {
        messages: vec![
            Message::system("base rules".to_string()),
            Message::system("restored context".to_string()),
            Message::user("hello".to_string()),
        ],
        ..ChatRequest::default()
    };
    let body = serde_json::to_value(client.convert_request(&request)?)?;
    assert_eq!(
        body.pointer("/system/0/text")
            .and_then(serde_json::Value::as_str),
        Some("base rules\n\nrestored context")
    );
    Ok(())
}

#[test]
fn message_delta_usage_accepts_output_tokens_only() -> Result<()> {
    let mut adapter = NativeAnthropicStream::default();
    adapter.map(serde_json::json!({"type":"message_start","message":{"id":"msg_usage","usage":{"input_tokens":0,"output_tokens":0}}}))?;
    let chunks = adapter.map(serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":17}}))?;
    assert!(chunks.iter().all(|chunk| chunk.finish_reason.is_none()));
    assert!(
        chunks
            .iter()
            .any(|chunk| chunk.delta.provider_response.is_some())
    );
    assert_eq!(adapter.usage().completion_tokens, Some(17));
    Ok(())
}

#[test]
fn tool_start_keeps_provider_block_index() -> Result<()> {
    let mut adapter = NativeAnthropicStream::default();
    adapter.map(serde_json::json!({"type":"message_start","message":{"id":"msg_1"}}))?;
    let chunks = adapter.map(serde_json::json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call-1","name":"read_file","input":{}}}))?;
    assert_eq!(
        chunks
            .first()
            .and_then(|c| c.delta.tool_calls.as_ref())
            .and_then(|t| t.first())
            .map(|t| t.index),
        Some(1)
    );
    Ok(())
}

#[test]
fn thinking_response_is_projected_to_reasoning_content()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let raw = r#"{"id":"msg-thinking-projection","content":[{"type":"thinking","thinking":"reason","signature":"sig"},{"type":"text","text":"answer"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":3}}"#;
    let response = serde_json::from_str::<AnthropicResponse>(raw)?;
    let converted =
        AnthropicClient::new("sk-test", "claude-sonnet-4-6").convert_response(response)?;
    assert_eq!(
        converted
            .message
            .provider_response
            .as_ref()
            .and_then(|metadata| metadata.request_id.as_deref()),
        Some("msg-thinking-projection")
    );
    assert_eq!(
        converted.message.reasoning_content.as_deref(),
        Some("reason")
    );
    assert_eq!(
        converted.message.content.as_text().as_deref(),
        Some("answer")
    );
    assert_eq!(
        converted.message.reasoning_blocks,
        Some(vec![ReasoningBlock::Signed {
            thinking: "reason".to_string(),
            signature: "sig".to_string(),
        }])
    );
    assert_eq!(
        converted.usage.and_then(|usage| usage.total_tokens),
        Some(5)
    );
    Ok(())
}

#[test]
fn signed_reasoning_blocks_are_replayed_before_tool_calls() -> Result<()> {
    let client = AnthropicClient::new("sk-test", "claude-sonnet-4-6");
    let mut assistant = Message::assistant_with_tools(vec![ToolCall {
        provider_source: None,
        id: "call-1".to_string(),
        call_type: "function".to_string(),
        function: FunctionCall {
            name: "read_file".to_string(),
            arguments: "{}".to_string(),
        },
    }]);
    assistant.provider_response = Some(serde_json::from_value(serde_json::json!({
        "protocol":"anthropic","provider":"anthropic","request_id":"observed",
        "replay":{"endpoint":crate::providers::native_message::endpoint_fingerprint(&client.base_url)}
    }))?);
    assistant.reasoning_blocks = Some(vec![ReasoningBlock::Signed {
        thinking: "reason".to_string(),
        signature: "sig".to_string(),
    }]);
    let request = client.convert_request(&ChatRequest::new(vec![assistant]))?;

    let blocks = request
        .messages
        .first()
        .and_then(|message| match &message.content {
            AnthropicContent::Blocks(blocks) => Some(blocks),
            AnthropicContent::Text(_) => None,
        });
    assert!(matches!(
        blocks.and_then(|values| values.first()),
        Some(ContentBlock::Thinking { thinking, signature })
            if thinking == "reason" && signature.as_deref() == Some("sig")
    ));
    assert!(matches!(
        blocks.and_then(|values| values.get(1)),
        Some(ContentBlock::ToolUse { name, .. }) if name == "read_file"
    ));
    Ok(())
}

#[test]
fn native_none_and_text_are_supported_without_silent_json_mode() -> Result<()> {
    let client = AnthropicClient::new("fixture-only", "claude-sonnet-4-5");
    let mut request = ChatRequest::new(vec![Message::user("hello".into())]);
    request.tool_choice = Some(ToolChoice::None);
    request.response_format = Some(ResponseFormat::Text);
    let wire = serde_json::to_value(client.convert_request(&request)?)
        .map_err(|error| LlmError::SerializationError(error.to_string()))?;
    assert_eq!(
        wire.get("tool_choice"),
        Some(&serde_json::json!({"type":"none"}))
    );
    assert!(wire.get("output_config").is_none());
    request.response_format = Some(ResponseFormat::JsonObject);
    assert!(client.convert_request(&request).is_err());
    Ok(())
}

/// Sprint 2: main think path sends `cache_hints: Some` with **empty**
/// breakpoints (agent computes layout for the hash but leaves breakpoint
/// derivation to the provider). The provider MUST fall back to
/// `AnthropicCachePlan::from_layout` and place cache_control — not silently
/// emit zero breakpoints (pre-fix bug: has_system/tool=false,
/// history_breakpoint_count=0 → no cache_control on the main path).
#[test]
fn cache_hints_with_empty_breakpoints_still_places_cache_control()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use echo_core::llm::cache::CacheHints;
    use echo_core::llm::types::{FunctionSpec, Message, ToolDefinition};

    let messages = vec![
        Message::system("You are Echo Agent".to_string()),
        Message::user("h1".to_string()),
        Message::user("h2".to_string()),
        Message::user("h3".to_string()),
        Message::user("h4".to_string()),
    ];
    let tools = vec![ToolDefinition {
        tool_type: "function".to_string(),
        function: FunctionSpec {
            strict: None,
            name: "t".to_string(),
            description: "d".to_string(),
            parameters: serde_json::json!({}),
        },
    }];
    // Main-path shape: Some(CacheHints { breakpoints: vec![], .. }). The
    // provider recomputes the layout from request.messages+tools itself
    // (it does not read hints.segments), so segments can be default.
    let req = ChatRequest {
        messages,
        tools: Some(tools),
        cache_hints: Some(CacheHints {
            breakpoints: vec![],
            stable_prefix_hash: Some("deadbeef".to_string()),
            segments: Default::default(),
        }),
        ..ChatRequest::default()
    };

    let client = AnthropicClient::new("sk-xxx".to_string(), "claude-sonnet-4-6".to_string());
    let body = serde_json::to_value(client.convert_request(&req)?)?;
    // Before fix: zero cache_control. After: from_layout places system +
    // tools + history breakpoints.
    let body_str = body.to_string();
    assert!(
        body_str.contains("cache_control"),
        "main-path (empty breakpoints) must still place cache_control via from_layout fallback; got: {body_str}"
    );
    assert!(
        body_str.contains("ephemeral"),
        "cache_control must be ephemeral; got: {body_str}"
    );
    Ok(())
}

// ── 2B: file_to_content_block dispatches by inferred media type ──────────

#[test]
fn pdf_attachment_becomes_document_block() -> std::result::Result<(), String> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4 fake");
    let block = file_to_content_block("report.pdf", &b64).map_err(|error| error.to_string())?;
    let ContentBlock::Document { source, .. } = block else {
        return Err("expected Document block".to_string());
    };
    let ImageSource::Base64 { media_type, data } = source else {
        return Err("expected base64 document source".to_string());
    };
    assert_eq!(media_type, "application/pdf");
    assert_eq!(data, b64);
    Ok(())
}

#[test]
fn text_attachment_inlined_as_text() -> std::result::Result<(), String> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(b"hello notes");
    let block = file_to_content_block("notes.txt", &b64).map_err(|error| error.to_string())?;
    let ContentBlock::Text { text, .. } = block else {
        return Err("expected Text block".to_string());
    };
    assert!(
        text.contains("hello notes"),
        "text should contain decoded content"
    );
    assert!(
        text.contains("notes.txt"),
        "text should mention the filename"
    );
    Ok(())
}

#[test]
fn binary_non_pdf_attachment_is_explicitly_unsupported() {
    let b64 = base64::engine::general_purpose::STANDARD.encode(b"\x00\x01binary");
    assert!(file_to_content_block("archive.zip", &b64).is_err());
}

#[test]
fn literal_stream_events_preserve_usage_tool_identity_and_partial_json() -> Result<()> {
    let mut adapter = NativeAnthropicStream::default();
    adapter.map(serde_json::json!({"type":"message_start","message":{"id":"msg_literal","usage":{"input_tokens":9,"output_tokens":0}}}))?;
    adapter.map(serde_json::json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call-1","name":"read_file","input":{}}}))?;
    let delta = adapter.map(serde_json::json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"中文.md\"}"}}))?;
    assert_eq!(
        delta
            .first()
            .and_then(|c| c.delta.tool_calls.as_ref())
            .and_then(|c| c.first())
            .and_then(|c| c.function.as_ref())
            .and_then(|c| c.arguments.as_deref()),
        Some("{\"path\":\"中文.md\"}")
    );
    adapter.map(serde_json::json!({"type":"content_block_stop","index":1}))?;
    adapter.map(serde_json::json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}))?;
    let terminal = adapter.map(serde_json::json!({"type":"message_stop"}))?;
    assert_eq!(
        terminal.first().and_then(|c| c.finish_reason.as_deref()),
        Some("tool_calls")
    );
    Ok(())
}

#[test]
fn deepseek_messages_uses_enabled_and_output_config_without_budget()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use echo_core::llm::{ThinkingConfig, ThinkingLevel};
    let cfg = crate::providers::LlmConfig::for_provider(
        "deepseek",
        "https://api.deepseek.com",
        "fixture",
        "deepseek-flash",
        LlmApiProtocol::Anthropic,
    )?;
    assert_eq!(
        cfg.base_url,
        "https://api.deepseek.com/anthropic/v1/messages"
    );
    let client = AnthropicClient::with_base_url(&cfg.base_url, "fixture", &cfg.model)
        .with_model_profile_resolver("deepseek", ModelProfileResolver::new());
    for (level, effort) in [
        (ThinkingLevel::None, None),
        (ThinkingLevel::Minimal, Some("low")),
        (ThinkingLevel::High, Some("high")),
        (ThinkingLevel::Max, Some("max")),
    ] {
        let mut req = chat_request_with_user(None);
        req.thinking = Some(ThinkingConfig::Level(level));
        let body = serde_json::to_value(client.convert_request(&req)?)?;
        assert_eq!(
            body.pointer("/thinking/type").and_then(|v| v.as_str()),
            Some(if effort.is_some() {
                "enabled"
            } else {
                "disabled"
            })
        );
        assert_eq!(
            body.pointer("/output_config/effort")
                .and_then(|v| v.as_str()),
            effort
        );
        assert!(body.pointer("/thinking/budget_tokens").is_none());
    }
    Ok(())
}
