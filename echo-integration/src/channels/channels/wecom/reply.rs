use super::*;

impl SendResult {
    pub(super) fn outcome(self) -> OutboundSendOutcome {
        match self {
            SendResult::NotSent => OutboundSendOutcome::NotSent,
            SendResult::Accepted => OutboundSendOutcome::Accepted,
            SendResult::Rejected(_) => OutboundSendOutcome::Rejected,
            SendResult::Unknown => OutboundSendOutcome::Unknown,
        }
    }
}

impl WecomSender {
    // 一个群内所有成员和主动通知共用限额。不能按 Agent 会话独立计算。
    async fn reserve(&self, key: &str, tx: &Connection) -> bool {
        loop {
            let wait = {
                let mut rates = self.rates.lock().await;
                let entries = rates.entry(key.into()).or_default();
                let now = Instant::now();
                while entries
                    .front()
                    .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(3600))
                {
                    entries.pop_front();
                }
                let hour = entries
                    .iter()
                    .rev()
                    .nth(999)
                    .map(|at| *at + Duration::from_secs(3600));
                let minute = entries
                    .iter()
                    .rev()
                    .nth(29)
                    .map(|at| *at + Duration::from_secs(60));
                let Some(wait) = hour.max(minute).filter(|w| *w > now) else {
                    entries.push_back(now);
                    return true;
                };
                wait
            };
            tokio::select! {_=self.cancel.cancelled()=>return false,_=tx.closed()=>return false,_=tokio::time::sleep_until(wait)=>{}}
        }
    }

    async fn request(
        &self,
        tx: &Connection,
        key: &str,
        req: &str,
        frame: Value,
        observer: Option<&Arc<dyn OutboundSendObserver>>,
    ) -> SendResult {
        if !self.reserve(key, tx).await {
            return SendResult::NotSent;
        }
        let slot = tokio::select! {
            _=self.cancel.cancelled()=>return SendResult::NotSent,
            slot=timeout(WAIT,tx.reserve())=>match slot{Ok(Ok(slot))=>slot,_=>return SendResult::NotSent}
        };
        if let Some(observer) = observer
            && !matches!(observer.before_network().await, Ok(true))
        {
            return SendResult::NotSent;
        }
        if self.cancel.is_cancelled() || tx.is_closed() {
            return SendResult::NotSent;
        }
        let (receipt, ack) = oneshot::channel();
        slot.send(Request {
            req: req.into(),
            body: frame,
            receipt,
        });
        ack.await.unwrap_or(SendResult::Unknown)
    }

    pub async fn push(&self, kind: ChatType, peer: &str, text: &str) -> Result<SendResult> {
        self.push_observed(kind, peer, text, None).await
    }

    pub(super) async fn push_observed(
        &self,
        kind: ChatType,
        peer: &str,
        text: &str,
        observer: Option<&Arc<dyn OutboundSendObserver>>,
    ) -> Result<SendResult> {
        if text.trim().is_empty() || text.len() > 20480 || !self.interacted(kind, peer).await? {
            return Ok(SendResult::NotSent);
        }
        let Some(tx) = self.live.borrow().clone() else {
            return Ok(SendResult::NotSent);
        };
        let req = uuid::Uuid::new_v4().to_string();
        let frame = json!({"cmd":"aibot_send_msg","headers":{"req_id":req},"body":{"chatid":peer,"chat_type":if kind==ChatType::Group{2}else{1},"msgtype":"markdown","markdown":{"content":text}}});
        Ok(self
            .request(
                &tx,
                &target(&self.config.bot_id, kind, peer),
                &req,
                frame,
                observer,
            )
            .await)
    }
}

struct StreamReply {
    id: String,
    content: String,
    opened: Instant,
}
impl StreamReply {
    fn new() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            content: String::new(),
            opened: Instant::now(),
        }
    }
    async fn update(
        &self,
        sender: &WecomSender,
        tx: &Connection,
        cb: &Callback,
        finish: bool,
        observer: Option<&Arc<dyn OutboundSendObserver>>,
    ) -> SendResult {
        let frame = json!({"cmd":"aibot_respond_msg","headers":{"req_id":cb.req},"body":{"msgtype":"stream","stream":{"id":self.id,"content":self.content,"finish":finish}}});
        sender
            .request(tx, &cb.message.chat_id, &cb.req, frame, observer)
            .await
    }
}

pub(super) async fn drive(
    sender: WecomSender,
    handler: Arc<dyn MessageHandler>,
    tx: Connection,
    cb: Callback,
) -> Result<()> {
    if sender.cancel.is_cancelled() || !sender.admit(&cb).await? {
        return Ok(());
    }
    let mut stream = handler
        .handle_stream_with_cancel(cb.message.clone(), sender.cancel.child_token())
        .await?;
    let mut reply = StreamReply::new();
    let mut last = None;
    let mut failed = false;
    let mut long = false;
    loop {
        let next = tokio::select! {
            item=stream.next()=>item,
            _=tokio::time::sleep_until(reply.opened+Duration::from_secs(540)),if !long && !failed=>{
                long=true;
                if let Some(template)=last.as_ref() {
                    let _lease=OutboundMessage::begin_delivery(template)?;
                    failed=reply.update(&sender,&tx,&cb,true,None).await!=SendResult::Accepted;
                }
                continue;
            }
        };
        let Some(item) = next else {
            break;
        };
        let msg = match item {
            Ok(msg) => msg,
            Err(_) => {
                failed = true;
                continue;
            }
        };
        if msg.channel_id != "wecom"
            || msg.to != cb.message.chat_id
            || msg.chat_type != cb.destination.kind
            || msg
                .reply_to
                .as_ref()
                .is_some_and(|id| id != &cb.message.message_id)
            || !msg.attachments.is_empty()
        {
            failed = true;
            continue;
        }
        if msg.text.is_empty() {
            continue;
        }
        let Ok(_permit) = msg.begin_delivery() else {
            failed = true;
            continue;
        };
        let observer = msg.send_observer.as_ref();
        if let Some(o) = observer
            && !o.started().await?
        {
            continue;
        }
        // 审批提示独立结束，之后的流式刷新不会带回已处理或过期的提示。
        let control = observer.is_some_and(|o| o.is_control());
        let result = if failed || msg.text.len() > 20480 {
            SendResult::NotSent
        } else if long || tx.is_closed() {
            long = true;
            sender
                .push_observed(
                    cb.destination.kind,
                    &cb.destination.peer,
                    &msg.text,
                    observer,
                )
                .await
                .unwrap_or(SendResult::NotSent)
        } else {
            if !reply.content.is_empty()
                && (control
                    || reply
                        .content
                        .len()
                        .saturating_add(msg.text.len())
                        .saturating_add(2)
                        > 20480)
            {
                failed = reply.update(&sender, &tx, &cb, true, None).await != SendResult::Accepted;
                reply = StreamReply::new();
            }
            if !reply.content.is_empty() {
                reply.content.push_str("\n\n");
            }
            reply.content.push_str(&msg.text);
            if failed {
                SendResult::NotSent
            } else {
                reply.update(&sender, &tx, &cb, control, observer).await
            }
        };
        super::super::observe_receipt(observer, result.outcome()).await;
        if control {
            reply = StreamReply::new();
            last = None;
            // 已失效的确认提示被发送前校验拦下，不中止同一 Turn 的最终回复。
            if result == SendResult::NotSent {
                continue;
            }
        } else {
            last = Some(msg);
        }
        if result != SendResult::Accepted {
            failed = true;
        }
    }
    if !failed
        && !long
        && let Some(template) = last
    {
        let _permit = template.begin_delivery()?;
        failed = reply.update(&sender, &tx, &cb, true, None).await != SendResult::Accepted;
    }
    if failed {
        Err(error("企业微信回复未确认"))
    } else {
        Ok(())
    }
}
