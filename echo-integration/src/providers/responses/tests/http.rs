use super::*;
use echo_core::llm::types::ImageUrl;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn implicit_temperature_simple_chat_wire(provider: &str, model: &str) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let accepted = tokio::select! {
            accepted = listener.accept() => Some(accepted),
            _ = stopped => None,
        };
        let Some(accepted) = accepted else {
            return Ok::<_, echo_core::error::ReactError>(None);
        };
        let (mut socket, _) = accepted?;
        let body = tokio::time::timeout(Duration::from_secs(5), read_request(&mut socket))
            .await
            .map_err(|_| invalid_response("temperature fixture read timeout"))??;
        let reply = response(2).to_string();
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.len()).as_bytes()).await?;
        socket.write_all(reply.as_bytes()).await?;
        socket.shutdown().await?;
        Ok(Some(body))
    });
    let client = ResponsesClient::new(LlmConfig {
        provider_name: Some(provider.into()),
        api_protocol: LlmApiProtocol::Responses,
        base_url: format!("http://{address}"),
        api_key: "owned-dummy-key".into(),
        model: model.into(),
        input_modalities: echo_core::llm::ModelInputModality::all_supported(),
        thinking_protocol: ThinkingProtocol::OpenaiReasoningEffort,
        timeouts: echo_core::llm::LlmTimeouts::default(),
    })?;
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        client.chat_simple(vec![Message::user("probe".into())]),
    )
    .await;
    let _ = stop.send(());
    // 两侧都收回后先保原请求首因，fixture读写错误不遮掉client错误。
    let captured = server.await;
    let text = result.map_err(|_| invalid_response("temperature request timeout"))??;
    let captured = captured.map_err(|_| invalid_response("temperature fixture join failed"))??;
    assert_eq!(text, "最终回答");
    let body =
        captured.ok_or_else(|| invalid_response("original chat_simple never sent a request"))?;
    assert!(
        body.get("temperature").is_none(),
        "default helper injected a wire sampling parameter"
    );
    assert_eq!(body.get("max_output_tokens"), Some(&json!(2048)));
    Ok(())
}

#[tokio::test]
async fn implicit_temperature_default_simple_chat_deepseek_reasoning_wire() -> Result<()> {
    implicit_temperature_simple_chat_wire("deepseek", "deepseek-flash").await
}

#[tokio::test]
async fn implicit_temperature_default_simple_chat_openai_wire() -> Result<()> {
    // 仅使用当前源码已识别的模型名；不声称这是用户现场的模型或外部API验收。
    implicit_temperature_simple_chat_wire("openai", "gpt-5.1").await
}

#[tokio::test]
async fn implicit_temperature_explicit_simple_options_keep_provider_rejection() -> Result<()> {
    let client = ResponsesClient::new(LlmConfig {
        provider_name: Some("openai".into()),
        model: "gpt-5.6-sol".into(),
        api_protocol: LlmApiProtocol::Responses,
        base_url: "http://127.0.0.1:1".into(),
        api_key: "owned-dummy-key".into(),
        input_modalities: echo_core::llm::ModelInputModality::all_supported(),
        thinking_protocol: ThinkingProtocol::OpenaiReasoningEffort,
        timeouts: echo_core::llm::LlmTimeouts::default(),
    })?;
    let error = client.request_body(
        &ChatRequest {
            thinking: Some(ThinkingConfig::Level(ThinkingLevel::Medium)),
            temperature: Some(0.25),
            ..Default::default()
        },
        false,
    );
    assert!(
        matches!(error, Err(echo_core::error::ReactError::Llm(error)) if matches!(error.as_ref(), LlmError::SerializationError(message) if message == "Responses request: temperature cannot be honored with this reasoning configuration"))
    );
    Ok(())
}

fn response(round: usize) -> Value {
    let output = match round {
        0 => json!([
            {"id":"early","type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"仍需工具","annotations":[]}]},
            {"id":"reason","type":"reasoning","encrypted_content":"sealed-original","summary":[{"type":"summary_text","text":"同文🙂"}],"content":[{"type":"reasoning_text","text":"同文🙂"}]},
            {"id":"fc","type":"function_call","call_id":"call","name":"inspect","arguments":"{}"}
        ]),
        1 => {
            json!([{"id":"progress","type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"已读取图片","annotations":[]}]}])
        }
        _ => {
            json!([{"id":"final","type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"最终回答","annotations":[]}]}])
        }
    };
    json!({"id":format!("response-{round}"),"status":"completed","output":output,"usage":{"input_tokens":9,"output_tokens":4,"total_tokens":13}})
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Result<Value> {
    let mut bytes = Vec::new();
    loop {
        if socket.read_buf(&mut bytes).await? == 0 {
            return Err(invalid_response("HTTP fixture request truncated"));
        }
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() => continue,
            Err(error) => return Err(invalid_response(error.to_string())),
        };
        if let Some((headers, payload)) = text.split_once("\r\n\r\n") {
            let length = headers
                .lines()
                .find_map(|line| {
                    line.split_once(':')
                        .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .map(|(_, value)| value.trim().parse::<usize>())
                })
                .transpose()
                .map_err(|error| invalid_response(error.to_string()))?
                .ok_or_else(|| invalid_response("missing HTTP Content-Length"))?;
            // HTTP长度是字节数，不以此截断任何文本。
            if payload.len() >= length {
                return serde_json::from_str(payload).map_err(Into::into);
            }
        }
    }
}

async fn exchange(
    client: &ResponsesClient,
    request: ChatRequest,
    stream: bool,
) -> Result<(Message, String)> {
    if !stream {
        let response = client.chat(request).await?;
        return Ok((response.message, response.finish_reason.unwrap_or_default()));
    }
    let mut stream = client.chat_stream(request).await?;
    let mut blocks = Vec::new();
    let mut observed = None;
    let mut calls = Vec::new();
    let mut text = String::new();
    let mut finish = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if chunk.delta.provider_response.is_some() {
            observed = chunk.delta.provider_response;
        }
        if let Some(reason) = chunk.finish_reason {
            finish.push(reason);
        }
        text.push_str(chunk.delta.content.as_deref().unwrap_or_default());
        blocks.extend(chunk.delta.assistant_blocks.unwrap_or_default());
        // 本HTTP夹具仅在completed携带完整tool；断言完整性，不从预期JSON补原件。
        for call in chunk.delta.tool_calls.unwrap_or_default() {
            let function = call
                .function
                .ok_or_else(|| invalid_response("fixture tool function missing"))?;
            calls.push(ToolCall {
                provider_source: call.provider_source,
                id: call
                    .id
                    .ok_or_else(|| invalid_response("fixture tool call id missing"))?,
                call_type: "function".into(),
                function: FunctionCall {
                    name: function
                        .name
                        .ok_or_else(|| invalid_response("fixture tool name missing"))?,
                    arguments: function
                        .arguments
                        .ok_or_else(|| invalid_response("fixture arguments missing"))?,
                },
            });
        }
    }
    assert_eq!(finish.len(), 1);
    let mut message = Message::assistant(text);
    message.provider_response = observed;
    message.assistant_blocks = Some(blocks);
    message.tool_calls = (!calls.is_empty()).then_some(calls);
    Ok((
        message,
        finish
            .into_iter()
            .next()
            .ok_or_else(|| invalid_response("fixture finish missing"))?,
    ))
}

async fn roundtrip(stream: bool) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for round in 0..3 {
            let (mut socket, _) = listener.accept().await?;
            requests.push(read_request(&mut socket).await?);
            let raw = response(round);
            let body = if stream {
                let mut events = vec![
                    json!({"type":"response.created","response":{"id":format!("response-{round}")}}),
                ];
                if round == 0 {
                    // plaintext先闭合，encrypted原件仅在completed晚到。
                    events.push(json!({"type":"response.output_item.done","output_index":1,"item":{"id":"reason","type":"reasoning","content":[{"type":"reasoning_text","text":"同文🙂"}]}}));
                }
                events.push(json!({"type":"response.completed","response":raw}));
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
                    .collect::<String>()
            } else {
                raw.to_string()
            };
            let content_type = if stream {
                "text/event-stream"
            } else {
                "application/json"
            };
            // Content-Length使用完整UTF-8 body字节数。
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).as_bytes()).await?;
            socket.write_all(body.as_bytes()).await?;
            socket.flush().await?;
        }
        Ok::<_, echo_core::error::ReactError>(requests)
    });
    let result = async {
        let client = ResponsesClient::new(LlmConfig {
            provider_name: Some("test-provider".into()),
            api_protocol: LlmApiProtocol::Responses,
            base_url: format!("http://{address}"),
            api_key: "fixture-key".into(),
            model: "gpt-test".into(),
            input_modalities: echo_core::llm::ModelInputModality::all_supported(),
            thinking_protocol: ThinkingProtocol::OpenaiReasoningEffort,
            timeouts: echo_core::llm::LlmTimeouts::default(),
        })?;
        let mut history = vec![Message::user("检查".into())];
        let (first, finish) = exchange(&client, ChatRequest::new(history.clone()), stream).await?;
        assert_eq!(finish, "tool_calls", "early final文字不能覆盖其后tool");
        let restored: Message = serde_json::from_value(serde_json::to_value(first)?)?;
        history.push(restored);
        let mut tool = Message::tool_result("call".into(), "inspect".into(), "".into())
            .with_tool_result_is_error(false);
        tool.content = MessageContent::Parts(vec![
            ContentPart::Text {
                text: "截图🙂".into(),
            },
            ContentPart::ImageUrl {
                image_url: ImageUrl {
                    url: "data:image/png;base64,AAAA".into(),
                    detail: Some("low".into()),
                },
            },
        ]);
        history.push(serde_json::from_value(serde_json::to_value(tool)?)?);
        let (progress, finish) =
            exchange(&client, ChatRequest::new(history.clone()), stream).await?;
        assert_eq!(finish, "stop");
        assert!(
            progress
                .assistant_blocks
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|block| block.phase == AssistantPhase::Commentary)
        );
        history.push(progress);
        let (final_message, _) = exchange(&client, ChatRequest::new(history), stream).await?;
        assert_eq!(final_message.content.as_text().as_deref(), Some("最终回答"));
        Ok::<_, echo_core::error::ReactError>(())
    }
    .await;
    if let Err(error) = result {
        server.abort();
        return Err(error);
    }
    let requests = server
        .await
        .map_err(|error| invalid_response(error.to_string()))??;
    let second = requests
        .get(1)
        .ok_or_else(|| invalid_response("second request missing"))?;
    let replay = second
        .get("input")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_response("request input missing"))?;
    let original = response(0);
    let original = original
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_response("fixture output missing"))?;
    assert_eq!(
        replay.iter().skip(1).take(3).cloned().collect::<Vec<_>>(),
        *original
    );
    assert_eq!(
        replay
            .get(4)
            .and_then(|item| item.pointer("/output/1/type")),
        Some(&json!("input_image"))
    );
    assert!(
        replay
            .iter()
            .all(|item| item.get("tool_result_is_error").is_none()
                && item.get("is_error").is_none()
                && item.get("execution_status").is_none())
    );
    Ok(())
}

#[tokio::test]
async fn http_dual_mode_late_opaque_tool_parts_and_progress_next_request() -> Result<()> {
    for stream in [false, true] {
        tokio::time::timeout(Duration::from_secs(10), roundtrip(stream))
            .await
            .map_err(|_| invalid_response("HTTP fixture deadline"))??;
    }
    Ok(())
}

#[tokio::test]
async fn provisional_phase_then_tool_replays_once() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let client = ResponsesClient::new(LlmConfig {
        provider_name: Some("sample".into()),
        api_protocol: LlmApiProtocol::Responses,
        base_url: format!("http://{address}"),
        api_key: "fixture-key".into(),
        model: "native-model".into(),
        input_modalities: echo_core::llm::ModelInputModality::all_supported(),
        thinking_protocol: ThinkingProtocol::OpenaiReasoningEffort,
        timeouts: echo_core::llm::LlmTimeouts::default(),
    })?;
    let reason = json!({"type":"reasoning","id":"r","status":"completed","content":[{"type":"reasoning_text","text":"分析"}]});
    let part = json!({"type":"output_text","text":"正在查询🙂","annotations":[]});
    let message = json!({"id":"m","type":"message","role":"assistant","phase":"commentary","status":"completed","content":[part]});
    let call = json!({"type":"function_call","id":"fc","call_id":"call","name":"inspect","arguments":"{}","status":"completed"});
    let events = [
        json!({"type":"response.created","response":{"id":"resp","status":"in_progress","model":"native-model"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":reason}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"m","type":"message","role":"assistant","status":"in_progress","phase":"final_answer","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"m","output_index":1,"content_index":0,"part":{"type":"output_text","text":""}}),
        json!({"type":"response.output_text.delta","item_id":"m","output_index":1,"content_index":0,"delta":"正在"}),
        json!({"type":"response.output_text.delta","item_id":"m","output_index":1,"content_index":0,"delta":"查询🙂"}),
        json!({"type":"response.output_text.done","item_id":"m","output_index":1,"content_index":0,"text":"正在查询🙂"}),
        json!({"type":"response.content_part.done","item_id":"m","output_index":1,"content_index":0,"part":part}),
        json!({"type":"response.output_item.done","output_index":1,"item":message}),
        json!({"type":"response.completed","response":{"id":"resp","model":"native-model","status":"completed","output":[reason,message,call]}}),
    ];
    let server = async {
        let (mut socket, _) = listener.accept().await?;
        let request = read_request(&mut socket).await?;
        assert_eq!(request.get("stream"), Some(&json!(true)));
        let body = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(headers.as_bytes()).await?;
        socket.write_all(body.as_bytes()).await?;
        socket.shutdown().await?;
        Ok::<_, echo_core::error::ReactError>(())
    };
    let input = Message::user("检查".into());
    let ((), (first, finish)) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(
            server,
            exchange(&client, ChatRequest::new(vec![input.clone()]), true)
        )
    })
    .await
    .map_err(|_| invalid_response("Flash phase fixture timed out"))??;
    assert_eq!(finish, "tool_calls");
    assert_eq!(first.content.as_text().as_deref(), Some("正在查询🙂"));
    let blocks = first
        .assistant_blocks
        .iter()
        .flatten()
        .filter(|b| b.block_id == "m:content:0")
        .collect::<Vec<_>>();
    assert_eq!(
        blocks.iter().map(|b| b.delta.as_str()).collect::<String>(),
        "正在查询🙂"
    );
    assert!(
        blocks
            .iter()
            .all(|b| b.phase != AssistantPhase::FinalAnswer)
    );
    assert!(
        blocks
            .last()
            .is_some_and(|b| b.complete && b.phase == AssistantPhase::Commentary)
    );
    let restored: Message = serde_json::from_value(serde_json::to_value(first)?)?;
    let body = client.request_body(
        &ChatRequest::new(vec![
            input,
            restored,
            Message::tool_result("call".into(), "inspect".into(), "ok".into()),
        ]),
        true,
    )?;
    assert_eq!(body.pointer("/input/2/phase"), Some(&json!("commentary")));
    assert_eq!(
        body.pointer("/input/2/content/0/text"),
        Some(&json!("正在查询🙂"))
    );
    assert_eq!(body.pointer("/input/3/call_id"), Some(&json!("call")));
    assert_eq!(
        body.pointer("/input/4/type"),
        Some(&json!("function_call_output"))
    );
    Ok(())
}
