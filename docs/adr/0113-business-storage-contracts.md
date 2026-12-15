# ADR 0113：业务存储契约、可注入后端与可选 journal 的边界

- 状态：已接受，实施与最终验证中（2026-11-14，当前 SQLite Goal）
- 相关：ADR 0111（共享 SQLite 持久化基础）、ADR 0112（数据库开发工具）

## 背景

框架已有 `ConversationStore`、`RuntimeStateStore`、`Store`、`ChangeLog`、`RunStore` 等业务契约，
但多个生产构造器仍直接建立在文件 journal 之上（`FileEventJournal`、`SegmentedFileEventJournal`、
`FileCheckpointStore`、`JsonlChangeLog`、`JsonlRunStore`、`OccurrenceJournal`、`DeliveryLedger`）。
产品侧因此无法只选择一个后端：即使会话已使用 SQLite，任务、聊天、投递、调度、演进、Trace
仍会间接创建 JSONL 文件。通用事件溯源（journal + reducer + checkpoint + replay + floor）也被
误当作所有存储的共同父契约，迫使业务调用方实现它并不需要的机制。

## 决策

1. **业务存储是各自独立的 trait，可注入实现。** 允许文件、内存、关系型数据库或调用方通过
   HTTP 访问的远端实现；契约只接收类型化读写请求、原 operation 身份与 expected revision，
   返回真实业务结果，不要求本地路径、`SqliteDatabase`、`JournalIdentity`、replay/floor 或 SQL
   事务句柄。
2. **通用 journal 是独立的可选能力。** 它是真正选择事件溯源的消费者才使用的组件，不删除
   现有公开实现，也不让业务接口继承 `EventJournal`。Echo 的业务表路线不以 journal 为前置。
3. **schema 作用域显式化。** `SqliteDatabase` 增加 `SchemaScope::{Core, Full}` 与
   `open_workspace_core`/`open_user_core`/`open_in_memory_core`；`ensure_core_schema` 只创建内容、
   会话/transcript、runtime authority 与资产表。`ensure_journal_schema` 由 journal 适配器显式
   调用。Echo 只使用 `Core`，因此启动不会创建 `echo_agent_journal_*`、
   `read_projection*`、`retention_pin`。
4. **应用策略留在应用。** Echo 的业务表 DDL、可见性/接纳、任务完成与恢复就绪在应用 crate
   注册（`state/business_schema.rs`）；框架不硬编码 Echo 的表形状或产品状态机。
5. **演进操作与 Curator 同样通过业务 trait 注入。** `MutationOperationStore` 保存操作身份、当前 phase、指纹和实际结果；`CuratorStateStore` 保存技能、候选 authority 与 last-run 等当前实体。`MemoryRuntimeIntegrationBuilder`、技能/候选 owner 与 `Curator::with_store` 不要求 SQL 类型。Framework 保留合理文件/内存实现，Echo 显式使用 SQL；只注入 `ChangeLog` 不能视为已消除隐式操作文件。
6. **领域规则仍只有一个权威。** 现有 reducer 中无 I/O 的校验/状态转换可复用于“当前状态 +
   命令 → 新状态”，但启动恢复直接读取当前表或未完成操作，不以已结算历史重建当前值；SQL adapter 用短事务保存校验后的
   变化，不绕过领域规则直接 UPDATE。
7. **具体 SQL 事务核对物理归属。** `SqliteDatabase::same_owner` 与 `owns_transaction` 校验同一 live owner/Connection。备份保留的逻辑 id 不是源连接身份；不允许以 id/path 相等把另一连接事务混入联合保存。该校验不进入后端无关 trait，也不创建跨库事务能力。

## 仅接纳已有本机数据库

`SqliteDatabase::open_existing_workspace_core` 只接纳符合当前格式、原工作区/代际和物理身份的已有库，复用普通共享owner与文件生命周期lease；不创建父目录、数据库或可选journal，不补建或修复schema。只有路径确实缺失且没有原live owner时返回None；原live owner的文件消失、身份替换、损坏或scope不符均报错。此能力不加载应用执行资源，调用方仍须验证已有业务表与索引，再按原代际捕获执行上下文；发现库存不授予执行权，也不回放历史修出空状态。

## 取舍

- 不把所有存储统一为 EventJournal：避免强迫 HTTP/内存后端提供本地原子能力，也避免把
  “append + replay”当成唯一恢复方式。
- 不新建通用数据库 trait：业务方法按域表达，HTTP 只是同一契约的另一种实现；否则所有后端都
  被迫实现任意 SQL。
- 保留 `JsonlChangeLog`、`JsonlRunStore`、`DeliveryLedger` 等公开文件实现：它们是框架能力菜单，
  但 Echo 生产路径不再构造。

## 影响

- 框架 `echo-state/src/sqlite/{db,schema}.rs`、`echo-state/src/delivery.rs`、
  `echo-orchestration/src/scheduler/schedule_store.rs`、`src/evolution/sqlite_audit.rs`、
  `src/evolution/operation_store.rs`、`src/evolution/curator.rs`、`src/evolution/runtime_integration.rs`、
  `src/trace/sqlite_store.rs`、`echo-state/src/memory/sqlite_store.rs`（`SqliteMemoryKv`）。
- 应用 `state/business_schema.rs` 成为唯一注册点；`infra/factory.rs`、`state/app_state.rs`、
  `workspace/runtime.rs` 使用注入构造器。
- 未变更的边界：SDK 协议与 framework pin、旧用户数据、GUI 资格、精确依赖风险均不由此 ADR 扩大。

## 当前格式8的内容与有界读取

- 共享内容body单份保存；`echo_agent_content_hash_window` 每64KiB保存长度/SHA，不复制正文。完整读取验证byte_length/完整SHA与窗口闭合；range返回≤65536B、最多读取验证两个窗口≤128KiB。校验metadata不能代替所选正文校验，权威损坏不能当空结果。
- Framework新格式8为Full30/Core24；User Full10、User Core4。正式必需shared Core memory_kv_head不是可丢弃索引；可选journal仍6张，不在Echo Core。旧7/6打开先拒、不读旧payload、不迁旧数据。
- typed toolcall count保持None/空/非空，参数单份content ref+canonical SHA，不再存整tool_calls数组。Parts为`json/message-content-parts-references-v1` manifest，标量叶和native/UI附件复用；metadata根绑定真实envelope。显式search按Text/ResourceLink原有序空分隔拼接，不读Image/File、不另存整份search body。
- KV FTS只作current key/namespace/content ref对应缓存；正常open不解码全部值，缺失/孤儿/旧ref从current KV重建。只明确缓存损坏触发一次修复/原只读重试，权威digest错误不修复为成功。
- RunStore有界header/roster/event/content方法默认Unsupported，SQLite提供keyset/epoch/snapshot和小immutable witness；原File/InMemory/custom显式full仍保留，不用隐藏full load补分页。


## 格式8：当前记忆键权威与见证

`echo_agent_memory_kv_head` 是shared Core正式必需权威，按 `(scope_id,key)` 保存 checked u64/BLOB8 的 `semantic_revision`、physical presence/tombstone与可空 `tip_operation_id`；不保存正文、不引用Root操作历史外键。KV/head/FTS在同一原事务变化，失败全回滚。普通put（包括同值put）、语义CAS、实际delete、TTL/dedup删除和删除后重建都推进语义代际并清旧tip；delete保留absent tombstone。present表示KV物理行存在，不等同TTL过滤后的可见性。未触碰缺失的 `(0,false,None)` 与删除后缺失不同；已存零/溢出代际、缺head或presence矛盾明确失败，不能以相同Value放过ABA。

唯一遥测例外只沿真实recall CAS路径：前后均有效TypedMemoryValue，recall_count恰为原饱和+1，新last_recalled_at为Some(u64)、可随时钟回拨，其余原始Value（含unknown字段）完全相等。普通put/update_meta不能借此保留见证。快照在同一读取切点取值与见证；tip CAS核原revision/presence/tip，不改语义代际。实际hot文件效果后的见证推进只更新head，不声称文件与SQL原子。

head每个touched key保一行，只有整个数据库generation退役才能清除；不因操作历史裁剪删除或回填。tip仅文本，不pin Root历史；Undo点查原目标不存在应HistoryUnavailable，但不能因此重造head或阻止新Save。正常open只校验required schema、不枚举keys/100k历史；cold/liveowner重开和backup缺head均先拒、不读旧payload、不自动创建遗失权威。Full可选journal仅在required Core校验成功后显式opt-in。

格式8不读取、迁移或回填旧7/6。Framework Full30/Core24/UserFull10/UserCore4，应用workspace普通57=Core24+原投影/业务33；FTS虚表1/aux5不变，SQLite系统表另计。旧29/23/56或临时漏5投影的52统计保留原切点，不能当当前结构数量。

Root prepared、Save/Merge、Undo与mixed Hot步骤的收尾目标是受影响key的snapshot/witness、pending存在性和目标/receipt点查，不在启动或准备时扫全operation历史。跨await的current witness/同值ABA最终复核、稳定receipt与原batch/tip保留；Root具体新API和混合步骤结算待其writer稳定后补，不先写未稳方法名。Hot源文件仍由原外部effect owner和指纹/phase观察，不伪file+SQLatomic。

## 纯准备与宿主同事务结算

Framework原owner提供opaque `PreparedMemoryMutation`及write/merge/rollback准备接口，App不可构造或改写before/after/audit/lineage。prepare无KV、审计或operation持久副作用，不跨宿主等待持锁。SQL `commit_prepared_in_transaction`核物理owner/原Store Arc/scope/稳定operation及当前值/generation，和宿主业务回执在同一事务prepare/提交KV/FTS/audit/settle；不嵌套事务或建全局注册表。原普通API与准备API共用私有领域构造规则。

同值已Active no-op仍保最终读断言和源文件指纹，不降Draft或制造修改；Undo只回原batch/tip/generation并拒同值ABA，不删后继事实。实际Hot before/after效果明确拒绝纯SQLprepared commit，File/InMemory等普通接口及原外部文件owner保留；没有库/任意文件全局原子承诺。

FTS每次search核当前scope键/namespace/contentref及形状，missing/partial局部重建；physicalindex坏才重建cache形状且仅decode当前scope，其它livehandles惰性补齐。健康search有scope元信息成本，不宣称O(1)；权威摘要错误不修复为成功。

## 收尾验证边界

2026-11-14 收尾审查发现的硬绑定 SQL、隐式记忆操作文件、共享 audit 首次绑定、Review 终态 CAS 和历史重建当前值等问题正在按原目标修复。当前状态不能由旧局部测试或计划校验推导为已交付；最终源码须分别取得相关 feature、公共消费者、示例和仓库门禁。该记录保留实现方向，不宣称 Echo 全路径、备份、性能、GUI、真实 Provider 或 main CI 已通过。

已取得的局部切点：Main 保存的 `state-tests-r02` 为 `echo_state --features sqlite --lib --locked` 527通过/0失败，含 WAL 一致备份、坏快照只读拒绝与内容摘要损坏拒绝3项；`orchestration-tests-r01` 的 scheduler 定向结果为76通过/0失败。后继调度 definition 接线仍须复跑，最终 Framework/应用消费者、新根、性能和 Review 尚未由本记录验收。

本轮格式7、Parts、window hash、FTS与Trace页接口仅按SOURCE_STABLE来源同步契约，没有新增Cargo验证。2298P/1376P等原r11之前切点及TS scoped482P/类型lint0只证明各自旧来源，不续签本轮完整性或真实IPC/GUI资格。


## 2026-11-15 r15源契约与资格切点

Framework受测冻结输入r15无漂移：State格式7完整lib544通过/0失败，FTS live scopes原实际RED0P/3F→同命令GREEN3P/0F，Root sqlite,subagent完整lib1388通过/0失败/2原ignored，均按原receipt自然退出。Framework workspace libs no-default check-r02自然0但仍有一条dead_code警告（W1），不能签W0；fmt-r15自然0；这些只签各自原source/features，不是Framework全feature/应用新源最终门禁。原失败与旧数字保留原切点。

应用消费者仍须各自同源验收；产品专属候选/action receipt、工具作用域与GUI/wire消费者由产品层独立验证，不能从Framework库测试推导完成。新根/备份/性能、正式精确依赖采用/原gate、最终Review、真实GUI/Provider/手机/mainCI/发布继续独立，计划不标完成。

## 格式8本轮资格边界

State owner五源清单匹配，新增10条回归定义。Main本轮 `state-format8-tests-r01` 已自然0、554通过/0失败/0ignored；只签该State source/features切点。Root全历史/Store ABA反例已有实际tests-only RED：raw三项和history一项均自然101，原程序/源/raw保全，Root后继实现尚无GREEN。原格式7 State544/Root1388/no-default零警告等结果只保原受测切点，不续签格式8或新App。

r17 typecheck曾自然101/3错误，Main/Tool的源码修复尚未后继验证；r17 Task源审查PASS和其它修复只按原范围记录，不能合并成最终实现Review通过。新Tauri v2 exporter、TS真实新wire、App/GUI全量、新根/备份/性能、正式精确依赖与最终门禁/Review仍未取得。五计划保持ready，Outcome与ID不变；旧raw/失败/abandoned不追改，官网本轮不刷新。


## 统一执行链下的存储与发布边界（2026-11-15）

GUI、IM、cron是应用的触发适配器，继续复用同一Framework AgentTurnDriver、原typed TurnReceipt、工具/HITL、取消和runtime保存能力。应用一次捕获自己的scope、物理DB/代际、产品资料根、工具cwd、仓库与策略；这些产品字段不成为Framework新的任务owner、路径策略或状态schema。复杂任务才增加已有Plan/DAG/Subagent，普通回合不以空计划或虚构PlanTask适配通用driver。

应用共享流式边界可以按条数/字节/时间微批持久化，原事件身份、顺序、完整正文、来源和摘要必须逐值保留。batch transfer、SQL commit和对外发布是不同确认；工具关键效果、HITL、暂停和terminal边界必须等待所需提交，失败沿原typed error/outcome传播，不以返回了TurnReceipt就推断成功。Task当前native identity点查去重与必要历史同时保存，不为每条观察从0扫描历史。

同owner允许相关业务单元同事务，但不由“共用owner”推断所有callback共用一次COMMIT。当前应用Session按同一flush组先等待Task观察batch（原Note/native_fact），再执行Chat业务batch；这是两个原事务的顺序确认，不声称联合原子事务。Task已提交而Chat失败时保留真实错误和原身份，不靠重跑模型、工具或外部发送补齐。结果引用和Task终态由Task原业务单元同事务提交后，才可发布任务完成；渠道送达另外结算。纯SQL动作不另造永久Prepared或通用exactly-once协议，外部副作用UNKNOWN保持原恢复边界。

Framework显式文件/内存后端、既有checkpoint与完整Trace接口仍供其它宿主选择，应用的SQLite收敛不反向删合理公共能力；也不扩通用journal来承载每种产品状态。本段为已确认设计的实现约束；当前新上下文、Session、直接结果和发布接线仍在Build中，未取得本轮统一编译/行为/性能资格。旧source/features通过只保原切点，不签当前改动。


应用装配的command-cell默认能力须从已注入conversation SQL adapter取得原owner；同库要求实际SqliteDatabase.same_owner，不以路径或逻辑id替代。薄的工作区日志绑定继续共享原command kernel、cancel/watch/shutdown，装配失败沿正式compose rollback，不能先拼另一数据库再冒共享。

长期Agent/ToolManager缓存不拥有单次turn的scope lease：应用安装turn-owned HumanLoopProvider弱代理，当前ChatResources及实际HITL请求强持原provider到匹配结果结算；idle Agent不能因此阻止旧scope退休。弱代理失去原turn owner时真实失败，不重选当前焦点或另一个provider。此为应用生命周期适配，不更改Framework HITL请求/回复或审批语义。

store-backed完成观察必须晚于Task原结果/终态提交；应用可在读取原Completed确认后发可选Webhook。可选读取失败不发hook，也不回滚或改写已提交执行结果，更不能重跑效果。上述短后继仅按当前源码同步，尚未取得本轮类型/运行资格。

### 按调用捕获的HITL transport与应用当前记录

HumanLoopProvider继续是原通用请求/回复契约。invocation provider以值捕获，在实际permission/tool await和受监督Subagent/Team任务中恢复；显式无override保留原工具/permission provider选择，不借共享ToolManager单槽接走另一个已捕获调用。应用weak provider/cache与真实请求/后代的强持有守原生命周期，复用现有流和请求/回复合同，不新增控制协议。

当前HITL等待、原请求来源FK、sealed generation receipt与可操作GUI资格由应用业务存储/transport共同确定，Framework不复制产品sender、SQL状态或UI重连状态机。None清理不代表用户决定，原owner已选Some回答不能被后续观察写失败撤销；观察错误保留实际错误与原选答边界，不伪造观察成功。

当前State sqlite完整lib实际566项通过、0失败、0 ignored；其中包含已有库合同12项，类型检查及原raw均无warning。该结果只签原State受测源码，不替代应用冷开/离线SSH库存消费或三入口行为验收。原Memory/Undo15项、audit11项、Trace10项、focused Clippy与15个独立feature仍只签各自原切点；完整workspace、GUI/真实wire、新根/备份/性能和最终依赖门禁继续单独验收。

## 调用级临时预览与宿主注入（2026-11-16 当前源码）

Framework以`AssistantPreviewSink`提供默认关闭的typed调用级观察，Chat/Execute新入口默认转发原typed方法，Box与共享Agent显式透传。callback只随本次原producer持有，不改公开invocation字面量，不从仅保活的InvocationResourceGuard读取依赖，也不自动传给辅助模型、Subagent或SDK旧入口。预览不产生canonical sequence/hash/approved、SQLite当前状态、历史、Trace正文、checkpoint/恢复输入、HITL/HLPReady或TaskCompleted；原EOF、取消、typed receipt及提交顺序仍属原执行owner。

仅稳定的typed assistant text/output_text或明确legacy content可进入预览；每request锁定单一native/legacy来源，不跨chunk切换。captured GuardManager非空、structured JSON、opaque/signed/redacted reasoning、工具参数/结果、隐藏或未知类别均不提前公开。独立观察代次在Reset/critic拒绝/canonical替换、取消或consumer关闭后退役对应request/block，同execution迟到片段不可重建；新attempt取得新观察代次。队列、字节及节奏有界并保持UTF-8，慢/关闭/超预算只停临时显示，不阻塞或取消canonical执行。

应用Review manager在取cached manager前要求原EvolutionStore，缺失则明确失败，不能进入Framework文件默认；原global/workspace bootstrap此前已注入SQL。该应用组合边界不删除合理Framework File/InMemory选项。此修复已有Source与production type检查；r76显式AppCore opt1候选已实际通过SQL owner正控1项及缺owner/旧文件负控2项，只签候选profile，不泛称默认opt0运行通过。

Framework preview10与echo_core默认/Box/U64 3项的实际通过保原切点；Main/Framework/Hub/TS及Review两方已列Source review均PASS0，不代真实链路。r76显式AppCore opt1候选非pressure31项通过，候选压力原20s父命令仍自然101，Cargo/profile未采用。r77默认Root GUI lib+tests类型检查自然0、无warning，实际依赖包含新真实Tauri preview测试，但只签typed；r78 Chat计时两文件已Source应用，尚未typed/run或取得性能收益，不能继承r77 type0。应用/GUI实际贯穿、真实9case wire/全文npm、34项最终门禁/默认压力/精确风险及人工GUI/Provider/SDK/mainCI仍待；r68 type0、r70/r73失败保留。r65新根、备份与性能仅旧f43aeb91…源通过，不续新源。
