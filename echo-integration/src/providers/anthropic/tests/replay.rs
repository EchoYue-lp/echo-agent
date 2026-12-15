use super::*;
use serde_json::json;

#[test]
fn provider_native_anthropic_signed_blocks_keep_order_and_replay() -> Result<()> {
    let client = AnthropicClient::new("test-key", "test-model");
    let raw = json!({"id":"msg_native","content":[{"type":"thinking","thinking":"中文推理","signature":"signature-完整"},{"type":"text","text":"公开进度"},{"type":"tool_use","id":"call_native","name":"lookup","input":{}},{"type":"redacted_thinking","data":"opaque"},{"type":"text","text":"后续正文"}],"stop_reason":"tool_use"});
    let response = client.convert_response(
        serde_json::from_value(raw.clone())
            .map_err(|error| LlmError::InvalidResponse(error.to_string()))?,
    )?;
    let request = client.convert_request(&ChatRequest::new(vec![response.message]))?;
    let wire = serde_json::to_value(request)
        .map_err(|error| LlmError::InvalidResponse(error.to_string()))?;
    let content = wire
        .pointer("/messages/0/content")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| LlmError::InvalidResponse("missing replay content".into()))?;
    let kinds = content
        .iter()
        .filter_map(|b| b.get("type").and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        vec!["thinking", "text", "tool_use", "redacted_thinking", "text"]
    );
    assert_eq!(
        content
            .first()
            .and_then(|b| b.get("signature"))
            .and_then(serde_json::Value::as_str),
        Some("signature-完整")
    );
    Ok(())
}

#[test]
fn provider_native_anthropic_stream_retains_full_thinking_and_signature() -> Result<()> {
    let mut adapter = NativeAnthropicStream::new("anthropic".into());
    let events = [
        json!({"type":"message_start","message":{"id":"msg_sig"}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"中文😀"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-A"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"-B"}}),
        json!({"type":"content_block_stop","index":0}),
    ];
    let mut chunks = Vec::new();
    for event in events {
        chunks.extend(adapter.map(event)?);
    }
    let block = chunks
        .iter()
        .flat_map(|c| c.delta.assistant_blocks.as_deref().unwrap_or_default())
        .find(|b| b.reasoning.is_some())
        .ok_or_else(|| LlmError::InvalidResponse("signature block missing".into()))?;
    assert!(
        matches!(&block.reasoning,Some(ReasoningBlock::Signed {thinking,signature}) if thinking=="中文😀" && signature=="sig-A-B")
    );
    assert_eq!(block.block_id, "msg_sig:content:0");
    assert!(block.complete);
    Ok(())
}

#[test]
fn switching_endpoint_keeps_public_history_without_signatures_or_redactions() -> Result<()> {
    let from = AnthropicClient::new("key", "test-model");
    let next =
        AnthropicClient::with_base_url("https://other.example/v1/messages", "key", "test-model");
    let raw = json!({"id":"first","stop_reason":"tool_use","content":[
        {"type":"thinking","thinking":"private","signature":"signature_only"},
        {"type":"text","text":"progress"},{"type":"redacted_thinking","data":"sealed"},
        {"type":"tool_use","name":"lookup","id":"call","input":{}}
    ]});
    let message = from.convert_response(serde_json::from_value(raw)?)?.message;
    let req = ChatRequest::new(vec![
        message,
        Message::tool_result("call".into(), "lookup".into(), "result".into()),
    ]);
    let body = serde_json::to_value(next.convert_request(&req)?)?;
    for text in ["private", "signature_only", "sealed"] {
        assert!(!body.to_string().contains(text));
    }
    assert_eq!(
        body.pointer("/messages/0/content/0/text"),
        Some(&json!("progress"))
    );
    assert_eq!(
        body.pointer("/messages/0/content/1/id"),
        Some(&json!("call"))
    );
    assert_eq!(
        body.pointer("/messages/1/content/0/tool_use_id"),
        Some(&json!("call"))
    );
    Ok(())
}
