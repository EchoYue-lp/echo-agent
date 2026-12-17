//! 钉钉开放平台 HTTP 边界：Stream 连接注册与会话 Webhook 回复。

use super::{DingTalkConfig, Route};
use crate::channels::types::OutboundSendOutcome;
use crate::redaction::request_error;
use echo_core::error::{ChannelError, ReactError, Result};
use serde_json::{Value, json};
use std::time::Duration;
use tracing::debug;

pub(super) const DEFAULT_API_DOMAIN: &str = "https://api.dingtalk.com";
pub const DINGTALK_OPEN_CONNECTION_PATH: &str = "/v1.0/gateway/connections/open";
pub const DINGTALK_BOT_MESSAGE_TOPIC: &str = "/v1.0/im/bot/messages/get";
/// 平台单条消息的长度限制（字节，保守上限）。
pub const DINGTALK_MAX_MESSAGE_BYTES: usize = 20_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DINGTALK_USER_AGENT: &str = concat!("echo-agent/", env!("CARGO_PKG_VERSION"));

pub(super) fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| {
            ReactError::Channel(Box::new(ChannelError::NetworkError(
                "DingTalk HTTP client initialization failed".into(),
            )))
        })
}

pub(super) struct OpenedConnection {
    pub endpoint: String,
    pub ticket: String,
}

/// 注册一条 Stream 连接。ticket 一次性且 90 秒内有效，不能缓存或跨连接复用。
pub(super) async fn open_connection(
    http: &reqwest::Client,
    config: &DingTalkConfig,
) -> Result<OpenedConnection> {
    let url = format!(
        "{}{}",
        config.api_domain.trim_end_matches('/'),
        DINGTALK_OPEN_CONNECTION_PATH
    );
    let body = json!({
        "clientId": config.client_id,
        "clientSecret": config.client_secret,
        "subscriptions": [{"topic": DINGTALK_BOT_MESSAGE_TOPIC, "type": "CALLBACK"}],
        "ua": DINGTALK_USER_AGENT,
    });
    let response = http
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|error| {
            ReactError::Channel(Box::new(ChannelError::NetworkError(format!(
                "DingTalk Stream open request failed: {}",
                request_error(error, [config.client_secret.as_str()])
            ))))
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(ReactError::Channel(Box::new(ChannelError::AuthError(
            format!("DingTalk Stream open request failed (status {status})"),
        ))));
    }
    let value: Value = response.json().await.map_err(|error| {
        ReactError::Channel(Box::new(ChannelError::NetworkError(format!(
            "DingTalk Stream open response was not JSON: {}",
            request_error(error, [config.client_secret.as_str()])
        ))))
    })?;
    let endpoint = value
        .get("endpoint")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            ReactError::Channel(Box::new(ChannelError::AuthError(
                "DingTalk Stream open response is missing endpoint".to_string(),
            )))
        })?;
    let ticket = value
        .get("ticket")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            ReactError::Channel(Box::new(ChannelError::AuthError(
                "DingTalk Stream open response is missing ticket".to_string(),
            )))
        })?;
    Ok(OpenedConnection {
        endpoint: endpoint.to_string(),
        ticket: ticket.to_string(),
    })
}

fn message_title(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Echo");
    let title: String = line.chars().take(40).collect();
    if title.is_empty() {
        "Echo".to_string()
    } else {
        title
    }
}

/// 通过会话 Webhook 发送一条 Markdown 消息。只有 `errcode == 0` 才是平台接纳。
/// 请求得到明确非成功答复时为 Rejected；无响应或响应结构无法确认时为 Unknown。
pub(super) async fn send_session_webhook(
    http: &reqwest::Client,
    route: &Route,
    text: &str,
    client_secret: &str,
) -> (OutboundSendOutcome, Result<()>) {
    if text.trim().is_empty() {
        return (OutboundSendOutcome::NotSent, Ok(()));
    }
    if route.expires_at_ms <= super::now_ms().saturating_add(super::ROUTE_EXPIRY_MARGIN_MS) {
        return (
            OutboundSendOutcome::NotSent,
            Err(ReactError::Channel(Box::new(ChannelError::SendError(
                "DingTalk session webhook expired before delivery".into(),
            )))),
        );
    }
    let payload = json!({
        "msgtype": "markdown",
        "markdown": {"title": message_title(text), "text": text},
    });
    let response = match http.post(&route.webhook).json(&payload).send().await {
        Ok(response) => response,
        Err(error) => {
            return (
                OutboundSendOutcome::Unknown,
                Err(ReactError::Channel(Box::new(ChannelError::NetworkError(
                    format!(
                        "DingTalk session webhook request failed: {}",
                        request_error(error, [client_secret, route.webhook.as_str()],)
                    ),
                )))),
            );
        }
    };
    let status = response.status();
    if !status.is_success() {
        return (
            OutboundSendOutcome::Rejected,
            Err(ReactError::Channel(Box::new(ChannelError::ApiError {
                status: status.as_u16(),
                message: "DingTalk session webhook rejected the request".into(),
            }))),
        );
    }
    let parsed: Value = match response.json().await {
        Ok(parsed) => parsed,
        Err(_) => {
            return (
                OutboundSendOutcome::Unknown,
                Err(ReactError::Channel(Box::new(ChannelError::SendError(
                    "DingTalk session webhook response was not JSON".to_string(),
                )))),
            );
        }
    };
    match parsed.get("errcode").and_then(Value::as_i64) {
        Some(0) => (OutboundSendOutcome::Accepted, Ok(())),
        Some(code) => {
            debug!(
                errcode = code,
                "DingTalk session webhook rejected the message"
            );
            (
                OutboundSendOutcome::Rejected,
                Err(ReactError::Channel(Box::new(ChannelError::SendError(
                    format!("DingTalk session webhook rejected the message (errcode {code})"),
                )))),
            )
        }
        None => (
            OutboundSendOutcome::Unknown,
            Err(ReactError::Channel(Box::new(ChannelError::SendError(
                "DingTalk session webhook response is missing errcode".to_string(),
            )))),
        ),
    }
}
