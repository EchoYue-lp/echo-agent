//! Feishu Webhook Server
//!
//! HTTP event push mode; requires a public IP.
//!
//! Used to receive event messages pushed by Feishu.

use super::super::super::types::*;
use axum::response::IntoResponse;
use axum::{Router, body::Bytes, extract::State, routing::post};
use dashmap::DashMap;
use echo_core::agent::CancellationToken;
use hmac::{Hmac, Mac};
use serde_json::json;
use sha2::Sha256;
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

/// Feishu event type
const FEISHU_IM_MESSAGE_RECEIVE: &str = "im.message.receive_v1";

/// TTL for processed event dedup cache
const DEDUP_TTL_SECS: u64 = 300;

type HmacSha256 = Hmac<Sha256>;

/// Verify Feishu Webhook signature (constant-time comparison to prevent timing attacks).
///
/// Feishu signature algorithm:
/// 1. Concatenate `timestamp + "\n" + nonce + "\n" + body`
/// 2. Compute HMAC-SHA256 using signing_key
/// 3. Base64-encode to get the signature
/// 4. Compare `X-Lark-Signature` header with the computed value
fn verify_feishu_signature(
    signing_key: &str,
    timestamp: &str,
    nonce: &str,
    body: &[u8],
    expected_signature: &str,
) -> bool {
    let Ok(mut mac) = HmacSha256::new_from_slice(signing_key.as_bytes()) else {
        return false;
    };
    mac.update(timestamp.as_bytes());
    mac.update(b"\n");
    mac.update(nonce.as_bytes());
    mac.update(b"\n");
    mac.update(body);
    let computed = mac.finalize().into_bytes();

    // Base64-encode the computed result
    let computed_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, computed);

    // Constant-time comparison to prevent timing attacks
    if computed_b64.len() != expected_signature.len() {
        return false;
    }
    computed_b64
        .as_bytes()
        .ct_eq(expected_signature.as_bytes())
        .into()
}

/// Webhook state
pub(super) struct Keys {
    pub signing: Option<String>,
    pub encrypt: Option<String>,
}
struct WebhookState {
    encrypt_key: Option<String>,
    handler: Arc<dyn MessageHandler>,
    verification_token: Option<String>,
    /// Signing key (for HMAC signature verification)
    signing_key: Option<String>,
    /// Processed event dedup cache (message_id -> processing time)
    processed_events: DashMap<String, Instant>,
    event_locks: DashMap<String, Arc<Mutex<()>>>,
}

fn empty_response(status: axum::http::StatusCode) -> axum::response::Response {
    let mut response = axum::response::Response::new(axum::body::Body::empty());
    *response.status_mut() = status;
    response
}

fn decrypt_event(
    key: &str,
    headers: &axum::http::HeaderMap,
    raw: &[u8],
    body: &serde_json::Value,
) -> Option<serde_json::Value> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sha2::Digest;
    let mut buf = STANDARD.decode(body.get("encrypt")?.as_str()?).ok()?;
    let (iv, data) = buf.split_at_mut_checked(16)?;
    let plain = super::super::callback::decrypt(&Sha256::digest(key.as_bytes()), iv, data, 16)?;
    let clear: serde_json::Value = serde_json::from_slice(plain).ok()?;
    if clear["type"] != "url_verification" || clear["challenge"].as_str().is_none() {
        let ts = headers.get("x-lark-request-timestamp")?.to_str().ok()?;
        let nonce = headers.get("x-lark-request-nonce")?.to_str().ok()?;
        let signature = headers.get("x-lark-signature")?.to_str().ok()?;
        if nonce.is_empty() || !super::super::callback::fresh(ts) {
            return None;
        }
        let sum = Sha256::new()
            .chain_update(ts)
            .chain_update(nonce)
            .chain_update(key)
            .chain_update(raw)
            .finalize();
        if !bool::from(format!("{sum:x}").as_bytes().ct_eq(signature.as_bytes())) {
            return None;
        }
    }
    Some(clear)
}

/// Handle Feishu event
async fn handle_event(
    State(state): State<Arc<WebhookState>>,
    headers: axum::http::HeaderMap,
    raw_body: Bytes,
) -> axum::response::Response {
    // Signature authority is the exact HTTP payload, before JSON normalization.
    if let Some(ref signing_key) = state.signing_key {
        let timestamp = headers
            .get("X-Lark-Request-Timestamp")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let nonce = headers
            .get("X-Lark-Request-Nonce")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let signature = headers
            .get("X-Lark-Signature")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !verify_feishu_signature(signing_key, timestamp, nonce, &raw_body, signature) {
            warn!("Feishu webhook: signature verification failed");
            return empty_response(axum::http::StatusCode::UNAUTHORIZED);
        }
    }
    let body: serde_json::Value = match serde_json::from_slice(&raw_body) {
        Ok(body) => body,
        Err(error) => {
            warn!(%error, "Feishu webhook: invalid JSON body");
            return empty_response(axum::http::StatusCode::BAD_REQUEST);
        }
    };
    let body = if let Some(key) = state.encrypt_key.as_deref() {
        let Some(clear) = decrypt_event(key, &headers, &raw_body, &body) else {
            return empty_response(axum::http::StatusCode::UNAUTHORIZED);
        };
        clear
    } else {
        body
    };
    let challenge = body.get("challenge").and_then(|v| v.as_str());
    if let Some(token) = state.verification_token.as_deref() {
        let actual = if challenge.is_some() {
            body.get("token")
        } else {
            body.pointer("/header/token")
        };
        if !actual
            .and_then(|v| v.as_str())
            .is_some_and(|v| bool::from(v.as_bytes().ct_eq(token.as_bytes())))
        {
            return empty_response(axum::http::StatusCode::UNAUTHORIZED);
        }
    }
    if let Some(challenge) = challenge {
        return axum::Json(json!({"challenge":challenge})).into_response();
    }

    // 4. Verify event type
    let event_type = body["header"]["event_type"].as_str();
    if event_type != Some(FEISHU_IM_MESSAGE_RECEIVE) {
        debug!("Feishu webhook: ignoring event type: {:?}", event_type);
        return axum::Json(json!({})).into_response();
    }

    // 5. Parse message
    let event = &body["event"];
    let message = &event["message"];

    if message.is_null() {
        return axum::Json(json!({})).into_response();
    }

    let message_id = message["message_id"].as_str().unwrap_or("").to_string();

    // 6. Serialize duplicate deliveries for the same event ID.
    let event_lock = if message_id.is_empty() {
        None
    } else {
        Some(
            state
                .event_locks
                .entry(message_id.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone(),
        )
    };
    let _event_guard = if let Some(lock) = &event_lock {
        Some(lock.lock().await)
    } else {
        None
    };
    if !message_id.is_empty() {
        if state.processed_events.contains_key(&message_id) {
            debug!(
                "Feishu webhook: duplicate event, message_id={}, skipping",
                message_id
            );
            return axum::Json(json!({})).into_response();
        }
        let ttl = Duration::from_secs(DEDUP_TTL_SECS);
        state.processed_events.retain(|_, v| v.elapsed() < ttl);
    }

    let message_type = message["message_type"].as_str().unwrap_or("").to_string();
    let chat_id = match require_conversation_id(message["chat_id"].as_str()) {
        Ok(chat_id) => chat_id,
        Err(error) => {
            state.event_locks.remove(&message_id);
            warn!(%error, "Feishu webhook: invalid conversation identity");
            return empty_response(axum::http::StatusCode::BAD_REQUEST);
        }
    };
    let chat_type_str = message["chat_type"].as_str().unwrap_or("p2p").to_string();

    // Only handle text messages
    if message_type != "text" {
        debug!(
            "Feishu webhook: ignoring non-text message: {}",
            message_type
        );
        return axum::Json(json!({})).into_response();
    }

    // Parse text content
    let content_str = message["content"].as_str().unwrap_or("{}").to_string();
    let content: serde_json::Value = serde_json::from_str(&content_str).unwrap_or_default();
    let text = content["text"].as_str().unwrap_or("").to_string();

    if text.is_empty() {
        return axum::Json(json!({})).into_response();
    }

    let sender_id = match super::sender_scope(
        event["sender"]["sender_id"]["open_id"]
            .as_str()
            .filter(|value| !value.is_empty()),
        event["sender"]["sender_id"]["user_id"]
            .as_str()
            .filter(|value| !value.is_empty()),
    ) {
        Ok(sender_id) => sender_id,
        Err(error) => {
            state.event_locks.remove(&message_id);
            warn!(%error, "Feishu webhook: invalid sender identity");
            return empty_response(axum::http::StatusCode::BAD_REQUEST);
        }
    };

    // A successful HTTP acknowledgement means handler and delivery completed.
    let handler = state.handler.clone();
    let chat_type = if chat_type_str == "group" {
        ChatType::Group
    } else {
        ChatType::Direct
    };
    let inbound = InboundMessage::new(
        "feishu",
        sender_id,
        chat_id,
        chat_type,
        text,
        message_id.clone(),
    );
    let delivered = match handler.handle(inbound).await {
        Ok(outbound) => handler.reply(outbound).await,
        Err(error) => Err(error),
    };
    if let Err(error) = delivered {
        state.event_locks.remove(&message_id);
        warn!(
            error = %crate::redaction::text_with_secrets(
                &error.to_string(),
                state
                    .verification_token
                    .as_deref()
                    .into_iter()
                    .chain(state.signing_key.as_deref()),
            ),
            "Feishu webhook: processing failed; returning retryable status"
        );
        return empty_response(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }
    if !message_id.is_empty() {
        state
            .processed_events
            .insert(message_id.clone(), Instant::now());
        state.event_locks.remove(&message_id);
    }

    axum::Json(json!({})).into_response()
}

/// Start Webhook Server
#[cfg(test)]
pub(super) async fn run_webhook_server(
    bind_addr: String,
    webhook_path: String,
    handler: Arc<dyn MessageHandler>,
    verification_token: Option<String>,
    signing_key: Option<String>,
    transport: TransportStatus,
    cancellation: CancellationToken,
) -> Result<(), echo_core::error::ChannelError> {
    serve_events(
        bind_addr,
        webhook_path,
        handler,
        verification_token,
        Keys {
            signing: signing_key,
            encrypt: None,
        },
        transport,
        cancellation,
    )
    .await
}
pub(super) async fn serve_events(
    bind_addr: String,
    webhook_path: String,
    handler: Arc<dyn MessageHandler>,
    verification_token: Option<String>,
    keys: Keys,
    transport: TransportStatus,
    cancellation: CancellationToken,
) -> Result<(), echo_core::error::ChannelError> {
    // Axum 0.7's public route insertion panics on malformed configuration.
    // Reuse its exact locked parser (including captures/catch-all support),
    // preceded only by Axum's own leading-slash check. Do not duplicate grammar.
    if !webhook_path.starts_with('/') {
        return Err(echo_core::error::ChannelError::InvalidConfig(
            "webhook path must start with '/'".into(),
        ));
    }
    matchit::Router::new()
        .insert(webhook_path.clone(), ())
        .map_err(|error| {
            echo_core::error::ChannelError::InvalidConfig(format!("invalid webhook path: {error}"))
        })?;
    let state = Arc::new(WebhookState {
        encrypt_key: keys.encrypt,
        handler,
        verification_token,
        signing_key: keys.signing,
        processed_events: DashMap::new(),
        event_locks: DashMap::new(),
    });

    let app = Router::new()
        .route(&webhook_path, post(handle_event))
        .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024))
        .with_state(state);

    let bound = tokio::select! {
        biased;
        () = cancellation.cancelled() => return Ok(()),
        result = TcpListener::bind(&bind_addr) => result,
    };
    let listener = bound.map_err(|e| {
        echo_core::error::ChannelError::ConnectionError(format!(
            "Failed to bind webhook server: {}",
            e
        ))
    })?;

    transport.publish(
        ChannelTransportPhase::Ready,
        Some(ChannelTransportEvidence::LocalWebhookListener),
        None,
    );
    info!("Feishu webhook local listener bound");
    axum::serve(listener, app)
        .with_graceful_shutdown(cancellation.cancelled_owned())
        .await
        .map_err(|e| {
            echo_core::error::ChannelError::ConnectionError(format!("Webhook server error: {}", e))
        })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingHandler {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl MessageHandler for CountingHandler {
        async fn handle(&self, msg: InboundMessage) -> echo_core::error::Result<OutboundMessage> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            Ok(OutboundMessage::new(
                &msg.channel_id,
                msg.reply_target(),
                msg.chat_type,
                "ok",
            ))
        }

        async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn webhook_observes_only_successful_local_bind_and_awaits_original_listener()
    -> Result<(), Box<dyn std::error::Error>> {
        let transport = TransportStatus::new(ChannelTransportPhase::Connecting);
        let mut receiver = transport.subscribe();
        let cancellation = CancellationToken::new();
        let server = tokio::spawn(run_webhook_server(
            "127.0.0.1:0".into(),
            "/events".into(),
            Arc::new(CountingHandler {
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            None,
            None,
            transport,
            cancellation.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(2), receiver.changed()).await??;
        assert_eq!(receiver.borrow().phase, ChannelTransportPhase::Ready);
        assert_eq!(
            receiver.borrow().evidence,
            Some(ChannelTransportEvidence::LocalWebhookListener)
        );
        cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(2), server).await???;
        Ok(())
    }

    #[tokio::test]
    async fn webhook_failed_bind_never_publishes_ready() -> Result<(), Box<dyn std::error::Error>> {
        let occupied = TcpListener::bind("127.0.0.1:0").await?;
        let transport = TransportStatus::new(ChannelTransportPhase::Connecting);
        let receiver = transport.subscribe();
        let result = run_webhook_server(
            occupied.local_addr()?.to_string(),
            "/events".into(),
            Arc::new(CountingHandler {
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            None,
            None,
            transport,
            CancellationToken::new(),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(receiver.borrow().phase, ChannelTransportPhase::Connecting);
        assert_eq!(receiver.borrow().evidence, None);
        Ok(())
    }

    #[tokio::test]
    async fn webhook_locked_grammar_preserves_captures_and_wildcards_and_rejects_invalid_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        for path in ["/events/:tenant", "/events/*tail", "/events"] {
            let transport = TransportStatus::new(ChannelTransportPhase::Connecting);
            let mut receiver = transport.subscribe();
            let cancellation = CancellationToken::new();
            let server = tokio::spawn(run_webhook_server(
                "127.0.0.1:0".into(),
                path.into(),
                Arc::new(CountingHandler {
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
                None,
                None,
                transport,
                cancellation.clone(),
            ));
            tokio::time::timeout(Duration::from_secs(2), receiver.changed()).await??;
            assert_eq!(
                receiver.borrow().evidence,
                Some(ChannelTransportEvidence::LocalWebhookListener)
            );
            cancellation.cancel();
            tokio::time::timeout(Duration::from_secs(2), server).await???;
        }
        for path in [
            "",
            "events",
            "/events/:tenant:other",
            "/events/*tail/more",
            "/events/*",
        ] {
            let transport = TransportStatus::new(ChannelTransportPhase::Connecting);
            let receiver = transport.subscribe();
            // Return a typed invalid-configuration error before routing/bind;
            // malformed configuration must not panic the original task.
            let result = run_webhook_server(
                "127.0.0.1:0".into(),
                path.into(),
                Arc::new(CountingHandler {
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
                None,
                None,
                transport,
                CancellationToken::new(),
            )
            .await;
            assert!(
                matches!(
                    result,
                    Err(echo_core::error::ChannelError::InvalidConfig(_))
                ),
                "unexpected result for {path:?}: {result:?}"
            );
            assert_eq!(receiver.borrow().phase, ChannelTransportPhase::Connecting);
        }
        Ok(())
    }

    #[tokio::test]
    async fn missing_sender_never_reaches_feishu_webhook_handler() -> Result<(), String> {
        let calls = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(WebhookState {
            encrypt_key: None,
            handler: Arc::new(CountingHandler {
                calls: calls.clone(),
            }),
            verification_token: None,
            signing_key: None,
            processed_events: DashMap::new(),
            event_locks: DashMap::new(),
        });
        let body = serde_json::to_vec(&json!({
            "header": {"event_type": FEISHU_IM_MESSAGE_RECEIVE},
            "event": {
                "sender": {"sender_id": {}},
                "message": {
                    "message_id": "m1",
                    "message_type": "text",
                    "chat_id": "group-1",
                    "chat_type": "group",
                    "content": "{\"text\":\"hello\"}"
                }
            }
        }))
        .map_err(|error| error.to_string())?;

        let response = handle_event(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            Bytes::from(body),
        )
        .await;
        if response.status() != axum::http::StatusCode::BAD_REQUEST {
            return Err(format!(
                "Feishu webhook returned {} for missing sender",
                response.status()
            ));
        }
        if calls.load(Ordering::Acquire) != 0 || !state.event_locks.is_empty() {
            return Err("Feishu webhook retained or forwarded an invalid event".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn user_id_fallback_reaches_feishu_webhook_handler() -> Result<(), String> {
        let calls = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(WebhookState {
            encrypt_key: None,
            handler: Arc::new(CountingHandler {
                calls: calls.clone(),
            }),
            verification_token: None,
            signing_key: None,
            processed_events: DashMap::new(),
            event_locks: DashMap::new(),
        });
        let body = serde_json::to_vec(&json!({
            "header": {"event_type": FEISHU_IM_MESSAGE_RECEIVE},
            "event": {
                "sender": {"sender_id": {"user_id": "user-1"}},
                "message": {
                    "message_id": "m1",
                    "message_type": "text",
                    "chat_id": "group-1",
                    "chat_type": "group",
                    "content": "{\"text\":\"hello\"}"
                }
            }
        }))
        .map_err(|error| error.to_string())?;

        let response = handle_event(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            Bytes::from(body),
        )
        .await;
        if response.status() != axum::http::StatusCode::OK {
            return Err(format!(
                "Feishu webhook rejected user_id fallback with {}",
                response.status()
            ));
        }
        if calls.load(Ordering::Acquire) != 1
            || !state.event_locks.is_empty()
            || !state.processed_events.contains_key("m1")
        {
            return Err("Feishu webhook did not complete the user_id event".to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
mod encrypted_tests {
    use super::*;
    use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sha2::Digest;
    #[test]
    fn encrypted_feishu_uses_original_body_and_rejects_downgrade()
    -> Result<(), Box<dyn std::error::Error>> {
        let key = "encryption-key";
        let ts = chrono::Utc::now().timestamp().to_string();
        let iv = [11u8; 16];
        let clear = json!({"header":{"token":"token","event_type":"im.message.receive_v1"}});
        let mut buf = serde_json::to_vec(&clear)?;
        let len = buf.len();
        buf.resize(len.saturating_add(16), 0);
        let encrypted = cbc::Encryptor::<aes::Aes256>::new_from_slices(&Sha256::digest(key), &iv)
            .map_err(|_| "fixture key")?
            .encrypt_padded::<Pkcs7>(&mut buf, len)
            .map_err(|_| "pad")?;
        let body = json!({"encrypt":STANDARD.encode([iv.as_slice(),encrypted].concat())});
        let raw = serde_json::to_vec_pretty(&body)?;
        let digest = Sha256::new()
            .chain_update(&ts)
            .chain_update("nonce")
            .chain_update(key)
            .chain_update(&raw)
            .finalize();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-lark-request-timestamp", ts.parse()?);
        headers.insert("x-lark-request-nonce", "nonce".parse()?);
        headers.insert("x-lark-signature", format!("{digest:x}").parse()?);
        assert_eq!(
            decrypt_event(key, &headers, &raw, &body),
            Some(clear.clone())
        );
        assert!(decrypt_event(key, &headers, &serde_json::to_vec(&body)?, &body).is_none());
        assert!(decrypt_event(key, &headers, &raw, &clear).is_none());
        assert!(decrypt_event(key, &headers, &raw, &json!({"encrypt":"AA=="})).is_none());
        Ok(())
    }
}
