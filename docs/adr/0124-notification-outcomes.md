# ADR 0124 主动发送的可确认回执与代次围栏

2026-12-19

## 背景与候选

`OutboundSendOutcome` 四态（`NotSent`/`Accepted`/`Rejected`/`Unknown`）与
`OutboundSendObserver` 已存在，但 `ChannelPlugin::send` 与 `ChannelHandle::send`
只返回 `Result<()>`：调用方拿不到阶段、平台码或消息 ID；`ChannelHandle::send`
也不核对 `mutation_epoch`，不在原来的 `InvocationGeneration` 上记活动。钉钉主动
通知 `DingTalkConfig::notify_text` 只返回三态枚举，没有可选的数值码。应用只能
根据布尔返回值与进程内观察者猜测结果，且 `text=None` 的“资格检查”会被混同于
真实发送。

候选：

1. 改 `send` 的返回类型：破坏所有现有插件与调用方，且旧观察者路径仍需要。
2. 给 `OutboundSendObserver::finished` 加参数：改变必需方法签名，旧实现不兼容。
3. 新增并行的“记录式发送”入口与回执类型（本决策）：旧 `send`/observer/枚举全部
   保留，未实现新入口的适配器明确 Unsupported 且零发送。

## 决策

### 1. 回执类型（`echo-integration::channels::types`）

```rust
pub struct OutboundReceipt {
    pub phase: SendPhase,                    // Local|Queued|BeforeNetwork|Submitted|Response|Unconfirmed
    pub outcome: OutboundSendOutcome,        // 沿用唯一四态，不新造 outcome 枚举
    pub platform_code: Option<String>,       // 原回执确实提供时才填
    pub platform_message_id: Option<String>, // 原回执确实提供时才填
    pub reason: Option<SafeReason>,          // 稳定、非敏感的分类枚举
}
```

- `SendPhase` 与 `SafeReason` 都是 `#[non_exhaustive]`；阶段表示“已证实到的最远
  边界”，不得越过证据：`Local` 表示未入队未入网，`BeforeNetwork` 表示队列/令牌
  等待后在提交前结束，`Response` 表示收到可按原协议分类的响应，`Unconfirmed`
  表示无法确认（回执丢失/传输中断/缺接受依据）。`Accepted` 从不表示用户已读。
- `platform_code` / `platform_message_id` 只保留原平台确实给出的值：钉钉
  `processQueryKey`、企微 `req_id`、微信 `client_id` 都**不是**消息 ID；钉钉的
  `code`（若存在且非 0）作为字符串 `platform_code` 保留，被过滤/无效名单拒绝时
  无码则为 `None`，不虚构数值。
- `OutboundReceipt` 暂不实现 serde；需要持久化的宿主（Echo M 侧）用自己的表/编码。

### 2. 新入口与默认行为

- `ChannelPlugin::send_recorded(&self, message: OutboundMessage) -> OutboundReceipt`
  是新的可选方法，默认返回 `OutboundReceipt::unsupported()`：`Local` + `NotSent`
  + `SafeReason::Unsupported`，**不发送任何内容，也不回退调用旧 `send`**。旧插件
  与测试适配器无需改动即可编译。
- `ChannelHandle::send_observed(expected_mutation_epoch: u64, message) ->
  BoxFuture<'static, OutboundReceipt>`：`expected_mutation_epoch` 取自
  `management_snapshot()`。执行时在 entry 的 state 读锁前后核对 epoch，并核对
  `message.channel_id`、当前 handler generation 的 ready/cancelled；不符直接返回
  `Local`/`NotSent`（`EpochMismatch`、`ChannelIdMismatch`、`GenerationInactive`），
  不调用插件。发送期间通过现有 `InvocationGeneration::begin` 记一个活动调用，因此
  `stop`/`stop_all_owned`/`replace_stopped_plugin` 会等这次真实发送结算；调用方
  drop 不会让 `active_invocations` 提前归零。旧 `ChannelHandle::send` 不变。
- `DingTalkConfig::notify_text_observed(peer, group, text, observer: Option<Arc<dyn
  OutboundSendObserver>>) -> OutboundReceipt`：与 `notify_text` 使用同一令牌请求与
  同一个 `oToMessages/batchSend` / `groupMessages/send` POST；原 `notify_text` 保留
  `Result<NotificationReceipt>` 契约（发送前失败仍是 `Err`），实现改为委托同一发送
  逻辑后再映射回三态。`observer` 是可选的原观察者，依次收到
  `started`/`before_network`/`finished`；旧调用不传。
- 内置 `send_recorded`（只用现有证据，不动 `feishu/api.rs`、`qq/api.rs`）：
  - 微信：`WeixinSendOutcome` → `Rejected{code}` 进 `platform_code`、
    `Accepted{message_id}` 进 `platform_message_id`，`Unknown` → `Unconfirmed`；
  - 企微：`SendResult` → `Rejected(code)` 进 `platform_code`；
  - 飞书主动卡片复用发送队列。业务码为零时确认接受并保留非空消息 ID，明确非零时保留拒绝码，协议字段缺失、解析失败或传输中断保持未知。
  - QQ：队列 `Accepted` 仅表示 HTTP 成功、没有业务 ACK，保守降为
    `Unknown`/`Unconfirmed`；
  - 钉钉 `ChannelPlugin`（会话 webhook 回复）不在本轮文件范围，保持默认
    Unsupported；主动通知走 `notify_text_observed`。
- `send_recorded` 路径仍尊重 `message.send_observer`，旧观察者语义
  （`finished` 收到四态 outcome）不变；但 `send_observed` 以返回的
  `OutboundReceipt` 为准，观察者回调失败不能把已确认的结果改成 `NotSent`。

## 取舍与影响

- 全部是增量：`OutboundSendOutcome` 四态、`OutboundSendObserver` 三方法、`send`、
  `ChannelHandle::send`、`DingTalkConfig::notify_text`、`NotificationReceipt`、
  `WeixinSendOutcome`、`SendResult` 保留；任何旧插件/旧调用点无需改动。
- 不新增依赖、锁或表；不改变既有普通回复/流式回复路径的投递语义。
- `OutboundReceipt` 只覆盖“能证明什么”，`Accepted` 不等于已读、`NotSent` 只表示
  本次调用未发出（不能推断平台历史结果），`Unknown`/`Unconfirmed` 禁止自动重发。
- 飞书的本地 HTTP 契约测试分别覆盖直接消息、群、明确拒绝及缺失确认。QQ 只有 HTTP 成功时仍缺少业务确认。真实账号未在这些测试中使用。
- 应用 M 侧（Echo）仍用自己的 attempt/claim 身份与 `AttemptReceipt`；本回执不带
  attempt 身份，也不改 `DeliveryStore`。`send_observed` 的 epoch 必须来自同一
  `ChannelHandle::management_snapshot`；重连/替换后再用旧 epoch 会被拒绝。

## 验证

实施后由 lead 的统一窗口运行（结果见 05a handoff）：
`echo_integration --features channels` 的 `channels::manager::send_observed_tests`、
`channels::channels::dingtalk::notification::observed_tests` 与既有 channels 测试；
`echo_agent --features channels --test channel_receipt_contract`（若保留该 consumer）、
`demo38_im_channels` 编译。未取得运行证据前，本 ADR 的实现状态为待验。
