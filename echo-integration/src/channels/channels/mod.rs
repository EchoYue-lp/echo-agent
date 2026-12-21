mod callback;
pub mod dingtalk;
pub mod feishu;
pub mod qq;
pub mod wecom;
pub mod weixin;

use super::types::*;
use echo_core::error::{ChannelError, ReactError, Result};
use futures::StreamExt;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

pub(crate) struct DeliveryRequest {
    pub message: OutboundMessage,
    pub receipt: oneshot::Sender<DeliveryReceipt>,
    pub delivery_permit: Option<ChannelDeliveryPermit>,
}

pub(crate) struct DeliveryReceipt {
    pub outcome: OutboundSendOutcome,
    pub result: Result<()>,
    service_stopped: bool,
    platform_message_id: Option<String>,
    platform_code: Option<String>,
}
impl DeliveryReceipt {
    pub fn attempted(result: Result<()>) -> Self {
        Self {
            outcome: if result.is_ok() {
                OutboundSendOutcome::Accepted
            } else {
                OutboundSendOutcome::Unknown
            },
            result,
            platform_message_id: None,
            platform_code: None,
            service_stopped: false,
        }
    }
    pub fn not_sent(result: Result<()>) -> Self {
        Self {
            outcome: OutboundSendOutcome::NotSent,
            result,
            platform_message_id: None,
            platform_code: None,
            service_stopped: false,
        }
    }
    pub fn stopped() -> Self {
        Self {
            outcome: OutboundSendOutcome::NotSent,
            result: Err(ReactError::Other(
                "Channel stopped before network admission".into(),
            )),
            platform_message_id: None,
            platform_code: None,
            service_stopped: true,
        }
    }

    /// Project the original queue result into the public evidence-backed shape.
    ///
    /// 只透传原始发送者确认的回执字段。缺少业务确认时保留未知。
    fn into_outbound_receipt(self) -> OutboundReceipt {
        match self.outcome {
            OutboundSendOutcome::Accepted => OutboundReceipt::accepted(self.platform_message_id),
            OutboundSendOutcome::Rejected => OutboundReceipt::rejected(self.platform_code),
            OutboundSendOutcome::Unknown => {
                OutboundReceipt::unconfirmed(SafeReason::MissingReceipt)
            }
            OutboundSendOutcome::NotSent => {
                if self.service_stopped {
                    OutboundReceipt::not_sent(SendPhase::BeforeNetwork, SafeReason::ChannelStopped)
                } else {
                    OutboundReceipt::not_sent(
                        SendPhase::BeforeNetwork,
                        SafeReason::BeforeNetworkDenied,
                    )
                }
            }
        }
    }
}

pub(crate) type DeliverySender = mpsc::Sender<DeliveryRequest>;

struct ChannelDispatchState {
    accepting: bool,
    tasks: tokio::task::JoinSet<Result<()>>,
    failed: Option<String>,
}

pub(crate) struct ChannelDispatchOwner(tokio::sync::Mutex<ChannelDispatchState>);

impl ChannelDispatchOwner {
    pub fn new() -> Self {
        Self(tokio::sync::Mutex::new(ChannelDispatchState {
            accepting: true,
            tasks: tokio::task::JoinSet::new(),
            failed: None,
        }))
    }
    pub async fn dispatch(
        &self,
        inner: Arc<dyn MessageHandler>,
        send_tx: DeliverySender,
        msg: InboundMessage,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<OutboundMessage> {
        let mut state = self.0.lock().await;
        if !state.accepting {
            return Err(ReactError::Other(
                "Channel dispatch admission is closed".into(),
            ));
        }
        while let Some(result) = state.tasks.try_join_next() {
            let failure = match result {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error.to_string()),
                Err(error) => Some(error.to_string()),
            };
            if let Some(error) = failure {
                state.failed.get_or_insert(error);
            }
        }
        let placeholder =
            OutboundMessage::new(&msg.channel_id, msg.reply_target(), msg.chat_type, "");
        let (admitted, received) = oneshot::channel();
        state.tasks.spawn(async move {
            dispatch_stream_to_send_tx(&inner, &send_tx, msg, cancel, Some(admitted))
                .await
                .map(|_| ())
        });
        drop(state);
        received.await.map_err(|error| {
            ReactError::Other(format!("Channel dispatch setup ended: {error}"))
        })??;
        Ok(placeholder)
    }
    pub async fn close_admission(&self) {
        self.0.lock().await.accepting = false;
    }
    pub async fn join(&self) -> Result<()> {
        let mut state = self.0.lock().await;
        while let Some(result) = state.tasks.join_next().await {
            let failure = match result {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error.to_string()),
                Err(error) => Some(error.to_string()),
            };
            if let Some(error) = failure {
                state.failed.get_or_insert(error);
            }
        }
        state.failed.take().map_or(Ok(()), |error| {
            Err(ReactError::Other(format!(
                "Channel dispatch failed: {error}"
            )))
        })
    }
}

async fn deliver(send_tx: &DeliverySender, message: OutboundMessage) -> Result<()> {
    let permit = message.begin_delivery()?;
    deliver_admitted(send_tx, message, permit).await
}

async fn deliver_admitted(
    send_tx: &DeliverySender,
    message: OutboundMessage,
    permit: Option<ChannelDeliveryPermit>,
) -> Result<()> {
    deliver_recorded(send_tx, message, permit, None)
        .await
        .result
}

/// Same queue admission as [`deliver_admitted`], returning the evidence-backed
/// public receipt instead of a bare `Result<()>`.
pub(crate) async fn deliver_admitted_receipt(
    send_tx: &DeliverySender,
    message: OutboundMessage,
    permit: Option<ChannelDeliveryPermit>,
) -> OutboundReceipt {
    deliver_recorded(send_tx, message, permit, None)
        .await
        .into_outbound_receipt()
}

async fn deliver_recorded(
    send_tx: &DeliverySender,
    message: OutboundMessage,
    delivery_permit: Option<ChannelDeliveryPermit>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> DeliveryReceipt {
    let observer = message.send_observer.clone();
    if let Some(observer) = observer.as_ref() {
        match observer.started().await {
            Ok(true) => {}
            Ok(false) => return DeliveryReceipt::not_sent(Ok(())),
            Err(error) => return DeliveryReceipt::not_sent(Err(error)),
        }
    }
    let (receipt, delivered) = oneshot::channel();
    let request = DeliveryRequest {
        message,
        receipt,
        delivery_permit,
    };
    let queued = match cancel {
        Some(cancel) => tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            queued = send_tx.send(request) => Some(queued),
        },
        None => Some(send_tx.send(request).await),
    };
    let result = match queued {
        // No sender owns a rejected enqueue, so this caller observes its no-effect result.
        None => DeliveryReceipt::stopped(),
        Some(Err(error)) => DeliveryReceipt::not_sent(Err(ReactError::Channel(Box::new(
            ChannelError::SendError(format!("Failed to enqueue reply: {error}")),
        )))),
        Some(Ok(())) => {
            return delivered.await.unwrap_or_else(|_| {
                DeliveryReceipt::attempted(Err(ReactError::Channel(Box::new(
                    ChannelError::SendError(
                        "Message delivery task stopped before acknowledging the reply".into(),
                    ),
                ))))
            });
        }
    };
    observe_receipt(observer.as_ref(), result.outcome).await;
    result
}

async fn observe_receipt(
    observer: Option<&Arc<dyn OutboundSendObserver>>,
    outcome: OutboundSendOutcome,
) {
    if let Some(observer) = observer
        && let Err(error) = observer.finished(outcome).await
    {
        tracing::warn!(%error, "channel send receipt observation remains unconfirmed");
    }
}

async fn finish_delivery(request: DeliveryRequest, result: DeliveryReceipt) {
    let _permit = request.delivery_permit;
    // The original sender observes the effect even if its transport waiter was dropped.
    observe_receipt(request.message.send_observer.as_ref(), result.outcome).await;
    let _ = request.receipt.send(result);
}

/// 消费 inner handler 的流式分段(`handle_stream`),逐 chunk 经 `send_tx` 投递到 IM。
///
/// 返回**空 text 占位** `OutboundMessage`:gateway 在 `handle` 返回后会再调 `reply`,
/// `reply_with_empty_guard` 对空 text no-op,防止最后一段 chunk 重复发送(spec D2-5)。
///
/// QQ 和飞书 wrapper 共用此函数。
pub(crate) async fn dispatch_stream_to_send_tx(
    inner: &Arc<dyn MessageHandler>,
    send_tx: &DeliverySender,
    msg: InboundMessage,
    cancel: tokio_util::sync::CancellationToken,
    admitted: Option<oneshot::Sender<Result<()>>>,
) -> Result<OutboundMessage> {
    let placeholder = OutboundMessage::new(&msg.channel_id, msg.reply_target(), msg.chat_type, "");
    let setup = match admitted {
        Some(admitted) => {
            inner
                .handle_stream_with_admission(msg, cancel.clone(), admitted)
                .await
        }
        None => inner.handle_stream_with_cancel(msg, cancel.clone()).await,
    };
    let mut stream = match setup {
        Ok(s) => s,
        Err(e) => return Err(e),
    };
    while let Some(item) = stream.next().await {
        let chunk = item?;
        let permit = match chunk.begin_delivery() {
            Ok(permit) => permit,
            Err(ReactError::Channel(error))
                if cancel.is_cancelled()
                    && matches!(error.as_ref(), ChannelError::StaleDelivery { .. }) =>
            {
                tracing::debug!(error=%crate::redaction::text(&error.to_string()), "closed channel retained an unstarted delivery");
                break;
            }
            Err(error) => return Err(error),
        };
        let receipt = deliver_recorded(send_tx, chunk, permit, Some(&cancel)).await;
        if receipt.service_stopped {
            if let Err(error) = &receipt.result {
                tracing::debug!(error=%crate::redaction::text(&error.to_string()), "closed channel delivery settled before network admission");
            }
            break;
        }
        receipt.result?;
    }
    Ok(placeholder)
}

/// `reply` 的双发防护:空 text 视为流式占位 no-op(防 gateway 再 reply 导致最后一段双发);
/// 非空 text(向后兼容:直接 reply 一段完整文本)正常 `send_tx`。
pub(crate) async fn reply_with_empty_guard(
    send_tx: &DeliverySender,
    msg: OutboundMessage,
) -> Result<()> {
    if msg.text.is_empty() {
        return Ok(());
    }
    deliver(send_tx, msg).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use futures::stream::{BoxStream, StreamExt};
    use std::sync::Arc;
    use tokio::sync::Notify;
    use tokio::time::{Duration, timeout};

    use crate::channels::session::{ChannelSessionInstance, SessionConfig, SessionHandler};

    /// inner:override handle_stream 产 N 条分段
    struct ChunkInner {
        chunks: Vec<String>,
    }

    struct ParkAfterFirstChunk {
        release: Arc<Notify>,
    }

    struct GatedSetup {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }
    #[async_trait]
    impl MessageHandler for GatedSetup {
        async fn handle(&self, _msg: InboundMessage) -> Result<OutboundMessage> {
            Err(ReactError::Other("use the original stream".into()))
        }
        async fn reply(&self, _msg: OutboundMessage) -> Result<()> {
            Ok(())
        }
        async fn handle_stream<'a>(
            &'a self,
            _msg: InboundMessage,
        ) -> Result<BoxStream<'a, Result<OutboundMessage>>> {
            self.entered.notify_one();
            self.release.notified().await;
            Err(ReactError::Other("original setup failure".into()))
        }
    }
    #[async_trait]
    impl MessageHandler for ChunkInner {
        async fn handle(&self, msg: InboundMessage) -> Result<OutboundMessage> {
            Ok(OutboundMessage::new(
                &msg.channel_id,
                msg.reply_target(),
                msg.chat_type,
                "full",
            ))
        }
        async fn reply(&self, _msg: OutboundMessage) -> Result<()> {
            Ok(())
        }
        async fn handle_stream<'a>(
            &'a self,
            msg: InboundMessage,
        ) -> Result<BoxStream<'a, Result<OutboundMessage>>> {
            let (ch, to, ct) = (msg.channel_id, msg.chat_id, msg.chat_type);
            let items: Vec<Result<OutboundMessage>> = self
                .chunks
                .iter()
                .map(|c| Ok(OutboundMessage::new(&ch, &to, ct, c)))
                .collect();
            Ok(futures::stream::iter(items).boxed())
        }
    }

    #[async_trait]
    impl MessageHandler for ParkAfterFirstChunk {
        async fn handle(&self, msg: InboundMessage) -> Result<OutboundMessage> {
            Ok(OutboundMessage::new(
                &msg.channel_id,
                msg.reply_target(),
                msg.chat_type,
                "old-full",
            ))
        }

        async fn reply(&self, _msg: OutboundMessage) -> Result<()> {
            Ok(())
        }

        async fn handle_stream<'a>(
            &'a self,
            msg: InboundMessage,
        ) -> Result<BoxStream<'a, Result<OutboundMessage>>> {
            let release = Arc::clone(&self.release);
            let (channel_id, to, chat_type) = (msg.channel_id, msg.chat_id, msg.chat_type);
            Ok(async_stream::stream! {
                yield Ok(OutboundMessage::new(
                    &channel_id,
                    &to,
                    chat_type,
                    "old-first",
                ));
                release.notified().await;
                yield Ok(OutboundMessage::new(
                    &channel_id,
                    &to,
                    chat_type,
                    "old-second",
                ));
            }
            .boxed())
        }
    }

    #[tokio::test]
    async fn transport_waits_for_original_inner_admission_and_receives_its_error() -> Result<()> {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let factory_entered = entered.clone();
        let factory_release = release.clone();
        let inner: Arc<dyn MessageHandler> = Arc::new(SessionHandler::new(
            SessionConfig::default(),
            move |_: &ChannelSessionInstance| {
                Box::new(GatedSetup {
                    entered: factory_entered.clone(),
                    release: factory_release.clone(),
                }) as Box<dyn MessageHandler>
            },
        ));
        let owner = Arc::new(ChannelDispatchOwner::new());
        let (tx, _rx) = mpsc::channel(1);
        let running = owner.clone();
        let caller = tokio::spawn(async move {
            running
                .dispatch(
                    inner,
                    tx,
                    InboundMessage::new("qq", "u", "c", ChatType::Direct, "hi", "m"),
                    tokio_util::sync::CancellationToken::new(),
                )
                .await
        });
        timeout(Duration::from_secs(2), entered.notified())
            .await
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert!(
            !caller.is_finished(),
            "lazy session wrapper was mistaken for original input admission"
        );
        release.notify_one();
        let error = caller
            .await
            .map_err(|error| ReactError::Other(error.to_string()))?
            .err()
            .ok_or_else(|| ReactError::Other("original setup failure was lost".into()))?;
        assert!(error.to_string().contains("original setup failure"));
        owner.close_admission().await;
        owner.join().await?;
        Ok(())
    }

    #[tokio::test]
    async fn service_close_settles_known_unstarted_dispatch_without_hiding_direct_error()
    -> Result<()> {
        for stopped in [true, false] {
            let owner = Arc::new(ChannelDispatchOwner::new());
            let (tx, mut rx) = mpsc::channel::<DeliveryRequest>(1);
            let cancel = tokio_util::sync::CancellationToken::new();
            owner
                .dispatch(
                    Arc::new(ChunkInner {
                        chunks: vec!["public".into()],
                    }),
                    tx,
                    InboundMessage::new("qq", "u", "c", ChatType::Direct, "hi", "m"),
                    cancel.clone(),
                )
                .await?;
            let request = timeout(Duration::from_secs(2), rx.recv())
                .await
                .map_err(|error| ReactError::Other(error.to_string()))?
                .ok_or_else(|| ReactError::Other("original queued delivery missing".into()))?;
            cancel.cancel();
            finish_delivery(
                request,
                if stopped {
                    DeliveryReceipt::stopped()
                } else {
                    DeliveryReceipt::not_sent(Err(ReactError::Other(
                        "original journal failed".into(),
                    )))
                },
            )
            .await;
            owner.close_admission().await;
            let joined = timeout(Duration::from_secs(2), owner.join())
                .await
                .map_err(|error| ReactError::Other(error.to_string()))?;
            assert_eq!(
                joined.is_ok(),
                stopped,
                "shutdown classification hid an unrelated failure"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn lost_transport_waiter_does_not_hide_original_setup_error() -> Result<()> {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let factory_entered = entered.clone();
        let factory_release = release.clone();
        let inner: Arc<dyn MessageHandler> = Arc::new(SessionHandler::new(
            SessionConfig::default(),
            move |_: &ChannelSessionInstance| {
                Box::new(GatedSetup {
                    entered: factory_entered.clone(),
                    release: factory_release.clone(),
                }) as Box<dyn MessageHandler>
            },
        ));
        let owner = Arc::new(ChannelDispatchOwner::new());
        let (tx, _rx) = mpsc::channel(1);
        let running = owner.clone();
        let caller = tokio::spawn(async move {
            running
                .dispatch(
                    inner,
                    tx,
                    InboundMessage::new("qq", "u", "c", ChatType::Direct, "hi", "m"),
                    tokio_util::sync::CancellationToken::new(),
                )
                .await
        });
        timeout(Duration::from_secs(2), entered.notified())
            .await
            .map_err(|error| ReactError::Other(error.to_string()))?;
        caller.abort();
        let _ = caller.await;
        release.notify_one();
        let error = owner
            .join()
            .await
            .err()
            .ok_or_else(|| ReactError::Other("original setup error was lost".into()))?;
        assert!(error.to_string().contains("original setup failure"));
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_join_waiter_preserves_original_task_failure() -> Result<()> {
        let owner = ChannelDispatchOwner::new();
        let release = Arc::new(Notify::new());
        let abort = {
            let mut state = owner.0.lock().await;
            let abort = state.tasks.spawn(std::future::pending::<Result<()>>());
            let held = release.clone();
            state.tasks.spawn(async move {
                held.notified().await;
                Ok(())
            });
            abort
        };
        abort.abort();
        timeout(Duration::from_secs(2), async {
            while !abort.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|error| ReactError::Other(error.to_string()))?;
        let mut joining = Box::pin(owner.join());
        assert!(futures::poll!(joining.as_mut()).is_pending());
        drop(joining);
        assert!(owner.0.lock().await.failed.is_some());
        release.notify_one();
        assert!(owner.join().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn original_service_finishes_stream_after_transport_admission_returns() -> Result<()> {
        let release = Arc::new(Notify::new());
        let inner: Arc<dyn MessageHandler> = Arc::new(ParkAfterFirstChunk {
            release: release.clone(),
        });
        let owner = Arc::new(ChannelDispatchOwner::new());
        let (tx, mut rx) = mpsc::channel::<DeliveryRequest>(1);
        let running = owner.clone();
        let caller = tokio::spawn(async move {
            running
                .dispatch(
                    inner,
                    tx,
                    InboundMessage::new("qq", "u", "c", ChatType::Direct, "hi", "m"),
                    tokio_util::sync::CancellationToken::new(),
                )
                .await
        });
        let first = timeout(Duration::from_secs(2), rx.recv())
            .await
            .map_err(|error| ReactError::Other(error.to_string()))?
            .ok_or_else(|| ReactError::Other("first original chunk missing".into()))?;
        assert_eq!(first.message.text, "old-first");
        let admitted = timeout(Duration::from_secs(2), caller)
            .await
            .map_err(|error| ReactError::Other(error.to_string()))?
            .map_err(|error| ReactError::Other(error.to_string()))??;
        assert!(
            admitted.text.is_empty(),
            "transport admission returned business output"
        );
        finish_delivery(first, DeliveryReceipt::attempted(Ok(()))).await;
        release.notify_one();
        let second = timeout(Duration::from_secs(2), rx.recv())
            .await
            .map_err(|error| ReactError::Other(error.to_string()))?
            .ok_or_else(|| ReactError::Other("second original chunk lost on disconnect".into()))?;
        assert_eq!(second.message.text, "old-second");
        finish_delivery(second, DeliveryReceipt::attempted(Ok(()))).await;
        owner.close_admission().await;
        owner.join().await?;
        assert!(rx.recv().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn dispatch_sends_each_chunk_returns_empty_placeholder() {
        let (tx, mut rx) = mpsc::channel::<DeliveryRequest>(16);
        let inner: Arc<dyn MessageHandler> = Arc::new(ChunkInner {
            chunks: vec!["a".into(), "b".into()],
        });
        let msg = InboundMessage::new("qq", "u1", "c1", ChatType::Direct, "hi", "m1");
        let dispatch = tokio::spawn(async move {
            dispatch_stream_to_send_tx(
                &inner,
                &tx,
                msg,
                tokio_util::sync::CancellationToken::new(),
                None,
            )
            .await
        });
        let mut got = Vec::new();
        for _ in 0..2 {
            let request = rx.recv().await.expect("delivery request");
            got.push(request.message.text.clone());
            finish_delivery(request, DeliveryReceipt::attempted(Ok(()))).await;
        }
        let ret = dispatch.await.expect("dispatch task").expect("dispatch ok");
        assert_eq!(ret.text, "", "returns empty placeholder");
        assert_eq!(got, vec!["a".to_string(), "b".to_string()]);
    }

    #[tokio::test]
    async fn reply_guard_empty_is_noop_nonempty_sends() {
        let (tx, mut rx) = mpsc::channel::<DeliveryRequest>(16);
        // 空 text:no-op,不 send
        reply_with_empty_guard(&tx, OutboundMessage::new("qq", "u1", ChatType::Direct, ""))
            .await
            .unwrap();
        assert!(rx.try_recv().is_err(), "empty text must not be sent");
        // 非空 text:正常 send
        let reply = tokio::spawn(async move {
            reply_with_empty_guard(&tx, OutboundMessage::new("qq", "u1", ChatType::Direct, "x"))
                .await
        });
        let request = rx.recv().await.expect("delivery request");
        assert_eq!(request.message.text, "x");
        finish_delivery(request, DeliveryReceipt::attempted(Ok(()))).await;
        assert!(reply.await.expect("reply task").is_ok());
    }

    #[tokio::test]
    async fn dispatch_with_no_chunks_returns_empty() {
        let (tx, mut rx) = mpsc::channel::<DeliveryRequest>(16);
        let inner: Arc<dyn MessageHandler> = Arc::new(ChunkInner { chunks: vec![] });
        let msg = InboundMessage::new("qq", "u1", "c1", ChatType::Direct, "hi", "m1");
        let ret = dispatch_stream_to_send_tx(
            &inner,
            &tx,
            msg,
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(ret.text, "");
        assert!(rx.try_recv().is_err(), "no chunks → nothing sent");
    }

    #[tokio::test]
    async fn reset_waits_for_admitted_delivery_and_fences_later_old_chunks() -> Result<()> {
        let release = Arc::new(Notify::new());
        let session_handler: Arc<dyn MessageHandler> = Arc::new(SessionHandler::new(
            SessionConfig::default()
                .with_reset_keywords(vec!["reset-now".to_string()])
                .with_command_prefix(None),
            {
                let release = Arc::clone(&release);
                move |_instance: &ChannelSessionInstance| {
                    Box::new(ParkAfterFirstChunk {
                        release: Arc::clone(&release),
                    }) as Box<dyn MessageHandler>
                }
            },
        ));
        let (send_tx, mut send_rx) = mpsc::channel::<DeliveryRequest>(4);

        let old_handler = Arc::clone(&session_handler);
        let old_send_tx = send_tx.clone();
        let old_delivery = tokio::spawn(async move {
            dispatch_stream_to_send_tx(
                &old_handler,
                &old_send_tx,
                InboundMessage::new(
                    "qq",
                    "sender",
                    "conversation",
                    ChatType::Direct,
                    "old-turn",
                    "old-message",
                ),
                tokio_util::sync::CancellationToken::new(),
                None,
            )
            .await
        });
        let admitted = timeout(Duration::from_secs(2), send_rx.recv())
            .await
            .map_err(|_| ReactError::Other("old delivery was not admitted".to_string()))?
            .ok_or_else(|| ReactError::Other("delivery queue closed unexpectedly".to_string()))?;
        let DeliveryRequest {
            message,
            receipt,
            delivery_permit,
        } = admitted;
        if message.text != "old-first" {
            return Err(ReactError::Other(
                "unexpected first old-generation output".to_string(),
            ));
        }

        let reset_started = Arc::new(Notify::new());
        let reset_handler = Arc::clone(&session_handler);
        let reset_started_task = Arc::clone(&reset_started);
        let reset = tokio::spawn(async move {
            reset_started_task.notify_one();
            let mut stream = reset_handler
                .handle_stream(InboundMessage::new(
                    "qq",
                    "sender",
                    "conversation",
                    ChatType::Direct,
                    "reset-now",
                    "reset-message",
                ))
                .await?;
            stream.next().await.ok_or_else(|| {
                ReactError::Other("reset stream closed without acknowledgement".to_string())
            })?
        });
        reset_started.notified().await;
        tokio::task::yield_now().await;
        if reset.is_finished() {
            return Err(ReactError::Other(
                "reset acknowledged before admitted old delivery settled".to_string(),
            ));
        }

        drop(delivery_permit);
        receipt
            .send(DeliveryReceipt::attempted(Ok(())))
            .map_err(|_| {
                ReactError::Other("old delivery stopped waiting for its receipt".to_string())
            })?;
        let reset_reply = timeout(Duration::from_secs(2), reset)
            .await
            .map_err(|_| ReactError::Other("reset did not settle".to_string()))?
            .map_err(|error| ReactError::Other(format!("reset task failed: {error}")))??;
        if reset_reply.text != SessionConfig::default().reset_reply {
            return Err(ReactError::Other(
                "reset returned an unexpected acknowledgement".to_string(),
            ));
        }

        release.notify_waiters();
        let old_result = timeout(Duration::from_secs(2), old_delivery)
            .await
            .map_err(|_| ReactError::Other("retired stream did not stop".to_string()))?
            .map_err(|error| ReactError::Other(format!("old delivery task failed: {error}")))??;
        if !old_result.text.is_empty() {
            return Err(ReactError::Other(
                "retired stream did not return its delivery placeholder".to_string(),
            ));
        }
        if send_rx.try_recv().is_ok() {
            return Err(ReactError::Other(
                "retired generation enqueued output after reset".to_string(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod send_receipt_observation_tests {
    use super::*;
    #[derive(Debug, Default)]
    struct Observer {
        outcomes: std::sync::Mutex<Vec<OutboundSendOutcome>>,
        fail_observation: bool,
    }
    #[async_trait::async_trait]
    impl OutboundSendObserver for Observer {
        async fn started(&self) -> Result<bool> {
            Ok(true)
        }
        async fn finished(&self, outcome: OutboundSendOutcome) -> Result<()> {
            self.outcomes
                .lock()
                .map_err(|_| ReactError::Other("test receipt lock".into()))?
                .push(outcome);
            if self.fail_observation {
                Err(ReactError::Other("receipt journal unavailable".into()))
            } else {
                Ok(())
            }
        }
    }
    #[tokio::test]
    async fn closed_queue_returns_original_error_and_observes_no_effect() -> Result<()> {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let observer = Arc::new(Observer::default());
        let mut message = OutboundMessage::new("qq", "peer", ChatType::Direct, "public");
        message.send_observer = Some(observer.clone());
        let result = deliver(&tx, message).await;
        assert!(result.is_err());
        assert_eq!(
            *observer
                .outcomes
                .lock()
                .map_err(|_| ReactError::Other("test lock".into()))?,
            vec![OutboundSendOutcome::NotSent]
        );
        Ok(())
    }
    #[tokio::test]
    async fn sender_observes_actual_receipt_after_delivery_waiter_is_dropped() -> Result<()> {
        let (tx, mut rx) = mpsc::channel::<DeliveryRequest>(1);
        let observer = Arc::new(Observer::default());
        let mut message = OutboundMessage::new("qq", "peer", ChatType::Direct, "public");
        message.send_observer = Some(observer.clone());
        let caller = tokio::spawn(async move { deliver(&tx, message).await });
        let request = rx
            .recv()
            .await
            .ok_or_else(|| ReactError::Other("original request missing".into()))?;
        caller.abort();
        let _ = caller.await;
        finish_delivery(request, DeliveryReceipt::attempted(Ok(()))).await;
        assert_eq!(
            *observer
                .outcomes
                .lock()
                .map_err(|_| ReactError::Other("test lock".into()))?,
            vec![OutboundSendOutcome::Accepted]
        );
        Ok(())
    }

    #[tokio::test]
    async fn journal_observation_error_does_not_replace_the_actual_send_result() -> Result<()> {
        let (tx, mut rx) = mpsc::channel::<DeliveryRequest>(1);
        let sender = tokio::spawn(async move {
            if let Some(request) = rx.recv().await {
                finish_delivery(request, DeliveryReceipt::attempted(Ok(()))).await;
            }
        });
        let observer = Arc::new(Observer {
            fail_observation: true,
            ..Default::default()
        });
        let mut message = OutboundMessage::new("qq", "peer", ChatType::Direct, "public");
        message.send_observer = Some(observer.clone());
        deliver(&tx, message).await?;
        sender
            .await
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert_eq!(
            *observer
                .outcomes
                .lock()
                .map_err(|_| ReactError::Other("test lock".into()))?,
            vec![OutboundSendOutcome::Accepted]
        );
        Ok(())
    }
}
