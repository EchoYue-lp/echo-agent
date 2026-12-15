use super::*;
use echo_core::error::ReactError;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn full() -> Value {
    json!({"id":"history-native","status":"completed","model":"native-history-model","output":[
        {"type":"message","id":"history-message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"原文🙂","annotations":[]}]},
        {"type":"reasoning","id":"history-reason","encrypted_content":"opaque-history","summary":[{"type":"summary_text","text":"摘要🙂"}],"content":[{"type":"reasoning_text","text":"公开原文"}]},
        {"type":"function_call","id":"history-fc","call_id":"history-call","name":"inspect","arguments":"{}"}
    ]})
}

fn split_message() -> Result<Message> {
    let mut message = response_to_chat_for_provider(full(), "historical-vendor")?.message;
    let blocks = message
        .assistant_blocks
        .take()
        .ok_or_else(|| invalid_response("blocks missing"))?;
    let mut observed = Vec::new();
    for block in blocks {
        let mut prefix = block.clone();
        prefix.provider_source = None;
        prefix.complete = false;
        let mut closure = block;
        closure.delta.clear();
        closure.reasoning = None;
        observed.extend([prefix, closure]);
    }
    message.assistant_blocks = Some(observed);
    Ok(message)
}

fn altered(case: &str) -> Result<Message> {
    let mut message = split_message()?;
    if case == "foreign-middle-source" {
        let blocks = message
            .assistant_blocks
            .as_mut()
            .ok_or_else(|| invalid_response("blocks missing"))?;
        let mut middle = blocks
            .get(1)
            .cloned()
            .ok_or_else(|| invalid_response("closure missing"))?;
        middle
            .provider_source
            .as_mut()
            .ok_or_else(|| invalid_response("source missing"))?
            .protocol = LlmApiProtocol::Anthropic;
        blocks.insert(1, middle);
    } else if case == "foreign-provider-then-cleared" {
        let blocks = message
            .assistant_blocks
            .as_mut()
            .ok_or_else(|| invalid_response("blocks missing"))?;
        blocks
            .get_mut(0)
            .ok_or_else(|| invalid_response("prefix missing"))?
            .provider = Some("foreign-provider".into());
        blocks
            .get_mut(1)
            .ok_or_else(|| invalid_response("closure missing"))?
            .provider = None;
    } else if case == "whole-group-owner-swapped" {
        for block in message.assistant_blocks.iter_mut().flatten() {
            if let Some(source) = block.provider_source.as_mut() {
                source.request_id = "foreign-native-owner".into();
            }
        }
        for tool in message.tool_calls.iter_mut().flatten() {
            if let Some(source) = tool.provider_source.as_mut() {
                source.request_id = "foreign-native-owner".into();
            }
        }
    } else if case == "observation-protocol-conflict" {
        message
            .provider_response
            .as_mut()
            .ok_or_else(|| invalid_response("observation missing"))?
            .protocol = LlmApiProtocol::Anthropic;
    } else if case == "whole-group-provider-swapped" {
        for block in message.assistant_blocks.iter_mut().flatten() {
            if block.block_id == "history-message:content:0" {
                block.provider = Some("foreign-provider".into());
            }
        }
    } else {
        return Err(invalid_response("unknown case"));
    }
    serde_json::from_value(serde_json::to_value(message)?).map_err(Into::into)
}

#[test]
fn canonical_group_collects_foreign_middle_and_provider_rollback_before_filtering() -> Result<()> {
    for case in ["foreign-middle-source", "foreign-provider-then-cleared"] {
        assert!(
            messages_to_input(&[altered(case)?]).is_err(),
            "中间观察不能被protocol/provider过滤吞掉:{case}"
        );
    }
    Ok(())
}

#[test]
fn replay_requires_same_d1_native_owner_protocol_and_recorded_vendor() -> Result<()> {
    for case in [
        "whole-group-owner-swapped",
        "observation-protocol-conflict",
        "whole-group-provider-swapped",
    ] {
        assert!(
            messages_to_input(&[altered(case)?]).is_err(),
            "DTO观察与source冲突不得进入历史:{case}"
        );
    }
    Ok(())
}

#[test]
fn runtime_never_upgraded_groups_are_excluded_and_none_to_some_keeps_original_payload() -> Result<()>
{
    let mut message = split_message()?;
    let diagnostic = AssistantMessageBlock {
        provider_source: None,
        block_id: "runtime-diagnostic".into(),
        request_id: "runtime-owner".into(),
        sequence: 99,
        phase: AssistantPhase::Commentary,
        delta: "MUST_NOT_ENTER_WIRE".into(),
        complete: true,
        provider: Some("runtime".into()),
        reasoning: None,
    };
    message
        .assistant_blocks
        .as_mut()
        .ok_or_else(|| invalid_response("blocks missing"))?
        .push(diagnostic.clone());
    message.approved_assistant_blocks = Some(vec![diagnostic]);
    let restored: Message = serde_json::from_value(serde_json::to_value(message)?)?;
    assert_eq!(
        messages_to_input(&[restored])?,
        full()
            .get("output")
            .cloned()
            .ok_or_else(|| invalid_response("fixture output missing"))?
    );
    Ok(())
}

pub(super) fn client(url: String) -> Result<ResponsesClient> {
    ResponsesClient::new(LlmConfig {
        provider_name: Some("current-client-alias".into()),
        api_protocol: LlmApiProtocol::Responses,
        base_url: url,
        api_key: "fixture-key".into(),
        model: "gpt-test".into(),
        input_modalities: echo_core::llm::ModelInputModality::all_supported(),
        thinking_protocol: echo_core::llm::ThinkingProtocol::OpenaiReasoningEffort,
        timeouts: echo_core::llm::LlmTimeouts::default(),
    })
}

pub(super) async fn read_request(socket: &mut tokio::net::TcpStream) -> Result<Value> {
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

#[tokio::test]
async fn cold_dto_foreign_source_and_d1_conflicts_never_send_real_http() -> Result<()> {
    for case in [
        "foreign-middle-source",
        "foreign-provider-then-cleared",
        "whole-group-owner-swapped",
        "observation-protocol-conflict",
        "whole-group-provider-swapped",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            match tokio::time::timeout(Duration::from_millis(150), listener.accept()).await {
                Err(_) => Ok::<_, ReactError>(false),
                Ok(accept) => {
                    let (mut socket, _) = accept?;
                    read_request(&mut socket).await?;
                    let body=json!({"id":"negative-control-response","status":"completed","output":[{"type":"message","id":"negative-control-message","role":"assistant","content":[{"type":"output_text","text":"done","annotations":[]}]}]}).to_string();
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).as_bytes()).await?;
                    socket.write_all(body.as_bytes()).await?;
                    socket.flush().await?;
                    Ok(true)
                }
            }
        });
        let result = client(format!("http://{address}"))?
            .chat(ChatRequest::new(vec![altered(case)?]))
            .await;
        let connected = server
            .await
            .map_err(|error| invalid_response(error.to_string()))??;
        assert!(
            matches!(result,Err(ReactError::Llm(ref error))if matches!(error.as_ref(),LlmError::InvalidResponse(_))),
            "cold DTO冲突必须在请求构造时拒绝:{case}"
        );
        assert!(!connected, "冲突不得实际连HTTP:{case}");
    }
    Ok(())
}

#[tokio::test]
async fn cold_history_switch_keeps_public_text_and_tools_without_private_items() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10),async {
            let listener=TcpListener::bind("127.0.0.1:0").await?;let address=listener.local_addr()?;
            let server=tokio::spawn(async move {
                let (mut socket,_)=listener.accept().await?;let request=read_request(&mut socket).await?;
                let body=json!({"id":"new-native","status":"completed","output":[{"type":"message","id":"new-message","role":"assistant","content":[{"type":"output_text","text":"done","annotations":[]}]}]}).to_string();
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).as_bytes()).await?;socket.write_all(body.as_bytes()).await?;socket.flush().await?;Ok::<_,ReactError>(request)
            });
            let restored:Message=serde_json::from_value(serde_json::to_value(split_message()?)?)?;
            let result=client(format!("http://{address}"))?.chat(ChatRequest::new(vec![restored])).await;
            if let Err(error)=result{server.abort();return Err(error);}
            let request=server.await.map_err(|error|invalid_response(error.to_string()))??;
            assert_eq!(request.get("input"),Some(&json!([
                {"type":"message","role":"assistant","phase":"commentary","content":"原文🙂"},
                {"type":"function_call","call_id":"history-call","name":"inspect","arguments":"{}"}
            ])));
            assert!(!request.to_string().contains("opaque-history"));
            assert!(request.get("input").and_then(Value::as_array).is_some_and(|items|items.iter().all(|item|item.get("provider_response").is_none())));Ok(())
        }).await.map_err(|_|invalid_response("HTTP fixture timeout"))?
}
