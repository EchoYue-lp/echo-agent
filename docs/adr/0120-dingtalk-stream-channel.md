# ADR 0120 钉钉机器人 Stream 长连接渠道

## 背景和候选

echo-agent 的渠道能力已有 QQ Bot、飞书、企业微信和个人微信。桌面宿主不能假定有公网回调地址；钉钉企业内部应用机器人的 Stream 模式由本机主动建立 WebSocket，官方协议说明了连接注册、系统 ping/disconnect 与机器人消息回调。[钉钉 Stream 协议](https://open.dingtalk.com/document/direction/stream-mode-protocol-access-description)使用一次性 ticket 注册连接，再以 `CALLBACK` 订阅 `/v1.0/im/bot/messages/get`；机器人消息的回调 data 包含会话、发送者、消息类型与短期 `sessionWebhook`。

可选方案包括：只支持自定义群机器人 Webhook（不能接收消息）、要求用户提供公网 HTTP 回调地址（违背桌面应用前提）、或复用官方 Java/Node SDK 另起网关进程（复制运行循环与凭据边界）。选择在现有 `ChannelPlugin`、`ChannelManager`、发送队列与传输观察内实现本机 Stream 客户端和会话 Webhook 回复。

## 决策与影响

- `echo-integration` 新增 `channels::dingtalk::{DingTalkChannel, DingTalkConfig}`，在 `channels` feature 下导出。配置只有 Client ID、Client Secret 与可替换的 API 基址；Debug 输出不暴露 Secret，错误与日志经过凭据和 URL 脱敏。
- 每个渠道实例只持有一条 Stream 连接。启动任务按退避重连，每次重连重新向 `/v1.0/gateway/connections/open` 注册新 ticket；ticket 不落盘、不复用。只有 WebSocket 握手成功才发布 `ChannelTransportEvidence::DingTalkStreamConnected` 的 Ready 观察，它不代表消息送达。
- 只订阅机器人消息回调，不订阅 `EVENT`。系统 ping 以原 `messageId` 和 `opaque` 应答，即使 disconnect 缺少 `messageId` 也重新注册并重连。机器人回调在宿主确认准入后才记录 `msgId`，五分钟内对重复回调逐次应答，不重复执行。记录容量为 4096，满时淘汰最早的记录。错误帧不携带凭据或原始消息正文到日志。
- 仅处理机器人单聊和群内 @ 的文字消息（含富文本文字、语音识别结果与媒体占位文本）。群聊与单聊分别以 `conversationId` 为会话目标；发送者优先使用 `senderStaffId` 并以 `staff:` 命名空间隔离，缺省使用 `senderId` 的 `sender:` 命名空间。未知会话类型、缺失身份或空文本不进入 Agent。
- 群聊遵循机器人订阅的 @ 语义，兼容省略可选字段 `isInAtList` 的回调。若该字段存在，只有布尔值 `true` 可以进入 Agent。
- 生产注册使用 HTTPS，连接使用 WSS。会话回复只接受钉钉官方 `oapi.dingtalk.com` 或配置基址同源的 `/robot/sendBySession`，要求非空 `session` 参数。禁用自动重定向，HTTP 错误仅保留状态或平台错误码，避免凭据与消息内容随错误回显。回环 HTTP 和 WS 仅供测试。
- 回复只通过随入站消息下发的 `sessionWebhook` 发送 Markdown 消息。该地址是短期凭证，只保存在当前渠道实例内存中，以 `conversationId` 为键、按过期时间清理并限制容量；换实例或过期后必须等用户的新消息刷新。发送以 HTTP 成功且 `errcode == 0` 为平台接纳；明确的非零错误或非 2xx 为 Rejected，网络失败或无法确认的响应为 Unknown，不自动重发。渠道停止关闭新准入、取消连接并等待原发送任务与 dispatch owner 结算。
- 本实现不包含主动推送、互动卡片、媒体上传、事件订阅和定时任务/后台任务通知。需要主动通知的宿主应使用其它渠道或基于开放平台接口扩展，而不能把短期会话 Webhook 持久化为定时目的地。

本地 fixture 覆盖连接注册、WebSocket 回调、ACK、会话 Webhook 回复、重复消息排重与无路由不触网；真实钉钉组织、应用权限和手机端收件需单独验收。官方参数语义以[机器人接收消息](https://open.dingtalk.com/document/development/receive-message.md)与 [Stream 协议描述](https://open-dingtalk.github.io/developerpedia/docs/learn/stream/protocol/)为准。
