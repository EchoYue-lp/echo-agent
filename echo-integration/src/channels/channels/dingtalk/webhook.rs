//! 钉钉加密回调。先验签，再解密并校验消息所属应用。
use super::super::{
    super::types::{MessageHandler, TransportStatus},
    callback,
};
use super::{DingTalkConfig, RouteStore, parse_callback};
use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::NoPadding};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::post,
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(super) struct Webhook {
    bind: String,
    path: String,
    token: String,
    key: [u8; 32],
}

impl Webhook {
    pub(super) fn new(
        bind: String,
        path: String,
        token: String,
        key: &str,
    ) -> Result<Self, echo_core::error::ChannelError> {
        callback::validate(&bind, &path)?;
        let invalid = || {
            echo_core::error::ChannelError::InvalidConfig(
                "请填写钉钉 Token 和 43 位 AES Key".into(),
            )
        };
        if token.trim().is_empty() || key.len() != 43 {
            return Err(invalid());
        }
        let key = STANDARD_NO_PAD
            .decode(key)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(invalid)?;
        Ok(Self {
            bind,
            path,
            token,
            key,
        })
    }
    fn sign(&self, ts: &str, nonce: &str, cipher: &str) -> String {
        let mut fields = [self.token.as_str(), ts, nonce, cipher];
        fields.sort_unstable();
        format!("{:x}", Sha1::digest(fields.concat().as_bytes()))
    }
    fn decode(&self, query: &Params, cipher: &str, app: &str) -> Option<Value> {
        if query.nonce.is_empty()
            || !callback::fresh(&query.timestamp)
            || !bool::from(
                self.sign(&query.timestamp, &query.nonce, cipher)
                    .as_bytes()
                    .ct_eq(query.signature.as_bytes()),
            )
        {
            return None;
        }
        let mut bytes = STANDARD.decode(cipher).ok()?;
        let data = callback::decrypt(&self.key, self.key.get(..16)?, &mut bytes, 32)?;
        let n = usize::try_from(u32::from_be_bytes(data.get(16..20)?.try_into().ok()?)).ok()?;
        let (msg, receiver) = data.get(20..)?.split_at_checked(n)?;
        if receiver != app.as_bytes() {
            return None;
        }
        serde_json::from_slice(msg).ok()
    }
    fn encode(&self, app: &str, content: &str) -> Option<Value> {
        let mut buf = rand::random::<[u8; 16]>().to_vec();
        buf.extend_from_slice(&u32::try_from(content.len()).ok()?.to_be_bytes());
        buf.extend_from_slice(content.as_bytes());
        buf.extend_from_slice(app.as_bytes());
        let pad = 32usize.checked_sub(buf.len() % 32)?;
        let len = buf.len().checked_add(pad)?;
        buf.resize(len, u8::try_from(pad).ok()?);
        let cipher = STANDARD.encode(
            cbc::Encryptor::<aes::Aes256>::new_from_slices(&self.key, self.key.get(..16)?)
                .ok()?
                .encrypt_padded::<NoPadding>(&mut buf, len)
                .ok()?,
        );
        let ts = super::now_ms().to_string();
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        Some(
            json!({"msg_signature":self.sign(&ts,&nonce,&cipher),"encrypt":cipher,"timeStamp":ts,"nonce":nonce}),
        )
    }
}
#[derive(Deserialize)]
struct Params {
    #[serde(alias = "msg_signature")]
    signature: String,
    #[serde(alias = "timeStamp")]
    timestamp: String,
    nonce: String,
}
struct Hook {
    webhook: Webhook,
    config: DingTalkConfig,
    handler: Arc<dyn MessageHandler>,
    routes: Arc<RouteStore>,
    seen: Mutex<callback::Seen>,
}
async fn receive(
    State(s): State<Arc<Hook>>,
    Query(q): Query<Params>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    let cipher = body["encrypt"].as_str().ok_or(StatusCode::BAD_REQUEST)?;
    let data = s
        .webhook
        .decode(&q, cipher, &s.config.client_id)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let ack = s
        .webhook
        .encode(&s.config.client_id, "success")
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    let payload = data.get("data").filter(|v| v.is_object()).unwrap_or(&data);
    if let Some(parsed) = parse_callback(payload).map_err(|_| StatusCode::BAD_REQUEST)? {
        let id = parsed.message.message_id.clone();
        let mut seen = s.seen.lock().await;
        if !seen.duplicate(&id)? {
            if !s.routes.capture(
                &s.config,
                &parsed.message.chat_id,
                &parsed.webhook,
                parsed.expires_at_ms,
            ) {
                return Err(StatusCode::BAD_REQUEST);
            }
            let out = s
                .handler
                .handle(parsed.message)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            seen.accept(&id);
            drop(seen);
            if s.handler.reply(out).await.is_err() {
                tracing::warn!("钉钉回调的回复投递未确认");
            }
        }
    }
    Ok(Json(ack))
}
pub(super) async fn run(
    webhook: Webhook,
    config: DingTalkConfig,
    routes: Arc<RouteStore>,
    handler: Arc<dyn MessageHandler>,
    transport: TransportStatus,
    cancel: CancellationToken,
) {
    let state = Arc::new(Hook {
        webhook,
        config,
        handler,
        routes,
        seen: Mutex::default(),
    });
    let router = Router::new()
        .route(&state.webhook.path, post(receive))
        .with_state(state.clone());
    callback::serve(&state.webhook.bind, router, &transport, cancel).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dingtalk_encryption_verifies_signature_time_padding_and_recipient()
    -> Result<(), Box<dyn std::error::Error>> {
        let hook = Webhook::new(
            "127.0.0.1:9002".into(),
            "/events".into(),
            "token".into(),
            &STANDARD_NO_PAD.encode([8u8; 32]),
        )?;
        let payload = json!({"EventType":"check_url","text":"你好"});
        let msg = hook.encode("app", &payload.to_string()).ok_or("fixture")?;
        let mut query: Params = serde_json::from_value(msg.clone())?;
        let cipher = msg["encrypt"].as_str().ok_or("missing ciphertext")?;
        assert_eq!(hook.decode(&query, cipher, "app"), Some(payload));
        assert!(hook.decode(&query, cipher, "other").is_none());
        assert!(hook.decode(&query, "bad", "app").is_none());
        query.timestamp = "1".into();
        query.signature = hook.sign("1", &query.nonce, cipher);
        assert!(hook.decode(&query, cipher, "app").is_none());
        assert!(
            Webhook::new(
                "127.0.0.1:9002".into(),
                "/events".into(),
                "token".into(),
                "invalid"
            )
            .is_err()
        );
        Ok(())
    }
}
