//! Feishu Channel Implementation
//!
//! 支持两种模式：
//! - Long Poll（WebSocket 长连接）：无需公网 IP，纯 Rust 实现
//! - Webhook：需要公网 IP，HTTP 事件推送
//!
//! 消息流程：
//! 1. 用户发送消息 → bot 添加 "OK" 表情反应
//! 2. Bot 回复：发送卡片消息
//! 3. Agent 处理消息并返回结果
//! 4. Bot 更新卡片内容
//! 5. Bot 添加 "DONE" 表情反应

use super::super::super::types::*;
use super::super::{DeliveryReceipt, DeliveryRequest, DeliverySender};
use super::api::{
    FEISHU_API_BASE, FEISHU_WS_BASE, LARK_API_BASE, LARK_WS_BASE, TokenManager, add_reaction,
    http_client, patch_card_message, reply_message, send_message_ack,
};
use super::long_poll::WsClient;
use super::webhook;
use async_trait::async_trait;
use echo_core::agent::CancellationToken;
use echo_core::error::{ChannelError, ReactError, Result};
use std::fmt;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

// ── Config ────────────────────────────────────────────────────────────────────

/// 飞书通道模式
#[derive(Clone, Default)]
pub enum FeishuMode {
    /// Webhook 模式：需要公网 IP
    Webhook {
        bind: String,
        path: String,
        verification_token: Option<String>,
        /// 签名密钥（用于 HMAC 签名验证，防止伪造请求）
        signing_key: Option<String>,
    },
    /// 长连接模式：无需公网 IP（默认，推荐）
    #[default]
    LongPoll,
}

impl fmt::Debug for FeishuMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Webhook {
                bind,
                path,
                verification_token,
                signing_key,
            } => formatter
                .debug_struct("Webhook")
                .field("bind", bind)
                .field("path", path)
                .field(
                    "verification_token",
                    &crate::redaction::optional(verification_token.as_ref()),
                )
                .field(
                    "signing_key",
                    &crate::redaction::optional(signing_key.as_ref()),
                )
                .finish(),
            Self::LongPoll => formatter.write_str("LongPoll"),
        }
    }
}

/// 飞书通道配置
#[derive(Clone)]
pub struct FeishuConfig {
    /// 飞书 App ID
    pub app_id: String,
    /// 飞书 App Secret
    pub app_secret: String,
    /// API 基础地址（用于发送消息，带 /open-apis）
    pub api_domain: String,
    /// WebSocket 基础地址（用于获取 endpoint，不带 /open-apis）
    pub ws_domain: String,
    /// 连接模式（默认长连接）
    pub mode: FeishuMode,
}

impl fmt::Debug for FeishuConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FeishuConfig")
            .field("app_id", &self.app_id)
            .field("app_secret", &crate::redaction::REDACTED)
            .field("api_domain", &crate::redaction::url(&self.api_domain))
            .field("ws_domain", &crate::redaction::url(&self.ws_domain))
            .field("mode", &self.mode)
            .finish()
    }
}

impl FeishuConfig {
    /// 创建长连接模式配置（国内版飞书）
    pub fn new_long_poll(app_id: String, app_secret: String) -> Self {
        Self {
            app_id,
            app_secret,
            api_domain: FEISHU_API_BASE.to_string(),
            ws_domain: FEISHU_WS_BASE.to_string(),
            mode: FeishuMode::LongPoll,
        }
    }

    /// 创建长连接模式配置（国际版 Lark）
    pub fn new_long_poll_lark(app_id: String, app_secret: String) -> Self {
        Self {
            app_id,
            app_secret,
            api_domain: LARK_API_BASE.to_string(),
            ws_domain: LARK_WS_BASE.to_string(),
            mode: FeishuMode::LongPoll,
        }
    }

    /// 创建 Webhook 模式配置
    pub fn new_webhook(
        app_id: String,
        app_secret: String,
        bind: String,
        path: String,
        verification_token: Option<String>,
    ) -> Self {
        Self {
            app_id,
            app_secret,
            api_domain: FEISHU_API_BASE.to_string(),
            ws_domain: FEISHU_WS_BASE.to_string(),
            mode: FeishuMode::Webhook {
                bind,
                path,
                verification_token,
                signing_key: None,
            },
        }
    }

    /// 自定义 domain
    pub fn with_domain(mut self, api_domain: String, ws_domain: String) -> Self {
        self.api_domain = api_domain;
        self.ws_domain = ws_domain;
        self
    }

    /// 设置 Webhook 签名密钥
    pub fn with_webhook_signing_key(mut self, key: String) -> Self {
        if let FeishuMode::Webhook {
            ref mut signing_key,
            ..
        } = self.mode
        {
            *signing_key = Some(key);
        }
        self
    }
}

// ── Channel ───────────────────────────────────────────────────────────────────

/// 飞书 IM 通道实现
pub struct FeishuChannel {
    encrypt_key: Option<String>,
    config: FeishuConfig,
    token_manager: Option<Arc<TokenManager>>,
    http: reqwest::Client,
    send_tx: Option<DeliverySender>,
    send_handle: Option<JoinHandle<()>>,
    task_handle: Option<JoinHandle<()>>,
    transport_cancel: CancellationToken,
    transport: TransportStatus,
    shutdown_failed: bool,
    dispatch: Arc<super::super::ChannelDispatchOwner>,
    /// 消息 ID -> (卡片消息 ID, 创建时间)（用于更新运行中的卡片，带 TTL 防泄漏）
    running_cards: Arc<dashmap::DashMap<String, (String, std::time::Instant)>>,
}

impl FeishuChannel {
    /// 启用飞书官方加密事件格式。与旧版自定义 HMAC 验证互斥。
    pub fn with_webhook_encrypt_key(mut self, key: String) -> Result<Self> {
        if !matches!(
            self.config.mode,
            FeishuMode::Webhook {
                signing_key: None,
                ..
            }
        ) || key.trim().is_empty()
        {
            return Err(ReactError::Channel(Box::new(ChannelError::InvalidConfig(
                "Encrypt Key 需要使用飞书回调模式".into(),
            ))));
        }
        self.encrypt_key = Some(key);
        Ok(self)
    }
    pub fn new(config: FeishuConfig) -> Result<Self> {
        if config.app_id.is_empty() || config.app_secret.is_empty() {
            return Err(ReactError::Channel(Box::new(ChannelError::InvalidConfig(
                "Feishu requires app_id and app_secret".to_string(),
            ))));
        }

        Ok(Self {
            config,
            encrypt_key: None,
            token_manager: None,
            http: http_client(),
            send_tx: None,
            send_handle: None,
            task_handle: None,
            transport_cancel: CancellationToken::new(),
            transport: TransportStatus::new(ChannelTransportPhase::Stopped),
            shutdown_failed: false,
            dispatch: Arc::new(super::super::ChannelDispatchOwner::new()),
            running_cards: Arc::new(dashmap::DashMap::new()),
        })
    }

    /// 构建卡片内容（Markdown 格式）
    fn build_card_content(text: &str) -> String {
        let card = serde_json::json!({
            "config": {
                "wide_screen_mode": true,
                "update_multi": true
            },
            "elements": [
                {
                    "tag": "markdown",
                    "content": text
                }
            ]
        });
        card.to_string()
    }
}

#[async_trait]
impl ChannelPlugin for FeishuChannel {
    fn id(&self) -> &str {
        "feishu"
    }

    fn label(&self) -> &str {
        "Feishu"
    }

    fn capabilities(&self) -> &ChannelCapabilities {
        static CAPS: std::sync::OnceLock<ChannelCapabilities> = std::sync::OnceLock::new();
        CAPS.get_or_init(|| ChannelCapabilities {
            chat_types: &[ChatType::Direct, ChatType::Group],
            supports_media: false,
            supports_threads: true,
        })
    }

    async fn start(&mut self, handler: Arc<dyn MessageHandler>) -> Result<()> {
        if self.task_handle.is_some() || self.send_handle.is_some() {
            return Err(ReactError::Channel(Box::new(ChannelError::Other(
                "Feishu channel is already started".to_string(),
            ))));
        }
        self.transport_cancel = CancellationToken::new();
        self.dispatch = Arc::new(super::super::ChannelDispatchOwner::new());
        self.transport = TransportStatus::new(ChannelTransportPhase::Connecting);
        info!("Starting Feishu channel...");

        // 1. 初始化 Token 管理器
        let token_manager = Arc::new(TokenManager::new(
            self.config.app_id.clone(),
            self.config.app_secret.clone(),
            self.config.api_domain.clone(),
        ));
        self.token_manager = Some(token_manager.clone());

        // 验证配置（获取 token）
        if let Err(error) = token_manager.get_token().await {
            self.transport.publish(
                ChannelTransportPhase::Failed,
                None,
                Some(crate::redaction::text_with_secrets(
                    &error.to_string(),
                    [self.config.app_secret.as_str()],
                )),
            );
            return Err(error);
        }

        // 2. 启动消息发送任务
        let (send_tx, mut send_rx) = mpsc::channel::<DeliveryRequest>(256);
        self.send_tx = Some(send_tx.clone());

        let http = self.http.clone();
        let api_domain = self.config.api_domain.clone();
        let token_mgr = token_manager.clone();
        let running_cards = self.running_cards.clone();

        let send_cancel = self.transport_cancel.clone();
        self.send_handle = Some(tokio::spawn(async move {
            loop {
                let request = tokio::select! {
                    biased;
                    _ = send_cancel.cancelled() => { send_rx.close(); None },
                    request = send_rx.recv() => request,
                };
                let Some(request) = request else {
                    break;
                };
                let message = &request.message;
                let result = async {
                    let token = match token_mgr.get_token().await {
                        Ok(token) => token,
                        Err(error) => return DeliveryReceipt::not_sent(Err(error)),
                    };
                    if send_cancel.is_cancelled() {
                        return DeliveryReceipt::stopped();
                    }
                    if let Some(observer) = message.send_observer.as_ref() {
                        match observer.before_network().await {
                            Ok(true) => {}
                            Ok(false) => return DeliveryReceipt::not_sent(Ok(())),
                            Err(error) => return DeliveryReceipt::not_sent(Err(error)),
                        }
                    }

                    send_feishu_message_internal(
                        &http,
                        &api_domain,
                        &token,
                        message.clone(),
                        running_cards.clone(),
                    )
                    .await
                    .unwrap_or_else(|error| DeliveryReceipt::attempted(Err(error)))
                }
                .await;
                super::super::finish_delivery(request, result).await;
            }
            while let Some(request) = send_rx.recv().await {
                super::super::finish_delivery(request, DeliveryReceipt::stopped()).await;
            }
        }));

        // 3. 创建 wrapper handler
        let wrapper_handler = Arc::new(FeishuMessageHandler {
            dispatch: self.dispatch.clone(),
            cancellation: self.transport_cancel.clone(),
            inner: handler,
            send_tx: send_tx.clone(),
            http: self.http.clone(),
            api_domain: self.config.api_domain.clone(),
            token_manager: token_manager.clone(),
        });

        // 4. 根据模式启动不同的消息接收服务
        match &self.config.mode {
            FeishuMode::LongPoll => {
                let config = super::long_poll::WsClientConfig::new(
                    self.config.app_id.clone(),
                    self.config.app_secret.clone(),
                    self.config.ws_domain.clone(),
                );

                let transport = self.transport.clone();
                let cancellation = self.transport_cancel.clone();
                let secret = self.config.app_secret.clone();
                let task_handle = tokio::spawn(async move {
                    let mut observation = transport.task_guard();
                    let mut client = WsClient::new(config);
                    // WsClient::run() 内部已有完整的重连逻辑，无需外层 loop
                    if let Err(e) = client
                        .run_observed(wrapper_handler.clone(), transport.clone(), cancellation)
                        .await
                    {
                        transport.publish(
                            ChannelTransportPhase::Failed,
                            None,
                            Some(crate::redaction::text_with_secrets(
                                &e.to_string(),
                                [secret.as_str()],
                            )),
                        );
                        warn!(
                            "Feishu WebSocket: fatal error: {}",
                            crate::redaction::text_with_secrets(&e.to_string(), [secret.as_str()])
                        );
                    }
                    observation.finish();
                });
                self.task_handle = Some(task_handle);
                info!("Feishu channel started (long poll mode)");
            }
            FeishuMode::Webhook {
                bind,
                path,
                verification_token,
                signing_key,
            } => {
                let bind_addr = bind.clone();
                let webhook_path = path.clone();
                let token = verification_token.clone();
                let skey = webhook::Keys {
                    signing: signing_key.clone(),
                    encrypt: self.encrypt_key.clone(),
                };

                let transport = self.transport.clone();
                let cancellation = self.transport_cancel.clone();
                let secret = self.config.app_secret.clone();
                let task_handle = tokio::spawn(async move {
                    let mut observation = transport.task_guard();
                    if let Err(e) = webhook::serve_events(
                        bind_addr,
                        webhook_path,
                        wrapper_handler,
                        token,
                        skey,
                        transport.clone(),
                        cancellation,
                    )
                    .await
                    {
                        transport.publish(
                            ChannelTransportPhase::Failed,
                            None,
                            Some(crate::redaction::text_with_secrets(
                                &e.to_string(),
                                [secret.as_str()],
                            )),
                        );
                        warn!(
                            "Feishu webhook server error: {}",
                            crate::redaction::text_with_secrets(&e.to_string(), [secret.as_str()])
                        );
                    }
                    observation.finish();
                });
                self.task_handle = Some(task_handle);
                info!("Feishu channel started (webhook on {})", bind);
            }
        }

        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        info!("Stopping Feishu channel...");

        self.dispatch.close_admission().await;
        self.transport_cancel.cancel();
        // Retain join ownership until the actual original task completes, even
        // if the caller drops this stop future and retries later.
        if let Some(handle) = self.task_handle.as_mut() {
            self.shutdown_failed |= handle.await.is_err();
            self.task_handle = None;
        }
        self.shutdown_failed |= self.dispatch.join().await.is_err();
        self.send_tx = None;
        if let Some(handle) = self.send_handle.as_mut() {
            self.shutdown_failed |= handle.await.is_err();
            self.send_handle = None;
        }
        self.token_manager = None;
        if std::mem::take(&mut self.shutdown_failed) {
            self.transport.publish(
                ChannelTransportPhase::Failed,
                None,
                Some("Feishu transport task failed during shutdown".into()),
            );
            return Err(ReactError::Channel(Box::new(
                ChannelError::ConnectionError(
                    "Feishu transport task failed during shutdown".into(),
                ),
            )));
        }
        self.transport
            .publish(ChannelTransportPhase::Stopped, None, None);
        info!("Feishu channel stopped");
        Ok(())
    }

    async fn send(&self, msg: OutboundMessage) -> Result<()> {
        let permit = msg.begin_delivery()?;
        let send_tx = self.send_tx.as_ref().ok_or_else(|| {
            ReactError::Channel(Box::new(ChannelError::SendError(
                "Feishu channel not started".into(),
            )))
        })?;
        super::super::deliver_admitted(send_tx, msg, permit).await
    }

    /// 同一发送队列保留飞书主动消息确认的消息 ID 或明确拒绝码。
    async fn send_recorded(&self, msg: OutboundMessage) -> OutboundReceipt {
        let permit = match msg.begin_delivery() {
            Ok(permit) => permit,
            Err(_) => {
                return OutboundReceipt::not_sent(SendPhase::Local, SafeReason::InvalidMessage);
            }
        };
        let Some(send_tx) = self.send_tx.as_ref() else {
            return OutboundReceipt::not_sent(SendPhase::Local, SafeReason::ChannelStopped);
        };
        super::super::deliver_admitted_receipt(send_tx, msg, permit).await
    }

    fn transport_status(&self) -> Option<tokio::sync::watch::Receiver<ChannelTransportSnapshot>> {
        Some(self.transport.subscribe())
    }

    async fn health_check(&self) -> Result<()> {
        if self.task_handle.as_ref().is_some_and(|h| h.is_finished()) {
            return Err(ReactError::Channel(Box::new(
                ChannelError::ConnectionError("Feishu channel task has terminated".to_string()),
            )));
        }
        if let Some(ref tm) = self.token_manager {
            tm.get_token().await?;
        }
        Ok(())
    }
}

/// 内部发送消息函数
async fn send_feishu_message_internal(
    http: &reqwest::Client,
    api_domain: &str,
    token: &str,
    msg: OutboundMessage,
    running_cards: Arc<dashmap::DashMap<String, (String, std::time::Instant)>>,
) -> Result<DeliveryReceipt> {
    let receive_id_type = match msg.chat_type {
        ChatType::Direct => "open_id",
        ChatType::Group => "chat_id",
    };

    let card_content = FeishuChannel::build_card_content(&msg.text);

    // 清理超过 1 小时的过期卡片缓存
    let card_ttl = std::time::Duration::from_secs(3600);
    running_cards.retain(|_, (_, created)| created.elapsed() < card_ttl);

    // 检查是否有回复目标（thread_ts）
    if let Some(ref reply_to) = msg.reply_to {
        // 检查是否有运行中的卡片
        if let Some(entry) = running_cards.get(reply_to) {
            let (card_id, _) = entry.value();
            patch_card_message(http, api_domain, token, card_id, &card_content).await?;
            debug!("Feishu: updated card {} for reply_to {}", card_id, reply_to);
        } else {
            // 发送新的卡片回复
            let card_msg_id = reply_message(
                http,
                api_domain,
                token,
                reply_to,
                "interactive",
                &card_content,
            )
            .await?;
            running_cards.insert(reply_to.clone(), (card_msg_id, std::time::Instant::now()));
            debug!("Feishu: sent card reply to {}", reply_to);
        }
        Ok(DeliveryReceipt::attempted(Ok(())))
    } else {
        let ack = send_message_ack(
            http,
            api_domain,
            token,
            &msg.to,
            receive_id_type,
            "interactive",
            &card_content,
        )
        .await?;
        Ok(match ack.result {
            Ok(id) => DeliveryReceipt {
                platform_message_id: (!id.trim().is_empty()).then_some(id),
                ..DeliveryReceipt::attempted(Ok(()))
            },
            Err(error) => DeliveryReceipt {
                outcome: OutboundSendOutcome::Rejected,
                platform_code: ack.rejection_code.map(|code| code.to_string()),
                ..DeliveryReceipt::attempted(Err(error))
            },
        })
    }
}

/// Wrapper Handler：处理消息并自动发送回复
struct FeishuMessageHandler {
    dispatch: Arc<super::super::ChannelDispatchOwner>,
    cancellation: CancellationToken,
    inner: Arc<dyn MessageHandler>,
    send_tx: DeliverySender,
    http: reqwest::Client,
    api_domain: String,
    token_manager: Arc<TokenManager>,
}

#[async_trait]
impl MessageHandler for FeishuMessageHandler {
    async fn handle(&self, msg: InboundMessage) -> Result<OutboundMessage> {
        // 先添加 OK 表情反应
        let token = self.token_manager.get_token().await?;
        if let Err(e) =
            add_reaction(&self.http, &self.api_domain, &token, &msg.message_id, "OK").await
        {
            warn!(
                "Feishu: failed to add OK reaction: {}",
                crate::redaction::text(&e.to_string())
            );
        }

        // 消费 inner 的流式分段,逐 chunk 经 send_tx 投递(真流式);返回空 text 占位
        // (gateway 会再调 reply,reply 对空 text no-op 防双发,见 super::reply_with_empty_guard)。
        self.dispatch
            .dispatch(
                self.inner.clone(),
                self.send_tx.clone(),
                msg,
                self.cancellation.child_token(),
            )
            .await
    }

    async fn reply(&self, msg: OutboundMessage) -> Result<()> {
        super::super::reply_with_empty_guard(&self.send_tx, msg).await
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;
    use crate::channels::types::ChannelDeliveryFence;

    #[tokio::test]
    async fn proactive_card_preserves_business_ack_and_never_invents_one()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (kind, body, outcome, message_id, code) in [
            (
                ChatType::Direct,
                r#"{"code":0,"data":{"message_id":"real-id"}}"#,
                OutboundSendOutcome::Accepted,
                Some("real-id"),
                None,
            ),
            (
                ChatType::Group,
                r#"{"code":0}"#,
                OutboundSendOutcome::Accepted,
                None,
                None,
            ),
            (
                ChatType::Group,
                r#"{"code":123,"msg":"rejected"}"#,
                OutboundSendOutcome::Rejected,
                None,
                Some("123"),
            ),
            (
                ChatType::Direct,
                r#"{}"#,
                OutboundSendOutcome::Unknown,
                None,
                None,
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let domain = format!("http://{}", listener.local_addr()?);
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await?;
                let mut request = Vec::new();
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    if stream.read_buf(&mut request).await? == 0 {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).await?;
                Ok::<_, std::io::Error>(String::from_utf8_lossy(&request).to_string())
            });
            let target = if kind == ChatType::Direct {
                "open_id"
            } else {
                "chat_id"
            };
            let ack = send_feishu_message_internal(
                &reqwest::Client::builder().no_proxy().build()?,
                &domain,
                "fixture",
                OutboundMessage::new("feishu", "peer", kind, "notice"),
                Default::default(),
            )
            .await
            .unwrap_or_else(|err| DeliveryReceipt::attempted(Err(err)))
            .into_outbound_receipt();
            assert!(
                server
                    .await??
                    .contains(&format!("receive_id_type={target}"))
            );
            assert_eq!(ack.outcome, outcome);
            assert_eq!(ack.platform_message_id.as_deref(), message_id);
            assert_eq!(ack.platform_code.as_deref(), code);
        }
        Ok(())
    }

    #[tokio::test]
    async fn stopped_health_is_not_readiness_and_dropping_observer_has_no_side_effect() -> Result<()>
    {
        let mut channel = FeishuChannel::new(FeishuConfig::new_long_poll(
            "fixture-app".into(),
            "fixture-secret".into(),
        ))?;
        let receiver = channel
            .transport_status()
            .ok_or_else(|| ReactError::Other("missing built-in observation".into()))?;
        assert_eq!(receiver.borrow().phase, ChannelTransportPhase::Stopped);
        drop(receiver);
        channel.health_check().await?;
        assert_eq!(
            channel
                .transport_status()
                .ok_or_else(|| ReactError::Other("missing observation".into()))?
                .borrow()
                .phase,
            ChannelTransportPhase::Stopped
        );
        channel.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_stop_waiter_retains_the_original_transport_join()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut channel = FeishuChannel::new(FeishuConfig::new_long_poll(
            "fixture-app".into(),
            "fixture-secret".into(),
        ))?;
        let release = Arc::new(tokio::sync::Notify::new());
        let task_release = release.clone();
        channel.task_handle = Some(tokio::spawn(async move {
            task_release.notified().await;
        }));
        let sender_release = Arc::new(tokio::sync::Notify::new());
        let sending = sender_release.clone();
        channel.send_handle = Some(tokio::spawn(async move {
            sending.notified().await;
        }));
        let cancellation = channel.transport_cancel.clone();
        let channel = Arc::new(tokio::sync::Mutex::new(channel));
        let stopping = channel.clone();
        let stop = tokio::spawn(async move { stopping.lock().await.stop().await });
        tokio::time::timeout(std::time::Duration::from_secs(2), cancellation.cancelled()).await?;
        stop.abort();
        let stopped_waiter = stop.await;
        assert!(stopped_waiter.is_err());
        assert!(channel.lock().await.task_handle.is_some());
        assert!(
            channel
                .lock()
                .await
                .send_handle
                .as_ref()
                .is_some_and(|task| !task.is_finished())
        );
        release.notify_one();
        sender_release.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            channel.lock().await.stop(),
        )
        .await??;
        let locked = channel.lock().await;
        assert!(locked.task_handle.is_none());
        assert_eq!(
            locked.transport.subscribe().borrow().phase,
            ChannelTransportPhase::Stopped
        );
        Ok(())
    }

    #[tokio::test]
    async fn completed_abnormal_join_is_removed_and_stop_retry_does_not_repoll_it() -> Result<()> {
        let mut channel = FeishuChannel::new(FeishuConfig::new_long_poll(
            "fixture-app".into(),
            "fixture-secret".into(),
        ))?;
        let task = tokio::spawn(std::future::pending::<()>());
        task.abort();
        channel.task_handle = Some(task);
        assert!(channel.stop().await.is_err());
        assert!(channel.task_handle.is_none());
        assert_eq!(
            channel.transport.subscribe().borrow().phase,
            ChannelTransportPhase::Failed
        );
        // This second physical stop has no old JoinHandle to poll again.
        channel.stop().await?;
        assert_eq!(
            channel.transport.subscribe().borrow().phase,
            ChannelTransportPhase::Stopped
        );
        Ok(())
    }

    struct GatedWebhookHandler {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        completed: Arc<std::sync::atomic::AtomicBool>,
        closes: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl MessageHandler for GatedWebhookHandler {
        async fn handle(&self, _message: InboundMessage) -> Result<OutboundMessage> {
            Err(ReactError::Other(
                "fixture uses the production streaming wrapper".into(),
            ))
        }
        async fn handle_stream<'a>(
            &'a self,
            _message: InboundMessage,
        ) -> Result<futures::stream::BoxStream<'a, Result<OutboundMessage>>> {
            self.entered.notify_one();
            self.release.notified().await;
            self.completed
                .store(true, std::sync::atomic::Ordering::Release);
            // Do not send an IM reply from this fixture. The real webhook
            // wrapper still executes its original handle/reply/HTTP receipt.
            Ok(Box::pin(futures::stream::empty()))
        }
        async fn reply(&self, _message: OutboundMessage) -> Result<()> {
            Ok(())
        }
        async fn close(&self) -> Result<()> {
            if !self.completed.load(std::sync::atomic::Ordering::Acquire) {
                return Err(ReactError::Other(
                    "handler closed before its admitted HTTP request settled".into(),
                ));
            }
            self.closes
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            Ok(())
        }
    }

    #[tokio::test]
    async fn webhook_stop_waiter_cancellation_preserves_pending_request_join_and_original_handler_close()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::channels::ChannelManager;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::Duration;
        use tokio::sync::Notify;
        use tokio::time::timeout;
        let token_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let token_address = token_listener.local_addr()?;
        let token_shutdown = CancellationToken::new();
        let token_cancel = token_shutdown.clone();
        // Only this loopback fixture receives token/reaction API requests.
        let api = axum::Router::new().fallback(|| async {
            axum::Json(
                serde_json::json!({"code":0,"tenant_access_token":"fixture-token","expire":7200}),
            )
        });
        let token_server = tokio::spawn(async move {
            axum::serve(token_listener, api)
                .with_graceful_shutdown(token_cancel.cancelled_owned())
                .await
        });
        let reserved = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let webhook_address = reserved.local_addr()?;
        drop(reserved);
        let config = FeishuConfig::new_webhook(
            "fixture-app".into(),
            "fixture-secret".into(),
            webhook_address.to_string(),
            "/events/:tenant".into(),
            None,
        )
        .with_domain(
            format!("http://{token_address}"),
            format!("http://{token_address}"),
        );
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let completed = Arc::new(AtomicBool::new(false));
        let closes = Arc::new(AtomicUsize::new(0));
        let plugin = FeishuChannel::new(config)?;
        // Observe the exact source installed by start through the same handle.
        let mut manager = ChannelManager::new();
        manager.register(Box::new(plugin))?;
        let channel = manager.get_owned("feishu").ok_or("missing Feishu entry")?;
        channel
            .start(Arc::new(GatedWebhookHandler {
                entered: entered.clone(),
                release: release.clone(),
                completed: completed.clone(),
                closes: closes.clone(),
            }))
            .await?;
        let observation = channel.transport_status().await;
        let mut receiver = observation
            .receiver
            .ok_or("missing Feishu transport source")?;
        timeout(Duration::from_secs(2), async {
            loop {
                if receiver.borrow().phase != ChannelTransportPhase::Connecting {
                    break;
                }
                receiver.changed().await?;
            }
            Ok::<_, tokio::sync::watch::error::RecvError>(())
        })
        .await??;
        assert_eq!(
            receiver.borrow().evidence,
            Some(ChannelTransportEvidence::LocalWebhookListener)
        );
        let request = tokio::spawn(async move {
            reqwest::Client::new().post(format!("http://{webhook_address}/events/fixture"))
                .json(&serde_json::json!({"header":{"event_type":"im.message.receive_v1"},
                    "event":{"sender":{"sender_id":{"open_id":"fixture-sender"}},"message":{
                        "message_id":"fixture-message","message_type":"text","chat_id":"fixture-chat",
                        "chat_type":"p2p","content":"{\"text\":\"pending\"}"}}}))
                .send().await
        });
        timeout(Duration::from_secs(2), entered.notified()).await?;
        let mut stopping = channel.stop();
        // Poll the real stop future through transport cancellation into its
        // pending join, rather than inferring that boundary from a sleep.
        assert!(futures::poll!(stopping.as_mut()).is_pending());
        assert_eq!(closes.load(Ordering::Acquire), 0);
        assert!(!completed.load(Ordering::Acquire));
        drop(stopping);
        // Original handler and the saved transport JoinHandle must still own
        // the pending request after the observer/stop waiter disappears.
        let snapshot = channel.management_snapshot().await;
        assert!(snapshot.handler_attached);
        assert!(!snapshot.shutdown_settled);
        assert_eq!(closes.load(Ordering::Acquire), 0);
        // Retry before releasing the request: a lost handle would let this
        // advance into an early handler close instead of the original join.
        let mut retry = channel.stop();
        assert!(futures::poll!(retry.as_mut()).is_pending());
        // Allow scheduled cancellation/join work to progress while admission is
        // already proven and the HTTP handler is still gated. A discarded old
        // join must not let retry reach close during this bounded observation.
        assert!(
            timeout(Duration::from_millis(25), retry.as_mut())
                .await
                .is_err()
        );
        assert_eq!(closes.load(Ordering::Acquire), 0);
        assert!(!completed.load(Ordering::Acquire));
        release.notify_one();
        let response = timeout(Duration::from_secs(2), request).await???;
        assert!(response.status().is_success());
        timeout(Duration::from_secs(2), retry).await??;
        let settled = channel.management_snapshot().await;
        assert!(settled.shutdown_settled);
        assert!(!settled.handler_attached);
        assert_eq!(settled.transport.phase, ChannelTransportPhase::Stopped);
        assert!(completed.load(Ordering::Acquire));
        assert_eq!(closes.load(Ordering::Acquire), 1);
        token_shutdown.cancel();
        timeout(Duration::from_secs(2), token_server).await???;
        Ok(())
    }

    #[test]
    fn debug_does_not_expose_webhook_credentials() {
        let config = FeishuConfig::new_webhook(
            "app-id".to_string(),
            "feishu-app-secret".to_string(),
            "127.0.0.1:8080".to_string(),
            "/events".to_string(),
            Some("verification-secret".to_string()),
        )
        .with_webhook_signing_key("signing-secret".to_string())
        .with_domain(
            "https://example.invalid/open-apis?token=api-domain-secret".to_string(),
            "https://example.invalid?ticket=ws-domain-secret".to_string(),
        );

        let debug = format!("{config:?}");
        assert!(debug.contains("app-id"));
        assert!(
            !debug.contains("feishu-app-secret"),
            "debug leaked app secret: {debug}"
        );
        assert!(
            !debug.contains("verification-secret"),
            "debug leaked verification token: {debug}"
        );
        assert!(
            !debug.contains("signing-secret"),
            "debug leaked signing key: {debug}"
        );
        for secret in ["api-domain-secret", "ws-domain-secret"] {
            assert!(!debug.contains(secret), "debug leaked URL secret: {debug}");
        }
    }

    #[tokio::test]
    async fn direct_send_rejects_retired_generation_before_channel_state() -> Result<()> {
        let channel = FeishuChannel::new(FeishuConfig::new_long_poll(
            "app-id".to_string(),
            "app-secret".to_string(),
        ))?;
        let fence = ChannelDeliveryFence::new("retired-feishu".to_string());
        fence.retire();
        let result = channel
            .send(
                OutboundMessage::new("feishu", "recipient", ChatType::Direct, "stale")
                    .with_delivery_fence(fence),
            )
            .await;
        if !matches!(
            result,
            Err(ReactError::Channel(ref error))
                if matches!(
                    error.as_ref(),
                    ChannelError::StaleDelivery { incarnation_id }
                        if incarnation_id == "retired-feishu"
                )
        ) {
            return Err(ReactError::Other(
                "Feishu direct send did not reject the retired generation first".to_string(),
            ));
        }
        Ok(())
    }
}
