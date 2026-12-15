use super::*;
use echo_core::error::ReactError;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn full() -> Value {
    json!({"id":"actual-native","status":"completed","output":[
        {"type":"message","id":"message-A","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"前缀终🙂","annotations":[]}]},
        {"type":"reasoning","id":"reason-A","encrypted_content":"opaque-original","summary":[{"type":"summary_text","text":"摘要🙂"}],"content":[{"type":"reasoning_text","text":"公开原文"}]},
        {"type":"function_call","id":"fc-A","call_id":"call-A","name":"inspect","arguments":"{}"}
    ]})
}

fn message_with_late_source() -> Result<Message> {
    let response = response_to_chat(full())?;
    let mut message = response.message;
    let blocks = message
        .assistant_blocks
        .take()
        .ok_or_else(|| invalid_response("blocks missing"))?;
    let mut split = Vec::new();
    for block in blocks {
        let mut early = block.clone();
        early.provider_source = None;
        early.complete = false;
        let mut closure = block;
        closure.delta.clear();
        closure.reasoning = None;
        split.extend([early, closure]);
    }
    message.assistant_blocks = Some(split);
    Ok(message)
}

#[test]
fn local_message_none_prefix_then_some_empty_closure_preserves_all_native_items() -> Result<()> {
    let restored: Message =
        serde_json::from_value(serde_json::to_value(message_with_late_source()?)?)?;
    assert_eq!(
        messages_to_input(&[restored])?,
        full()
            .get("output")
            .cloned()
            .ok_or_else(|| invalid_response("fixture output missing"))?
    );
    Ok(())
}

#[test]
fn runtime_or_foreign_unbound_blocks_do_not_enter_provider_history_and_known_source_conflicts_reject()
-> Result<()> {
    let mut message = message_with_late_source()?;
    let runtime = AssistantMessageBlock {
        provider_source: None,
        block_id: "runtime-diagnostic".into(),
        request_id: "runtime-request".into(),
        sequence: 99,
        phase: AssistantPhase::Commentary,
        delta: "NOT_NATIVE".into(),
        complete: true,
        provider: Some("runtime".into()),
        reasoning: None,
    };
    message
        .assistant_blocks
        .as_mut()
        .ok_or_else(|| invalid_response("blocks missing"))?
        .push(runtime.clone());
    message.approved_assistant_blocks = Some(vec![runtime]);
    assert_eq!(
        messages_to_input(&[message])?,
        full()
            .get("output")
            .cloned()
            .ok_or_else(|| invalid_response("fixture output missing"))?
    );
    let mut conflict = message_with_late_source()?;
    let mut changed = conflict
        .assistant_blocks
        .as_ref()
        .and_then(|blocks| blocks.iter().find(|block| block.provider_source.is_some()))
        .cloned()
        .ok_or_else(|| invalid_response("source block missing"))?;
    changed
        .provider_source
        .as_mut()
        .ok_or_else(|| invalid_response("source missing"))?
        .item_id = "foreign-item".into();
    changed.delta.clear();
    changed.reasoning = None;
    conflict
        .assistant_blocks
        .as_mut()
        .ok_or_else(|| invalid_response("blocks missing"))?
        .push(changed);
    assert!(messages_to_input(&[conflict]).is_err());
    Ok(())
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Result<Value> {
    let mut bytes = Vec::new();
    loop {
        if socket.read_buf(&mut bytes).await? == 0 {
            return Err(invalid_response("HTTP request truncated"));
        }
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() => continue,
            Err(error) => return Err(invalid_response(error.to_string())),
        };
        if let Some((headers, body)) = text.split_once("\r\n\r\n") {
            let length = headers
                .lines()
                .find_map(|line| {
                    line.split_once(':')
                        .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                        .map(|(_, value)| value.trim().parse::<usize>())
                })
                .transpose()
                .map_err(|error| invalid_response(error.to_string()))?
                .ok_or_else(|| invalid_response("Content-Length missing"))?;
            if body.len() >= length {
                return serde_json::from_str(body).map_err(Into::into);
            }
        }
    }
}

async fn replay_http() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for turn in 0..2 {
            let (mut socket, _) = listener.accept().await?;
            requests.push(read_http_request(&mut socket).await?);
            let (kind, body) = if turn == 0 {
                let mut events = vec![
                    json!({"type":"response.output_text.delta","item_id":"message-A","output_index":0,"content_index":0,"delta":"前缀"}),
                    json!({"type":"response.output_item.done","output_index":1,"item":{"type":"reasoning","id":"reason-A","encrypted_content":"opaque-original","summary":[{"type":"summary_text","text":"摘要🙂"}],"content":[{"type":"reasoning_text","text":"公开原文"}]}}),
                    json!({"type":"response.created","response":{"id":"actual-native","status":"in_progress"}}),
                ];
                events.push(json!({"type":"response.completed","response":full()}));
                (
                    "text/event-stream",
                    events
                        .iter()
                        .map(|event| {
                            format!(
                                "event: {}\ndata: {event}\n\n",
                                event
                                    .get("type")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                            )
                        })
                        .collect::<String>(),
                )
            } else {
                ("application/json",json!({"id":"second-native","status":"completed","output":[{"type":"message","id":"final","role":"assistant","content":[{"type":"output_text","text":"second","annotations":[]}]}]}).to_string())
            };
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).as_bytes()).await?;
            socket.write_all(body.as_bytes()).await?;
            socket.flush().await?;
        }
        Ok::<_, ReactError>(requests)
    });
    let client = ResponsesClient::new(LlmConfig {
        provider_name: Some("actual-provider".into()),
        api_protocol: LlmApiProtocol::Responses,
        base_url: format!("http://{address}"),
        api_key: "fixture-key".into(),
        model: "gpt-test".into(),
        input_modalities: echo_core::llm::ModelInputModality::all_supported(),
        thinking_protocol: echo_core::llm::ThinkingProtocol::OpenaiReasoningEffort,
        timeouts: echo_core::llm::LlmTimeouts::default(),
    })?;
    let result = async {
        let mut stream = client
            .chat_stream(ChatRequest::new(vec![Message::user("first".into())]))
            .await?;
        let mut blocks = Vec::new();
        let mut observed = None;
        let mut content = String::new();
        let mut tools = Vec::new();
        let mut finishes = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if chunk.delta.provider_response.is_some() {
                observed = chunk.delta.provider_response;
            }
            finishes += usize::from(chunk.finish_reason.is_some());
            content.push_str(chunk.delta.content.as_deref().unwrap_or_default());
            blocks.extend(chunk.delta.assistant_blocks.unwrap_or_default());
            for tool in chunk.delta.tool_calls.unwrap_or_default() {
                let function = tool
                    .function
                    .ok_or_else(|| invalid_response("tool function missing"))?;
                tools.push(ToolCall {
                    provider_source: tool.provider_source,
                    id: tool.id.ok_or_else(|| invalid_response("tool id missing"))?,
                    call_type: "function".into(),
                    function: FunctionCall {
                        name: function
                            .name
                            .ok_or_else(|| invalid_response("tool name missing"))?,
                        arguments: function
                            .arguments
                            .ok_or_else(|| invalid_response("tool args missing"))?,
                    },
                });
            }
        }
        assert_eq!(finishes, 1);
        assert_eq!(content, "前缀终🙂");
        let mut message = Message::assistant(content);
        message.provider_response = observed;
        message.assistant_blocks = Some(blocks);
        message.tool_calls = Some(tools);
        let restored: Message = serde_json::from_value(serde_json::to_value(message)?)?;
        client
            .chat(ChatRequest::new(vec![
                restored,
                Message::tool_result("call-A".into(), "inspect".into(), "result".into()),
            ]))
            .await?;
        Ok::<_, ReactError>(())
    }
    .await;
    if result.is_err() {
        server.abort();
        return result;
    }
    let requests = server
        .await
        .map_err(|error| invalid_response(error.to_string()))??;
    let input = requests
        .get(1)
        .and_then(|request| request.get("input"))
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_response("next HTTP input missing"))?;
    assert_eq!(
        input.iter().take(3).cloned().collect::<Vec<_>>(),
        full()
            .get("output")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| invalid_response("fixture output missing"))?
    );
    Ok(())
}

#[tokio::test]
async fn real_http_late_actual_id_empty_source_closure_next_request_keeps_full_opaque_and_text()
-> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), replay_http())
        .await
        .map_err(|_| invalid_response("HTTP fixture timeout"))??;
    Ok(())
}
