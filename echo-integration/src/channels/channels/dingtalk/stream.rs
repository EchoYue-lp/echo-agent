//! 钉钉 Stream 长连接：注册连接凭证、WebSocket 帧循环、ACK 与重连。

use super::super::super::types::*;
use super::{DedupCache, DingTalkConfig, RouteStore, api, parse_callback};
use crate::redaction::{text_with_secrets, url as redact_url};
use echo_core::agent::CancellationToken;
use echo_core::error::{ChannelError, ReactError, Result};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::{debug, info, warn};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const ACK_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BACKOFF_SECS: u64 = 60;

enum Flow {
    Continue,
    Reconnect,
}

fn connection_error(message: impl Into<String>) -> ReactError {
    ReactError::Channel(Box::new(ChannelError::ConnectionError(message.into())))
}

/// 长期运行的重连循环。取消只结束本任务；已准入的会话由原 dispatch owner 收尾。
pub(super) async fn run(
    config: DingTalkConfig,
    http: reqwest::Client,
    routes: Arc<RouteStore>,
    dedup: Arc<DedupCache>,
    handler: Arc<dyn MessageHandler>,
    transport: TransportStatus,
    cancel: CancellationToken,
) {
    let mut delay_secs = 1u64;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        transport.publish(ChannelTransportPhase::Connecting, None, None);
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            outcome = connect_once(
                &config,
                &http,
                &routes,
                &dedup,
                &handler,
                &transport,
                &cancel,
                &mut delay_secs,
            ) => outcome,
        };
        if cancel.is_cancelled() {
            break;
        }
        match outcome {
            Ok(()) => {
                transport.publish(ChannelTransportPhase::Disconnected, None, None);
                info!("DingTalk Stream connection closed; reconnecting");
            }
            Err(error) => {
                let message =
                    text_with_secrets(&error.to_string(), [config.client_secret.as_str()]);
                transport.publish(
                    ChannelTransportPhase::Disconnected,
                    None,
                    Some(message.clone()),
                );
                warn!(%message, "DingTalk Stream connection ended; reconnecting");
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(delay_secs)) => {}
        }
        delay_secs = delay_secs.saturating_mul(2).min(MAX_BACKOFF_SECS);
    }
}

fn websocket_url(config: &DingTalkConfig, endpoint: &str, ticket: &str) -> Result<String> {
    let mut url = url::Url::parse(endpoint).map_err(|_| {
        connection_error("DingTalk Stream returned an invalid endpoint URL (not logged)")
    })?;
    let allowed = url.scheme() == "wss"
        || (super::local_test_url(&url, "ws")
            && url::Url::parse(&config.api_domain)
                .is_ok_and(|base| super::local_test_url(&base, "http")));
    if !allowed
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query_pairs().any(|(name, _)| name == "ticket")
    {
        return Err(connection_error(
            "DingTalk Stream endpoint is not a valid WebSocket base URL",
        ));
    }
    url.query_pairs_mut().append_pair("ticket", ticket);
    Ok(url.to_string())
}

#[allow(clippy::too_many_arguments)]
async fn connect_once(
    config: &DingTalkConfig,
    http: &reqwest::Client,
    routes: &RouteStore,
    dedup: &DedupCache,
    handler: &Arc<dyn MessageHandler>,
    transport: &TransportStatus,
    cancel: &CancellationToken,
    delay_secs: &mut u64,
) -> Result<()> {
    let opened = api::open_connection(http, config).await?;
    let ws_url = websocket_url(config, &opened.endpoint, &opened.ticket)?;
    info!("DingTalk Stream: connecting to {}", redact_url(&ws_url));
    let connected = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(()),
        connected = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(ws_url.as_str())) => connected,
    };
    let socket = match connected {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(error)) => {
            return Err(connection_error(format!(
                "DingTalk Stream WebSocket handshake failed: {}",
                text_with_secrets(
                    &error.to_string(),
                    [
                        config.client_secret.as_str(),
                        opened.ticket.as_str(),
                        ws_url.as_str(),
                    ]
                )
            )));
        }
        Err(_) => {
            return Err(connection_error(
                "DingTalk Stream WebSocket handshake timed out",
            ));
        }
    };
    transport.publish(
        ChannelTransportPhase::Ready,
        Some(ChannelTransportEvidence::DingTalkStreamConnected),
        None,
    );
    *delay_secs = 1;
    info!("DingTalk Stream: connected");
    let mut socket = socket;
    serve(&mut socket, config, routes, dedup, handler, cancel).await
}

async fn serve(
    socket: &mut Socket,
    config: &DingTalkConfig,
    routes: &RouteStore,
    dedup: &DedupCache,
    handler: &Arc<dyn MessageHandler>,
    cancel: &CancellationToken,
) -> Result<()> {
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            next = socket.next() => next,
        };
        match next {
            Some(Ok(Message::Text(text))) => {
                match handle_frame(&text, config, routes, dedup, handler, socket).await? {
                    Flow::Continue => {}
                    Flow::Reconnect => return Ok(()),
                }
            }
            Some(Ok(Message::Binary(_))) => {
                debug!("DingTalk Stream: ignored unexpected binary frame");
            }
            Some(Ok(Message::Ping(_))) => {
                // tungstenite 已排队 Pong，flush 才会真正写回。
                socket.flush().await.map_err(|error| {
                    connection_error(format!(
                        "DingTalk Stream flush failed: {}",
                        text_with_secrets(&error.to_string(), [config.client_secret.as_str()])
                    ))
                })?;
            }
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(_))) => {
                info!("DingTalk Stream: server closed the connection");
                return Ok(());
            }
            Some(Ok(Message::Frame(_))) => {}
            Some(Err(error)) => {
                return Err(connection_error(format!(
                    "DingTalk Stream WebSocket read failed: {}",
                    text_with_secrets(&error.to_string(), [config.client_secret.as_str()])
                )));
            }
            None => return Ok(()),
        }
    }
}

fn parse_data(frame: &Value) -> Value {
    match frame.get("data") {
        Some(Value::String(text)) => serde_json::from_str(text).unwrap_or(Value::Null),
        Some(value @ Value::Object(_)) => value.clone(),
        _ => Value::Null,
    }
}

async fn send_ack(
    socket: &mut Socket,
    secret: &str,
    message_id: &str,
    code: u16,
    message: &str,
    data: Value,
) -> Result<()> {
    let response = json!({
        "code": code,
        "message": message,
        "headers": {"contentType": "application/json", "messageId": message_id},
        "data": data.to_string(),
    });
    let sent = tokio::time::timeout(
        ACK_TIMEOUT,
        socket.send(Message::Text(response.to_string())),
    )
    .await;
    match sent {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(connection_error(format!(
            "DingTalk Stream ACK send failed: {}",
            text_with_secrets(&error.to_string(), [secret])
        ))),
        Err(_) => Err(connection_error("DingTalk Stream ACK send timed out")),
    }
}

async fn handle_frame(
    text: &str,
    config: &DingTalkConfig,
    routes: &RouteStore,
    dedup: &DedupCache,
    handler: &Arc<dyn MessageHandler>,
    socket: &mut Socket,
) -> Result<Flow> {
    let Ok(frame) = serde_json::from_str::<Value>(text) else {
        warn!("DingTalk Stream: ignored a frame that was not JSON");
        return Ok(Flow::Continue);
    };
    let kind = frame.get("type").and_then(Value::as_str).unwrap_or("");
    let topic = frame
        .pointer("/headers/topic")
        .and_then(Value::as_str)
        .unwrap_or("");
    // 平台的 disconnect 通知无需 ACK，也可能没有 messageId。
    if kind == "SYSTEM" && topic == "disconnect" {
        info!("DingTalk Stream: server requested disconnect");
        return Ok(Flow::Reconnect);
    }
    let Some(message_id) = frame
        .pointer("/headers/messageId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        warn!("DingTalk Stream: ignored a frame without messageId");
        return Ok(Flow::Continue);
    };
    let secret = config.client_secret.as_str();
    match kind {
        "SYSTEM" => match topic {
            "ping" => {
                let opaque = parse_data(&frame)
                    .get("opaque")
                    .cloned()
                    .unwrap_or(Value::Null);
                send_ack(
                    socket,
                    secret,
                    message_id,
                    200,
                    "OK",
                    json!({"opaque": opaque}),
                )
                .await?;
            }
            _ => {
                debug!("DingTalk Stream: ignored unknown system topic");
                send_ack(
                    socket,
                    secret,
                    message_id,
                    404,
                    "topic not found",
                    json!({}),
                )
                .await?;
            }
        },
        "CALLBACK" => {
            if topic != api::DINGTALK_BOT_MESSAGE_TOPIC {
                send_ack(
                    socket,
                    secret,
                    message_id,
                    404,
                    "topic not found",
                    json!({"response": null}),
                )
                .await?;
                return Ok(Flow::Continue);
            }
            let data = parse_data(&frame);
            let parsed = match parse_callback(&data) {
                Ok(Some(parsed)) => parsed,
                Ok(None) => {
                    debug!("DingTalk Stream: ignored an unsupported or empty bot message");
                    send_ack(
                        socket,
                        secret,
                        message_id,
                        200,
                        "OK",
                        json!({"response": null}),
                    )
                    .await?;
                    return Ok(Flow::Continue);
                }
                Err(error) => {
                    warn!(
                        "DingTalk Stream: rejected an invalid bot message: {}",
                        text_with_secrets(&error.to_string(), [secret])
                    );
                    send_ack(
                        socket,
                        secret,
                        message_id,
                        500,
                        "internal error",
                        json!({"response": null}),
                    )
                    .await?;
                    return Ok(Flow::Continue);
                }
            };
            if dedup.duplicate(&parsed.message.message_id) {
                debug!("DingTalk Stream: ignored a duplicate bot message");
                send_ack(
                    socket,
                    secret,
                    message_id,
                    200,
                    "OK",
                    json!({"response": null}),
                )
                .await?;
                return Ok(Flow::Continue);
            }
            let conversation_id = parsed.message.chat_id.clone();
            if !routes.capture(
                config,
                &conversation_id,
                &parsed.webhook,
                parsed.expires_at_ms,
            ) {
                warn!("DingTalk Stream: ignored a message without a usable session webhook");
                send_ack(
                    socket,
                    secret,
                    message_id,
                    200,
                    "OK",
                    json!({"response": null}),
                )
                .await?;
                return Ok(Flow::Continue);
            }
            let id = parsed.message.message_id.clone();
            match handler.handle(parsed.message).await {
                Ok(outbound) => {
                    dedup.admitted(id);
                    if let Err(error) = handler.reply(outbound).await {
                        warn!(
                            "DingTalk Stream: failed to forward a reply: {}",
                            text_with_secrets(&error.to_string(), [secret])
                        );
                    }
                    send_ack(
                        socket,
                        secret,
                        message_id,
                        200,
                        "OK",
                        json!({"response": null}),
                    )
                    .await?;
                }
                Err(error) => {
                    warn!(
                        "DingTalk Stream: message admission failed: {}",
                        text_with_secrets(&error.to_string(), [secret])
                    );
                    send_ack(
                        socket,
                        secret,
                        message_id,
                        500,
                        "internal error",
                        json!({"response": null}),
                    )
                    .await?;
                }
            }
        }
        _ => {
            debug!("DingTalk Stream: ignored an unknown frame type");
            send_ack(
                socket,
                secret,
                message_id,
                404,
                "topic not found",
                json!({"response": null}),
            )
            .await?;
        }
    }
    Ok(Flow::Continue)
}
