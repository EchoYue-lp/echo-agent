//! 企业内部机器人主动通知。不会读取、延长或回退到临时 sessionWebhook。
use super::{DingTalkConfig, api};
use crate::channels::types::{
    OutboundReceipt, OutboundSendObserver, OutboundSendOutcome, SafeReason, SendPhase,
};
use echo_core::error::{ChannelError, ReactError, Result};
use serde_json::{Value, json};
use std::sync::Arc;

/// 单个目标的主动投递结果。平台接纳不代表用户已读。
#[derive(Debug, PartialEq, Eq)]
pub enum NotificationReceipt {
    Accepted,
    Rejected,
    Unknown,
}

impl DingTalkConfig {
    /// 向已由宿主授权的内部员工或机器人所在群主动发送一条文本。
    /// Err 只用于发送前失败。提交后缺少权威回执时不重试。
    pub async fn notify_text(
        &self,
        peer: &str,
        group: bool,
        text: &str,
    ) -> Result<NotificationReceipt> {
        // Preserve the historical contract: only pre-send failures are Err.
        match self
            .notify_text_observed(peer, group, text, None)
            .await
            .outcome
        {
            OutboundSendOutcome::Accepted => Ok(NotificationReceipt::Accepted),
            OutboundSendOutcome::Rejected => Ok(NotificationReceipt::Rejected),
            OutboundSendOutcome::Unknown => Ok(NotificationReceipt::Unknown),
            OutboundSendOutcome::NotSent => Err(ReactError::Channel(Box::new(
                ChannelError::SendError("钉钉主动通知未在网络提交前发出，请核对目标与授权".into()),
            ))),
        }
    }

    /// 与 [`Self::notify_text`] 使用同一令牌与 POST，返回带阶段、平台码和
    /// 安全原因的 [`OutboundReceipt`]。
    ///
    /// `observer` 是可选的原发送观察者：它在取令牌前收到 `started`，在网络
    /// 提交前收到 `before_network`，并在得到原始结果后收到 `finished`。旧
    /// `notify_text` 不传观察者，发送行为与返回值不变。`processQueryKey` 不是
    /// 消息 ID，不填入 `platform_message_id`。
    pub async fn notify_text_observed(
        &self,
        peer: &str,
        group: bool,
        text: &str,
        observer: Option<Arc<dyn OutboundSendObserver>>,
    ) -> OutboundReceipt {
        if self.validate().is_err()
            || peer.trim().is_empty()
            || peer.trim() != peer
            || text.trim().is_empty()
            || text.len() > api::DINGTALK_MAX_MESSAGE_BYTES
        {
            return OutboundReceipt::not_sent(SendPhase::Local, SafeReason::InvalidMessage);
        }
        if let Some(observer) = observer.as_ref()
            && !matches!(observer.started().await, Ok(true))
        {
            return OutboundReceipt::not_sent(
                SendPhase::BeforeNetwork,
                SafeReason::BeforeNetworkDenied,
            );
        }
        let Ok(http) = api::http_client() else {
            return OutboundReceipt::not_sent(
                SendPhase::BeforeNetwork,
                SafeReason::BeforeNetworkDenied,
            );
        };
        let domain = self.api_domain.trim_end_matches('/');
        let token = http
            .post(format!("{domain}/v1.0/oauth2/accessToken"))
            .json(&json!({"appKey":self.client_id,"appSecret":self.client_secret}))
            .send()
            .await
            .ok()
            .and_then(|reply| reply.error_for_status().ok());
        let access = match token {
            Some(reply) => match reply.json::<Value>().await {
                Ok(value) => value
                    .get("accessToken")
                    .and_then(Value::as_str)
                    .filter(|v| !v.trim().is_empty())
                    .map(str::to_owned),
                Err(_) => None,
            },
            None => None,
        };
        let Some(access) = access else {
            return OutboundReceipt::not_sent(
                SendPhase::BeforeNetwork,
                SafeReason::BeforeNetworkDenied,
            );
        };
        if let Some(observer) = observer.as_ref()
            && !matches!(observer.before_network().await, Ok(true))
        {
            return OutboundReceipt::not_sent(
                SendPhase::BeforeNetwork,
                SafeReason::BeforeNetworkDenied,
            );
        }
        let mut body = json!({"robotCode":self.client_id,"msgKey":"sampleText","msgParam":json!({"content":text}).to_string()});
        let path = if group {
            body["openConversationId"] = json!(peer);
            "groupMessages/send"
        } else {
            body["userIds"] = json!([peer]);
            "oToMessages/batchSend"
        };
        let reply = http
            .post(format!("{domain}/v1.0/robot/{path}"))
            .header("x-acs-dingtalk-access-token", access.as_str())
            .json(&body)
            .send()
            .await;
        let receipt = match reply {
            Err(_) => OutboundReceipt::unconfirmed(SafeReason::TransportError),
            Ok(reply) => {
                let status = reply.status();
                if status.is_client_error() && status.as_u16() != 408 {
                    OutboundReceipt::rejected(None)
                } else if !status.is_success() {
                    OutboundReceipt::unconfirmed(SafeReason::MissingReceipt)
                } else {
                    match reply.json::<Value>().await {
                        Ok(value) => receipt_from_value(&value),
                        Err(_) => OutboundReceipt::unconfirmed(SafeReason::MissingReceipt),
                    }
                }
            }
        };
        if let Some(observer) = observer.as_ref() {
            let _ = observer.finished(receipt.outcome).await;
        }
        receipt
    }
}

fn receipt_from_value(value: &Value) -> OutboundReceipt {
    let (receipt, platform_code) = receipt_detail(value);
    match receipt {
        NotificationReceipt::Accepted => OutboundReceipt::accepted(None),
        NotificationReceipt::Rejected => OutboundReceipt::rejected(platform_code),
        NotificationReceipt::Unknown => OutboundReceipt::unconfirmed(SafeReason::MissingReceipt),
    }
}

fn receipt_detail(value: &Value) -> (NotificationReceipt, Option<String>) {
    let platform_code =
        value
            .get("code")
            .filter(|code| !code.is_null())
            .and_then(|code| match code {
                Value::String(text) if text != "0" => Some(text.clone()),
                Value::Number(number) if number.as_i64() != Some(0) => Some(number.to_string()),
                _ => None,
            });
    for field in [
        "filteredStaffIdList",
        "flowControlledStaffIdList",
        "invalidStaffIdList",
    ] {
        match value.get(field) {
            Some(Value::Array(ids)) if !ids.is_empty() => {
                return (NotificationReceipt::Rejected, platform_code);
            }
            None | Some(Value::Null | Value::Array(_)) => (),
            _ => return (NotificationReceipt::Unknown, None),
        }
    }
    if value
        .get("code")
        .is_some_and(|code| !code.is_null() && code != 0 && code != "0")
    {
        return (NotificationReceipt::Rejected, platform_code);
    }
    if value
        .get("processQueryKey")
        .and_then(Value::as_str)
        .is_some_and(|k| !k.trim().is_empty())
    {
        (NotificationReceipt::Accepted, None)
    } else {
        (NotificationReceipt::Unknown, None)
    }
}

#[cfg(test)]
fn receipt(value: &Value) -> NotificationReceipt {
    receipt_detail(value).0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dingtalk_rejects_filtered_or_unknown_receipt() {
        assert_eq!(receipt(&json!({})), NotificationReceipt::Unknown);
        for field in [
            "filteredStaffIdList",
            "flowControlledStaffIdList",
            "invalidStaffIdList",
        ] {
            assert_eq!(
                receipt(&json!({field:["staff"],"processQueryKey":"k"})),
                NotificationReceipt::Rejected
            );
        }
    }
    #[tokio::test]
    async fn dingtalk_uses_durable_robot_destination_without_webhook()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use axum::{Json, Router, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let token = tokio_util::sync::CancellationToken::new();
        let stop = token.clone();
        let app = Router::new()
            .route(
                "/v1.0/oauth2/accessToken",
                post(|Json(body): Json<Value>| async move {
                    assert_eq!(body, json!({"appKey":"robot","appSecret":"local"}));
                    Json(json!({"accessToken":"fixture"}))
                }),
            )
            .route(
                "/v1.0/robot/oToMessages/batchSend",
                post(
                    |h: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                        assert_eq!(
                            h.get("x-acs-dingtalk-access-token")
                                .and_then(|v| v.to_str().ok()),
                            Some("fixture")
                        );
                        assert_eq!(body["userIds"], json!(["person"]));
                        assert_eq!(body["msgParam"], json!({"content":"早报"}).to_string());
                        Json(json!({"processQueryKey":"sent"}))
                    },
                ),
            )
            .route(
                "/v1.0/robot/groupMessages/send",
                post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["openConversationId"], "group");
                    assert_eq!(body["robotCode"], "robot");
                    assert!(body.get("userIds").is_none());
                    Json(json!({"processQueryKey":"group-sent"}))
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await
        });
        let config = DingTalkConfig::new("robot".into(), "local".into())
            .with_api_domain(format!("http://{addr}"));
        for (peer, group) in [("person", false), ("group", true)] {
            assert_eq!(
                config.notify_text(peer, group, "早报").await?,
                NotificationReceipt::Accepted
            );
        }
        token.cancel();
        server.await??;
        Ok(())
    }
}

#[cfg(test)]
mod observed_tests {
    use super::*;
    use axum::{Json, Router, routing::post};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Default)]
    struct CountingObserver {
        started: AtomicUsize,
        before_network: AtomicUsize,
        finished: Mutex<Vec<OutboundSendOutcome>>,
    }

    #[async_trait::async_trait]
    impl OutboundSendObserver for CountingObserver {
        async fn started(&self) -> Result<bool> {
            self.started.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
        async fn before_network(&self) -> Result<bool> {
            self.before_network.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
        async fn finished(&self, outcome: OutboundSendOutcome) -> Result<()> {
            if let Ok(mut finished) = self.finished.lock() {
                finished.push(outcome);
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn notify_text_observed_maps_outcomes_phases_codes_and_observer()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let stop = tokio_util::sync::CancellationToken::new();
        let shutdown = stop.clone();
        let app = Router::new()
            .route(
                "/v1.0/oauth2/accessToken",
                post(|| async { Json(json!({"accessToken":"fixture"})) }),
            )
            .route(
                "/v1.0/robot/oToMessages/batchSend",
                post(|Json(body): Json<Value>| async move {
                    let peer = body["userIds"][0].as_str().unwrap_or_default().to_string();
                    match peer.as_str() {
                        "ok" => Json(json!({"processQueryKey":"fixture"})),
                        "refused" => {
                            Json(json!({"invalidStaffIdList":["u"],"processQueryKey":"fixture"}))
                        }
                        "coded" => Json(json!({"code":42,"processQueryKey":"fixture"})),
                        _ => Json(json!({})),
                    }
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
        });
        let config = DingTalkConfig::new("robot".into(), "local".into())
            .with_api_domain(format!("http://{addr}"));

        let observer = Arc::new(CountingObserver::default());
        let accepted = config
            .notify_text_observed("ok", false, "早报", Some(observer.clone()))
            .await;
        assert_eq!(accepted.outcome, OutboundSendOutcome::Accepted);
        assert_eq!(accepted.phase, SendPhase::Response);
        // processQueryKey is not a platform message id.
        assert_eq!(accepted.platform_message_id, None);
        assert_eq!(observer.started.load(Ordering::SeqCst), 1);
        assert_eq!(observer.before_network.load(Ordering::SeqCst), 1);
        assert_eq!(
            observer.finished.lock().ok().map(|items| items.clone()),
            Some(vec![OutboundSendOutcome::Accepted])
        );

        let refused = config
            .notify_text_observed("refused", false, "早报", None)
            .await;
        assert_eq!(refused.outcome, OutboundSendOutcome::Rejected);
        assert_eq!(refused.phase, SendPhase::Response);
        assert_eq!(refused.platform_code, None);

        let coded = config
            .notify_text_observed("coded", false, "早报", None)
            .await;
        assert_eq!(coded.outcome, OutboundSendOutcome::Rejected);
        assert_eq!(coded.platform_code.as_deref(), Some("42"));

        let missing = config
            .notify_text_observed("missing", false, "早报", None)
            .await;
        assert_eq!(missing.outcome, OutboundSendOutcome::Unknown);
        assert_eq!(missing.phase, SendPhase::Unconfirmed);

        let invalid = config.notify_text_observed("", false, "早报", None).await;
        assert_eq!(invalid.outcome, OutboundSendOutcome::NotSent);
        assert_eq!(invalid.phase, SendPhase::Local);
        assert_eq!(invalid.reason, Some(SafeReason::InvalidMessage));

        // The legacy entry point keeps its three-state shape.
        assert_eq!(
            config.notify_text("ok", false, "早报").await?,
            NotificationReceipt::Accepted
        );

        stop.cancel();
        server.await??;
        Ok(())
    }
}
