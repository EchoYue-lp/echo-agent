//! 企业内部机器人主动通知。不会读取、延长或回退到临时 sessionWebhook。
use super::{DingTalkConfig, api};
use echo_core::error::{ChannelError, ReactError, Result};
use serde_json::{Value, json};

/// 单个目标的主动投递结果。平台接纳不代表用户已读。
#[derive(Debug, PartialEq, Eq)]
pub enum NotificationReceipt {
    Accepted,
    Rejected,
    Unknown,
}

fn auth_error() -> ReactError {
    ReactError::Channel(Box::new(ChannelError::AuthError(
        "钉钉应用授权失败，请检查应用凭据及机器人权限".into(),
    )))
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
        self.validate()?;
        if peer.trim().is_empty()
            || peer.trim() != peer
            || text.trim().is_empty()
            || text.len() > api::DINGTALK_MAX_MESSAGE_BYTES
        {
            return Err(ReactError::Channel(Box::new(ChannelError::InvalidConfig(
                "钉钉通知目标或正文无效".into(),
            ))));
        }
        let http = api::http_client()?;
        let domain = self.api_domain.trim_end_matches('/');
        let token = http
            .post(format!("{domain}/v1.0/oauth2/accessToken"))
            .json(&json!({"appKey":self.client_id,"appSecret":self.client_secret}))
            .send()
            .await
            .map_err(|_| auth_error())?
            .error_for_status()
            .map_err(|_| auth_error())?
            .json::<Value>()
            .await
            .map_err(|_| auth_error())?;
        let access = token
            .get("accessToken")
            .and_then(Value::as_str)
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(auth_error)?;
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
            .header("x-acs-dingtalk-access-token", access)
            .json(&body)
            .send()
            .await;
        let Ok(reply) = reply else {
            return Ok(NotificationReceipt::Unknown);
        };
        let status = reply.status();
        if status.is_client_error() && status.as_u16() != 408 {
            return Ok(NotificationReceipt::Rejected);
        }
        if !status.is_success() {
            return Ok(NotificationReceipt::Unknown);
        }
        let Ok(value) = reply.json::<Value>().await else {
            return Ok(NotificationReceipt::Unknown);
        };
        Ok(receipt(&value))
    }
}

fn receipt(value: &Value) -> NotificationReceipt {
    for field in [
        "filteredStaffIdList",
        "flowControlledStaffIdList",
        "invalidStaffIdList",
    ] {
        match value.get(field) {
            Some(Value::Array(ids)) if !ids.is_empty() => return NotificationReceipt::Rejected,
            None | Some(Value::Null | Value::Array(_)) => (),
            _ => return NotificationReceipt::Unknown,
        }
    }
    if value
        .get("code")
        .is_some_and(|code| !code.is_null() && code != 0 && code != "0")
    {
        return NotificationReceipt::Rejected;
    }
    if value
        .get("processQueryKey")
        .and_then(Value::as_str)
        .is_some_and(|k| !k.trim().is_empty())
    {
        NotificationReceipt::Accepted
    } else {
        NotificationReceipt::Unknown
    }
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
