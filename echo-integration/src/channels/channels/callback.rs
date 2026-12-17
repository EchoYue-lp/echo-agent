//! HTTP 回调共用的监听器和有界去重。认证与消息格式由各平台处理。
use super::super::types::{ChannelTransportEvidence, ChannelTransportPhase, TransportStatus};
use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::NoPadding};
use axum::Router;
use echo_core::error::ChannelError;
use std::{
    collections::HashMap,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

pub(super) fn validate(bind: &str, path: &str) -> Result<(), ChannelError> {
    if bind.parse::<std::net::SocketAddr>().is_err()
        || !path.starts_with('/')
        || path.contains(['*', ':', '?', '#', '{', '}'])
        || path.chars().any(char::is_whitespace)
    {
        return Err(ChannelError::InvalidConfig(
            "请填写有效的本机 IP:端口和以 / 开头的固定回调路径".into(),
        ));
    }
    Ok(())
}

pub(super) async fn serve(
    bind: &str,
    app: Router,
    transport: &TransportStatus,
    cancel: CancellationToken,
) {
    let result = async {
        let listener = tokio::net::TcpListener::bind(bind).await?;
        if cancel.is_cancelled() {
            return Ok(());
        }
        transport.publish(
            ChannelTransportPhase::Ready,
            Some(ChannelTransportEvidence::LocalWebhookListener),
            None,
        );
        axum::serve(
            listener,
            app.layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)),
        )
        .with_graceful_shutdown(cancel.cancelled_owned())
        .await
    }
    .await;
    if result.is_err() {
        transport.publish(
            ChannelTransportPhase::Failed,
            None,
            Some("本机回调监听失败，请检查地址或端口是否被占用".into()),
        );
    }
}

pub(super) fn fresh(timestamp: &str) -> bool {
    let Ok(mut seconds) = timestamp.parse::<u64>() else {
        return false;
    };
    if timestamp.len() == 13 {
        seconds /= 1000;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .is_ok_and(|now| now.as_secs().abs_diff(seconds) <= 300)
}

pub(super) fn decrypt<'a>(key: &[u8], iv: &[u8], buf: &'a mut [u8], block: u8) -> Option<&'a [u8]> {
    let plain = cbc::Decryptor::<aes::Aes256>::new_from_slices(key, iv)
        .ok()?
        .decrypt_padded::<NoPadding>(buf)
        .ok()?;
    let pad = *plain.last()?;
    if pad == 0 || pad > block {
        return None;
    }
    let len = plain.len().checked_sub(usize::from(pad))?;
    if !plain.get(len..)?.iter().all(|v| *v == pad) {
        return None;
    }
    plain.get(..len)
}

// 在调用方的准入锁内检查并登记；失败不消费消息 ID。
#[derive(Default)]
pub(super) struct Seen(HashMap<String, Instant>);
impl Seen {
    pub(super) fn duplicate(&mut self, id: &str) -> Result<bool, axum::http::StatusCode> {
        if id.is_empty() || id.len() > 512 {
            return Err(axum::http::StatusCode::BAD_REQUEST);
        }
        self.0
            .retain(|_, time| time.elapsed() < Duration::from_secs(610));
        if self.0.contains_key(id) {
            return Ok(true);
        }
        if self.0.len() >= 16384 {
            return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
        }
        Ok(false)
    }
    pub(super) fn accept(&mut self, id: &str) {
        self.0.insert(id.to_owned(), Instant::now());
    }
}
