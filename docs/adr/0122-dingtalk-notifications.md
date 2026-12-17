# ADR 0122 钉钉机器人主动通知

日期 2026-12-17

在 [ADR 0120](0120-dingtalk-stream-channel.md) 既有回复路径之外提供显式的 `DingTalkConfig::notify_text`。由宿主选择并验证单个目标，框架不持有定时任务或联系人列表。仅适用于企业内部机器人，使用 Client ID 作为 robotCode，单聊使用企业员工 ID，群聊使用 openConversationId。应用需有主动发消息权限。

按[钉钉开放平台 SDK 2.2.59](https://www.npmjs.com/package/@alicloud/dingtalk/v/2.2.59) 的 GetAccessToken、BatchSendOTO 和 OrgGroupSend 约定，以应用授权获取短期令牌，发送 sampleText。令牌不写入配置、投递记录或日志。收到 processQueryKey 且未被过滤、限流或报告无效员工时才返回 Accepted。无法确认接纳时返回 Unknown，由宿主保留结果，不重试。互动回复仍用原来的 sessionWebhook。
