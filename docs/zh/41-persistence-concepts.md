# Store、Journal、Checkpoint 与 Trace

这四个概念并不处于同一抽象层：`Store` 表示某类数据的读写边界；`Journal`、`Checkpoint` 和 `Trace` 表示数据承担的不同语义角色。业务存储可以直接保存当前状态，也可以显式选择事件溯源；框架不要求所有 Store 都继承 Journal 或通过历史重放恢复。

## 核心区别

| 概念         | 回答的问题                         | 典型形态                 | 主要用途               |
| ------------ | ---------------------------------- | ------------------------ | ---------------------- |
| `Store`      | 数据存在哪里、如何读写？           | trait、文件、内存或 SQLite 后端 | 持久化和查询某类数据   |
| `Journal`    | 按确定顺序发生了什么？             | append-only event stream | 重放、恢复、生成投影   |
| `Checkpoint` | 执行到某个边界时状态是什么？       | Journal identity + state + sequence | 快速恢复、避免全量重放 |
| `Trace`      | 一次执行如何运行、为何成功或失败？ | `Run` + `RunEvent`       | 调试、诊断、评估和统计 |

```text
业务命令 + 当前状态
   │
   ├─> 业务 Store ─> 校验后的当前状态 + 必要历史/回执
   │
   ├─> 显式选择事件溯源时：Journal ─> reducer ─> Checkpoint
   │
   └─> Trace（执行观察）

不同 Store 负责持久化各自领域；事件溯源是可选路径。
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
| `DeliveryStore`      | 投递 envelope、当前 claim/attempt 与结算 | 投递生命周期 |
| `ScheduleStore`      | 调度配置、occurrence 与原触发身份 | 定时触发 |
| `MutationOperationStore` | 变更意图、当前 phase、指纹与结果 | 记忆/技能/候选操作 |
| `CuratorStateStore`  | 技能、候选 authority 与 last-run 当前实体 | 技能演进 |

长期记忆 `Store` 提供 namespace 隔离、KV 读写、搜索和删除。它只是框架中的一种 Store，不是 `ConversationStore`、`RuntimeStateStore` 或 `RunStore` 的父接口。

## 业务当前状态与可注入后端

业务 trait 只表达本领域的类型化方法、稳定操作身份、expected revision/attempt 和实际结果，不要求调用方提供文件路径、SQLite 句柄、journal identity、replay/floor 或任意 SQL。宿主可实现文件、内存、SQL 或远端适配；远端实现不被假设与本地数据库具有同样的事务能力。`SqliteDatabase` 只出现在具体 SQL 后端及宿主装配边界。

长期记忆仍通过 `Store` 读写；`MemoryRuntimeIntegrationBuilder` 可以分别注入 `ChangeLog` 与 `mutation_operations`。显式注入操作存储时，不先建立默认文件 journal。`Curator::with_store` 接收 `CuratorStateStore`；文件构造与 `InMemoryCuratorStateStore` 保留给选择它们的调用方，`SqliteCuratorStateStore` 则复用注入的 SQL owner。技能/候选操作也通过 `MutationOperationStore` 注入，SQL feature 不是所有实现都必须启用的前提。

当前状态表是选择 SQL 路线的消费者的恢复权威；历史用于显式追溯、回执幂等和 lineage。启动只查询活动状态或未完成操作，不能把已结算历史重放为当前 KV、Curator 或任务状态。未完成的外部文件操作按原 before/after 指纹核对并结算，不把“未收到返回值”推断成“效果没有发生”。清理历史前仍须遵守原保留者、幂等身份和回滚 lineage 的约束。

同一 `SqliteDatabase` owner 的业务变更在短事务中写当前行、内容引用、必要历史及回执，只有真实 COMMIT 成功才返回成功。`owns_transaction` 核对的是实际物理 Connection，不能用相同 database_id/path 代替；一致备份保留逻辑身份，也不因此获得源 owner 的事务资格。数据库内跨域原子更新由具体适配器使用同一事务完成，业务 trait 不因此引入全局事务要求。外部发送、源文件写入和跨库复制继续由原回执观察，不能承诺全局 exactly-once。

在 Unix 上，`SqliteDatabase::backup_to` 在仅所有者可访问的目录中生成快照，并以 `0600` 权限发布文件。macOS 在创建暂存目录时阻止继承父目录的 ACL。

`CronTaskStore::from_store` 显式接收后端而不读取或采用旧文件；它与仍供显式消费者选择的文件/迁移构造分开。Echo 的 definition adapter 将集合式接口拆成逐条 schedule 当前行，退休行保留被 occurrence 引用的身份，不把整个集合存入单个 KV。

调度配置与触发实例的通用 SQLite 后端 `SqliteScheduleStore` 位于 `echo_orchestration::scheduler` 的 `sqlite` feature（`echo_agent::sqlite` 透传）；调用方显式传入业务 `scope_id`，表名与 DDL 保持不变，详见[运行时与任务系统](29-long-running-tasks.md)与 [ADR 0119](../adr/0119-scheduler-weekday-timezone-metadata.md)。

`SqliteRunStore` 保存 Trace 头部与分条事件；`JsonlRunStore` 是框架保留的显式文件选项。Trace 的成功、失败或缺失均不替代任务、聊天或投递当前状态。`SchemaScope::Core` 只初始化共享内容/会话/runtime 基础；独立 journal 消费者另选 `Full` 或 `ensure_journal_schema`。选择 Core 的宿主不必创建通用 journal 表。

契约与取舍见 [ADR 0113](../adr/0113-business-storage-contracts.md)。本节说明当前接口与边界；各产品的装配、完整门禁和运行资格由其自身验收，不由框架文档代签。


### 格式8：当前记忆键权威与见证

`echo_agent_memory_kv_head` 是shared Core正式必需权威，按 `(scope_id,key)` 保存 checked u64/BLOB8 的 `semantic_revision`、physical presence/tombstone与可空 `tip_operation_id`；不保存正文、不引用Root操作历史外键。KV/head/FTS在同一原事务变化，失败全回滚。普通put（包括同值put）、语义CAS、实际delete、TTL/dedup删除和删除后重建都推进语义代际并清旧tip；delete保留absent tombstone。present表示KV物理行存在，不等同TTL过滤后的可见性。未触碰缺失的 `(0,false,None)` 与删除后缺失不同；已存零/溢出代际、缺head或presence矛盾明确失败，不能以相同Value放过ABA。

唯一遥测例外只沿真实recall CAS路径：前后均有效TypedMemoryValue，recall_count恰为原饱和+1，新last_recalled_at为Some(u64)、可随时钟回拨，其余原始Value（含unknown字段）完全相等。普通put/update_meta不能借此保留见证。快照在同一读取切点取值与见证；tip CAS核原revision/presence/tip，不改语义代际。实际hot文件效果后的见证推进只更新head，不声称文件与SQL原子。

head每个touched key保一行，只有整个数据库generation退役才能清除；不因操作历史裁剪删除或回填。tip仅文本，不pin Root历史；Undo点查原目标不存在应HistoryUnavailable，但不能因此重造head或阻止新Save。正常open只校验required schema、不枚举keys/100k历史；cold/liveowner重开和backup缺head均先拒、不读旧payload、不自动创建遗失权威。Full可选journal仅在required Core校验成功后显式opt-in。

格式8不读取、迁移或回填旧7/6。Framework Full30/Core24/UserFull10/UserCore4，应用workspace普通57=Core24+原投影/业务33；FTS虚表1/aux5不变，SQLite系统表另计。旧29/23/56或临时漏5投影的52统计保留原切点，不能当当前结构数量。

Root prepared、Save/Merge、Undo与mixed Hot步骤的收尾目标是受影响key的snapshot/witness、pending存在性和目标/receipt点查，不在启动或准备时扫全operation历史。跨await的current witness/同值ABA最终复核、稳定receipt与原batch/tip保留；Root具体新API和混合步骤结算待其writer稳定后补，不先写未稳方法名。Hot源文件仍由原外部effect owner和指纹/phase观察，不伪file+SQLatomic。

### Memory纯准备与同owner事务

`prepare_write_memory`、`prepare_merge_proposal`、`prepare_rollback_memory`由原MemoryLayerManager领域规则生成opaque准备对象；其字段私有，宿主只有batch_id/affected_keys等只读观察。准备无持久副作用，稳定业务身份由宿主关联，不能先落一个会脱离宿主候选独自恢复的prepared行。

同物理owner的SQL prepared commit在宿主原事务中核原Store Arc/scope/current/generation与请求身份，提交Memory/KV/FTS/audit/op与宿主业务回执；失败全回滚，回应丢失按原receipt查询。no-op仍复验已Active事实，不降级/制造修改；Undo沿原batch/tip与generation拒ABA，不按key删除后继。实际Hot源文件效果沿原owner，纯SQL方法明确拒绝；Framework不认识Echo候选表，不增加跨后端事务或平行规则。

SqliteMemoryKv每次search先核shape和本scope key/ref，missing/partial局部重建，physicalindex坏才重建cache形状并只decode当前scope，其他livehandles惰性补齐。健康search有scope元信息成本，不宣称O(1)或全历史解码；坏权威摘要不进入缓存repair。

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

对显式选择事件溯源的消费者，Journal 承担其有序领域事实，当前状态、列表或 UI DTO 可以从它投影，但不应反过来覆盖事实历史。直接保存当前状态的业务 Store 使用自己的权威行与必要历史，不受本节 replay/checkpoint 合同约束。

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

`AgentCheckpoint` 保存 ReAct 继续运行所需的消息、激活技能、blocked reason、working directory 和时间戳，由 `RuntimeStateStore` 持久化。它不承载计划副本；版本化任务图与计划 artifact 由 `TaskRevisionService` 持有。当前 `payload` 直接持有版本 4 的 `ManagedAgentCheckpointPayload`，包含消息、cursor 与 pending，不保存嵌套 `messages_json`。合法无 cursor 的 runtime-only/raw 用途仍保留；旧裸数组、缺版本与旧迁移恢复义务退出，不能据此删除通用 Store 或当前 CAS/恢复能力。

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
内部 checkpoint payload version 4 保留严格递增的事实 ordinal/digest cursor，并用可选
`context_only` 位置/digest 绑定标明派生项；完整 messages 与绑定通过同一次 runtime CAS
保存。存在 pending 时，当前消息视图校验针对 cursor-after，原 cursor-before 的形状和
lineage 约束保留。后续同文新 turn 仍分配新 ordinal，清空活跃视图也不倒退 append frontier。
当前 reader 只接纳显式 schema version 4；此前版本、缺版本和旧裸数组明确拒绝，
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
append 坐标，不可作为重写存储行的方法。当前操作身份按规范化逻辑 JSON 计算，
不维护旧 JSON 空白、键顺序或等价转义的字节身份；opaque 字符串与大整数保持原值。
应用呈现扩展的变化不代表新的模型执行事实。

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

- CAS/ACK 请求解析在原 keyed blocking 操作内执行；同次读取的 owner 返回已校验的
  payload，供 transition/proof/writer 共用，不重复解析多兆字节正文。冷恢复可复用其实际
  校验的目标。原 operation/digest、epoch/revision、cursor、messages、active_skills、
  blocked_reason、working_dir 和退休校验保持。
- prepare CAS 与 ACK 成功只等待 runtime owner、scope owner 的必要耐久提交。
  `_scope_index` 仍为可重建投影，两个回执路径均不再物化索引；实际枚举按需重建，
  其缺失、损坏或不可写不改变权威提交。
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

File 后端在同一规范化 root 的共享 `FileRuntimeStateAuthority` 中维护内存目录：runtime →
scope 定位及每个 scope 的 revision/epoch/lifecycle 聚合。目录不落盘、不保存 checkpoint
正文、不从 `_scope_index` 初始化。scope owner 和实际 generation 才是权威。

- 锁序固定为 recovery 准入 → scope 分片 → runtime 分片 → 目录短临界区。
- 冷初始化/目录失效后的重建，在取得分片锁之前独占 recovery 准入；完整扫描不持目录锁，
  扫描和原调用的首个冷操作共同受该准入保护，避免快照过期或锁升级。
- 暖态 load/CAS/ACK 只读取目标；scope admission 只核对本 scope 的 generation，保留
  损坏拒绝，不扫描无关会话。多目标退休/枚举继续真实核对所需记录。
- writer/remove 在原物理操作结束前更新或失效目录；调用方超时不能释放后端责任。
  缺失 generation 只失效定位，稳定 scope authority 保留，旧 Managed expected version 仍拒绝。
- 冷扫描、准入等待都计入原绝对 deadline；队列/准入/分片等待后继续检查，不重置预算。

暖态保存的成功仍来自真实回执。辅助索引和缓存不决定保存成功，不因“可能已落盘”发布确认。

### SQLite：共同 owner、内容引用与历史页

`echo_agent::sqlite` 提供 `SqliteDatabase` 和数据库 scope 类型；启用 `sqlite` 后，
会话与 runtime adapter 可以通过 `from_database` 共享同一 owner。数据库以
WAL、`synchronous=FULL` 和外键运行，内部表统一使用 `echo_agent_` 前缀。
格式、scope 与代际不符时拒绝打开，不迁移或回读不支持的数据。 当前SQLite格式为8，旧7/6先拒不读旧payload；Framework Full30/Core24，User Full10/Core4（六张可选journal表不在Core）。应用业务组件与FTS/引擎辅助表另计。

`echo_agent_content_blob`的body单份保存，每64KiB只增加`content_hash_window`长度/SHA元行。完整get读取核整体SHA/长度与窗口闭合；bounded range每次返回≤64KiB，只读校验覆盖的一至两个窗口（≤128KiB），UTF8/二进制拼接由typed消费者严格处理，未读区域不冒已验证。

格式7引入且格式8延续的typed toolcall参数逐行原顺序保存content ref与可选canonical SHA，count区分None/显式空/非空；不另存完整调用数组。Parts使用小JsonReference manifest，共享Text/Image/File/ResourceLink标量与native/UI附件内容，metadata根绑定实际envelope的`/content`树。原None/空/custom投影不回退，完整恢复验原Message摘要。显式search按Text/ResourceLink原逻辑拼接，只加载相应标量，limit在匹配后应用，不读Image/File正文或另存搜索大正文。

SqliteMemoryKv的FTS5为可重建缓存，current KV rowid与scope/namespace/key/content-ref闭合。正常open仅查引用元信息，缺失/孤儿/旧ref从当前KV重建；明确cache损坏才一次只读重试，权威内容摘要错误仍失败。

原协调器通过实际 adapter 能力及 `SqliteDatabase::same_owner` 选择同库事务，
一次提交窗口 CAS、transcript 与 ACK proof。普通独立 `save` 或分别提交两个 Store
不构成联合事务。具备原 managed 能力的 File 或不同 owner 的 Store 组合继续走原
prepare/apply/ACK 结算；没有相应能力时明确拒绝。各领域原有 InMemory 功能继续保留，
不能把通用 InMemory KV 当作现成的 managed runtime/transcript 后端。

SQLite 用不可变内容和有序引用保存原消息、raw/approved 视图及 checkpoint 窗口。
raw 与 approved 分别保留：前者是原始观测，后者是接纳后的有序视图；`None`、
显式空集和子集不能合并。相同正文可共享物理内容，来源、顺序、签名及批准含义仍
分别保存。保存或读取这些字段本身不授予应用的终态或 publication 资格。

历史浏览与模型恢复是两个接口边界：

| 接口 | 读取范围 |
| --- | --- |
| `get_history_page` | 具有冻结 snapshot 的 canonical 有限消息页 |
| `read_history_content` | 原物理内容引用的 UTF-8 分片，显式总字节和结束边界 |
| `get_history_part_page` | 原 raw/approved 视图的有限 part 头部与正文引用 |
| `get_history_tool_call_page` | 原 tool-call 顺序、身份、来源与坐标头部，不读取参数正文 |
| `get_history_metadata_nodes` / `get_history_metadata_page` | 扩展 metadata 路径点查及父节点 keyset 页 |
| `validate_history_snapshot` | 原数据库、会话 epoch、transcript generation 与冻结读取点的有效性 |

跨页不持有长事务。正文未读、扩展节点缺失、损坏或来源未批准是不同状态；
逻辑引用不能当作已经加载的物理正文。完整模型恢复仍显式读取并校验当前窗口，
不能把有限历史页当成完整运行上下文。后端未实现这些可选接口时返回 `Unsupported`，
不全量读取后冒充分页。

SQLite journal/checkpoint 的新增类型仍处于当前 Goal 的审查修复与应用接入阶段。
独立 `CheckpointStore::save` 与 journal append 是两个提交；joint 路径才由同一
事实事务和派生 savepoint 结算。完整合同与当前未完成项见
[ADR 0111](../adr/0111-shared-sqlite-persistence-foundation.md)。通用能力不代表
Echo 的 ChatEventLog、TaskRuntime、前端或完整性能验收已经完成。

### 数据完整性、外部资源与当前完成资格

通用 SQLite backup 的数据库/内容校验只证明其合同内的数据一致，不自动运行宿主业务验证器或访问项目文件。宿主可在显式恢复预检中，于同一只读事务复用原 typed codec 核当前记录、owner/代际、内容引用和领域交叉来源；该检查不应构造会恢复 Running 的生产对象，不从历史回放修补当前值。合法旧修订、Stale/Unknown、已删/tombstone 与未完成状态是需要保留的事实，不能为“恢复成功”补成成功终态。

数据库完整性、明确外部资源 availability 与当前业务 Ready 是三项不同结论。文件/权限/provider 不可用应作为资源状态报告，来源/SHA/路径/绑定损坏仍失败；即使文件可读，也须由原宿主完成入口核当前要求。产物 pin 不是文件正文备份，资源清单必须覆盖实际选中的来源，并以源路径不可用的独立恢复验证其完整性。Echo 的直接文件 pin 和选中子产物清单闭合仍按本轮各自源码、独立进程与坏备份原回执取证，本页不签完整应用恢复或性能资格。

### 调用上下文与恢复所有权

项目说明、Turn 契约与进度状态的调用级绑定是模型前投影来源，不是 checkpoint、数据库或可读服务容器。宿主在原接纳/有限 Turn 装配捕获，随原 `ExternalRunContext.delegation_scope` 和快照值跨异步任务传递；Framework 在实际模型 producer 内使用既有 `scope_execution` 恢复该绑定。caller task-local 或 committed 回调存在登记，不证明模型任务收到它。原 driver/producer、类型化结果、HITL、工具与物理 EOF/UNKNOWN 的 owner 不由该投影重新创建或结算。

真正 child 使用自己的绑定，同一调用合法 retry 复用原绑定；最小无 scope embedding 保原显式合同，不为上下文补造数据库、业务节点或子调用。宿主的生产装配与集成测试应消费同一合同及真实生命周期，备份/恢复测试不能用拼接的不同 owner 或假注册代替。冷恢复需区分原中间事实、真实启动恢复和再次调用的幂等；已删除/tombstone 是保留事实，正常读取是否可见与物理行是否保留分别核验。

跨模型任务接线仍须用实际模型请求和并发场景证明；原权限阶段恢复的 provider、请求唯一性与原栈预算另行验收。当前 Framework r123 定向 237 通过、0 失败、1 原有 ignored，只覆盖该 source/feature/profile；应用 r124 类型检查不代运行、独立备份或统一功能/性能资格，原 SIGABRT 与失败继续保留。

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

RunStore的`load_trace_header/list_trace_headers_page/read_event_page/read_event_content`是可选有界合同，未实现默认Unsupported；原File/InMemory/custom显式完整load保持，不自动full load后分页。SQLite roster/header先SQL索引keyset/LIMIT，再读小immutable summary；event_count/history_epoch冻结前缀，替换轮换epoch，追加不影响捕获前缀。event正文单份canonical JSON，小descriptor验证scope/run/position/type/bodyref/bytes/SHA；页1..256条、inline≤64KiB，大event为Deferred verified ref并显式range续读。计数/位置/长度/next_offset为十进制字符串，canonical JSON原字符串保大整数。普通页诊断只代表event_page，不冒作全程总量；显式full仍可用于完整导出/分析。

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


## 2026-11-15 r15源契约与资格切点

Framework受测冻结输入r15无漂移：State格式7完整lib544通过/0失败，FTS live scopes原实际RED0P/3F→同命令GREEN3P/0F，Root sqlite,subagent完整lib1388通过/0失败/2原ignored，均按原receipt自然退出。Framework workspace libs no-default check-r02自然0但仍有一条dead_code警告（W1），不能签W0；fmt-r15自然0；这些只签各自原source/features，不是Framework全feature/应用新源最终门禁。原失败与旧数字保留原切点。

应用消费者仍须各自同源验收；产品专属候选/action receipt、工具作用域与GUI/wire消费者由产品层独立验证，不能从Framework库测试推导完成。新根/备份/性能、正式精确依赖采用/原gate、最终Review、真实GUI/Provider/手机/mainCI/发布继续独立，计划不标完成。

## 格式8本轮资格边界

State owner五源清单匹配，新增10条回归定义。Main本轮 `state-format8-tests-r01` 已自然0、554通过/0失败/0ignored；只签该State source/features切点。Root全历史/Store ABA反例已有实际tests-only RED：raw三项和history一项均自然101，原程序/源/raw保全，Root后继实现尚无GREEN。原格式7 State544/Root1388/no-default零警告等结果只保原受测切点，不续签格式8或新App。

r17 typecheck曾自然101/3错误，Main/Tool的源码修复尚未后继验证；r17 Task源审查PASS和其它修复只按原范围记录，不能合并成最终实现Review通过。新Tauri v2 exporter、TS真实新wire、App/GUI全量、新根/备份/性能、正式精确依赖与最终门禁/Review仍未取得。五计划保持ready，Outcome与ID不变；旧raw/失败/abandoned不追改，官网本轮不刷新。
