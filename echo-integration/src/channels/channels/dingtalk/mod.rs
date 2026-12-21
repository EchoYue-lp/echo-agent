//! 钉钉机器人 Stream 长连接渠道。
//!
//! 本机主动发起 WebSocket 连接，不需要公网回调地址；只接收机器人单聊和群内
//! @ 机器人的文字消息，并通过钉钉随消息下发的 sessionWebhook 回复。主动
//! 通知使用独立的应用授权接口，详见 DingTalkConfig::notify_text。

use super::super::types::*;
use super::{DeliveryReceipt, DeliveryRequest, DeliverySender};
use crate::redaction;
use async_trait::async_trait;
use echo_core::error::{ChannelError, ReactError, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::info;

mod api;
mod notification;
pub use notification::NotificationReceipt;
mod stream;
mod webhook;

#[cfg(any(test, feature = "channel-test-support"))]
#[doc(hidden)]
pub mod test_support;

const DEDUP_TTL: Duration = Duration::from_secs(300);
const DEDUP_CAPACITY: usize = 4096;
const ROUTE_CAPACITY: usize = 1024;
const ROUTE_EXPIRY_MARGIN_MS: i64 = 5_000;

/// 钉钉企业内部应用机器人凭据。Stream 连接通过 clientId / clientSecret 注册。
#[derive(Clone)]
pub struct DingTalkConfig {
    pub client_id: String,
    pub client_secret: String,
    /// 开放平台 API 基址，默认 `https://api.dingtalk.com`。
    pub api_domain: String,
}

impl fmt::Debug for DingTalkConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DingTalkConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &redaction::REDACTED)
            .field("api_domain", &redaction::url(&self.api_domain))
            .finish()
    }
}

impl DingTalkConfig {
    pub fn new(client_id: String, client_secret: String) -> Self {
        Self {
            client_id,
            client_secret,
            api_domain: api::DEFAULT_API_DOMAIN.to_string(),
        }
    }

    /// 指定 HTTPS API 基址。专有网关可返回同源会话 Webhook。
    /// 仅测试构建及 channel-test-support 允许本机回环地址使用 HTTP。
    pub fn with_api_domain(mut self, api_domain: String) -> Self {
        self.api_domain = api_domain;
        self
    }

    fn validate(&self) -> Result<()> {
        if self.client_id.trim().is_empty() || self.client_secret.trim().is_empty() {
            return Err(ReactError::Channel(Box::new(ChannelError::InvalidConfig(
                "DingTalk requires client_id and client_secret".to_string(),
            ))));
        }
        let url = url::Url::parse(&self.api_domain).map_err(|_| {
            ReactError::Channel(Box::new(ChannelError::InvalidConfig(
                "DingTalk api_domain is not a valid URL".to_string(),
            )))
        })?;
        if !(url.scheme() == "https" || local_test_url(&url, "http"))
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ReactError::Channel(Box::new(ChannelError::InvalidConfig(
                "DingTalk requires an HTTPS API base without credentials, query or fragment".into(),
            ))));
        }
        Ok(())
    }

    fn allows_webhook(&self, webhook: &str) -> bool {
        let Ok(url) = url::Url::parse(webhook) else {
            return false;
        };
        if !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.path() != "/robot/sendBySession"
            || !url
                .query_pairs()
                .any(|(key, value)| key == "session" && !value.trim().is_empty())
        {
            return false;
        }
        // 不允许回调自行指定回复的接收服务。专有网关必须由宿主显式配置。
        let official = url.scheme() == "https"
            && url.host_str() == Some("oapi.dingtalk.com")
            && url.port().is_none();
        official
            || url::Url::parse(&self.api_domain).is_ok_and(|base| base.origin() == url.origin())
    }
}

fn local_test_url(url: &url::Url, scheme: &str) -> bool {
    cfg!(any(test, feature = "channel-test-support"))
        && url.scheme() == scheme
        && url.host_str().is_some_and(|host| {
            host.parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| i64::try_from(value.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn integer_field(value: &Value, key: &str) -> Option<i64> {
    match value.get(key)? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// 会话回复地址。sessionWebhook 是短期凭证，只保存在内存里并在同一实例内使用。
#[derive(Clone)]
pub(super) struct Route {
    pub(super) webhook: String,
    pub(super) expires_at_ms: i64,
}

/// 按 conversationId 保存最新会话回复地址，过期、越界与旧代次都不再复用。
#[derive(Default)]
pub(super) struct RouteStore {
    routes: Mutex<HashMap<String, Route>>,
}

impl RouteStore {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Route>> {
        self.routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn retain_live(routes: &mut HashMap<String, Route>, now: i64) {
        routes.retain(|_, route| route.expires_at_ms > now.saturating_add(ROUTE_EXPIRY_MARGIN_MS));
    }

    fn capture(
        &self,
        config: &DingTalkConfig,
        conversation_id: &str,
        webhook: &str,
        expires_at_ms: i64,
    ) -> bool {
        let now = now_ms();
        if expires_at_ms <= now.saturating_add(ROUTE_EXPIRY_MARGIN_MS)
            || !config.allows_webhook(webhook)
        {
            return false;
        }
        let mut routes = self.lock();
        Self::retain_live(&mut routes, now);
        if routes.len() >= ROUTE_CAPACITY
            && !routes.contains_key(conversation_id)
            && let Some(oldest) = routes
                .iter()
                .min_by_key(|(_, route)| route.expires_at_ms)
                .map(|(key, _)| key.clone())
        {
            routes.remove(&oldest);
        }
        routes.insert(
            conversation_id.to_string(),
            Route {
                webhook: webhook.to_string(),
                expires_at_ms,
            },
        );
        true
    }

    pub(super) fn route(&self, conversation_id: &str) -> Option<Route> {
        let now = now_ms();
        let mut routes = self.lock();
        Self::retain_live(&mut routes, now);
        routes.get(conversation_id).cloned()
    }

    /// 只在原实例启动时清空旧代次的临时回复地址。
    pub(super) fn clear(&self) {
        self.lock().clear();
    }
}

/// 以 msgId 拦截平台重复推送（机器人回调通常不重推，但仍保留窗口）。
#[derive(Default)]
pub(super) struct DedupCache {
    seen: Mutex<HashMap<String, Instant>>,
}

impl DedupCache {
    // 同一实例只有一个顺序消费帧的 Stream 任务。在准入成功后再记录，
    // 这样无效路由和明确的准入失败不会吞掉后续的有效回调。
    fn duplicate(&self, message_id: &str) -> bool {
        self.seen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(message_id)
            .is_some_and(|at| at.elapsed() < DEDUP_TTL)
    }

    fn admitted(&self, message_id: String) {
        let now = Instant::now();
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        seen.retain(|_, at| now.duration_since(*at) < DEDUP_TTL);
        while seen.len() >= DEDUP_CAPACITY {
            let Some(oldest) = seen
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if seen.remove(&oldest).is_none() {
                break;
            }
        }
        seen.insert(message_id, now);
    }

    pub(super) fn clear(&self) {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

struct ParsedMessage {
    message: InboundMessage,
    webhook: String,
    expires_at_ms: i64,
}

fn sender_scope(staff_id: Option<&str>, sender_id: Option<&str>) -> Result<String> {
    if let Some(staff) = non_empty(staff_id) {
        let value = format!("staff:{staff}");
        require_sender_id(Some(&value)).map_err(|error| ReactError::Channel(Box::new(error)))?;
        return Ok(value);
    }
    if let Some(sender) = non_empty(sender_id) {
        let value = format!("sender:{sender}");
        require_sender_id(Some(&value)).map_err(|error| ReactError::Channel(Box::new(error)))?;
        return Ok(value);
    }
    Err(ReactError::Channel(Box::new(ChannelError::Other(
        "missing channel message sender_id".to_string(),
    ))))
}

fn rich_text(value: &Value) -> Option<String> {
    let entries = value
        .get("content")
        .and_then(|content| content.get("richText"))
        .and_then(Value::as_array)?;
    let mut parts = Vec::new();
    for entry in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        if let Some(text) = non_empty(object.get("text").and_then(Value::as_str)) {
            parts.push(text.to_string());
            continue;
        }
        if let Some("picture") = object.get("type").and_then(Value::as_str) {
            parts.push("[图片]".to_string());
        }
    }
    let joined = parts.join("\n");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn message_text(payload: &Value) -> Option<String> {
    let msg_type = payload.get("msgtype").and_then(Value::as_str)?;
    let text = match msg_type {
        "text" => payload
            .get("text")
            .and_then(|text| text.get("content"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        "richText" => rich_text(payload),
        "audio" => payload
            .get("content")
            .and_then(|content| content.get("recognition"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        "picture" => Some("[图片]".to_string()),
        "video" => Some("[视频]".to_string()),
        "file" => payload
            .get("content")
            .and_then(|content| content.get("fileName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| format!("[文件] {name}"))
            .or_else(|| Some("[文件]".to_string())),
        _ => None,
    }?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn parse_callback(payload: &Value) -> Result<Option<ParsedMessage>> {
    let Some(msg_type) = payload.get("msgtype").and_then(Value::as_str) else {
        return Ok(None);
    };
    if msg_type == "empty" {
        return Ok(None);
    }
    let chat_type = match payload.get("conversationType").and_then(Value::as_str) {
        Some("1") => ChatType::Direct,
        // 机器人订阅本身只推送群 @。兼容省略可选标志的回调，但不接受明确否定或畸形值。
        Some("2")
            if payload
                .get("isInAtList")
                .is_none_or(|flag| flag.as_bool() == Some(true)) =>
        {
            ChatType::Group
        }
        _ => return Ok(None),
    };
    let Some(text) = message_text(payload) else {
        return Ok(None);
    };
    let Some(conversation_id) = payload.get("conversationId").and_then(Value::as_str) else {
        return Err(ReactError::Channel(Box::new(ChannelError::Other(
            "missing channel message conversation_id".to_string(),
        ))));
    };
    let conversation_id = require_conversation_id(Some(conversation_id))
        .map_err(|error| ReactError::Channel(Box::new(error)))?;
    let sender_id = sender_scope(
        payload.get("senderStaffId").and_then(Value::as_str),
        payload.get("senderId").and_then(Value::as_str),
    )?;
    let message_id = non_empty(payload.get("msgId").and_then(Value::as_str)).ok_or_else(|| {
        ReactError::Channel(Box::new(ChannelError::Other(
            "missing channel message msgId".to_string(),
        )))
    })?;
    let Some(webhook) = non_empty(payload.get("sessionWebhook").and_then(Value::as_str)) else {
        return Ok(None);
    };
    let Some(expires_at_ms) = integer_field(payload, "sessionWebhookExpiredTime") else {
        return Ok(None);
    };
    let timestamp = integer_field(payload, "createAt")
        .and_then(|value| u64::try_from(value / 1000).ok())
        .unwrap_or_else(|| u64::try_from(now_ms() / 1000).unwrap_or(0));
    let mut message = InboundMessage::new(
        "dingtalk",
        sender_id,
        conversation_id,
        chat_type,
        text,
        message_id,
    );
    message.timestamp = timestamp;
    Ok(Some(ParsedMessage {
        message,
        webhook: webhook.to_string(),
        expires_at_ms,
    }))
}

/// 钉钉机器人渠道。一个实例只持有一种入站连接。
pub struct DingTalkChannel {
    webhook: Option<webhook::Webhook>,
    config: DingTalkConfig,
    http: reqwest::Client,
    send_tx: Option<DeliverySender>,
    send_handle: Option<JoinHandle<()>>,
    task_handle: Option<JoinHandle<()>>,
    transport_cancel: CancellationToken,
    transport: TransportStatus,
    shutdown_failed: bool,
    dispatch: Arc<super::ChannelDispatchOwner>,
    routes: Arc<RouteStore>,
    dedup: Arc<DedupCache>,
}

impl DingTalkChannel {
    /// 通过钉钉加密 HTTP 回调接收消息，复用同一条会话回复路径。
    pub fn with_webhook(
        mut self,
        bind: String,
        path: String,
        token: String,
        aes_key: &str,
    ) -> Result<Self> {
        self.webhook = Some(
            webhook::Webhook::new(bind, path, token, aes_key)
                .map_err(|e| ReactError::Channel(Box::new(e)))?,
        );
        Ok(self)
    }
    pub fn new(config: DingTalkConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            webhook: None,
            http: api::http_client()?,
            config,
            send_tx: None,
            send_handle: None,
            task_handle: None,
            transport_cancel: CancellationToken::new(),
            transport: TransportStatus::new(ChannelTransportPhase::Stopped),
            shutdown_failed: false,
            dispatch: Arc::new(super::ChannelDispatchOwner::new()),
            routes: Arc::new(RouteStore::default()),
            dedup: Arc::new(DedupCache::default()),
        })
    }
}

#[async_trait]
impl ChannelPlugin for DingTalkChannel {
    fn id(&self) -> &str {
        "dingtalk"
    }

    fn label(&self) -> &str {
        "DingTalk"
    }

    fn capabilities(&self) -> &ChannelCapabilities {
        static CAPS: std::sync::OnceLock<ChannelCapabilities> = std::sync::OnceLock::new();
        CAPS.get_or_init(|| ChannelCapabilities {
            chat_types: &[ChatType::Direct, ChatType::Group],
            supports_media: false,
            supports_threads: false,
        })
    }

    async fn start(&mut self, handler: Arc<dyn MessageHandler>) -> Result<()> {
        if self.task_handle.is_some() || self.send_handle.is_some() {
            return Err(ReactError::Channel(Box::new(ChannelError::Other(
                "DingTalk channel is already started".to_string(),
            ))));
        }
        self.transport_cancel = CancellationToken::new();
        self.dispatch = Arc::new(super::ChannelDispatchOwner::new());
        self.transport = TransportStatus::new(ChannelTransportPhase::Connecting);
        self.routes.clear();
        self.dedup.clear();
        info!("Starting DingTalk channel...");

        let (send_tx, mut send_rx) = mpsc::channel::<DeliveryRequest>(256);
        self.send_tx = Some(send_tx.clone());
        let http = self.http.clone();
        let routes = self.routes.clone();
        let secret = self.config.client_secret.clone();
        let send_cancel = self.transport_cancel.clone();
        self.send_handle = Some(tokio::spawn(async move {
            loop {
                let request = tokio::select! {
                    biased;
                    _ = send_cancel.cancelled() => { send_rx.close(); None }
                    request = send_rx.recv() => request,
                };
                let Some(request) = request else {
                    break;
                };
                let message = &request.message;
                let result = async {
                    if send_cancel.is_cancelled() {
                        return DeliveryReceipt::stopped();
                    }
                    if message.text.trim().is_empty() {
                        return DeliveryReceipt::not_sent(Ok(()));
                    }
                    if message.text.len() > api::DINGTALK_MAX_MESSAGE_BYTES {
                        return DeliveryReceipt::not_sent(Err(ReactError::Channel(Box::new(
                            ChannelError::SendError(format!(
                                "DingTalk message exceeds {} bytes",
                                api::DINGTALK_MAX_MESSAGE_BYTES
                            )),
                        ))));
                    }
                    let Some(route) = routes.route(&message.to) else {
                        return DeliveryReceipt::not_sent(Err(ReactError::Channel(Box::new(
                            ChannelError::SendError(
                                "DingTalk conversation has no unexpired session webhook".into(),
                            ),
                        ))));
                    };
                    if let Some(observer) = message.send_observer.as_ref() {
                        match observer.before_network().await {
                            Ok(true) => {}
                            Ok(false) => return DeliveryReceipt::not_sent(Ok(())),
                            Err(error) => return DeliveryReceipt::not_sent(Err(error)),
                        }
                    }
                    if send_cancel.is_cancelled() {
                        return DeliveryReceipt::stopped();
                    }
                    let (outcome, result) =
                        api::send_session_webhook(&http, &route, &message.text, &secret).await;
                    DeliveryReceipt {
                        outcome,
                        result,
                        platform_message_id: None,
                        platform_code: None,
                        service_stopped: false,
                    }
                }
                .await;
                super::finish_delivery(request, result).await;
            }
            while let Some(request) = send_rx.recv().await {
                super::finish_delivery(request, DeliveryReceipt::stopped()).await;
            }
        }));

        let wrapper_handler = Arc::new(DingTalkMessageHandler {
            dispatch: self.dispatch.clone(),
            cancellation: self.transport_cancel.clone(),
            inner: handler,
            send_tx: send_tx.clone(),
        });

        let config = self.config.clone();
        let transport = self.transport.clone();
        let cancellation = self.transport_cancel.clone();
        let stream_http = self.http.clone();
        let stream_routes = self.routes.clone();
        let stream_dedup = self.dedup.clone();
        let hook = self.webhook.clone();
        let stream_task = tokio::spawn(async move {
            let mut observation = transport.task_guard();
            if let Some(hook) = hook {
                webhook::run(
                    hook,
                    config,
                    stream_routes,
                    wrapper_handler,
                    transport,
                    cancellation,
                )
                .await;
                observation.finish();
                return;
            }
            stream::run(
                config,
                stream_http,
                stream_routes,
                stream_dedup,
                wrapper_handler,
                transport.clone(),
                cancellation,
            )
            .await;
            observation.finish();
        });
        self.task_handle = Some(stream_task);
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        info!("Stopping DingTalk channel...");
        self.dispatch.close_admission().await;
        self.transport_cancel.cancel();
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
        self.routes.clear();
        self.dedup.clear();
        if std::mem::take(&mut self.shutdown_failed) {
            self.transport.publish(
                ChannelTransportPhase::Failed,
                None,
                Some("DingTalk transport task failed during shutdown".into()),
            );
            return Err(ReactError::Channel(Box::new(
                ChannelError::ConnectionError(
                    "DingTalk transport task failed during shutdown".into(),
                ),
            )));
        }
        self.transport
            .publish(ChannelTransportPhase::Stopped, None, None);
        info!("DingTalk channel stopped");
        Ok(())
    }

    async fn send(&self, msg: OutboundMessage) -> Result<()> {
        let permit = msg.begin_delivery()?;
        let send_tx = self.send_tx.as_ref().ok_or_else(|| {
            ReactError::Channel(Box::new(ChannelError::SendError(
                "DingTalk channel not started".into(),
            )))
        })?;
        super::deliver_admitted(send_tx, msg, permit).await
    }

    fn transport_status(&self) -> Option<tokio::sync::watch::Receiver<ChannelTransportSnapshot>> {
        Some(self.transport.subscribe())
    }

    async fn health_check(&self) -> Result<()> {
        if self
            .task_handle
            .as_ref()
            .is_some_and(|task| task.is_finished())
        {
            return Err(ReactError::Channel(Box::new(
                ChannelError::ConnectionError("DingTalk channel task has terminated".to_string()),
            )));
        }
        Ok(())
    }
}

/// 入口前转发：消费原 handler 的流式分段并通过原发送队列逐段投递。
struct DingTalkMessageHandler {
    dispatch: Arc<super::ChannelDispatchOwner>,
    cancellation: CancellationToken,
    inner: Arc<dyn MessageHandler>,
    send_tx: DeliverySender,
}

#[async_trait]
impl MessageHandler for DingTalkMessageHandler {
    async fn handle(&self, msg: InboundMessage) -> Result<OutboundMessage> {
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
        super::reply_with_empty_guard(&self.send_tx, msg).await
    }
}

#[cfg(test)]
mod tests;
