use super::super::super::types::{MessageHandler, TransportStatus};
use super::super::callback;
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use ring::signature::{self, Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

struct Hook {
    pair: Ed25519KeyPair,
    handler: Arc<dyn MessageHandler>,
    seen: Mutex<callback::Seen>,
}

pub(super) async fn run(
    bind: String,
    path: String,
    secret: String,
    handler: Arc<dyn MessageHandler>,
    transport: TransportStatus,
    cancel: CancellationToken,
) {
    let mut seed = [0u8; 32];
    for (dst, b) in seed.iter_mut().zip(secret.bytes().cycle()) {
        *dst = b;
    }
    let Ok(pair) = Ed25519KeyPair::from_seed_unchecked(&seed) else {
        transport.publish(
            super::super::super::types::ChannelTransportPhase::Failed,
            None,
            Some("QQ 回调密钥无效".into()),
        );
        return;
    };
    let state = Arc::new(Hook {
        pair,
        handler,
        seen: Mutex::default(),
    });
    callback::serve(
        &bind,
        Router::new().route(&path, post(receive)).with_state(state),
        &transport,
        cancel,
    )
    .await;
}

fn validate(headers: &HeaderMap, raw: &[u8], pair: &Ed25519KeyPair) -> Option<()> {
    let ts = headers.get("x-signature-timestamp")?.to_str().ok()?;
    let hex = headers.get("x-signature-ed25519")?.to_str().ok()?;
    if !callback::fresh(ts) || hex.len() != 128 || !hex.bytes().all(|v| v.is_ascii_hexdigit()) {
        return None;
    }
    let sig: Vec<_> = hex
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|v| u8::from_str_radix(std::str::from_utf8(v).ok()?, 16).ok())
        .collect::<Option<_>>()?;
    signature::UnparsedPublicKey::new(&signature::ED25519, pair.public_key().as_ref())
        .verify(&[ts.as_bytes(), raw].concat(), &sig)
        .ok()
}

async fn receive(
    State(state): State<Arc<Hook>>,
    headers: HeaderMap,
    raw: Bytes,
) -> Result<Json<Value>, StatusCode> {
    let body: Value = serde_json::from_slice(&raw).map_err(|_| StatusCode::BAD_REQUEST)?;
    if body["op"].as_i64() == Some(13) {
        let plain = body["d"]["plain_token"]
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 512
                    && s.bytes()
                        .all(|b| b.is_ascii_graphic() && !matches!(b, b'{' | b'}'))
            })
            .ok_or(StatusCode::BAD_REQUEST)?;
        let ts = body["d"]["event_ts"]
            .as_str()
            .filter(|s| callback::fresh(s))
            .ok_or(StatusCode::BAD_REQUEST)?;
        let sig = state.pair.sign(format!("{ts}{plain}").as_bytes());
        let hex = sig
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        return Ok(Json(json!({"plain_token":plain,"signature":hex})));
    }
    validate(&headers, &raw, &state.pair).ok_or(StatusCode::UNAUTHORIZED)?;
    if body["op"].as_i64() == Some(0)
        && matches!(
            body["t"].as_str(),
            Some(
                "C2C_MESSAGE_CREATE"
                    | "C2C_MESSAGE_CREATE_WITH_INTENT"
                    | "GROUP_AT_MESSAGE_CREATE"
                    | "AT_MESSAGE_CREATE"
            )
        )
    {
        let id = body["d"]["id"].as_str().ok_or(StatusCode::BAD_REQUEST)?;
        let mut seen = state.seen.lock().await;
        if !seen.duplicate(id)? {
            super::gateway::handle_gateway_event(state.handler.clone(), &body, "")
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            seen.accept(id);
        }
    }
    Ok(Json(json!({"op":12,"d":0})))
}

#[cfg(test)]
mod tests {
    use super::super::super::super::types::{InboundMessage, OutboundMessage};
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Probe(AtomicUsize);
    #[async_trait::async_trait]
    impl MessageHandler for Probe {
        async fn handle(&self, m: InboundMessage) -> echo_core::error::Result<OutboundMessage> {
            self.0.fetch_add(1, Ordering::AcqRel);
            Ok(OutboundMessage::new(
                &m.channel_id,
                m.reply_target(),
                m.chat_type,
                "ok",
            ))
        }
        async fn reply(&self, _: OutboundMessage) -> echo_core::error::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn qq_validation_signed_delivery_and_duplicate() -> Result<(), Box<dyn std::error::Error>>
    {
        let probe = Arc::new(Probe::default());
        let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).map_err(|_| "fixture seed")?;
        let hook = Arc::new(Hook {
            pair,
            handler: probe.clone(),
            seen: Mutex::default(),
        });
        let ts = chrono::Utc::now().timestamp().to_string();
        let challenge = json!({"op":13,"d":{"event_ts":ts,"plain_token":"abc"}});
        let reply = receive(
            State(hook.clone()),
            HeaderMap::new(),
            challenge.to_string().into(),
        )
        .await
        .map_err(|_| "challenge")?;
        assert_eq!(reply.0["plain_token"], "abc");
        assert_eq!(reply.0["signature"].as_str().map(str::len), Some(128));
        let raw=Bytes::from(json!({"op":0,"t":"C2C_MESSAGE_CREATE","d":{"id":"m1","author":{"user_openid":"a"},"content":"hi"}}).to_string());
        let mut headers = HeaderMap::new();
        let sig = hook.pair.sign(&[ts.as_bytes(), raw.as_ref()].concat());
        let hex = sig
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        headers.insert("x-signature-timestamp", ts.parse()?);
        headers.insert("x-signature-ed25519", hex.parse()?);
        assert_eq!(
            receive(
                State(hook.clone()),
                headers.clone(),
                Bytes::from_static(br#"{"op":0}"#)
            )
            .await
            .err(),
            Some(StatusCode::UNAUTHORIZED)
        );
        for _ in 0..2 {
            let reply = receive(State(hook.clone()), headers.clone(), raw.clone())
                .await
                .map_err(|_| "valid")?;
            assert_eq!(reply.0, json!({"op":12,"d":0}));
        }
        assert_eq!(probe.0.load(Ordering::Acquire), 1);
        Ok(())
    }
}
