//! Programmatic IM channel composition.
//!
//! Product config-file discovery belongs to the embedding application. This
//! framework example reads explicit environment values and constructs channel
//! configs directly.
//!
//! This remains a QQ/Feishu example. Personal Weixin requires the original host
//! to implement `MessageHandler::bind_durable_ingress` and `admit_with_ingress`;
//! `SessionHandler::with_durable_ingress` explicitly declares that factory.
//! `AgentChannelHandler` does not supply this opt-in. A stream or wrapper ACK
//! cannot substitute for real durable input/control ownership. Queued DATA and
//! bounded claimed long outputs stay with the original host, while transport
//! admits return without a response stream. Pressure/runtime/native checks need
//! separate evidence; these comments do not qualify login or delivery.
//!
//! Recorded outbound receipts: `ChannelHandle::management_snapshot()` yields
//! the current `mutation_epoch`, and `ChannelHandle::send_observed(epoch,
//! message)` returns an `OutboundReceipt` (`SendPhase` + the existing
//! `OutboundSendOutcome` + optional platform code/message id). It reaches the
//! plugin's optional `ChannelPlugin::send_recorded`; adapters without a recorded
//! path report `Local`/`NotSent`/`Unsupported` and send nothing. The legacy
//! `send`/`OutboundSendObserver` path used by the live session flow below is
//! unchanged.
//!
//! 如已配置外部 HTTPS 转发，可设置 QQ_WEBHOOK_BIND 或 FEISHU_WEBHOOK_BIND
//! 选择回调方式。飞书还需 FEISHU_VERIFICATION_TOKEN，加密时设置 FEISHU_ENCRYPT_KEY。
mod support;

use std::sync::Arc;
use std::time::Duration;

use echo_agent::channels::{
    AgentChannelHandler, ChannelManager, ChannelSessionInstance, FeishuChannel, FeishuConfig,
    MessageHandler, QqChannel, QqConfig, SessionConfig, SessionHandler,
};
use echo_agent::prelude::{AgentConfig, LlmClient};

#[tokio::main]
async fn main() -> echo_agent::error::Result<()> {
    dotenvy::dotenv().ok();
    let llm_config = support::llm_config(None)?;
    let model = llm_config.model.clone();
    let llm_client: Arc<dyn LlmClient> = Arc::from(llm_config.build_client()?);
    let mut manager = ChannelManager::new();

    if let (Ok(app_id), Ok(secret)) = (
        std::env::var("QQ_APP_ID"),
        std::env::var("QQ_CLIENT_SECRET"),
    ) {
        let mut channel = QqChannel::new(QqConfig::new(app_id, secret))?;
        if let Ok(bind) = std::env::var("QQ_WEBHOOK_BIND") {
            channel = channel.with_webhook(bind, "/webhook/qqbot".into())?;
        }
        manager.register(Box::new(channel))?;
    }

    if let (Ok(app_id), Ok(secret)) = (
        std::env::var("FEISHU_APP_ID"),
        std::env::var("FEISHU_APP_SECRET"),
    ) {
        let channel = if let Ok(bind) = std::env::var("FEISHU_WEBHOOK_BIND") {
            let token = std::env::var("FEISHU_VERIFICATION_TOKEN")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| {
                    echo_agent::error::ReactError::Other("请设置 FEISHU_VERIFICATION_TOKEN".into())
                })?;
            let channel = FeishuChannel::new(FeishuConfig::new_webhook(
                app_id,
                secret,
                bind,
                "/webhook/feishu".into(),
                Some(token),
            ))?;
            match std::env::var("FEISHU_ENCRYPT_KEY") {
                Ok(key) => channel.with_webhook_encrypt_key(key)?,
                Err(_) => channel,
            }
        } else {
            FeishuChannel::new(FeishuConfig::new_long_poll(app_id, secret))?
        };
        manager.register(Box::new(channel))?;
    }

    if manager.is_empty() {
        return Err(echo_agent::error::ReactError::Other(
            "configure either QQ or Feishu credentials before running demo38".to_string(),
        ));
    }

    let session_config = SessionConfig::default().with_timeout_minutes(60);
    let handler_factory = move |_channel_id: &str| -> Arc<dyn MessageHandler> {
        let model = model.clone();
        let llm_client = Arc::clone(&llm_client);
        Arc::new(SessionHandler::new(
            session_config.clone(),
            move |instance: &ChannelSessionInstance| -> Box<dyn MessageHandler> {
                let _runtime_incarnation = instance.incarnation_id();
                // SessionHandler fences late output from this incarnation
                // before a timeout/reset replacement is acknowledged.
                Box::new(AgentChannelHandler::from_config_with_client(
                    AgentConfig::standard(&model, "im-assistant", "Answer the user clearly."),
                    Arc::clone(&llm_client),
                ))
            },
        ))
    };

    for result in manager.start_all(handler_factory).await {
        result.result?;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    manager.stop_all().await
}
