//! Independent `channels`-feature consumer for the recorded-send seam.
//!
//! Uses only the public `echo_agent::channels` facade: the default
//! `send_recorded` must be an unsupported, zero-send result, and
//! `ChannelHandle::send_observed` must fence the caller's mutation epoch before
//! reaching an implementing plugin.

#![cfg(feature = "channels")]

use echo_agent::channels::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct DummyHandler;

#[async_trait::async_trait]
impl MessageHandler for DummyHandler {
    async fn handle(&self, msg: InboundMessage) -> echo_agent::error::Result<OutboundMessage> {
        Ok(OutboundMessage::new(
            &msg.channel_id,
            msg.reply_target(),
            msg.chat_type,
            "ok",
        ))
    }

    async fn reply(&self, _msg: OutboundMessage) -> echo_agent::error::Result<()> {
        Ok(())
    }
}

struct UnrecordedPlugin {
    legacy_sends: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl ChannelPlugin for UnrecordedPlugin {
    fn id(&self) -> &str {
        "unrecorded"
    }

    fn capabilities(&self) -> &ChannelCapabilities {
        static CAPS: ChannelCapabilities = ChannelCapabilities {
            chat_types: &[ChatType::Direct],
            supports_media: false,
            supports_threads: false,
        };
        &CAPS
    }

    async fn start(&mut self, _handler: Arc<dyn MessageHandler>) -> echo_agent::error::Result<()> {
        Ok(())
    }

    async fn stop(&mut self) -> echo_agent::error::Result<()> {
        Ok(())
    }

    async fn send(&self, _msg: OutboundMessage) -> echo_agent::error::Result<()> {
        self.legacy_sends.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct RecordedPlugin {
    recorded_sends: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl ChannelPlugin for RecordedPlugin {
    fn id(&self) -> &str {
        "recorded"
    }

    fn capabilities(&self) -> &ChannelCapabilities {
        static CAPS: ChannelCapabilities = ChannelCapabilities {
            chat_types: &[ChatType::Direct],
            supports_media: false,
            supports_threads: false,
        };
        &CAPS
    }

    async fn start(&mut self, _handler: Arc<dyn MessageHandler>) -> echo_agent::error::Result<()> {
        Ok(())
    }

    async fn stop(&mut self) -> echo_agent::error::Result<()> {
        Ok(())
    }

    async fn send(&self, _msg: OutboundMessage) -> echo_agent::error::Result<()> {
        self.recorded_sends.fetch_add(100, Ordering::SeqCst);
        Ok(())
    }

    async fn send_recorded(&self, _msg: OutboundMessage) -> OutboundReceipt {
        self.recorded_sends.fetch_add(1, Ordering::SeqCst);
        OutboundReceipt::accepted(Some("platform-message".into()))
    }
}

async fn started_handle(
    plugin: Box<dyn ChannelPlugin>,
) -> Result<ChannelHandle, Box<dyn std::error::Error>> {
    let mut manager = ChannelManager::new();
    let id = plugin.id().to_string();
    manager.register(plugin)?;
    let handle = manager.get_owned(&id).ok_or("missing channel handle")?;
    handle.start(Arc::new(DummyHandler)).await?;
    Ok(handle)
}

#[tokio::test]
async fn default_send_recorded_is_unsupported_and_never_sends()
-> Result<(), Box<dyn std::error::Error>> {
    let legacy_sends = Arc::new(AtomicUsize::new(0));
    let handle = started_handle(Box::new(UnrecordedPlugin {
        legacy_sends: Arc::clone(&legacy_sends),
    }))
    .await?;
    let epoch = handle.management_snapshot().await.mutation_epoch;
    let receipt = handle
        .send_observed(
            epoch,
            OutboundMessage::new("unrecorded", "peer", ChatType::Direct, "hello"),
        )
        .await;
    assert_eq!(receipt.outcome, OutboundSendOutcome::NotSent);
    assert_eq!(receipt.phase, SendPhase::Local);
    assert_eq!(receipt.reason, Some(SafeReason::Unsupported));
    assert_eq!(legacy_sends.load(Ordering::SeqCst), 0);

    handle
        .send(OutboundMessage::new(
            "unrecorded",
            "peer",
            ChatType::Direct,
            "legacy",
        ))
        .await?;
    assert_eq!(legacy_sends.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn send_observed_uses_plugin_receipt_and_fences_stale_epoch()
-> Result<(), Box<dyn std::error::Error>> {
    let recorded = Arc::new(AtomicUsize::new(0));
    let handle = started_handle(Box::new(RecordedPlugin {
        recorded_sends: Arc::clone(&recorded),
    }))
    .await?;
    let epoch = handle.management_snapshot().await.mutation_epoch;

    let accepted = handle
        .send_observed(
            epoch,
            OutboundMessage::new("recorded", "peer", ChatType::Direct, "hello"),
        )
        .await;
    assert_eq!(accepted.outcome, OutboundSendOutcome::Accepted);
    assert_eq!(accepted.phase, SendPhase::Response);
    assert_eq!(
        accepted.platform_message_id.as_deref(),
        Some("platform-message")
    );
    assert_eq!(recorded.load(Ordering::SeqCst), 1);

    let stale = handle
        .send_observed(
            epoch.wrapping_add(1),
            OutboundMessage::new("recorded", "peer", ChatType::Direct, "stale"),
        )
        .await;
    assert_eq!(stale.outcome, OutboundSendOutcome::NotSent);
    assert_eq!(stale.reason, Some(SafeReason::EpochMismatch));
    assert_eq!(recorded.load(Ordering::SeqCst), 1);

    let wrong_channel = handle
        .send_observed(
            epoch,
            OutboundMessage::new("other", "peer", ChatType::Direct, "wrong"),
        )
        .await;
    assert_eq!(wrong_channel.outcome, OutboundSendOutcome::NotSent);
    assert_eq!(wrong_channel.reason, Some(SafeReason::ChannelIdMismatch));
    assert_eq!(recorded.load(Ordering::SeqCst), 1);
    Ok(())
}
