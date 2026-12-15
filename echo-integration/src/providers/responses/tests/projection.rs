use super::ownership::{client, read_request};
use super::*;
use echo_core::agent::{AgentOutputProjection, AgentPhase, ExecutionStatus, ExecutionStatusKind};
use echo_core::error::ReactError;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

async fn provider_to_core(known_first: bool) -> Result<()> {
    let mut events = Vec::new();
    if known_first {
        events.push(json!({"type":"response.created","response":{"id":"actual-r03","status":"in_progress"}}));
    }
    events.extend([
            json!({"type":"response.reasoning_summary_text.delta","item_id":"reason-r03","output_index":0,"summary_index":0,"delta":"摘要"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"reason-r03","summary":[{"type":"summary_text","text":"摘要🙂"}]}}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","id":"fc-r03","call_id":"call-r03","name":"inspect","arguments":"{}"}}),
            json!({"type":"response.completed","response":{"id":"actual-r03","status":"completed","output":[{"type":"reasoning","id":"reason-r03","encrypted_content":"opaque-r03","summary":[{"type":"summary_text","text":"摘要🙂"}]},{"type":"message","id":"message-r03","role":"assistant","content":[{"type":"output_text","text":"正文","annotations":[]}]},{"type":"function_call","id":"fc-r03","call_id":"call-r03","name":"inspect","arguments":"{}"}]}}),
        ]);
    let payload = events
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
        .collect::<String>();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        read_request(&mut socket).await?;
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",payload.len()).as_bytes()).await?;
        socket.write_all(payload.as_bytes()).await?;
        socket.flush().await?;
        Ok::<_, ReactError>(())
    });
    let result = async {
        let mut projection = AgentOutputProjection::default();
        projection.observe_status(&ExecutionStatus {
            adapter_generated: false,
            execution_id: "actual-test-execution".into(),
            request_id: None,
            sequence: 0,
            phase: AgentPhase::Thinking,
            status: ExecutionStatusKind::Started,
            reason: None,
        })?;
        let mut stream = client(format!("http://{address}"))?
            .chat_stream(ChatRequest::new(vec![Message::user("request".into())]))
            .await?;
        let mut displayed = String::new();
        let mut body = String::new();
        let mut sequences = Vec::new();
        let mut names = Vec::new();
        let mut arguments = String::new();
        let mut terminals = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            terminals += usize::from(chunk.finish_reason.is_some());
            body.push_str(chunk.delta.content.as_deref().unwrap_or_default());
            for block in chunk.delta.assistant_blocks.as_deref().unwrap_or_default() {
                sequences.push(block.sequence);
                if let Some(delta) = projection.observe_block(block)?
                    && block.phase == AssistantPhase::Reasoning
                {
                    displayed.push_str(&delta.text);
                }
            }
            for call in chunk.delta.tool_calls.as_deref().unwrap_or_default() {
                if let Some(function) = call.function.as_ref() {
                    if let Some(name) = function.name.as_deref() {
                        names.push(name.to_string());
                    }
                    arguments.push_str(function.arguments.as_deref().unwrap_or_default());
                }
            }
        }
        assert_eq!(terminals, 1);
        assert_eq!(
            displayed, "摘要🙂",
            "真实provider→当前Core7be投影不能parent先显示全摘要后才搬childprefix"
        );
        assert_eq!(body, "正文");
        assert_eq!(names, vec!["inspect"]);
        assert_eq!(arguments, "{}");
        assert!(
            sequences
                .windows(2)
                .all(|pair| pair.first().zip(pair.get(1)).is_none_or(|(a, b)| a < b)),
            "重排后global sequence仍严格递增"
        );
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
async fn real_provider_late_id_child_source_update_precedes_dependent_opaque_parent_in_public_core_projection()
-> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), provider_to_core(false))
        .await
        .map_err(|_| invalid_response("HTTP fixture timeout"))??;
    Ok(())
}

#[tokio::test]
async fn known_id_provider_sequence_keeps_public_core_reasoning_and_tool_output_once() -> Result<()>
{
    tokio::time::timeout(Duration::from_secs(10), provider_to_core(true))
        .await
        .map_err(|_| invalid_response("HTTP fixture timeout"))??;
    Ok(())
}
