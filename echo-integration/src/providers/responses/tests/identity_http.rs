use super::*;
use echo_core::error::ReactError;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn serve_once(
    body: String,
    stream: bool,
) -> Result<(String, tokio::task::JoinHandle<Result<()>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut bytes = Vec::new();
        loop {
            if socket.read_buf(&mut bytes).await? == 0 {
                return Err(invalid_response("HTTP request ended early"));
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
                            .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                            .map(|(_, value)| value.trim().parse::<usize>())
                    })
                    .transpose()
                    .map_err(|error| invalid_response(error.to_string()))?
                    .ok_or_else(|| invalid_response("request Content-Length missing"))?;
                if payload.len() >= length {
                    break;
                }
            }
        }
        let kind = if stream {
            "text/event-stream"
        } else {
            "application/json"
        };
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).as_bytes()).await?;
        socket.write_all(body.as_bytes()).await?;
        socket.flush().await?;
        Ok(())
    });
    Ok((format!("http://{address}"), task))
}

fn client(url: String) -> Result<ResponsesClient> {
    ResponsesClient::new(LlmConfig {
        provider_name: Some("actual-fixture".into()),
        api_protocol: LlmApiProtocol::Responses,
        base_url: url,
        api_key: "fixture-key".into(),
        model: "gpt-test".into(),
        input_modalities: echo_core::llm::ModelInputModality::all_supported(),
        thinking_protocol: echo_core::llm::ThinkingProtocol::OpenaiReasoningEffort,
        timeouts: echo_core::llm::LlmTimeouts::default(),
    })
}

async fn nullable_roundtrip(stream: bool, present: bool) -> Result<()> {
    let mut raw = json!({"id":"status-response","model":"native","incomplete_details":null,"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5,"future":{"nested":[null,9007199254740993_u64]}},"output":[{"type":"message","id":"message-A","role":"assistant","content":[{"type":"output_text","text":"HTTP局部原文🙂","annotations":[]}]}]});
    if present {
        raw.as_object_mut()
            .ok_or_else(|| invalid_response("fixture missing"))?
            .insert("status".into(), Value::Null);
    }
    let body = if stream {
        format!(
            "event: response.incomplete\ndata: {}\n\n",
            json!({"type":"response.incomplete","response":raw.clone()})
        )
    } else {
        raw.to_string()
    };
    let (url, server) = serve_once(body, stream).await?;
    let request = ChatRequest::new(vec![Message::user("request".into())]);
    let client = client(url)?;
    let result = async {
        let error = if stream {
            let mut chunks = client.chat_stream(request).await?;
            let mut failure = None;
            while let Some(chunk) = chunks.next().await {
                match chunk {
                    Ok(chunk) => assert!(chunk.finish_reason.is_none()),
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            failure.ok_or_else(|| invalid_response("nullable stream completed without failure"))?
        } else {
            client
                .chat(request)
                .await
                .err()
                .ok_or_else(|| invalid_response("nullable nonstream accepted"))?
        };
        let partial = match error {
            ReactError::Llm(error) => match *error {
                LlmError::IncompleteResponse { partial } => *partial,
                other => return Err(invalid_response(format!("expected D2 got {other}"))),
            },
            other => return Err(other),
        };
        assert_eq!(partial.content.as_text().as_deref(), Some("HTTP局部原文🙂"));
        let observation = serde_json::to_value(partial.provider_response)?;
        assert_eq!(observation.get("status").is_some(), present);
        assert_eq!(observation.get("usage"), raw.get("usage"));
        assert_eq!(observation.get("incomplete_details"), Some(&Value::Null));
        Ok::<_, ReactError>(())
    }
    .await;
    if result.is_err() {
        server.abort();
        return result;
    }
    server
        .await
        .map_err(|error| invalid_response(error.to_string()))??;
    result
}

#[tokio::test]
async fn real_http_nullable_status_stream_and_nonstream_keep_partial_presence() -> Result<()> {
    for stream in [false, true] {
        for present in [false, true] {
            tokio::time::timeout(Duration::from_secs(10), nullable_roundtrip(stream, present))
                .await
                .map_err(|_| invalid_response("HTTP fixture timeout"))??;
        }
    }
    Ok(())
}

#[tokio::test]
async fn real_http_before_created_eof_has_no_fabricated_native_source() -> Result<()> {
    let body = format!(
        "event: response.output_text.delta\ndata: {}\n\n",
        json!({"type":"response.output_text.delta","item_id":"message-A","output_index":0,"content_index":0,"delta":"已收正文🙂"})
    );
    tokio::time::timeout(Duration::from_secs(10),async {
            let (url,server)=serve_once(body,true).await?;let result=async {
                let mut chunks=client(url)?.chat_stream(ChatRequest::new(vec![Message::user("request".into())])).await?;
                let mut failure=None;while let Some(chunk)=chunks.next().await {match chunk{Ok(chunk)=>{assert!(chunk.finish_reason.is_none());assert!(chunk.delta.assistant_blocks.as_deref().unwrap_or_default().iter().all(|block|block.provider_source.is_none()));},Err(error)=>{failure=Some(error);break;}}}
                let error=failure.ok_or_else(||invalid_response("EOF failure missing"))?;
                assert!(matches!(error,ReactError::Llm(ref error)if matches!(error.as_ref(),LlmError::IncompleteResponse {partial}if partial.assistant_blocks.as_deref().unwrap_or_default().iter().all(|block|block.provider_source.is_none()))));Ok::<_,ReactError>(())
            }.await;if result.is_err(){server.abort();return result;}server.await.map_err(|error|invalid_response(error.to_string()))??;result
        }).await.map_err(|_|invalid_response("HTTP fixture timeout"))??;
    Ok(())
}
