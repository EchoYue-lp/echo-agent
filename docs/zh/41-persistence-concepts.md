# Store、Journal、Checkpoint 与 Trace

这四个概念并不处于同一抽象层：`Store` 表示某类数据的读写边界；`Journal`、`Checkpoint` 和 `Trace` 表示数据承担的不同语义角色。

## 核心区别

| 概念         | 回答的问题                         | 典型形态                 | 主要用途               |
| ------------ | ---------------------------------- | ------------------------ | ---------------------- |
| `Store`      | 数据存在哪里、如何读写？           | trait、文件或内存后端    | 持久化和查询某类数据   |
| `Journal`    | 按确定顺序发生了什么？             | append-only event stream | 重放、恢复、生成投影   |
| `Checkpoint` | 执行到某个边界时状态是什么？       | Journal identity + state + sequence | 快速恢复、避免全量重放 |
| `Trace`      | 一次执行如何运行、为何成功或失败？ | `Run` + `RunEvent`       | 调试、诊断、评估和统计 |

```text
业务事件
   │
   ├─> Journal ─> reduce/fold ─> 当前状态
   │                               │
   │                               └─> Checkpoint
   │
   └─> Trace

不同 Store 负责持久化上述数据或其它领域数据。
```

## Store：领域存储接口

框架中不存在一个能表示所有持久化数据的总 `Store` trait。名字中包含 `Store`，只能说明它是某个领域的读写边界，不能据此推断数据模型或权威性。

| 接口                 | 所有的数据                       | 作用域         |
| -------------------- | -------------------------------- | -------------- |
| `Store`              | namespace/key/value 长期记忆     | 跨会话知识     |
| `ConversationStore`  | 用户可见的消息历史投影           | 对话浏览       |
| `RuntimeStateStore`  | `AgentCheckpoint`                | ReAct 会话恢复 |
| `CheckpointStore<S>` | Journal generation + reducer state + applied sequence | 事件投影恢复   |
| `RunStore`           | Trace `Run`/`RunEvent`           | 执行观测       |

长期记忆 `Store` 提供 namespace 隔离、KV 读写、搜索和删除。它只是框架中的一种 Store，不是 `ConversationStore`、`RuntimeStateStore` 或 `RunStore` 的父接口。

## Journal：有序事实历史

`EventJournal<E>` 保存有序事件，而不是反复覆盖当前状态。核心约束是：

- 事件只追加；
- sequence 从 1 开始连续递增；
- 每一代事实历史拥有一个稳定的 `JournalIdentity`；
- 可以从指定 sequence 后顺序重放；
- 事件先提交，再由 reducer 折叠为状态；
- append receipt 携带实际提交方的 Journal identity，typed adapter 也必须保留；
- 文件实现可修复撕裂的尾部记录，但历史中段损坏必须报错；
- 不确定的 batch commit 结果必须先 reopen/reconcile，不能盲目重试副作用。

Journal 通常适合承担“已经发生的领域事实”。当前状态、列表或 UI DTO 可以从 Journal 投影，但不应反过来覆盖事实历史。

## Checkpoint：稳定边界的状态快照

模型上下文中的版本投影随原 checkpoint 消息信封保存，恢复后仍可按最新版本去重；
旧版可压缩、最新版受保护，失效以追加版本表达。它是派生上下文，不是新的状态权威。
固定规则和协议诊断边界见 [ADR 0108](../adr/0108-versioned-context-projections.md)。

### Reducer checkpoint

`CheckpointedReducer` 将 Journal 事件 fold 为状态，并通过 `CheckpointStore<S>` 保存：

- 精确的 Journal generation identity；
- 已应用到的 sequence；
- 该 sequence 对应的 reducer state。

sequence 只在所属 Journal generation 内有意义；序号相同不代表两个 Journal 可以交换 checkpoint。

恢复时先加载 checkpoint，再只重放 Journal 尾部：

```text
Journal:      identity=A, 1 2 3 4 5 6 7 8 9 10
Checkpoint:   journal=A, state@7
恢复:          要求 journal=A，再 load@7 + replay 8..10
```

`FileCheckpointStore` 使用原子替换、schema version，以及覆盖 Journal identity、sequence、state 的 SHA-256 digest，避免把部分写入、被篡改或来自其它 Journal 的合法 JSON 当成可信状态。完整 Journal 仍在时，identity 不匹配会丢弃 checkpoint、从事实全量重放并修复；Journal prefix 已裁剪时则失败关闭，因为缺失事实无法重建。

`apply_committed` 会在 fold 任何 record 前校验外部 append receipt 的 Journal identity。adapter 可以转换 payload 类型，但必须与 batch identity、sequence 一起无损保留物理 Journal identity。

文件 Journal batch、checkpoint 与 segmented retention marker 使用带 identity 的 schema version 2。version 1 无法证明来源绑定，因此直接拒绝，不猜测 identity。详见 [ADR 0055](../adr/0055-checkpoint-journal-identity.md)。

### AgentCheckpoint

`AgentCheckpoint` 保存 ReAct 继续运行所需的消息、激活技能、blocked reason、working directory 和时间戳，由 `RuntimeStateStore` 持久化。它不承载计划副本；版本化任务图与计划 artifact 由 `TaskRevisionService` 持有。当前payload统一显式schema3，合法无cursor的runtime-only/raw用途仍保留；旧裸数组、缺版本与旧迁移恢复义务退出，不能据此删除通用Store或当前CAS/恢复能力。

恢复前会校验 assistant tool call 与 tool result 是否成对，避免恢复出 provider 无法接受的上下文，或重复执行已经完成的副作用。

当前 `Message.provider_response` 通过同一 canonical Message、projection metadata 和摘要
保存供应商响应观察，缺字段与显式 null 保持区分。它不拥有 runtime 完成或正文批准资格。
失败时完整 partial 只在直接 LlmClient 的 typed error 中供检查；ReAct 可保存的
metadata-only assistant 记录没有未执行工具片段或正文，冷开／Fork／import 后仍从
模型输入整条排除，不新增 Store、第二份消息历史或恢复 owner。

`AgentCheckpoint` 只拥有 ReAct runtime state，不拥有任务 DAG 或其它应用领域状态。它也不是 `ConversationStore` 中面向用户展示的 transcript。启用 transcript projection 时，其私有 versioned payload 可以保存一条完整的 `PendingTranscriptProjection`；在 ConversationStore receipt 确认提交前，它只是 durable intent，不是 transcript fact。

`AgentInvocationContext` 可以显式拆分这两种身份：`runtime.conversation_id` 继续表示产品事件与
transcript 身份，`runtime_state_id` 只选择 `RuntimeStateStore` checkpoint key。两者不同时，调用方
还应把 runtime incarnation 传给 `transcript_generation_id`。framework 会为规范 transcript 记录
附加 typed generation + ordinal，并在 `AgentCheckpoint` 中保存 ordinal/digest cursor。即使两轮
内容完全相同，多次 safe point、checkpoint 与产品 Store 的 crash cut 也保持幂等；压缩只在完整
pre-compaction transcript 已落盘后重新对齐 cursor。

压缩生成的摘要和改写后的工具内容属于模型上下文，不代表再次发生的 transcript 事件。
内部 checkpoint payload version 3 保留严格递增的事实 ordinal/digest cursor，并用可选
`context_only` 位置/digest 绑定标明派生项；完整 messages 与绑定通过同一次 runtime CAS
保存。存在 pending 时，当前消息视图校验针对 cursor-after，原 cursor-before 的形状和
lineage 约束保留。后续同文新 turn 仍分配新 ordinal，清空活跃视图也不倒退 append frontier。
当前 reader 只接纳显式 schema version 3；version 1/2、缺版本和旧裸数组明确拒绝，
不自动迁移或推断缺失来源。该版本限定不取消合法的 runtime-only/raw 保存用途。

Managed 压缩在 Store I/O 期间释放 Context 锁，让只读回调读取一致的 pre-view；候选 observer
和 cache 只在 checkpoint CAS 成功后接受。失败或取消恢复的是 volatile view，后续 managed
写入须先完成权威 hydration；timeout 时 CAS 可能已提交，不能声称 durable rollback。
恢复不重放 MemoryPromoter，也不假称撤销其外部效果。详见
[ADR 0056](../adr/0056-durable-transcript-projection-settlement.md)。

canonical root prompt 的身份来自 `CanonicalContext.system_prompt`。
工作目录刷新及根提示词 setter 会保留其它 System 消息（包括恢复出的摘要和 Global Objective）
以及 projection scopes；已存在目标根时直接复用。未配置 canonical context 的独立
ContextManager 继续保留原 first-System 更新语义。

live 根提示词沿用 runtime override 优先于配置 base 的原顺序，并保留原有 CoT、
模型 profile 后缀及项目规则层。更新 base 或注入 skill 不清除 active override；
只有显式 `replace_system_prompt` 清除它，借用型 trait getter 仍返回 base。
刷新与 reset 共用 effective renderer；reset 同时接受最终根消息和 canonical metadata，
并保留原有清空 projection scopes 的语义。

只要设置了 `transcript_generation_id`，它就必须与有效 runtime-state identity 相等。framework
会在 admission 产生 guard、trace、context、模型或 checkpoint 副作用前拒绝不匹配，并在
checkpoint 写入前再次校验，因此不会持久化出恢复端必然拒绝的 identity 漂移状态。
同一个共享 Agent 可以处理多个 value-scoped invocation：effective `runtime_state_id` 变化时，
framework 会在模型准备前精确 reset/restore；只有相同 ID 才复用 warm context。运行时显式记录
当前 hydrated ID：任何可取消的状态修改前先写 `Hydrating(target)`，restore hook 完整结算后才
提交 `Hydrated(target)`；非 exact 状态一律重建。identity 切换还会清空 rollback snapshots。
restore/save 使用相同优先级：显式 invocation runtime ID、invocation 产品 conversation、
configured conversation。旧 external setter 入口已退役，因此 A -> B -> A 不会把 A 的消息写入 B。

产品scope与runtime ID可以不同，即使runtime ID恰好等于Agent构造时的conversation配置，也不能
把构造期ID当作本轮产品scope。流准入使用原invocation快照先协调pending投影，后续上下文恢复
保留同一scope／runtime组合；默认快照的补充协调只适用于真正的默认scope，scope缺省时沿原
runtime回退。错误scope读仍由Store拒绝，不通过清空checkpoint或弱化归属校验恢复运行。

轮换 `runtime_state_id` 会创建干净的模型上下文，但不会删除稳定产品会话。
`save_checkpoint_for_scope` 把每个 runtime ID 持久索引到产品 scope。关闭 admission 并完成旧 owner
结算后，reset 通过 `clear_persisted_runtime_incarnation` 先结清 durable pending projection，再精确
退役旧 runtime checkpoint，并保留 transcript 数据。该协调入口要求 managed Store pair，
不会顺带删除同名 transcript；合法 raw CRUD 由调用方显式调用。产品删除
必须由调用方保留稳定的 `ManagedConversationDelete` request，并调用
`delete_persisted_conversation_managed`；timeout、重启、回执丢失以及会话后来以新 epoch 重建时，都复用
同一个 request identity。缺稳定 identity 的旧 `delete_persisted_conversation` 入口已退役，
不能由便捷调用推断是在重试旧删除，还是要删除后来重建的新 epoch。
managed generation 使用 revision CAS 与 retirement tombstone；产品删除先持久化完整 scope manifest、
全部 dropped operation identity，再取得带 epoch fence 的 ConversationStore receipt。详见
[ADR 0006](../adr/0006-runtime-state-scope-lineage.md) 和
[ADR 0056](../adr/0056-durable-transcript-projection-settlement.md)。

managed clear/delete helper 的 context-aware 变体把调用方 absolute deadline 贯穿整个 saga；
便利入口也使用既有有界操作期限。没有 managed／deadline 能力的 Store pair 明确返回
Unsupported；不保留无界兼容清理路径，也不影响显式 raw Store CRUD。

### Transcript 投影坐标与应用扩展元数据

`StoredMessage.attachments_json` 可同时包含 Framework 的规范消息字段与应用自有
JSON 扩展。`set_transcript_projection_meta` 先校验既有 projection marker、版本及已知
字段，再只替换 `transcript_generation_id` 和 `transcript_ordinal`。未知字段、嵌套值、
显式 `null`、布尔值和中文内容按 JSON 值保留；该操作不负责解释应用呈现 schema，
也不承诺 JSON 空白或对象键顺序逐字节不变。

`normalized_transcript_attachments` 是现有 **Framework canonical 摘要视图**，供
`transcript_projection_message_digest` 与 runtime cursor 使用。它继续忽略应用扩展及
append 坐标，不可作为重写存储行的方法。此次修复不改变该 v1 digest 的序列化、
旧 checkpoint hash 或 cursor 比较语义；应用呈现扩展的变化不代表新的模型执行事实。

Managed import／projection batch 的操作身份及 Store ordinal digest 仍覆盖完整
`StoredMessage`，包括应用扩展。修改扩展后须按原 CAS 生成新的有效请求，不能复用
旧 payload_digest；这与排除应用扩展的 runtime cursor 摘要是两层既有合同。FileStore
原件冷重载与重复请求回执沿用同一权威，无需新增 Store 或迁移版本。

原生 raw／approved assistant blocks、`Some(empty)` 的禁止回退语义、reasoning 签名／
opaque payload 及多模态 Parts 继续通过规范字段持久化。此处只保证数据保存，不使
应用呈现 provenance 成为 Framework 的成功终态或执行许可。

### 当前typed恢复与context-view派生

新执行及显式Resume沿原RuntimeStateStore严格load/reconcile、tool配对、cursor与pending
transcript检查；没有旧控制工具来源getter、宽松inspection、pending-control归一或
专用recovery commit。旧think/final日志与恢复原件不迁移/改写，不从旧参数补成功。

当前File CAS仍使用同scope/runtime锁、expected revision、epoch、replay/conflict与
普通pending transition内核。`derive_context_view_checkpoint`继续为runtime-only新
context view保原cursor lineage，不把未交付内容变成transcript事实。

同一React准备owner在当前Store已准入的Load/保存等待中持有原lease、execution mutex
与资源束；typedunknown或丢失等待者不等于物理结算，不能释放owner或重放真实工具。
原截止时间传播到实际Store，迟到结算后仍按原期限拒新写，不延长期限或另建Store。

旧兼容专用测试义务随人类新裁决retire，不新增skip、不记matched/pass；当前cursor
损坏拒绝、CAS幂等与stale hydrate、context lineage、deadline与资源保有继续由新
正常managed记录测试覆盖。

### Transcript ACK 的结算成本与投影降级

ACK 是 transcript projection 的提交确认，不是新的授权或第二套事实。2026-11-10
的实现调整只降低结算成本，不改变合同：

- 同一次 ACK 只解析一次请求 payload，`validate_transcript_ack` 接收调用方已解码
  的 pending 与 owner payload 做比较；scope reconcile 与 generation 定位复用同
  一次 `runtime_records_sync` 的扫描结果，扫描命中时不再二次读取目标 owner，未
  命中仍走权威读取以清除删除墓碑。operation/payload digest、conversation
  epoch、scope revision、`cursor_after`、messages、active_skills／blocked_reason／
  working_dir、retirement fence 与 proof 校验均保持不变。
- ACK 成功只耐久提交 runtime owner 与 scope owner。`_scope_index` 是可重建投影，
  ACK 不再同步物化该投影（也不再为此全库扫描）；其缺失、损坏或只读都不改变保存
  确认，也不能据此撤销已提交事实，枚举与恢复入口按需从 owner 权威重建。当前框架
  内没有该投影的读取点，它只被写入。
- effect deadline（总预算减 2 秒的 `PERSISTENCE_FAILURE_RECORD_RESERVE`）到期
  时，仅当总 deadline 仍有剩余预算，协调器才在剩余预算内至多再用同一
  `RuntimeTranscriptAckRequest`（同一 operation）调用一次
  `acknowledge_transcript_projection_with_context`，重放预算不超过剩余预算的
  一半；只有 `Applied`／`AlreadyCurrent` 才按正常成功收敛（只推进一次 revision，
  不重复 apply、不重放工具），其它结果或预算耗尽仍走原失败分类与
  `Deferred`／`OutcomeUnknown`。

ACK 仍返回真实 receipt；超时后的同请求核对只查询同一 operation 的提交结果，不
重新 dispatch transcript batch、不重放工具、不重复 apply，也不因为“可能已落盘”
把未知改判成功——它不是业务重试。该行为在本分支源码实现，完整门禁、A/B 性能
矩阵与 App 验收未执行。详见 [ADR 0056](../adr/0056-durable-transcript-projection-settlement.md)。

### 同一 authority 内的暖态目录

File 后端在同一个 canonical root 的共享 `FileRuntimeStateAuthority` 内维护内存目录：runtime → scope 的定位，以及每个 scope 的 `scope_revision`/epoch/lifecycle 聚合。它不落盘、不 serde、不从 `_scope_index` 初始化，进程重启即空，第一次操作仍走权威扫描并重建。

- 命中条件：目录聚合不高于已持久化的 scope owner 记录时，记录即权威，热路径不再扫描。
- 回退条件：聚合更高（owner 已落盘、scope owner 未落盘的崩溃切点）时必须完整扫描并从 records 修复；目录不保存退休 manifest 的逐条状态，不能推导。
- 目标 owner 永远逐次真实读取并全量校验；目录只做定位与聚合。
- 所有写入/删除经统一 writer/remove 点，成功即吸收；错误、未知结果、无法确认的删除使该 scope（无法判定时整个目录）失效，下一次回退扫描。
- 锁序固定 scope 分片 → runtime 分片 → 目录叶子锁；重建扫描期间持目录锁，避免发布半份目录。
- `_scope_index` 仍只是可重建投影，框架内没有读取点；索引补全可以从目录取身份集合，但绝不能用索引反向初始化目录。

代价：冷启动或失效后的首次操作仍是 O(N) 全库扫描；重建期间其它操作的目录吸收会等待该扫描。

### 其它同名 checkpoint

框架还有其它作用域不同的 checkpoint：

- compression checkpoint：记录上下文压缩边界；
- Git checkpoint：文件修改前创建 Git tag，用于工作区回滚；
- Trace 的 `Checkpoint`/`CheckpointResumed`：记录 checkpoint 行为已经发生，不是 checkpoint 本体。

因此讨论 checkpoint 时必须说明领域和恢复来源。

## Trace：执行观测

Trace 把一次 Agent invocation 保存为 `Run`。它可包含：

- run、parent run、session、turn 和 execution identity；
- agent、model、provider；
- input、final output、error 和 status；
- LLM 调用、token usage、cache 和耗时；
- tool call/result/error；
- context compression、phase transition、测试、文件修改和 Subagent 调度；
- checkpoint 保存与恢复事件。

Trace 通过 `RunStore` 持久化，供 analyzer、eval、replay 和诊断工具消费。

Trace 与 Journal 都可能包含按时间排列的事件，但职责不同：

| 对比                 | Journal        | Trace                          |
| -------------------- | -------------- | ------------------------------ |
| 目标                 | 保存领域事实   | 解释执行行为                   |
| 是否驱动领域投影     | 通常是         | 否                             |
| 是否适合作为恢复权威 | 按领域设计决定 | 默认不是                       |
| 常见内容             | 状态变更事件   | LLM、工具、usage、timing、错误 |

如果 Trace 写入失败允许主执行继续，Trace 就不能同时承担该执行的业务提交权威。

## 设计规则

新增或修改相关能力时，先回答：

1. 这是新的持久化后端，还是新的数据语义？只有前者主要是 Store 问题。
2. 哪份数据是不可丢失的事实？需要顺序恢复时优先扩展现有 Journal。
3. Checkpoint 是 Journal 派生缓存，还是独立 runtime snapshot？必须写清权威范围、generation identity 和重建来源。
4. Trace 写入失败是否允许主流程继续？如果允许，就不能用 Trace 判断业务是否已提交。
5. 是否已存在同作用域的 Journal、Checkpoint、Store 或 projection？不得平行实现同一语义。

## 代码入口

- 长期记忆 `Store`：`echo-core/src/memory/store.rs`
- `ConversationStore`：`echo-core/src/memory/conversation.rs`
- Journal 与 checkpointed reducer：`echo-state/src/journal/mod.rs`
- 文件 Journal/checkpoint：`echo-state/src/journal/file.rs`
- `AgentCheckpoint` / `RuntimeStateStore`：`src/state/mod.rs`
- Trace `Run` / `RunEvent` / `RunStore`：`src/trace/mod.rs`

延伸阅读：[记忆系统](03-memory.md)、[上下文压缩](04-compression.md)、[追踪系统](27-tracing.md)、[Git 隔离](34-git-isolation.md)。

## 工具结果错误观察的 canonical 投影

`Message.tool_result_is_error: Option<bool>` 保持工具调用结果的原始观察：None 表示没有该事实，Some(false) 表示真实工具调用成功，Some(true) 表示真实调用失败。它与 TaskRun 的 Completed/Cancelled/Paused/Failed、Agent execution status 及最终发布是不同维度，不能靠正文前缀推测，也不能把一条成功查询得到的失败任务状态改成工具调用失败。

该字段随 Message 手写 serde、既有 MessageProjectionMeta、FileConversationStore、managed import 和冷恢复一起保留；工具 ID/name 必须显式存在且与投影相等。没有该字段不恢复旧控制工具兼容，不放宽当前 canonical marker 校验。snapshot 和请求重建仍使用同一 Message，不新建错误观察 store。

Provider 只在原生支持的边界转换错误位，不能把它或服务同名 execution_status 扩展升级为运行时结束权威。SDK 基础字段与三语言消费由其独立 owner/consumers 组合，不能由框架局部测试推断消费者已验收。

### 同次保存的工作复用与分段观测

FileRuntimeStateStore 的 owner 扫描直接验证刚解码的记录，不再次读取同一文件；CAS 重用请求 payload 的已解析结果。Coordinator 复用 runtime snapshot 的 scope revision，Absent 仍查权威；投影与 checkpoint 共用一次冻结，Context 锁不跨 I/O。原十秒共享预算、文件格式、原件、fsync、CAS/epoch/退休围栏和未知结果恢复保持原合同。debug tracing 的 persistence stage 记录各段单调耗时和剩余预算，阶段离开不表示写入成功。详见 [ADR 0107](../adr/0107-command-cell-admission-and-save-work.md)。
