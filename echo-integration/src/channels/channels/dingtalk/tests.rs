use super::api::DINGTALK_BOT_MESSAGE_TOPIC;
use super::test_support::{Fixture, FixtureState};
use super::*;
use crate::channels::types::ChannelDeliveryFence;
use serde_json::json;
use tokio::time::timeout;

fn payload() -> Value {
    json!({
        "conversationId": "cid-direct",
        "conversationType": "1",
        "senderStaffId": "staff-1",
        "senderId": "encrypted-sender",
        "msgId": "msg-1",
        "msgtype": "text",
        "text": {"content": "  hello  "},
        "sessionWebhook": "https://oapi.dingtalk.com/robot/sendBySession?session=fixture",
        "sessionWebhookExpiredTime": now_ms() + 600_000,
        "createAt": 1_700_000_000_000i64,
    })
}

#[test]
fn parses_direct_and_group_bot_messages() -> Result<()> {
    let parsed = parse_callback(&payload())?
        .ok_or_else(|| ReactError::Other("direct fixture was not parsed".into()))?;
    assert_eq!(parsed.message.channel_id, "dingtalk");
    assert_eq!(parsed.message.sender_id, "staff:staff-1");
    assert_eq!(parsed.message.chat_id, "cid-direct");
    assert_eq!(parsed.message.chat_type, ChatType::Direct);
    assert_eq!(parsed.message.text, "hello");
    assert_eq!(parsed.message.message_id, "msg-1");
    assert_eq!(parsed.message.timestamp, 1_700_000_000);

    let group = json!({
        "conversationId": "cid-group",
        "conversationType": "2",
        "senderId": "encrypted-sender",
        "msgId": "msg-2",
        "msgtype": "richText",
        "content": {"richText": [
            {"text": "first"},
            {"type": "picture", "downloadCode": "fixture"},
            {"text": "last"},
        ]},
        "sessionWebhook": "https://oapi.dingtalk.com/robot/sendBySession?session=fixture",
        "sessionWebhookExpiredTime": now_ms() + 600_000,
    });
    let parsed = parse_callback(&group)?
        .ok_or_else(|| ReactError::Other("group fixture was not parsed".into()))?;
    assert_eq!(parsed.message.sender_id, "sender:encrypted-sender");
    assert_eq!(parsed.message.chat_id, "cid-group");
    assert_eq!(parsed.message.chat_type, ChatType::Group);
    assert_eq!(parsed.message.text, "first\n[图片]\nlast");
    Ok(())
}

#[test]
fn rejects_missing_identity_and_ignores_unsupported_messages() -> Result<()> {
    let mut missing_sender = payload();
    if let Some(object) = missing_sender.as_object_mut() {
        object.remove("senderStaffId");
        object.remove("senderId");
    }
    assert!(parse_callback(&missing_sender).is_err());

    let mut missing_conversation = payload();
    if let Some(object) = missing_conversation.as_object_mut() {
        object.remove("conversationId");
    }
    assert!(parse_callback(&missing_conversation).is_err());

    let mut unsupported = payload();
    unsupported["msgtype"] = json!("interactive");
    assert!(parse_callback(&unsupported)?.is_none());

    let mut unknown_kind = payload();
    unknown_kind["conversationType"] = json!("9");
    assert!(parse_callback(&unknown_kind)?.is_none());
    Ok(())
}

#[test]
fn debug_does_not_expose_credentials_or_domain_ticket() {
    let config = DingTalkConfig::new("client-id".into(), "client-secret-value".into())
        .with_api_domain("https://example.invalid?ticket=domain-secret".into());
    let debug = format!("{config:?}");
    assert!(debug.contains("client-id"));
    assert!(!debug.contains("client-secret-value"));
    assert!(!debug.contains("domain-secret"));
}

#[tokio::test]
async fn stopped_health_is_not_readiness_and_dropping_observer_has_no_side_effect() -> Result<()> {
    let channel = DingTalkChannel::new(DingTalkConfig::new(
        "fixture-client".into(),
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
    Ok(())
}

#[tokio::test]
async fn direct_send_rejects_retired_generation_before_channel_state() -> Result<()> {
    let channel = DingTalkChannel::new(DingTalkConfig::new(
        "fixture-client".into(),
        "fixture-secret".into(),
    ))?;
    let fence = ChannelDeliveryFence::new("retired-dingtalk".to_string());
    fence.retire();
    let result = channel
        .send(
            OutboundMessage::new("dingtalk", "conversation", ChatType::Direct, "stale")
                .with_delivery_fence(fence),
        )
        .await;
    if !matches!(
        result,
        Err(ReactError::Channel(ref error))
            if matches!(
                error.as_ref(),
                ChannelError::StaleDelivery { incarnation_id }
                    if incarnation_id == "retired-dingtalk"
            )
    ) {
        return Err(ReactError::Other(
            "DingTalk direct send did not reject the retired generation first".to_string(),
        ));
    }
    Ok(())
}

struct RecordingHandler {
    received: Arc<Mutex<Vec<InboundMessage>>>,
}

#[async_trait]
impl MessageHandler for RecordingHandler {
    async fn handle(&self, msg: InboundMessage) -> Result<OutboundMessage> {
        self.received
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(msg.clone());
        Ok(OutboundMessage::new(
            &msg.channel_id,
            msg.reply_target(),
            msg.chat_type,
            "pong",
        ))
    }

    async fn reply(&self, _msg: OutboundMessage) -> Result<()> {
        Ok(())
    }
}

fn callback_frame() -> Value {
    let callback = json!({
        "conversationId": "cid-direct",
        "conversationType": "1",
        "senderStaffId": "staff-1",
        "senderId": "encrypted-sender",
        "msgId": "msg-fixture-1",
        "msgtype": "text",
        "text": {"content": "hello"},
        "sessionWebhook": "SESSION_WEBHOOK",
        "sessionWebhookExpiredTime": now_ms() + 600_000,
        "createAt": 1_700_000_000_000i64,
        "robotCode": "robot-fixture",
    });
    json!({
        "specVersion": "1.0",
        "type": "CALLBACK",
        "headers": {
            "topic": DINGTALK_BOT_MESSAGE_TOPIC,
            "messageId": "frame-callback",
            "contentType": "application/json",
            "time": "1700000000000",
        },
        "data": callback.to_string(),
    })
}

fn ping_frame() -> Value {
    json!({
        "specVersion": "1.0",
        "type": "SYSTEM",
        "headers": {
            "topic": "ping",
            "messageId": "frame-ping",
            "contentType": "application/json",
        },
        "data": "{\"opaque\":\"opaque-fixture\"}",
    })
}

#[tokio::test]
async fn stream_fixture_receives_message_replies_and_acks()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::start().await?;
    let config = DingTalkConfig::new("fixture-client".into(), "fixture-secret".into())
        .with_api_domain(format!("http://{}", fixture.api_address));
    let mut channel = DingTalkChannel::new(config)?;
    let received = Arc::new(Mutex::new(Vec::new()));
    let handler = Arc::new(RecordingHandler {
        received: received.clone(),
    });
    channel.start(handler).await?;
    let mut status = channel
        .transport_status()
        .ok_or("missing DingTalk transport observation")?;
    timeout(
        Duration::from_secs(5),
        status.wait_for(|snapshot| {
            snapshot.phase == ChannelTransportPhase::Ready
                && snapshot.evidence == Some(ChannelTransportEvidence::DingTalkStreamConnected)
        }),
    )
    .await??;

    {
        let open = FixtureState::lock(&fixture.state.open_requests);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0]["clientId"], "fixture-client");
        assert_eq!(open[0]["clientSecret"], "fixture-secret");
        assert_eq!(
            open[0]["subscriptions"][0]["topic"],
            DINGTALK_BOT_MESSAGE_TOPIC
        );
        assert_eq!(open[0]["subscriptions"][0]["type"], "CALLBACK");
        assert!(
            open[0]["ua"]
                .as_str()
                .is_some_and(|ua| ua.starts_with("echo-agent/"))
        );
    }

    let mut frame = callback_frame();
    let webhook = format!(
        "http://{}/robot/sendBySession?session=fixture",
        fixture.api_address
    );
    frame["data"] = json!(
        serde_json::from_str::<Value>(
            frame["data"]
                .as_str()
                .ok_or("callback fixture missing data")?
        )?
        .to_string()
        .replace("SESSION_WEBHOOK", &webhook)
    );
    let callback_data = frame["data"].clone();
    fixture.send(frame)?;
    fixture.send(ping_frame())?;

    let ack = fixture.ack_for("frame-callback").await?;
    assert_eq!(ack["code"], 200);
    assert_eq!(ack["headers"]["contentType"], "application/json");
    let ack_data: Value = serde_json::from_str(ack["data"].as_str().ok_or("ACK missing data")?)?;
    assert!(ack_data["response"].is_null());
    let ping = fixture.ack_for("frame-ping").await?;
    assert_eq!(ping["code"], 200);
    let ping_data: Value =
        serde_json::from_str(ping["data"].as_str().ok_or("ping ACK missing data")?)?;
    assert_eq!(ping_data["opaque"], "opaque-fixture");

    timeout(
        Duration::from_secs(5),
        fixture.state.webhook_ready.notified(),
    )
    .await?;
    {
        let requests = FixtureState::lock(&fixture.state.webhook_requests);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["msgtype"], "markdown");
        assert_eq!(requests[0]["markdown"]["text"], "pong");
        assert_eq!(requests[0]["markdown"]["title"], "pong");
    }
    {
        let messages = received
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].channel_id, "dingtalk");
        assert_eq!(messages[0].sender_id, "staff:staff-1");
        assert_eq!(messages[0].chat_id, "cid-direct");
        assert_eq!(messages[0].chat_type, ChatType::Direct);
        assert_eq!(messages[0].text, "hello");
        assert_eq!(messages[0].message_id, "msg-fixture-1");
    }

    // A duplicate push is acknowledged but not admitted twice.
    let mut duplicate = callback_frame();
    duplicate["headers"]["messageId"] = json!("frame-duplicate");
    duplicate["data"] = callback_data;
    fixture.send(duplicate)?;
    let duplicate_ack = fixture.ack_for("frame-duplicate").await?;
    assert_eq!(duplicate_ack["code"], 200);
    assert_eq!(
        received
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len(),
        1
    );
    assert_eq!(FixtureState::lock(&fixture.state.webhook_requests).len(), 1);

    timeout(Duration::from_secs(5), channel.stop()).await??;
    let stopped = channel
        .transport_status()
        .ok_or("missing DingTalk transport observation after stop")?;
    assert_eq!(stopped.borrow().phase, ChannelTransportPhase::Stopped);
    fixture.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn send_without_a_session_route_is_not_attempted()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::start().await?;
    let config = DingTalkConfig::new("fixture-client".into(), "fixture-secret".into())
        .with_api_domain(format!("http://{}", fixture.api_address));
    let mut channel = DingTalkChannel::new(config)?;
    channel
        .start(Arc::new(RecordingHandler {
            received: Arc::new(Mutex::new(Vec::new())),
        }))
        .await?;
    let result = timeout(
        Duration::from_secs(5),
        channel.send(OutboundMessage::new(
            "dingtalk",
            "cid-unknown",
            ChatType::Direct,
            "hello",
        )),
    )
    .await?;
    assert!(result.is_err());
    assert!(
        FixtureState::lock(&fixture.state.webhook_requests).is_empty(),
        "missing route must not attempt a network request"
    );
    timeout(Duration::from_secs(5), channel.stop()).await??;
    fixture.shutdown().await?;
    Ok(())
}

#[test]
fn explicit_negative_or_malformed_group_mention_is_not_admitted() -> Result<()> {
    let mut data = payload();
    data["conversationType"] = json!("2");
    for flag in [json!(false), json!("true"), Value::Null] {
        data["isInAtList"] = flag;
        assert!(parse_callback(&data)?.is_none());
    }
    data["isInAtList"] = json!(true);
    assert!(parse_callback(&data)?.is_some());
    data["conversationType"] = json!("1");
    data["isInAtList"] = json!(false);
    assert!(parse_callback(&data)?.is_some());
    Ok(())
}

#[test]
fn reading_or_refreshing_a_full_cache_keeps_other_live_routes() {
    let config = DingTalkConfig::new("client".into(), "secret".into());
    let store = RouteStore::default();
    let webhook = "https://oapi.dingtalk.com/robot/sendBySession?session=fixture";
    let expiry = now_ms() + 600_000;
    for n in 0..ROUTE_CAPACITY {
        assert!(store.capture(&config, &n.to_string(), webhook, expiry + n as i64));
    }
    assert!(store.route("0").is_some());
    assert!(store.capture(&config, "1", webhook, expiry + 10_000));
    assert!(store.route("0").is_some());
    assert!(store.capture(&config, "new", webhook, expiry + 20_000));
    assert!(store.route("0").is_none());
    assert!(store.route("1").is_some());
    assert!(store.route("new").is_some());
    assert_eq!(store.lock().len(), ROUTE_CAPACITY);
}

#[tokio::test]
async fn disconnect_without_message_id_requests_fresh_registration()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::start().await?;
    let config = DingTalkConfig::new("fixture-client".into(), "fixture-secret".into())
        .with_api_domain(format!("http://{}", fixture.api_address));
    let mut channel = DingTalkChannel::new(config)?;
    channel
        .start(Arc::new(RecordingHandler {
            received: Arc::default(),
        }))
        .await?;
    let mut status = channel.transport_status().ok_or("no status")?;
    timeout(
        Duration::from_secs(5),
        status.wait_for(|s| s.phase == ChannelTransportPhase::Ready),
    )
    .await??;
    fixture.send(json!({
        "type":"SYSTEM", "headers":{"topic":"disconnect","contentType":"application/json"},
        "data":"{\"reason\":\"connection is expired\"}"
    }))?;
    timeout(
        Duration::from_secs(4),
        status.wait_for(|s| s.phase == ChannelTransportPhase::Disconnected && s.evidence.is_none()),
    )
    .await??;
    timeout(
        Duration::from_secs(5),
        status.wait_for(|s| s.phase == ChannelTransportPhase::Ready),
    )
    .await??;
    assert_eq!(FixtureState::lock(&fixture.state.open_requests).len(), 2);
    fixture.send(ping_frame())?;
    assert_eq!(fixture.ack_for("frame-ping").await?["code"], 200);
    channel.stop().await?;
    fixture.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn unusable_webhook_does_not_consume_message_id()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::start().await?;
    let config = DingTalkConfig::new("fixture-client".into(), "fixture-secret".into())
        .with_api_domain(format!("http://{}", fixture.api_address));
    let mut channel = DingTalkChannel::new(config)?;
    let received = Arc::new(Mutex::new(Vec::new()));
    channel
        .start(Arc::new(RecordingHandler {
            received: received.clone(),
        }))
        .await?;
    let mut frame = callback_frame();
    let mut data = payload();
    data["sessionWebhook"] = json!(format!(
        "http://{}/robot/sendBySession?session=test",
        fixture.api_address
    ));
    data["sessionWebhookExpiredTime"] = json!(now_ms() - 1);
    frame["data"] = data.clone();
    fixture.send(frame.clone())?;
    assert_eq!(fixture.ack_for("frame-callback").await?["code"], 200);
    assert!(
        received
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );
    data["sessionWebhookExpiredTime"] = json!(now_ms() + 600_000);
    frame["data"] = data;
    frame["headers"]["messageId"] = json!("corrected");
    fixture.send(frame)?;
    assert_eq!(fixture.ack_for("corrected").await?["code"], 200);
    assert_eq!(received.lock().unwrap_or_else(|p| p.into_inner()).len(), 1);
    timeout(
        Duration::from_secs(5),
        fixture.state.webhook_ready.notified(),
    )
    .await?;
    channel.stop().await?;
    fixture.shutdown().await?;
    Ok(())
}

#[test]
fn session_webhook_must_belong_to_dingtalk_or_the_configured_gateway() -> Result<()> {
    let config = DingTalkConfig::new("client".into(), "secret".into());
    for url in [
        "http://oapi.dingtalk.com/robot/sendBySession?session=test",
        "https://example.invalid/robot/sendBySession?session=test",
        "https://oapi.dingtalk.com:9999/robot/sendBySession?session=test",
        "https://oapi.dingtalk.com/robot/send?session=test",
        "https://oapi.dingtalk.com/robot/sendBySession?session=",
        "https://user@oapi.dingtalk.com/robot/sendBySession?session=test",
    ] {
        assert!(!config.allows_webhook(url));
    }
    let private = config
        .clone()
        .with_api_domain("https://gateway.example".into());
    private.validate()?;
    assert!(private.allows_webhook("https://gateway.example/robot/sendBySession?session=test"));
    for invalid in [
        "http://api.dingtalk.com",
        "https://user@example.invalid",
        "https://example.invalid?ticket=fixture",
    ] {
        assert!(
            config
                .clone()
                .with_api_domain(invalid.into())
                .validate()
                .is_err()
        );
    }
    Ok(())
}

struct RejectFirst(std::sync::atomic::AtomicUsize);

#[async_trait]
impl MessageHandler for RejectFirst {
    async fn handle(&self, msg: InboundMessage) -> Result<OutboundMessage> {
        if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            return Err(ReactError::Other("fixture admission rejected".into()));
        }
        Ok(OutboundMessage::new(
            &msg.channel_id,
            msg.reply_target(),
            msg.chat_type,
            "accepted",
        ))
    }

    async fn reply(&self, _msg: OutboundMessage) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn rejected_admission_can_be_retried_but_success_is_deduplicated()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::start().await?;
    let config = DingTalkConfig::new("fixture-client".into(), "fixture-secret".into())
        .with_api_domain(format!("http://{}", fixture.api_address));
    let mut channel = DingTalkChannel::new(config)?;
    let handler = Arc::new(RejectFirst(Default::default()));
    channel.start(handler.clone()).await?;
    let mut data = payload();
    data["sessionWebhook"] = json!(format!(
        "http://{}/robot/sendBySession?session=test",
        fixture.api_address
    ));
    for (id, code) in [("rejected", 500), ("admitted", 200), ("duplicate", 200)] {
        let mut frame = callback_frame();
        frame["data"] = data.clone();
        frame["headers"]["messageId"] = json!(id);
        fixture.send(frame)?;
        assert_eq!(fixture.ack_for(id).await?["code"], code);
    }
    timeout(Duration::from_secs(5), fixture.wait_for_reply("accepted")).await?;
    channel.stop().await?;
    assert_eq!(handler.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(fixture.replies().len(), 1);
    fixture.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn webhook_outcomes_do_not_follow_redirects_or_echo_response_content()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use axum::{Json, response::Redirect, routing::post};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let app = axum::Router::new()
        .route(
            "/redirect",
            post(|| async { Redirect::temporary("/accepted") }),
        )
        .route("/accepted", post(|| async { Json(json!({"errcode":0})) }))
        .route(
            "/rejected",
            post(|| async { Json(json!({"errcode":123,"errmsg":"private-text"})) }),
        )
        .route(
            "/missing",
            post(|| async { Json(json!({"errmsg":"private-text"})) }),
        )
        .route("/invalid", post(|| async { "private-text" }));
    let shutdown = CancellationToken::new();
    let signal = shutdown.clone();
    let task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(signal.cancelled_owned())
            .await
    });
    let client = api::http_client()?;
    for (path, expected) in [
        ("redirect", OutboundSendOutcome::Rejected),
        ("accepted", OutboundSendOutcome::Accepted),
        ("rejected", OutboundSendOutcome::Rejected),
        ("missing", OutboundSendOutcome::Unknown),
        ("invalid", OutboundSendOutcome::Unknown),
    ] {
        let route = Route {
            webhook: format!("http://{addr}/{path}?session=fixture"),
            expires_at_ms: now_ms() + 60_000,
        };
        let (outcome, result) = api::send_session_webhook(&client, &route, "test", "secret").await;
        assert_eq!(outcome, expected);
        assert_eq!(result.is_ok(), outcome == OutboundSendOutcome::Accepted);
        if let Err(error) = result {
            assert!(!error.to_string().contains("private-text"));
        }
    }
    shutdown.cancel();
    task.await??;
    Ok(())
}
