use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
fn config() -> WecomConfig {
    WecomConfig {
        bot_id: "bot".into(),
        secret: "hidden".into(),
        generation: "one".into(),
        access: WecomAccess::Allowlist,
        users: vec!["u".into()],
        groups: vec!["g".into()],
        direct: true,
    }
}
fn incoming() -> Value {
    json!({"cmd":"aibot_msg_callback","headers":{"req_id":"r"},"body":{"aibotid":"bot","msgid":"m","chattype":"group","chatid":"g","from":{"userid":"u"},"msgtype":"text","text":{"content":"@Echo /reply test"}}})
}
#[tokio::test]
async fn access_and_duplicate_are_checked_before_dispatch() -> Result<()> {
    let config = config();
    let store = super::super::weixin::test_store();
    let channel = WecomChannel::new(config.clone(), store.clone())?;
    let cb = parse(&config, &incoming()).ok_or_else(|| error("missing"))?;
    assert_eq!(cb.message.text, "/reply test");
    let mut invalid = incoming();
    invalid["body"]["from"]["userid"] = json!("other");
    assert!(
        !channel
            .sender
            .admit(&parse(&config, &invalid).ok_or_else(|| error("invalid"))?)
            .await?
    );
    invalid["body"]["msgtype"] = json!("mixed");
    assert!(parse(&config, &invalid).is_none());
    assert!(channel.sender.admit(&cb).await?);
    let restarted = WecomChannel::new(config, store)?;
    assert!(!restarted.sender.admit(&cb).await?);
    assert!(restarted.sender.interacted(ChatType::Group, "g").await?);
    assert!(!restarted.sender.interacted(ChatType::Direct, "u").await?);
    Ok(())
}
#[tokio::test]
async fn access_modes_apply_to_unknown_peers_and_bound_pushes() -> Result<()> {
    for (mode, dm, group) in [
        (WecomAccess::All, true, true),
        (WecomAccess::DirectOnly, true, false),
        (WecomAccess::Allowlist, false, false),
    ] {
        let cfg = WecomConfig {
            access: mode,
            users: vec![],
            groups: vec![],
            direct: false,
            ..config()
        };
        let channel = WecomChannel::new(cfg.clone(), super::super::weixin::test_store())?;
        for (kind, name, peer, expected) in [
            (ChatType::Direct, "single", "u", dm),
            (ChatType::Group, "group", "g", group),
        ] {
            assert!(!channel.sender.interacted(kind, peer).await?);
            let mut frame = incoming();
            frame["body"]["chattype"] = json!(name);
            frame["body"]["msgid"] = json!(name);
            let cb = parse(&cfg, &frame).ok_or_else(|| error("missing callback"))?;
            assert_eq!(channel.sender.admit(&cb).await?, expected);
            assert_eq!(channel.sender.interacted(kind, peer).await?, expected);
            assert!(!channel.sender.admit(&cb).await?);
            assert!(!channel.sender.interacted(kind, "other").await?);
        }
        assert!(!cfg.allows(ChatType::Direct, "unknown"));
        assert!(!cfg.allows(ChatType::Group, ""));
    }
    Ok(())
}
struct Handler(Arc<AtomicUsize>);
#[async_trait]
impl MessageHandler for Handler {
    async fn handle(&self, msg: InboundMessage) -> Result<OutboundMessage> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(OutboundMessage::new(
            "wecom",
            msg.chat_id,
            msg.chat_type,
            "已处理",
        ))
    }
    async fn reply(&self, _: OutboundMessage) -> Result<()> {
        Ok(())
    }
}
type Peer = WebSocketStream<tokio::net::TcpStream>;
async fn receive(ws: &mut Peer) -> Result<Value> {
    let text = timeout(Duration::from_secs(5), ws.next())
        .await
        .ok()
        .flatten()
        .and_then(|r| r.ok())
        .and_then(|m| m.into_text().ok())
        .ok_or_else(|| error("no frame"))?;
    serde_json::from_str(&text).map_err(|_| error("bad frame"))
}
async fn emit(ws: &mut Peer, v: Value) -> Result<()> {
    ws.send(Message::Text(v.to_string()))
        .await
        .map_err(|_| error("send"))
}
async fn authenticate(listener: &tokio::net::TcpListener, code: i64) -> Result<Peer> {
    let (tcp, _) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .map_err(|_| error("timeout"))?
        .map_err(|_| error("accept"))?;
    let mut ws = tokio_tungstenite::accept_async(tcp)
        .await
        .map_err(|_| error("upgrade"))?;
    let frame = receive(&mut ws).await?;
    assert_eq!(frame["cmd"], "aibot_subscribe");
    assert_eq!(frame["body"]["bot_id"], "bot");
    emit(
        &mut ws,
        json!({"headers":frame["headers"],"errcode":code,"errmsg":"hidden"}),
    )
    .await?;
    Ok(ws)
}
#[tokio::test]
async fn websocket_stream_reconnect_push_and_displacement()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut plugin = WecomChannel::new(config(), super::super::weixin::test_store())?
        .for_local_fixture(listener.local_addr()?)?;
    let count = Arc::new(AtomicUsize::new(0));
    plugin.start(Arc::new(Handler(count.clone()))).await?;
    let mut ws = authenticate(&listener, 0).await?;
    emit(&mut ws, incoming()).await?;
    emit(&mut ws, incoming()).await?;
    let mut stream = None;
    for finish in [false, true] {
        let frame = receive(&mut ws).await?;
        assert_eq!(frame["headers"]["req_id"], "r");
        assert_eq!(frame["body"]["stream"]["finish"], finish);
        assert_eq!(frame["body"]["stream"]["content"], "已处理");
        let id = frame["body"]["stream"]["id"].clone();
        assert_eq!(stream.get_or_insert(id.clone()), &id);
        emit(&mut ws, json!({"headers":frame["headers"],"errcode":0})).await?;
    }
    assert_eq!(count.load(Ordering::SeqCst), 1);
    drop(ws);
    let mut ws = authenticate(&listener, 0).await?;
    let mut status = plugin.status.subscribe();
    timeout(
        WAIT,
        status.wait_for(|s| s.phase == ChannelTransportPhase::Ready),
    )
    .await??;
    let sender = plugin.sender();
    let send = tokio::spawn(async move { sender.push(ChatType::Group, "g", "通知").await });
    let push = receive(&mut ws).await?;
    assert_eq!(push["cmd"], "aibot_send_msg");
    assert_eq!(push["body"]["chat_type"], 2);
    emit(&mut ws, json!({"headers":push["headers"],"errcode":42})).await?;
    assert_eq!(send.await??, SendResult::Rejected(42));
    emit(
        &mut ws,
        json!({"cmd":"aibot_event_callback","body":{"event":{"eventtype":"disconnected_event"}}}),
    )
    .await?;
    timeout(
        WAIT,
        status.wait_for(|s| s.phase == ChannelTransportPhase::Failed),
    )
    .await??;
    assert!(
        timeout(Duration::from_millis(1250), listener.accept())
            .await
            .is_err()
    );
    plugin.stop().await?;
    plugin.start(Arc::new(Handler(count))).await?;
    let _ws = authenticate(&listener, 400).await?;
    let mut status = plugin.status.subscribe();
    timeout(
        WAIT,
        status.wait_for(|s| s.phase == ChannelTransportPhase::Failed),
    )
    .await??;
    assert!(!format!("{:?}", status.borrow()).contains("hidden"));
    plugin.stop().await?;
    Ok(())
}

#[tokio::test]
async fn direct_push_waits_for_subscription_and_lost_ack_is_unknown()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut plugin = WecomChannel::new(config(), super::super::weixin::test_store())?
        .for_local_fixture(listener.local_addr()?)?;
    let sender = plugin.sender();
    let mut dm = incoming();
    dm["body"]["chattype"] = json!("single");
    dm["body"]["text"]["content"] = json!("hello");
    let cb = parse(&config(), &dm).ok_or("missing dm")?;
    assert_eq!(cb.message.chat_type, ChatType::Direct);
    assert!(sender.admit(&cb).await?);
    plugin.start(Arc::new(Handler(Arc::default()))).await?;
    let push = tokio::spawn(async move {
        assert!(sender.wait_connected().await);
        sender.push(ChatType::Direct, "u", "完成").await
    });
    let mut ws = authenticate(&listener, 0).await?;
    let frame = receive(&mut ws).await?;
    assert_eq!(frame["body"]["chatid"], "u");
    assert_eq!(frame["body"]["chat_type"], 1);
    emit(&mut ws, json!({"headers":{"req_id":"other"},"errcode":0})).await?;
    drop(ws);
    assert_eq!(push.await??, SendResult::Unknown);
    plugin.stop().await?;
    Ok(())
}

#[tokio::test]
async fn verified_conversations_restore_preexisting_receipts_without_replaying_input() -> Result<()>
{
    let store = super::super::weixin::test_store();
    let config = config();
    let ns = config.namespace();
    for (kind, peer) in [
        (ChatType::Direct, "u"),
        (ChatType::Group, "g"),
        (ChatType::Group, "other"),
    ] {
        store
            .put(&ns, &target("bot", kind, peer), json!(true))
            .await?;
    }
    store
        .put(&ns, &target("different", ChatType::Group, "g"), json!(true))
        .await?;
    store.put(&ns, "malformed", json!(true)).await?;
    store
        .put(
            &ns,
            &target("bot", ChatType::Direct, "hidden"),
            json!(false),
        )
        .await?;
    let sender = WecomChannel::new(config.clone(), store.clone())?.sender();
    assert!(sender.discovered().await.is_empty());
    let rows = sender.verified_conversations().await?;
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .any(|(kind, peer, _)| *kind == ChatType::Direct && peer == "u")
    );
    assert!(
        rows.iter()
            .any(|(kind, peer, _)| *kind == ChatType::Group && peer == "g")
    );
    let direct = WecomChannel::new(
        WecomConfig {
            access: WecomAccess::DirectOnly,
            ..config.clone()
        },
        store.clone(),
    )?;
    assert_eq!(direct.sender().verified_conversations().await?.len(), 1);
    let other = WecomChannel::new(
        WecomConfig {
            generation: "new".into(),
            ..config
        },
        store,
    )?;
    assert!(other.sender().verified_conversations().await?.is_empty());
    Ok(())
}
