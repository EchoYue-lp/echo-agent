//! 企业微信智能机器人。单个机器人只有一个连接所有者，普通断网允许重连，
//! 被替换或认证失败则等待用户操作。仅在收到匹配的成功回执后确认投递。
use super::super::types::*;
use async_trait::async_trait;
use echo_core::{
    error::Result,
    memory::store::{Store, StoreCompareAndPutOutcome},
};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::{Instant, timeout},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};
use tokio_util::sync::CancellationToken;

pub mod auth;
pub mod bot_qr;
mod reply;
#[cfg(test)]
mod tests;
mod transport;

#[cfg(feature = "channel-test-support")]
#[doc(hidden)]
pub mod test_support {
    pub use tokio_tungstenite::{accept_async, tungstenite::Message};
}

const ENDPOINT: &str = "wss://openws.work.weixin.qq.com";
const WAIT: Duration = Duration::from_secs(10);
fn error(message: &str) -> ReactError {
    ReactError::Channel(Box::new(ChannelError::Other(message.into())))
}
fn valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && !id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        && id != "unknown"
}

/// 由宿主显式选择。名单模式下空名单始终拒绝，不把通配符当作平台身份。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WecomAccess {
    All,
    DirectOnly,
    Allowlist,
}

/// 机器人身份、会话范围与原始平台 ID。
#[derive(Clone)]
pub struct WecomConfig {
    pub bot_id: String,
    pub secret: String,
    pub generation: String,
    pub access: WecomAccess,
    pub users: Vec<String>,
    pub groups: Vec<String>,
    pub direct: bool,
}
impl WecomConfig {
    pub fn validate(&self) -> Result<()> {
        if !valid(&self.bot_id)
            || !valid(&self.secret)
            || !valid(&self.generation)
            || self
                .users
                .iter()
                .chain(self.groups.iter())
                .any(|id| !valid(id))
        {
            return Err(error("企业微信 Bot ID、密钥或成员与群 ID 无效"));
        }
        Ok(())
    }
    pub fn allows(&self, kind: ChatType, peer: &str) -> bool {
        if !valid(peer) {
            return false;
        }
        match self.access {
            WecomAccess::All => true,
            WecomAccess::DirectOnly => kind == ChatType::Direct,
            WecomAccess::Allowlist => match kind {
                ChatType::Direct => self.direct && self.users.iter().any(|id| id == peer),
                ChatType::Group => {
                    !self.users.is_empty() && self.groups.iter().any(|id| id == peer)
                }
            },
        }
    }
    fn admits(&self, kind: ChatType, peer: &str, user: &str) -> bool {
        self.allows(kind, peer)
            && match kind {
                ChatType::Direct => user == peer,
                ChatType::Group => {
                    self.access != WecomAccess::Allowlist || self.users.iter().any(|id| id == user)
                }
            }
    }
    fn namespace(&self) -> [&str; 3] {
        ["wecom-session-v1", &self.bot_id, &self.generation]
    }
}

/// 机器人、会话类型与平台目标必须同时匹配，避免切换账号后复用同名会话。
pub fn target(bot_id: &str, kind: ChatType, peer: &str) -> String {
    json!(["wecom", bot_id, kind.to_string(), peer]).to_string()
}

#[derive(Clone)]
struct Destination {
    kind: ChatType,
    peer: String,
}
impl Destination {
    fn key(&self, config: &WecomConfig) -> String {
        target(&config.bot_id, self.kind, &self.peer)
    }
}

struct Callback {
    req: String,
    message: InboundMessage,
    destination: Destination,
}

fn field<'a>(value: &'a Value, path: &str) -> Option<&'a str> {
    value.pointer(path)?.as_str().filter(|s| valid(s))
}
fn parse(config: &WecomConfig, frame: &Value) -> Option<Callback> {
    let body = frame.get("body")?;
    if frame.get("cmd")? != "aibot_msg_callback"
        || body.get("msgtype")? != "text"
        || body.get("compat_info").is_some()
        || field(body, "/aibotid")? != config.bot_id
    {
        return None;
    }
    let user = field(body, "/from/userid")?;
    let mut text = body.pointer("/text/content")?.as_str()?.trim();
    let (kind, peer) = match field(body, "/chattype")? {
        "single" => (ChatType::Direct, user),
        "group" => {
            // 企微仅回调群内 @ 机器人。部分客户端保留开头的 @名称。
            if text.starts_with('@') {
                text = text.split_once(char::is_whitespace)?.1.trim_start();
            }
            (ChatType::Group, field(body, "/chatid")?)
        }
        _ => return None,
    };
    if text.is_empty() {
        return None;
    }
    Some(Callback {
        req: field(frame, "/headers/req_id")?.to_owned(),
        message: InboundMessage::new(
            "wecom",
            user,
            target(&config.bot_id, kind, peer),
            kind,
            text,
            field(body, "/msgid")?,
        ),
        destination: Destination {
            kind,
            peer: peer.to_owned(),
        },
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendResult {
    NotSent,
    Accepted,
    Rejected(i64),
    Unknown,
}

struct Request {
    req: String,
    body: Value,
    receipt: oneshot::Sender<SendResult>,
}

type Connection = mpsc::Sender<Request>;
type ContactIds = Arc<Mutex<VecDeque<(String, Option<String>)>>>;
type Rates = Arc<Mutex<HashMap<String, VecDeque<Instant>>>>;
/// 只绑定原实例。换凭据或重启不能将旧发送句柄转发给新实例。
#[derive(Clone)]
pub struct WecomSender {
    config: Arc<WecomConfig>,
    store: Arc<dyn Store>,
    live: watch::Receiver<Option<Connection>>,
    rates: Rates,
    cancel: CancellationToken,
    discovered: ContactIds,
}
impl WecomSender {
    pub fn matches(&self, bot: &str, generation: &str) -> bool {
        self.config.bot_id == bot && self.config.generation == generation
    }
    /// 启动恢复与订阅可能并发。仅等待本实例，不尝试替换机器人或重放请求。
    pub async fn wait_connected(&self) -> bool {
        let mut live = self.live.clone();
        tokio::select! {
            _=self.cancel.cancelled()=>false,
            result=timeout(WAIT,live.wait_for(|v|v.as_ref().is_some_and(|tx| !tx.is_closed())))=>matches!(result,Ok(Ok(_))),
        }
    }
    pub async fn discovered(&self) -> Vec<(String, Option<String>)> {
        self.discovered.lock().await.iter().cloned().collect()
    }
    /// 从当前机器人、原凭据代次的交互凭证中恢复最近的可推送会话。
    /// 仅列举协议记录，无需读取消息正文，不把未授权的 discovered 地址当成收件人。
    pub async fn verified_conversations(&self) -> Result<Vec<(ChatType, String, u64)>> {
        let ns = self.config.namespace();
        let mut records = self.store.list(&ns).await?;
        records.sort_by_key(|r| std::cmp::Reverse(r.updated_at));
        Ok(records
            .into_iter()
            .filter_map(|row| {
                if row.value != Value::Bool(true)
                    || !row.namespace.iter().map(String::as_str).eq(ns)
                {
                    return None;
                }
                let [_, _, kind, peer]: [String; 4] = serde_json::from_str(&row.key).ok()?;
                let kind = match kind.as_str() {
                    "direct" => ChatType::Direct,
                    "group" => ChatType::Group,
                    _ => return None,
                };
                if !self.config.allows(kind, &peer)
                    || target(&self.config.bot_id, kind, &peer) != row.key
                {
                    return None;
                }
                Some((kind, peer, row.updated_at))
            })
            .take(512)
            .collect())
    }

    pub async fn interacted(&self, kind: ChatType, peer: &str) -> Result<bool> {
        if !self.config.allows(kind, peer) {
            return Ok(false);
        }
        let key = target(&self.config.bot_id, kind, peer);
        Ok(self
            .store
            .get(&self.config.namespace(), &key)
            .await?
            .is_some())
    }
    async fn admit(&self, cb: &Callback) -> Result<bool> {
        let d = &cb.destination;
        let user = &cb.message.sender_id;
        let observed = (
            user.clone(),
            (d.kind == ChatType::Group).then(|| d.peer.clone()),
        );
        {
            let mut ids = self.discovered.lock().await;
            if !ids.contains(&observed) {
                if ids.len() >= 32 {
                    ids.pop_front();
                }
                ids.push_back(observed);
            }
        }
        if !self.config.admits(d.kind, &d.peer, user) {
            return Ok(false);
        }
        // 凭据轮换不使历史消息重新获得执行资格。控制命令在会话重置和 HITL 前同样排重。
        self.store
            .put(&self.config.namespace(), &d.key(&self.config), json!(true))
            .await?;
        let key = &cb.message.message_id;
        let outcome = self
            .store
            .compare_and_put(
                &["wecom-inbound-v1", &self.config.bot_id],
                key,
                None,
                json!(true),
            )
            .await?;
        Ok(outcome == StoreCompareAndPutOutcome::Applied)
    }
}

pub struct WecomChannel {
    sender: WecomSender,
    live: watch::Sender<Option<Connection>>,
    status: TransportStatus,
    task: Option<JoinHandle<Result<()>>>,
    endpoint: String,
}
impl WecomChannel {
    pub fn new(config: WecomConfig, store: Arc<dyn Store>) -> Result<Self> {
        config.validate()?;
        let (live, rx) = watch::channel(None);
        Ok(Self {
            sender: WecomSender {
                config: Arc::new(config),
                store,
                live: rx,
                rates: Arc::default(),
                cancel: CancellationToken::new(),
                discovered: Arc::default(),
            },
            live,
            status: TransportStatus::new(ChannelTransportPhase::Stopped),
            task: None,
            endpoint: ENDPOINT.into(),
        })
    }
    pub fn sender(&self) -> WecomSender {
        self.sender.clone()
    }
    #[cfg(any(test, feature = "channel-test-support"))]
    pub fn for_local_fixture(mut self, address: std::net::SocketAddr) -> Result<Self> {
        if !address.ip().is_loopback() {
            return Err(error("需要本地测试地址"));
        }
        self.endpoint = format!("ws://{address}");
        Ok(self)
    }
}
impl Drop for WecomChannel {
    fn drop(&mut self) {
        self.sender.cancel.cancel();
    }
}
#[async_trait]
impl ChannelPlugin for WecomChannel {
    fn id(&self) -> &str {
        "wecom"
    }
    fn label(&self) -> &str {
        "企业微信"
    }
    fn capabilities(&self) -> &ChannelCapabilities {
        &ChannelCapabilities {
            chat_types: &[ChatType::Direct, ChatType::Group],
            supports_media: false,
            supports_threads: false,
        }
    }
    fn transport_status(&self) -> Option<watch::Receiver<ChannelTransportSnapshot>> {
        Some(self.status.subscribe())
    }
    async fn start(&mut self, handler: Arc<dyn MessageHandler>) -> Result<()> {
        if self.task.is_some() {
            return Err(error("企业微信实例尚未停止"));
        }
        if self.sender.cancel.is_cancelled() {
            let (tx, rx) = watch::channel(None);
            self.live = tx;
            self.sender.live = rx;
            self.sender.cancel = CancellationToken::new();
        }
        self.status = TransportStatus::new(ChannelTransportPhase::Connecting);
        self.task = Some(tokio::spawn(transport::run(
            self.endpoint.clone(),
            self.sender.clone(),
            self.live.clone(),
            self.status.clone(),
            handler,
        )));
        Ok(())
    }
    async fn stop(&mut self) -> Result<()> {
        self.sender.cancel.cancel();
        if let Some(task) = self.task.as_mut() {
            let result = task.await;
            self.task = None;
            result.map_err(|_| error("企业微信连接任务异常结束"))??;
        }
        self.status
            .publish(ChannelTransportPhase::Stopped, None, None);
        Ok(())
    }
    async fn health_check(&self) -> Result<()> {
        if self
            .sender
            .live
            .borrow()
            .as_ref()
            .is_some_and(|s| !s.is_closed())
        {
            Ok(())
        } else {
            Err(error("企业微信尚未订阅"))
        }
    }
    async fn send(&self, msg: OutboundMessage) -> Result<()> {
        if msg.channel_id != "wecom" || msg.reply_to.is_some() || !msg.attachments.is_empty() {
            return Err(error("企业微信主动推送只接受已绑定会话的文字"));
        }
        let config = &self.sender.config;
        // 开放模式没有预先枚举的收件人，仍须精确匹配原机器人、会话类型与交互记录。
        let [_, _, _, peer]: [String; 4] =
            serde_json::from_str(&msg.to).map_err(|_| error("无效的企业微信会话"))?;
        if target(&config.bot_id, msg.chat_type, &peer) != msg.to
            || !self.sender.interacted(msg.chat_type, &peer).await?
        {
            return Err(error("未授权的企业微信会话"));
        }
        let _permit = msg.begin_delivery()?;
        let observer = msg.send_observer.as_ref();
        if let Some(guard) = observer
            && !guard.started().await?
        {
            return Ok(());
        }
        let result = self
            .sender
            .push_observed(msg.chat_type, &peer, &msg.text, observer)
            .await;
        super::observe_receipt(
            observer,
            result
                .as_ref()
                .copied()
                .unwrap_or(SendResult::NotSent)
                .outcome(),
        )
        .await;
        let result = result?;
        if result == SendResult::Accepted {
            Ok(())
        } else {
            Err(error("企业微信未确认发送"))
        }
    }

    /// Recorded variant of [`Self::send`]: same pre-checks and observed push,
    /// but the original `SendResult` (including `Rejected(code)`) becomes the
    /// public receipt instead of a bare `Result<()>`.
    async fn send_recorded(&self, msg: OutboundMessage) -> OutboundReceipt {
        if msg.channel_id != "wecom" || msg.reply_to.is_some() || !msg.attachments.is_empty() {
            return OutboundReceipt::not_sent(SendPhase::Local, SafeReason::InvalidMessage);
        }
        let config = &self.sender.config;
        // 开放模式没有预先枚举的收件人，仍须精确匹配原机器人、会话类型与交互记录。
        let Ok([_, _, _, peer]) = serde_json::from_str::<[String; 4]>(&msg.to) else {
            return OutboundReceipt::not_sent(SendPhase::Local, SafeReason::InvalidMessage);
        };
        if target(&config.bot_id, msg.chat_type, &peer) != msg.to {
            return OutboundReceipt::not_sent(SendPhase::Local, SafeReason::InvalidMessage);
        }
        if !matches!(self.sender.interacted(msg.chat_type, &peer).await, Ok(true)) {
            return OutboundReceipt::not_sent(SendPhase::Local, SafeReason::InvalidMessage);
        }
        let _permit = match msg.begin_delivery() {
            Ok(permit) => permit,
            Err(_) => {
                return OutboundReceipt::not_sent(SendPhase::Local, SafeReason::InvalidMessage);
            }
        };
        let observer = msg.send_observer.as_ref();
        if let Some(guard) = observer
            && !matches!(guard.started().await, Ok(true))
        {
            return OutboundReceipt::not_sent(
                SendPhase::BeforeNetwork,
                SafeReason::BeforeNetworkDenied,
            );
        }
        let result = self
            .sender
            .push_observed(msg.chat_type, &peer, &msg.text, observer)
            .await;
        let outcome = result.as_ref().copied().unwrap_or(SendResult::NotSent);
        super::observe_receipt(observer, outcome.outcome()).await;
        send_result_receipt(outcome)
    }
}

fn send_result_receipt(result: SendResult) -> OutboundReceipt {
    match result {
        SendResult::NotSent => {
            OutboundReceipt::not_sent(SendPhase::BeforeNetwork, SafeReason::BeforeNetworkDenied)
        }
        SendResult::Accepted => OutboundReceipt::accepted(None),
        SendResult::Rejected(code) => OutboundReceipt::rejected(Some(code.to_string())),
        SendResult::Unknown => OutboundReceipt::unconfirmed(SafeReason::MissingReceipt),
    }
}
