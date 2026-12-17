//! 框架与宿主共用的回环 Stream 服务，仅在测试中启用。
use super::api::DINGTALK_OPEN_CONNECTION_PATH;
use super::*;
use axum::Json;
use axum::routing::post;
use futures::{SinkExt, StreamExt};
use serde_json::json;
use std::net::SocketAddr;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Error as SocketError, Message, error::ProtocolError};

pub(super) struct FixtureState {
    pub(super) open_requests: Mutex<Vec<Value>>,
    notification_requests: Mutex<Vec<Value>>,
    pub(super) webhook_requests: Mutex<Vec<Value>>,
    pub(super) webhook_ready: tokio::sync::Notify,
}

impl FixtureState {
    pub(super) fn lock(requests: &Mutex<Vec<Value>>) -> std::sync::MutexGuard<'_, Vec<Value>> {
        requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub struct Fixture {
    pub api_address: SocketAddr,
    frames: mpsc::UnboundedSender<String>,
    acks: tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>,
    pub(super) state: Arc<FixtureState>,
    shutdown: CancellationToken,
    http_task: JoinHandle<std::result::Result<(), String>>,
    ws_task: JoinHandle<std::result::Result<(), String>>,
}

async fn serve_socket(
    listener: tokio::net::TcpListener,
    mut frames: mpsc::UnboundedReceiver<String>,
    acks: mpsc::UnboundedSender<Value>,
    shutdown: CancellationToken,
) -> std::result::Result<(), String> {
    loop {
        let accepted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            accepted = listener.accept() => accepted.map_err(|error| error.to_string())?,
        };
        let stream = accepted.0;
        let mut socket = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            socket = tokio_tungstenite::accept_async(stream) => socket.map_err(|error| error.to_string())?,
        };
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {
                    let _ = socket.close(None).await;
                    return Ok(());
                }
                frame = frames.recv() => {
                    let Some(frame) = frame else { return Ok(()) };
                    socket
                        .send(Message::Text(frame))
                        .await
                        .map_err(|error| error.to_string())?;
                }
                incoming = socket.next() => {
                    match incoming {
                        Some(Ok(Message::Text(text))) => {
                            let value: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
                            if acks.send(value).is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Close(_))) | None
                        | Some(Err(SocketError::Protocol(ProtocolError::ResetWithoutClosingHandshake))) => break,
                        Some(Ok(_)) => {}
                        Some(Err(error)) => return Err(error.to_string()),
                    }
                }
            }
        }
    }
}

impl Fixture {
    pub async fn start() -> std::result::Result<Self, String> {
        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|error| error.to_string())?;
        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|error| error.to_string())?;
        let api_address = http_listener
            .local_addr()
            .map_err(|error| error.to_string())?;
        let ws_address = ws_listener
            .local_addr()
            .map_err(|error| error.to_string())?;
        let state = Arc::new(FixtureState {
            open_requests: Mutex::new(Vec::new()),
            notification_requests: Mutex::default(),
            webhook_requests: Mutex::new(Vec::new()),
            webhook_ready: tokio::sync::Notify::new(),
        });
        let shutdown = CancellationToken::new();

        let open_state = state.clone();
        let endpoint = format!("ws://{ws_address}/connect");
        let open = move |Json(body): Json<Value>| {
            let state = open_state.clone();
            let endpoint = endpoint.clone();
            async move {
                let mut requests = FixtureState::lock(&state.open_requests);
                requests.push(body);
                Json(
                    json!({"endpoint": endpoint, "ticket": format!("fixture-ticket-{}", requests.len())}),
                )
            }
        };
        let webhook_state = state.clone();
        let webhook = move |Json(body): Json<Value>| {
            let state = webhook_state.clone();
            async move {
                FixtureState::lock(&state.webhook_requests).push(body);
                state.webhook_ready.notify_one();
                Json(json!({"errcode": 0, "errmsg": "ok"}))
            }
        };
        let notification_state = state.clone();
        let push = move |Json(body): Json<Value>| {
            let state = notification_state.clone();
            async move {
                FixtureState::lock(&state.notification_requests).push(body);
                Json(json!({"processQueryKey":"fixture-accepted"}))
            }
        };
        let router = axum::Router::new()
            .route(
                "/v1.0/oauth2/accessToken",
                post(|| async { Json(json!({"accessToken":"fixture-bot"})) }),
            )
            .route("/v1.0/robot/oToMessages/batchSend", post(push.clone()))
            .route("/v1.0/robot/groupMessages/send", post(push))
            .route(DINGTALK_OPEN_CONNECTION_PATH, post(open))
            .route("/robot/sendBySession", post(webhook));
        let http_shutdown = shutdown.clone();
        let http_task = tokio::spawn(async move {
            axum::serve(http_listener, router)
                .with_graceful_shutdown(http_shutdown.cancelled_owned())
                .await
                .map_err(|error| error.to_string())
        });

        let (frame_tx, frame_rx) = mpsc::unbounded_channel();
        let (ack_tx, ack_rx) = mpsc::unbounded_channel();
        let ws_shutdown = shutdown.clone();
        let ws_task = tokio::spawn(serve_socket(ws_listener, frame_rx, ack_tx, ws_shutdown));
        Ok(Self {
            api_address,
            frames: frame_tx,
            acks: tokio::sync::Mutex::new(ack_rx),
            state,
            shutdown,
            http_task,
            ws_task,
        })
    }

    pub fn send(&self, frame: Value) -> std::result::Result<(), String> {
        self.frames
            .send(frame.to_string())
            .map_err(|error| error.to_string())
    }

    pub async fn ack_for(&self, message_id: &str) -> std::result::Result<Value, String> {
        let mut acks = self.acks.lock().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!("timed out waiting for ACK {message_id}"));
            }
            match timeout(remaining, acks.recv()).await {
                Ok(Some(value))
                    if value.pointer("/headers/messageId").and_then(Value::as_str)
                        == Some(message_id) =>
                {
                    return Ok(value);
                }
                Ok(Some(_)) => continue,
                Ok(None) => return Err("ACK channel closed".into()),
                Err(_) => return Err(format!("timed out waiting for ACK {message_id}")),
            }
        }
    }

    pub async fn wait_for_reply(&self, text: &str) -> Vec<Value> {
        loop {
            let requests = self.replies();
            if requests.iter().any(|body| {
                body["markdown"]["text"]
                    .as_str()
                    .is_some_and(|s| s.contains(text))
            }) {
                return requests;
            }
            self.state.webhook_ready.notified().await;
        }
    }

    pub fn notifications(&self) -> Vec<Value> {
        FixtureState::lock(&self.state.notification_requests).clone()
    }
    pub fn replies(&self) -> Vec<Value> {
        FixtureState::lock(&self.state.webhook_requests).clone()
    }

    pub async fn shutdown(self) -> std::result::Result<(), String> {
        self.shutdown.cancel();
        timeout(Duration::from_secs(2), self.http_task)
            .await
            .map_err(|_| "fixture HTTP server did not stop".to_string())?
            .map_err(|error| error.to_string())??;
        timeout(Duration::from_secs(2), self.ws_task)
            .await
            .map_err(|_| "fixture WebSocket server did not stop".to_string())?
            .map_err(|error| error.to_string())??;
        Ok(())
    }
}
