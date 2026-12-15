# ADR 0111：共享 SQLite 持久化基础（内容去重与同库事务）

- 状态：部分实施（当前新格式基础已接入；联合保存、应用接入与最终验收未完成）
- 日期：2026-11-12
- 设计来源：`docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/design.md`

## 背景

当前 Echo 的会话与恢复链路用文件后端承载：`FileConversationStore` 维护 manifest 与按
generation 追加的 JSONL，`FileRuntimeStateStore` 维护 epoch/revision CAS、pending intent 与
ACK，TaskRuntime 绑定 `FileEventJournal`。框架内另有 `SqliteConversationStore` 与
`SqliteRuntimeStateStore`，但两者各自持有独立连接，且：

1. 一条 assistant 消息把 `assistant_blocks` 与 `approved_assistant_blocks` 两个完整数组
   写进同一个 `messages_json` 字符串。实测样本中这两份数组合计约占内部 payload 的 92%，
   且 32 条消息里两份数组逐值相等。
2. checkpoint 以整串 JSON 保存，恢复时先拼字符串再解析；`get_messages` 无 LIMIT，首屏
   读取会拉全量历史。
3. 相同数据库路径不等于一次原子提交：两个独立连接无法构成联合事务。

目标是把这些事实收敛到同一数据库内的不可变内容与有序引用，并让同一个 owner 的事务覆盖
窗口、transcript、回执与投影位置。

## 候选方案

| 方案 | 取舍 |
| --- | --- |
| 继续优化文件后端（加索引、减小 checkpoint） | 仍需自行维护发布顺序、manifest、修复旁路；query 成本仍与历史总量相关 |
| 仅把 checkpoint JSON 原样搬进一列 | 查询变快，但双数组与重复解析原样保留，未触及真正的放大点 |
| 引入独立数据库服务 | 与本地个人应用定位冲突，运维成本不可接受 |
| **SQLite + 不可变内容引用 + 同库事务**（采纳） | 消除同一消息的双份正文与嵌套 JSON；事务边界明确；无需外部服务 |

参考实现：SQLite 官方 WAL/事务/Backup 文档（单写者、短事务、快照备份），以及 Codex 在本机
同时使用 JSONL rollout 与 SQLite metadata 的分工方式——保留职责区分，不据此保留两套写权威。

## 决策

在 `echo_state::sqlite` 落地新的共享基础层：

1. **单一 owner**：`SqliteDatabase` 每个规范化数据库根一个连接与写 owner，置于
   `Arc<Mutex<Connection>>`，全部操作在 blocking任务 上执行，不跨 IPC/网络/模型调用持有事务。
   打开时强制 `journal_mode=WAL`、`synchronous=FULL`、`foreign_keys=ON`。
2. **deadline 语义**：调用方的绝对 deadline 只约束「准入前」的锁等待与本次操作
   （`busy_timeout` 取剩余预算，上限 5000ms）；提交成功后不因 deadline 过期把已提交结果
   改写成超时。未知结果必须靠原 operation/batch 回查结算。
3. **格式身份绑定**：`database_metadata` 记录 `database_id`、scope kind、格式版本、
   product-data generation 与 workspace id。根不匹配、kind 不符或 generation 过期一律拒绝，
   不静默移动或混用数据。
4. **显式拒绝旧格式**：新格式的 `message` 表用 `content_id` 等引用列，与旧
   `SqliteConversationStore` 的同名列不兼容。若发现旧表而无 `database_metadata`，启动明确
   失败并保留原件；本 Goal 不提供旧格式迁移或采用，不使用 `CREATE TABLE IF NOT EXISTS` 让旧列形状蒙混通过。
5. **内容去重**：`content_blob` 以 `(codec, sha256, byte_length)` 作为去重候选，写入前比对
   完整字节；摘要相同但字节不同视为碰撞并报错，绝不覆盖或混用同一行。
6. **输出去重**：每条不同的 assistant block 存一份 `output_delta`；raw 与 approved 是
   `message_block_ref` 的两组有序引用，指向同一批 delta。`None`／`Some([])`／`Some([..])`
   由 `raw_blocks_present`／`approved_blocks_present` 区分，并用触发器拒绝向 absent 视图插入引用。
7. **逻辑值校验**：`message_version` 存规范化摘要；读取时重建 `Message` 并按相同规范化规则
   比对，不一致直接报错。当前新格式中 `MessageContent::Empty` 编码为 `null`，`Text("")`
   编码为空字符串，数组保持数组语义；SQLite 的带标签内容 codec 同样保留这些区别。
8. **保留原后端**：File/InMemory 实现继续服务合理复用方，不因本决策删除公开后端。

## 影响

- 框架新增公开模块 `echo_state::sqlite`（受 `sqlite` feature 约束），暴露 `SqliteDatabase`、
  `ensure_schema` 与内容/消息版本 API；未改动既有 store 的公开签名。
- 应用侧默认 store 尚未切换，`echo-agent-cli` 仍走文件后端；旧文件与 `.eko` 数据不被读取、
  迁移或删除。
- GUI/任务投影表（`history_entry`、`conversation_visibility`、`task_run_projection`）刻意
  不放进框架，属于产品策略，由应用 crate 声明。

## 2026-11-12 依赖阻断的原始切点

`libsqlite3-sys` 0.6.0–0.38.2 捆绑的 SQLite < 3.54.0 受影响，修复版为 `>= 0.39.0`
（rusqlite 0.41+）。但本 workspace 的 `database` 工具使用 `sqlx::AnyPool`，而：

- `sqlx 0.9.0` 的最新 `features2.any` 实际会拉起 `sqlx-sqlite`（隔离探针三次复现）；
- `sqlx-sqlite 0.9.0` 要求 `libsqlite3-sys >=0.30.1, <0.38.0`；
- `libsqlite3-sys` 带 `links = "sqlite3"`，同一依赖图只允许一个版本。

结论：只要 `database` 工具保留 sqlx `any`，rusqlite 就无法升到修复版；去掉 `any` 后解析立即
通过。本轮不引入 ignore、不弱化 fresh/yanked 检查，也不假装依赖验收已通过。解除方向（按
取舍排序）：去掉 sqlx `any` 并改为具体驱动（SQLite 分支改用 rusqlite）／等待上游把
`sqlx-sqlite` 上限提到 `0.39+`／评估是否放弃该工具的 SQLite 能力。该决策属框架公开能力
变更，需单独裁决。

## 2026-11-12 未完成的原始切点

- 既有 `SqliteConversationStore`／`SqliteRuntimeStateStore` 尚未改为从 `SqliteDatabase`
  共享连接与事务。
- `EventJournal` 的 SQLite 后端、checkpoint 类型化 hydrate、历史分页、应用接入与旧数据采用
  均未实施。
- 性能对照与 GUI 人工验收未开始。


## 2026-11-13 当前新格式实施

本节更新当前状态，上面的依赖失败和“未实施”保留各自历史切点。用户已明确取消既有用户数据迁移和后向兼容；不保留旧 JSON 字符拼写、字节配方或旧版本操作摘要的兼容层。File/InMemory/SQLite 仍是合理复用方可选的功能后端。

驱动使用 rusqlite 0.42/libsqlite3-sys 0.40，SQLx 只使用 MySQL/PostgreSQL 具体驱动。Framework 本次精确锁已获批准并完成原正式控制；CLI 新来源及其锁仍需独立完成最终风险门禁，不能继承 Framework 授权。

当前 SQLite 格式版本为 6，Framework 工作区 28 表、用户域 8 张共享表，内部表统一 `echo_agent_` 前缀。应用另有 6 张表，承接可见性头部、内部投递回执/消息归属、全局 Handoff 回执及 GUI/任务投影，合计 34 张工作区表。旧采用回执表已取消。格式和 scope 身份在开启 WAL 或修改头部前验证；已有不支持文件明确拒绝并保留字节。规范路径共享 live owner，显式 `from_database` 复用同一数据库上下文。排队、锁等待和运行中 SQL 继续受原绝对 deadline 约束；开始后的真实提交结果不会被改写为超时。

canonical 与 pending 使用同一逻辑引用 codec。native 元数据中与规范化 Message 相同的子树以 JSON Pointer 引用原投影或原生字段；额外字段保存为不可变 JSON 内容引用。对象键顺序、空白和等价转义不再决定操作身份；有效 JSON 按既有递归键排序规范化，整数不经过浮点。opaque 字符串、signature 及无效 JSON 文本仍按原值保留。raw/approved 的 presence 和顺序分别保存，两视图可引用同一 delta；它们的来源和接纳含义没有合并。该 codec 不再保存 JSON token 范围、转义游程或原始排版配方。

`AgentCheckpoint` 直接持有版本 4 的类型化 payload：消息、cursor、pending 共用既有 validator。SQLite checkpoint 保存当前窗口的有序 message_version 引用和小型头部，加载后直接组装类型化 payload；正常路径不再制造或解析 `messages_json`。File 后端序列化同一类型。CAS 摘要绑定规范化逻辑值，pending 重建后仍必须通过当前批次和操作身份校验。

历史接口在原 ConversationStore 提供独立的有界页、正文分片和快照验证能力；不支持的后端明确返回 Unsupported，不先全量加载再切片。SQLite 使用 `(conversation_id, canonical_ordinal)` 唯一索引，首屏和深页各自准备带冻结上界的 SQL，只探测多一行而不物化该行。快照绑定数据库、会话 epoch、transcript generation 和冻结读取点；追加不进入旧快照，替换轮换 history_generation，使旧游标失效。IPC 再绑定 workspace generation。跨页不持有长事务。正文以不可变内容引用按 UTF-8 边界读取，不能把未加载正文当作空值。

有序 native 块页复用同一快照和视图引用，按 `(version_id, view_kind, position)` 排他 seek，限制条数与序列化字节；位置与模型序号分别以精确字符串返回。delta、reasoning 与大来源字段保留物理引用，execution status、provider response 和 provider source 明确区分 Absent、Loaded 与 Deferred。小型已读取 JSON 同样核对内容摘要。来源摘要只观察有限有序前缀，不能当作整段来源或 publication 批准。

格式 3 增加每个原输出块的 `canonical_publication_digest`，使用版本化的完整原 `AssistantMessageBlock` canonical JSON 摘要，保持原 `record_digest` 含义。该摘要用于核对原块，完整消息重建时验证；它本身不授予呈现资格。格式 2 原件被明确拒绝，不实现升级、迁移或旧字段兼容。通用块页不代表应用原 publication/source witness 桥已经接通；虚拟整数组导出的全量 hydrate、provenance 与工具来源摘要仍在当前 Goal 的未完成范围内。

这些是当前部分实施。原协调器的同库联合保存和 Echo 默认 Conversation/Runtime SQLite 已接入；native publication 的有界展示桥接、journal 审查修复、TaskRuntime/ChatEventLog 默认装配以及新数据根完整功能和最终性能验收仍未闭合。单项测试、已定义接口或仅源级审查均不代表完整 Goal、真实 App/GUI/Provider 或 main CI 资格。


## 2026-11-13 同库协调器与消费者接缝

原协调器已接入同 owner 的联合保存路径。ConversationStore 的可选 transaction participant 仅用于识别实际 SQLite adapter，随后用 SqliteDatabase::same_owner 核对相同 live owner；路径或数据库字符串相等不授予该能力。不支持的 File/Memory/其它组合返回 None，继续原 prepare/apply/ACK。能力探测借用请求，不为未支持后端复制完整 checkpoint。

SQLite 把原 CAS、transcript apply 和 ACK 单元借给同一 Transaction；语义拒绝回滚 savepoint，ACK/SQL 错误使外层整体回滚。最终 ACK proof 在原 JSON 列内附带完整原始 CAS 请求的规范化摘要。相同请求才能按原回执返回 AlreadyCurrent，不能把 Absent/Unmanaged、不同旧摘要或不同 pending 元数据折叠成同一请求。普通 ACK 保留原 op/digest、前驱版本与 checkpoint 核对，不把这项联合请求附加字段当成普通 ACK 输入。没有增加另一份回执表或执行状态机。

实际验证先取得基础2项失败，再转绿；扩展边界13项通过。真实 AgentRunSnapshot 协调器在延迟外键见证下完成保存，原 prepare-only 负控在 COMMIT 被拒绝。该切点 Root 完整 lib1068通过、2原有ignored；State484通过；相关Clippy/safety自然0。独立复核的空Text+toolcalls丢变体、联合请求身份两项先后阻断均已修复并复审 scoped pass。后继两条真实子进程 SIGKILL/重开场景分别覆盖提交前回滚和生产联合提交后丢失回执的幂等重试，另有1条子进程入口守卫；这不是硬件断电证据。取消和最终完整资格仍须分别补证，以上不是 App/GUI/Provider/main CI 资格。

面向应用消费者新增 feature-gated `echo_agent::sqlite` 统一入口，重导出共同 owner/content API 和同一 rusqlite 驱动类型；workspace_id getter 提供已绑定身份。App-core 已声明启用 sqlite，6张应用策略/投影表及索引由应用 `state/sqlite.rs` 创建，Framework26/User8不变。应用全局及工作区的默认 Conversation/Runtime 使用同一 live owner；创建失败向上传播，不回退 File。host generation 绑定工作区创建身份，项目执行目录 relink 不更换数据库代次。该切点 schema/身份3项、factory2项、运行恢复5项、workspace runtime17项通过；Task/Chat 的生产默认接线仍等待其 journal 接口和所属实现。

TaskRuntime目录已交用户指定会话独占。Main提供数据库创建/装配与App schema，TaskRuntime消费注入的 owner；journal仍需要同 projection savepoint 的薄派生写回调以同时写checkpoint、任务头和历史条目，不能嵌套另开事务。此缺口和原journal审查修复保持未完成；不据通用接口或局部测试签整个存储Outcome。

## 2026-11-13 数据库关闭与删除

所有磁盘 `SqliteDatabase` 在创建连接前取得稳定 sidecar 的共享 lifetime lease。成功构造后，owner 保留该 lease，字段声明顺序保证 SQLite 连接先关闭、lease 后释放；初始化失败时 lease 仍由调用方保留到连接退出。多个进程可正常共享数据库，写入并发仍由 SQLite 自身管理。

`remove_closed_workspace` 除进程内 owner 归零外，还必须取得同一 sidecar 的独占 lease，覆盖数据库身份与 generation 校验、WAL checkpoint、物理文件核对及 unlink。sidecar 始终保留，防止旧持有者与新打开者锁住不同文件。该协议只协调使用共同 owner 的进程；直接打开 SQLite 的外部程序不参与本协议。

这一选择复用现有 fs2 依赖。SQLite 官方明确指出，在其它连接仍使用数据库时 unlink/重命名可能令同名数据库共享错误的 WAL；仅 checkpoint 成功不能证明连接已关闭。fs2 的共享/独占锁提供所需生命周期协调：[SQLite 文件移除说明](https://www.sqlite.org/howtocorrupt.html#_unlinking_or_renaming_a_database_file_while_in_use)、[fs2 FileExt](https://docs.rs/fs2/latest/fs2/trait.FileExt.html)。

真实失败为外部空闲子进程持有时删除返回 `Ok(true)`、独占删除锁期间新连接仍可创建数据库，合计2失败/2通过。补齐 lease 后 owner 回归12项通过，State 完整 lib488项、Core 文件操作22项通过，独立审查 scoped pass。后继 App-core 的4项回归通过，包括完整 `delete_workspace_owned` 同根重建：旧会话清除、新库身份不同、用户 README 与规则文件保留。Core/State 及 App-core 的 all-target Clippy、生产 lib 严格安全检查均自然0，只读格式检查通过。App 测试首轮模块路径编译失败另行保留，没有计作行为失败或成功。未操作任何现有用户数据或 GUI。


## 2026-11-14 产品可见性与 Handoff 回执

原 ConversationArchiveStore 的 JSON authority 已替换为 SQLite adapter。归档与 transfer 小型头部、内部投递回执及其消息集合分别保存；空集合有独立 settled 行，同一消息可属于多个投递。页内分类读取当前 epoch/pending 标记和至多50个消息的成员索引，不扫描所有回执，也不在页读取中结算全量 transcript。内容引用读取核对 codec、长度与 SHA；SQL 读使用短 Deferred 快照，写使用原 owner 的单事务。

原 scoped runtime 从实际 SqliteConversationStore 取得同一数据库 owner，并携带原 I/O receipt。全局 Handoff catalog 继续保存 Prepared/TargetImported/SourceRetired 及原 completion/follow-up 语义，source/destination 数据库身份随回执保存和恢复核对，不外键依赖已退休的源会话。没有新增执行状态机或跨数据库原子提交保证。

SqliteDatabase::retaining(R) 仅给临时操作句柄附加资源，不写入共享 inner/Weak registry；same_owner 保持原 Arc 身份。异步派发的阻塞闭包持有原资源到实际提交或回滚结束。两条 caller-abort 用例在实际 commit/rollback hook 验证资源仍存活，随后才释放，当前自然2P/0F、无 warning，独立资源/准入边界 scoped pass。

当前直接证据为：新格式打开先取得JSON解析失败；改造后归档8项、schema3项及Handoff应用调用链9项自然通过。Side/投递可见性、SQL主体独立审查、最终完整门禁仍在推进。最初测试String/&str编译失败及资源hook编译失败/warning原件保留；这些局部结果不签真实GUI/Provider、SDK或main CI。


## 2026-11-14 原 ToolCall 来源的有界读取

原 typed Message 的 ToolCall 数组继续保存完整原参数，新增同版本的小 header 索引与独立 count；None、显式空、重复调用身份及原始位置保持。来源页按(version_id,position) seek，受条数与序列化字节预算限制，读取 call id/type/function name 和 provider source 的存在/已读/未读引用，不读取 arguments。原数组、count、headers 沿原 store_message 同事务保存，完整恢复校验数组 count；该索引没有新的执行 owner 或审批状态。普通非native StoredMessage 保留原JSON/引用路径，不将未解析字段当typed原Message的空调用集合。

必要表列进入新格式4（Framework27+应用6=33工作区表/User8）。旧格式2/3明确拒绝且保留原件，无迁移兼容。来源只提供原坐标；tool-only、publication、Settled及最终回答许可仍留应用原规则。大执行/请求对象的小坐标、bounded provenance和完整native桥仍未完成。

局部验证已取得真实能力失败2项及缺失header错误接受1项，修复后直接3项通过；首次全集498P/1F是旧版本3断言，原件保留，精确更新为4后全集499P/0F。Core501项、Core/State全目标Clippy和生产安全检查、Root消费编译及局部格式检查自然0；独立scoped review通过。这些结果不代表App/GUI、Provider、最终性能或main CI资格。


## 2026-11-14 大对象下的小坐标

execution status、provider response与provider source保留完整原值引用，并分别在原事务中准备独立的小坐标JSON引用。历史页/part/来源hint/tool-call页不会为了取原execution/request/protocol/phase/status解析整个reason/model/item数据；sequence以精确字符串保存，身份过大保持Deferred和完整坐标引用。完整body与坐标presence通过同表CHECK成对保持；原对象与坐标用途、codec、scope和SHA分别校验，没有重建占位ExecutionStatus或给予呈现批准。必要列进入新格式5，工作区仍33表/User8，无迁移。

真实两项缺失失败在接线后转绿，扩展3项回归覆盖长身份、None/空请求、分片、原body损坏后小坐标读取、成对presence回滚与小坐标SHA损坏。独立审查两处类型复杂度Minor经private Row alias关闭，SQL和展开代码不变，原Clippy失败保留。最终State502/Core501、相关Clippy/safety、Root与App-core消费编译及局部fmt自然0；资格仍限当前小坐标切片，不代表完整native/App/GUI、Provider、当前性能或main CI。


## 2026-11-14 通用metadata差异与物理正文

原envelope与canonical projection/native的引用继续保留。未知对象/数组递归为结构和叶值引用，opaque字符串为原UTF8内容；同一原事务另准备通用metadata_node差异索引，根明确区分已准备空差异和未准备。路径遵循JSON Pointer，固定node_key由路径SHA256导出且完整路径唯一；点查至多100项、父节点seek至多50项并限制字节。Core不识别应用import/local或批准字段，原import摘要、null/空容器/顺序/精确整数与完整恢复逐值保持。

缺失路径核对最近已读父节点：数组范围内缺口、未读逻辑引用及小对象count不闭合都报错。小对象最多检查51个索引项，大对象无法在预算内证明缺失时要求父分页，不能把损坏当无import。metadata标量和原native正文均走有归属的物理blob分片；raw/approved view只供part页，旧虚拟整Message重建后切片分支已删除。完整模型恢复与显式full读取仍保留，不兼容旧wire/数据格式。新格式6，Framework28+应用6=34W/User8。

当前定向已取得真实2F能力缺失和1F索引缺口误报，修复后3P；实际首/深子节点SQL命中UNIQUE索引。样本重复大文本仅存一份，无大聚合副本；完整metadata恢复一致，损坏大body后小源字段仍可读，完整恢复报错。独立scoped review为0C/0I/0M，Clippy与App-core消费编译自然0；最终全集与整体App/Chat/性能资格分别记录，不从此切片推断批准、恢复ready或整Goal完成。


当前metadata切片最终独审后验证：State505/Core501、Core/State Clippy/safety、Root及App-core全目标消费检查与局部fmt自然0无warning；1804项来源冻结后无漂移。日志/源/程序回读与准确target清理另按任务资格记录保留；这不是来源批准或整Goal完成。
