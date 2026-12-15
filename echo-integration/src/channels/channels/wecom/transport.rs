use super::*;

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
enum End {
    Retry,
    Replaced,
    Denied,
    Stop,
}
fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

async fn write(ws: &mut Socket, frame: Value) -> bool {
    matches!(
        timeout(WAIT, ws.send(Message::Text(frame.to_string()))).await,
        Ok(Ok(()))
    )
}
async fn read(ws: &mut Socket) -> Option<Value> {
    loop {
        match ws.next().await?.ok()? {
            Message::Text(text) => return serde_json::from_str(&text).ok(),
            Message::Ping(_) | Message::Pong(_) => continue,
            _ => return None,
        }
    }
}
async fn subscribe(endpoint: &str, config: &WecomConfig) -> std::result::Result<Socket, End> {
    let (mut ws, _) = tokio_tungstenite::connect_async(endpoint)
        .await
        .map_err(|_| End::Retry)?;
    let req = id();
    let subscription = json!({
        "cmd":"aibot_subscribe",
        "headers":{"req_id":req},
        "body":{"bot_id":config.bot_id,"secret":config.secret}
    });
    if !write(&mut ws, subscription).await {
        return Err(End::Retry);
    }
    let ack = read(&mut ws).await.ok_or(End::Retry)?;
    if field(&ack, "/headers/req_id") != Some(&req) || ack.get("cmd").is_some() {
        return Err(End::Retry);
    }
    match ack.get("errcode").and_then(Value::as_i64) {
        Some(0) => Ok(ws),
        Some(_) => Err(End::Denied),
        None => Err(End::Retry),
    }
}
pub(super) async fn run(
    endpoint: String,
    sender: WecomSender,
    live: watch::Sender<Option<Connection>>,
    status: TransportStatus,
    handler: Arc<dyn MessageHandler>,
) -> Result<()> {
    let mut guard = status.task_guard();
    let mut delay = 1u64;
    let mut jobs = JoinSet::new();
    let mut failed = false;
    loop {
        status.publish(ChannelTransportPhase::Connecting, None, None);
        let connected = tokio::select! {
            _=sender.cancel.cancelled()=>break,
            value=timeout(WAIT,subscribe(&endpoint,&sender.config))=>value.unwrap_or(Err(End::Retry)),
        };
        let end = match connected {
            Err(end) => end,
            Ok(socket) => {
                delay = 1;
                let (tx, rx) = mpsc::channel(64);
                live.send_replace(Some(tx.clone()));
                status.publish(
                    ChannelTransportPhase::Ready,
                    Some(ChannelTransportEvidence::WecomSubscribed),
                    None,
                );
                let end = serve(socket, &sender, &handler, tx, rx, &mut jobs, &mut failed).await;
                live.send_replace(None);
                end
            }
        };
        match end {
            End::Stop => break,
            End::Replaced | End::Denied => {
                let reason = if matches!(end, End::Denied) {
                    "企业微信认证失败，请核对 Bot ID 和长连接密钥"
                } else {
                    "机器人已在其他实例连接，自动重连已停止"
                };
                status.publish(ChannelTransportPhase::Failed, None, Some(reason.into()));
                break;
            }
            End::Retry => {
                status.publish(
                    ChannelTransportPhase::Disconnected,
                    None,
                    Some("企业微信连接中断，等待重连".into()),
                );
                tokio::select! {_=sender.cancel.cancelled()=>break,_=tokio::time::sleep(Duration::from_secs(delay))=>{}}
                delay = delay.saturating_mul(2).min(60);
            }
        }
    }
    sender.cancel.cancel();
    while let Some(result) = jobs.join_next().await {
        failed |= result.is_err();
    }
    guard.finish();
    if failed {
        return Err(error("企业微信消息处理任务异常退出"));
    }
    Ok(())
}

async fn serve(
    mut ws: Socket,
    sender: &WecomSender,
    handler: &Arc<dyn MessageHandler>,
    tx: Connection,
    mut rx: mpsc::Receiver<Request>,
    jobs: &mut JoinSet<()>,
    failed: &mut bool,
) -> End {
    let mut heartbeat = tokio::time::interval(Duration::from_secs(30));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let mut ping: Option<String> = None;
    let mut pending = HashMap::<String, (Instant, oneshot::Sender<SendResult>)>::new();
    loop {
        let deadline = pending.values().map(|(t, _)| *t).min();
        tokio::select! {
            _=sender.cancel.cancelled()=>return End::Stop,
            result=jobs.join_next(),if !jobs.is_empty()=>{ *failed |= result.is_some_and(|r| r.is_err()); }
            // 超时后更换连接，迟到的同 req_id 回执不能确认下一次刷新。
            _=tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)),if deadline.is_some()=>return End::Retry,
            _=heartbeat.tick()=>{
                if ping.is_some(){return End::Retry;}
                let req=id();
                if !write(&mut ws,json!({"cmd":"ping","headers":{"req_id":req}})).await{return End::Retry;}
                ping=Some(req);
            }
            Some(item)=rx.recv()=>{
                if item.receipt.is_closed(){continue;}
                if sender.cancel.is_cancelled(){let _=item.receipt.send(SendResult::NotSent);return End::Stop;}
                if pending.contains_key(&item.req) || ping.as_ref()==Some(&item.req) {
                    let _=item.receipt.send(SendResult::NotSent);
                    continue;
                }
                if !write(&mut ws,item.body).await{return End::Retry;}
                pending.insert(item.req,(Instant::now()+WAIT,item.receipt));
            }
            frame=read(&mut ws)=>{
                let Some(frame)=frame else{return End::Retry};
                if frame.get("cmd").is_some() {
                    if frame.get("cmd").and_then(Value::as_str)==Some("aibot_event_callback") &&
                        field(&frame,"/body/event/eventtype")==Some("disconnected_event"){
                        return End::Replaced;
                    }
                    if let Some(callback)=parse(&sender.config,&frame){
                        if jobs.len()>=128 {tracing::warn!("企业微信并发请求已达上限");continue;}
                        let sender=sender.clone();
                        let handler=handler.clone();
                        let tx=tx.clone();
                        jobs.spawn(async move{
                            if reply::drive(sender,handler,tx,callback).await.is_err(){
                                tracing::warn!("企业微信请求未能完成处理或投递");
                            }
                        });
                    }
                    continue;
                }
                let Some(req)=field(&frame,"/headers/req_id") else{continue;};
                let code=frame.get("errcode").and_then(Value::as_i64);
                if ping.as_deref()==Some(req){
                    if code!=Some(0){return End::Retry;}
                    ping=None;
                }else if let Some((_,receipt))=pending.remove(req) {
                    let _=receipt.send(match code {Some(0)=>SendResult::Accepted,Some(code)=>SendResult::Rejected(code),None=>SendResult::Unknown});
                }
            }
        }
    }
}
