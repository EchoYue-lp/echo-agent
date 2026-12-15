# ADR 0116 企业微信智能机器人长连接

## 背景和候选

桌面宿主无法假定有公网回调地址。群消息推送 Webhook 只提供发送入口，智能机器人 HTTP 回调需要可达的服务地址。[企微长连接协议](https://developer.work.weixin.qq.com/document/path/101463) 支持从本机发起 WSS 连接。[官方 SDK](https://github.com/WecomTeam/aibot-node-sdk/blob/main/src/ws.ts) 对同一请求串行等待回执，被新实例替换后停止重连。[企微 OpenClaw 插件](https://github.com/WecomTeam/wecom-openclaw-plugin) 将机器人连接、群和成员授权分开配置。

## 决策与影响

智能机器人可手动配置，也可由宿主调用 `wecom::bot_qr::BotQrApi` 扫码配对。扫码协议参考[企微接入工具 1.1.1](https://unpkg.com/@wecom/wecom-openclaw-cli@1.1.1/dist/utils/qrcode.js)，该工具的接口可能随版本变化。客户端仅向企微固定 HTTPS 地址请求，拒绝重定向，核对授权链接的域名、路径与本次查询码。宿主负责二维码展示、取消、超时、保存和连接。扫码得到的是机器人凭据，成员授权由宿主单独管理。

复用 channels feature 的 WebSocket 客户端、ChannelPlugin、SessionHandler 和 Store。由宿主提供授权范围、独立的协议存储和凭据代际。插件向服务端订阅成功才发布 WecomSubscribed。普通断线退避重连，认证拒绝和连接被替换时需要手动处理。

宿主显式选择所有成员、仅单聊或指定名单。协议层先验证机器人与回调身份，再按当前范围接收。名单模式下空名单拒绝所有人。推送单独验证目标身份与原凭据代际的交互记录，开放成员范围不会自动授权陌生目标接收主动推送。

按机器人和 msgid 条件写入，普通聊天、重置和审批命令共用排重入口。加入排重记录后若进程在执行前退出，原回调不会自动重做，使用者需要检查原会话后发新请求。只缓存最近的联系身份供宿主配置授权。群聊与单聊使用独立的会话标识，群内保留原发送者身份。流式回复保留原 req_id 和 stream.id，推送独立分配 req_id。进程内按目标会话共享分钟和小时额度，平台依旧可能拒绝超额消息。

消息写入连接后缺少可核实响应时保留 Unknown。平台接纳、使用者收到、执行结果及连接是否就绪分别观察。插件不会启动第二个 Agent 或独立调度器。
