use super::*;
mod cache;
mod http;
mod incomplete;
mod metadata;
mod request;
mod resume;
mod stream;

use echo_core::llm::types::{FunctionSpec, ResponseFormat, ToolDefinition};
use echo_core::llm::{LlmApiProtocol, ModelInputModality, ToolChoice};
use futures::StreamExt;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use http::*;
use metadata::*;
use resume::*;

#[test]
fn reported_usage_observation_keeps_source_absence_and_reported_zero() -> Result<()> {
    let client = OpenAiClient::new(LlmConfig::for_provider(
        "usage-fixture",
        "https://example.invalid/v1/chat/completions",
        "fixture-key",
        "fixture-model",
        echo_core::llm::LlmApiProtocol::ChatCompletions,
    )?)?;
    let mut observation: echo_core::llm::types::ProviderResponseMetadata = serde_json::from_value(
        serde_json::json!({
            "protocol":"chat_completions", "provider":"usage-fixture", "request_id":"native-original",
            "usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}
        }),
    )?;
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

use base64::Engine as _;
use echo_core::llm::types::ChatCompletionChunk;

fn multimodal_msg(parts: Vec<ContentPart>) -> Message {
    let mut msg = Message::user(String::new());
    msg.content = MessageContent::Parts(parts);
    msg
}

#[test]
fn client_protocol_facts_do_not_follow_the_configured_provider_label()
-> std::result::Result<(), String> {
    let openai = OpenAiClient::new(
        LlmConfig::for_provider(
            "openai",
            "https://api.openai.com/v1",
            "test-key",
            "gpt-test",
            echo_core::llm::LlmApiProtocol::ChatCompletions,
        )
        .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    assert_eq!(
        openai.protocol_capabilities(),
        ProviderCapabilityOverride::openai_chat_protocol()
    );
    assert!(openai.capabilities().structured_output);
    assert!(openai.capabilities().tool_support);

    let custom = OpenAiClient::new(
        LlmConfig::for_provider(
            "custom",
            "https://gateway.example/v1",
            "test-key",
            "future-model",
            echo_core::llm::LlmApiProtocol::ChatCompletions,
        )
        .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    assert_eq!(
        custom.protocol_capabilities(),
        openai.protocol_capabilities()
    );
    assert!(!custom.capabilities().structured_output);
    assert!(!custom.capabilities().tool_support);
    Ok(())
}

#[test]
fn text_and_image_parts_pass_through_unchanged() -> std::result::Result<(), String> {
    let msg = multimodal_msg(vec![
        ContentPart::Text {
            text: "hi".to_string(),
        },
        ContentPart::ImageUrl {
            image_url: echo_core::llm::types::ImageUrl {
                url: "data:image/png;base64,AAA".to_string(),
                detail: None,
            },
        },
    ]);
    let out = normalize_messages(vec![msg]).map_err(|error| error.to_string())?;
    let parts = out
        .first()
        .and_then(|message| match &message.content {
            MessageContent::Parts(parts) => Some(parts),
            MessageContent::Text(_) | MessageContent::Empty => None,
        })
        .ok_or_else(|| "expected message parts".to_string())?;
    assert_eq!(parts.len(), 2);
    assert!(matches!(parts.first(), Some(ContentPart::Text { .. })));
    assert!(matches!(parts.get(1), Some(ContentPart::ImageUrl { .. })));
    Ok(())
}

#[test]
fn files_are_lossless_or_rejected_at_the_wire_boundary() -> Result<()> {
    let b64 = base64::engine::general_purpose::STANDARD.encode("中文 notes🙂");
    let mut body = serde_json::json!({"messages":[{"role":"user","content":[
        {"type":"file","name":"notes.txt","content":b64}
    ]}]});
    normalize_wire_parts(&mut body)?;
    assert_eq!(
        body.pointer("/messages/0/content/0/text")
            .and_then(serde_json::Value::as_str),
        Some("[Attachment: notes.txt]\n中文 notes🙂")
    );
    let b64 = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.7");
    let mut native = serde_json::json!({"messages":[{"role":"user","content":[{"type":"file","name":"paper.pdf","content":b64}]}]});
    normalize_wire_parts(&mut native)?;
    assert_eq!(
        native
            .pointer("/messages/0/content/0/file/file_data")
            .and_then(serde_json::Value::as_str),
        Some(format!("data:application/pdf;base64,{b64}").as_str())
    );
    Ok(())
}

#[test]
fn linked_resource_becomes_text_only_at_provider_boundary() -> std::result::Result<(), String> {
    let resource = echo_core::llm::types::LinkedResource {
        annotations: None,
        description: Some("source context".to_string()),
        mime_type: Some("text/rust".to_string()),
        name: "lib.rs".to_string(),
        size: None,
        title: None,
        uri: "file:///workspace/src/lib.rs".to_string(),
        meta: None,
    };
    let msg = multimodal_msg(vec![ContentPart::ResourceLink {
        resource: Box::new(resource),
    }]);
    let out = normalize_messages(vec![msg]).map_err(|error| error.to_string())?;
    let part = out
        .first()
        .and_then(|message| match &message.content {
            MessageContent::Parts(parts) => parts.first(),
            MessageContent::Text(_) | MessageContent::Empty => None,
        })
        .ok_or_else(|| "expected one message part".to_string())?;
    let ContentPart::Text { text } = part else {
        return Err("expected provider text fallback".to_string());
    };
    assert!(text.contains("file:///workspace/src/lib.rs"));
    assert!(text.contains("source context"));
    Ok(())
}

#[test]
fn plain_text_message_is_untouched() -> std::result::Result<(), String> {
    let msg = Message::user("hello".to_string());
    let out = normalize_messages(vec![msg]).map_err(|error| error.to_string())?;
    assert_eq!(
        out.first().and_then(|message| message.content.as_text()),
        Some("hello".to_string())
    );
    Ok(())
}

#[test]
fn anthropic_reasoning_blocks_are_not_forwarded() -> std::result::Result<(), String> {
    use echo_core::llm::types::ReasoningBlock;

    let mut msg = Message::assistant("answer".to_string());
    msg.reasoning_blocks = Some(vec![ReasoningBlock::Signed {
        thinking: "private reasoning".to_string(),
        signature: "signature".to_string(),
    }]);

    let out = normalize_messages(vec![msg]).map_err(|error| error.to_string())?;
    assert!(
        out.first()
            .is_some_and(|message| message.reasoning_blocks.is_none())
    );
    Ok(())
}

#[test]
fn literal_stream_chunks_preserve_tool_identity_and_terminal_usage()
-> std::result::Result<(), serde_json::Error> {
    let tool: ChatCompletionChunk = serde_json::from_str(
        r#"{"id":"chatcmpl-1","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call-7","type":"function","function":{"name":"read_file","arguments":"{\"path\":"}}]},"finish_reason":null}]}"#,
    )?;
    let tool_call = tool
        .choices
        .first()
        .and_then(|choice| choice.delta.tool_calls.as_ref())
        .and_then(|calls| calls.first());
    assert!(matches!(
        tool_call,
        Some(call)
            if call.id.as_deref() == Some("call-7")
                && call.function.as_ref().and_then(|value| value.name.as_deref())
                    == Some("read_file")
                && call.function.as_ref().and_then(|value| value.arguments.as_deref())
                    == Some("{\"path\":")
    ));

    let terminal: ChatCompletionChunk = serde_json::from_str(
        r#"{"id":"chatcmpl-1","choices":[{"index":0,"delta":null,"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":11,"completion_tokens":3,"total_tokens":14,"prompt_tokens_details":{"cached_tokens":5}}}"#,
    )?;
    assert!(terminal.choices.first().is_some_and(|choice| {
        choice.delta.content.is_none() && choice.finish_reason.as_deref() == Some("tool_calls")
    }));
    assert!(terminal.usage.as_ref().is_some_and(|usage| {
        usage.total_tokens == Some(14)
            && usage
                .prompt_tokens_details
                .as_ref()
                .and_then(|details| details.cached_tokens)
                == Some(5)
    }));
    Ok(())
}
