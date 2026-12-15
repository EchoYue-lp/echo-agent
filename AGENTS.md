# echo-agent AGENTS.md

## 2026-11-17 当前 SQLite Goal：个人桌面轻量设计

用户已在当前主会话明确采用磁盘中 2026-11-17“个人桌面轻量设计”。本条取代下方旧通用 Goal/Review/产物证明链、消费者就绪证明、普遍 exactly-once、精确复活旧调用及完整外部环境恢复要求；旧源码、程序、失败、授权和验证原件保留原切点，不重签旧资格。执行入口仍为主根 `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/continuation-prompt.md`，以最新 Design、Goal、三个章节、delivery-map 和原 plan_04/05/07/09/06 为依据，五份活动计划保持 `ready`。

- 主 Agent 理解目标、维护普通 Todo、自行执行或委派，并依据真实结果判断完成。取消 Echo 通用 Goal/Review/产物证明门禁；工具 success、Turn 结束、Todo 勾选和投递仍各自表达事实，不伪造成功。
- Run、ToolCall 与子调用结果由原执行路径直接保存。UI、Trace 和异步投影只作观察/展示，不以消费者就绪或消费回执作为执行结束前置。保留原 owner、数据库、scope/generation、会话/窗口、权限、角色、委派深度、HITL、取消和物理 EOF 监督；Framework 通过中立宿主合同消费绑定，guard 不变可读容器。
- 保留普通短事务、必要 FK/唯一约束、内容去重和必要入口去重；不建设全效果 exactly-once、通用操作 digest 重放或跨效果事务。独立 Framework/记忆/文件等确有用途的原 CAS、hash 和 claim 不因名称批量删除。
- 崩溃后原活跃记录标为中断，读取已存会话和窗口，以新 Run 接续；不精确复活旧 future/调用，不盲目重发结果未知的写入。普通前后台、消息、等待、暂停/取消及独立子会话保留。
- 默认备份一致 SQLite 快照、应用托管附件/工具输出与简单 manifest。外部项目、用户数据库和远程环境列为依赖；包内应用数据在原路径不可用时可恢复，坏包拒绝，恢复不执行模型/工具/投递或复核历史 Goal 证明。
- Echo 无应用 DAG；Framework 独立可选 DAG 和合理 File/InMemory/SQLite 能力保留。GUI/IM/cron 继续复用原共享运行时，不新增调度器或人工 Agent 组控制台。
- 先完成功能和必要定向正确性，再固定明确源码/feature/profile统一功能验收，最后安静运行原规模性能。旧严格测试退出须逐项记录需求变更；仍成立的权限、数据保真、必要去重、HITL及原性能断言/预算不得削弱，不增加 skip/ignore 冒作通过。

严格唯一主目录、单文件单 writer、依赖冻结；在途命令自然结束并保全 source/program/log/真实出口，reader 归零后才写。文档更新不代表实现完成。新的代码、逻辑或设计冲突给出证据和建议及时找用户确认，已确认轻量方向不重复询问。不采用旧用户数据、不自动 GUI、不改 SDK pin、不 stage/commit/push/merge/发布；依赖风险、人工 GUI/Provider/手机/SDK Host/main CI 与 Git 资格分别验收。

## 2026-11-16 当前 SQLite Goal：Echo 应用退出 DAG

用户已在主会话明确裁决“采用磁盘新方向：退出 Echo 应用 DAG”。本条取代下方旧“应用保留显式图/CurrentAgent 节点”的目标；旧授权、源码、程序、失败与验证原件保留原切点，不因改方向重签资格。唯一执行入口仍为主根 `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/continuation-prompt.md`，最新方向见同目录 Design、Goal 与第三章。

- **主 Agent 安排与执行**：主模型理解目标，维护可选方案/Todo，自行调用工具或按需委派，读取真实结果后更新安排。Todo 不要求依赖、执行者、claim 或 SubagentRun，一项可由多个调用完成，同一子会话可继续工作。不把普通顺序安排编译成轻量图或另一个 Workflow 引擎。
- **Echo 应用退役范围**：移除 task_create/task_update/task_list/task_execute、图用途 create_complex_task、图专用 schema/提示词/IPC/HTTP/UI/默认内存工具旁路，以及 PlanTask/依赖/图 claim/节点自动重试和按图恢复。CurrentAgent 不再是应用正式节点选项，不保高级模式或隐藏 DAG。不按 TaskRuntime/tasks/claim/revision 名称整包删除共享运行能力。
- **Framework 独立能力**：TaskSpec/TaskExecution/TaskClaim、唯一 DAG 内核、合理公开图工具/存储/示例和测试继续作为独立可选能力维护；解除 Echo 消费，不扩大为框架能力删除。原图语义回归转入独立 Framework 消费者，不能以应用退役弱化其合同。
- **保留可靠运行**：GUI/IM/cron 共用原接纳、轻量 TaskRun、AgentTurnDriver 和 SQLite owner。保留 Goal/要求/证据、Todo、稳定 Agent/session、一次 invocation/execution、真实工具尝试、输入/producer/schedule/delivery 认领、CAS、消息/HITL、前后台/取消/暂停/恢复、配额与物理 EOF/UNKNOWN 监督。投影、监督槽和 lease 按真实非图用途复用，不盲回滚有效修复。
- **原归属与身份**：一次捕获原 owner、scope/宿主与产品代际、数据库、会话/窗口、工具、Trace、可信根、模型/HITL和生命周期。普通 child 派生自己的 scope/provider，缺必需 owner 在副作用前拒绝，不从全局投影注册、Pool 弱引用或 GUI 焦点重找。持久 scope_generation 使用 DB.product_data_generation；live host receipt 单独核对。Framework 只消费宿主行为，InvocationResourceGuard 仍只保活/匹配身份。
- **真实结果与目标验收**：accepted、调用 outcome、Turn 结束、TaskRun settled、Goal 验收、Todo 进度和 delivery 分开。保原目标修订、真实产物/来源、observed 和确有要求的 review；解除 PlanTask/claim 前置，不以清单勾完、父 Turn Completed 或工具 success 代签目标。证据不足、相关失败、验证器异常和 UNKNOWN 不得完成；辅助失败保真但不虚构所有历史调用必须成功。
- **领域与恢复**：角色/工具/委派深度和证据规则保持。requires_plan 若只要求方案正文沿原规则；确需可执行 DAG 的插件在激活/调用前明确不支持，不静默转 Todo。恢复读取原 SQLite 当前事实和窗口，由主模型继续安排，已完成效果不重跑，活跃/未知 session 不当空闲，消息入队不等于已读或立即中断工具。
- **当前计划与验收**：活动计划为原 plan_04/05/07/09/06；plan_08 保原身份/Outcome并 abandoned，不能改回 ready 或冒作完成。仍按功能开发→固定源统一功能（含备份/源路径不可用的独立恢复/坏备份拒绝）→安静性能推进。原图载体保全后逐项映射，Echo 无图替代场景保原1k/10k/100k、5,292,436B、5000 HTTP、15/10/20秒、SHA/FK/opaque/raw-approved/HITL/only-once断言，不加skip/ignore、不改低阈值；不声称旧原命令通过。

当前为功能开发，规则/文档更新不代表应用图已退役、目标新schema已建成或最终功能/性能通过。仍限唯一主目录、单文件单 writer、实际依赖冻结、在途命令自然退出/证据保全/reader归零后写。精确依赖风险、旧用户数据、SDK pin、自动GUI与Git交付边界不变；不 stage/commit/push/merge/发布。

## 2026-11-16 原三层关系历史切点（已由应用 DAG 退役裁决取代）

本轮用户已明确要求按原 Goal、唯一 Design 与原 plan_04/05/06/07/08 实施；执行入口为主根 `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/continuation-prompt.md`。以下是已确认目标及当前规则，不代表实现或验收已经完成，不创建替代 Goal，也不续签旧源码资格。

- **工作安排**：主模型理解目标、形成可选方案、维护普通 Todo、选择自行执行或委派并读取结果。普通 Todo 不要求执行者、依赖、claim 或 SubagentRun；一项可由主 Agent 或多个调用完成，不能由勾选推断 Agent、正式任务、Goal 或投递成功。
- **实际执行**：GUI、IM、cron 复用原共享运行时、接纳、轻量 TaskRun、AgentTurnDriver 与 SQLite owner。角色定义、Agent/子会话及一次调用各有身份；普通委派不以 `create_complex_task`/`task_create` 为前置，不因批准方案、更新 Todo、工作复杂或调用 Agent 自动建 DAG。同子会话可继续工作，独立上下文不自动创建新数据库、工作区或 worktree。
- **显式编排**：明确选择强依赖、逐节点验收、受控重试或可恢复编排时，复用唯一 TaskRuntime DAG 与 TaskSpec/TaskExecution/TaskClaim。`TaskRun → PlanTask → SubagentRun` 仅描述正式编排，不是所有普通工作的强制关系。节点 kind 与执行者选择分开；`CurrentAgent` 是原协调 Agent，不能按 GUI 焦点或固定 global primary 重选。领域 `requires_plan`、角色、工具、深度、claim、产物/observed/review 与完成规则保持。
- **调用归属**：接纳/领取时一次捕获原 owner、scope/generation、数据库、会话/窗口、TaskRuntime、ToolRepo、Trace、可信根、模型/HITL 和生命周期。仅正式节点携带原 task/revision/claim；无节点不填假 FK。必需 owner 缺失须在副作用前拒绝，不在 Subagent 深层通过全局投影注册表、Pool 弱引用或 GUI 焦点兜底。Framework 只消费宿主行为合同，不依赖 Echo 表，不把 InvocationResourceGuard 改为可读服务容器。
- **真实状态**：普通调用、Turn、TaskRun、Goal、Todo 与 delivery 分别表达当前事实。前台等待真实结果，后台先返回 `accepted`；`settled` 配原 `run_status`/调用 outcome，不用 `status=completed` 包住失败终态。消息入队不等于已读、完成或立即中断工具；父 Turn Completed 或工具 success 不能代正式验收，UNKNOWN 不盲重发。
- **收尾顺序**：先功能开发与必要定向正确性，再固定源码/feature/profile统一功能验收，最后独立安静窗口性能验收。备份、外部资源、源路径不可用的独立恢复及坏备份拒绝属于功能验收。保留既有成果/WIP、失败、原预算、SHA/FK/来源/opaque/raw-approved/HTTP/HITL/only-once 断言；不增加 skip/ignore 或弱化耐久。当前在途验证自然结束、证据保全且依赖 reader 归零后才写，严格单文件单 writer。

本条不扩大依赖风险、旧用户数据采用、SDK pin、自动 GUI 或 Git 交付授权；不 stage/commit/push/merge/发布。正式中文说明、ADR、示例及计划状态随真实实现同步；五份活动计划在完成 Review 与最终验证前保持 `ready`，旧资格仅保原切点。

## 2026-11-14 SQLite 最终收尾的写权统一与并行授权

用户在当前主会话直接回答“统一移交并允许并行 Subagent（推荐）”，将 TaskRuntime、ChatEventLog、分页 IPC 和性能验收写权统一移交本主会话，并允许按互不重叠范围派发 Subagent。原问答保存在主根 `.echo-semantic/local/sqlite-goal-20261113-r01/finalization-r01/authorization.json`，SHA256 `895e800e161d862a3a66ce40768f32978d620efc485ab367807a05d95584bc65`。此条取代下方这些范围的旧独占保留；原交付、失败、证据与冻结快照保留，仍严格单文件单 writer、独立 target 与依赖源码冻结。不扩大依赖风险、SDK pin、用户数据、自动 GUI 或 Git 交付授权。


## 2026-11-14 当前 SQLite Goal 的 journal／前端写权移交

用户对当前主会话列明两个范围、已有审查问题和接管理由的问题直接回答：“移交给主 AI 收尾（推荐）”。原问答保存于主根 `.echo-semantic/local/sqlite-goal-20261113-r01/main-takeover-r01/authorization.json`，SHA256 `5c2193cca71fe0f82b44fdafa95663850c82aee1523a01e434698cc53819ccbe`。

本次将 `echo-agent/echo-state/src/journal/` 与 `echo-agent-cli/web-frontend/` 的当前 SQLite Goal 写权移交主 AI，覆盖已列明缺陷修复、必要接口和最终验收，取代后文对这两处的旧独占保留。原未提交交付、失败与验证证据须保留；当前应用验证的源码冻结释放后才能写入其依赖。IPC、ChatEventLog、TaskRuntime 和性能会话的其它写权不变，不因此允许并发 writer 或全仓格式化。

本次不扩大 Goal、依赖风险接受、SDK pin、GUI 操作或现有用户数据权限；不授权 stage、commit、push、merge 或发布。唯一主目录、独立 target、源码冻结、真实失败与自然退出的规则继续保持。

## 2026-11-13 Framework 驱动统一新锁的精确绑定

用户对本次列明新锁和完整身份变化的问题直接回答：“同意，仅本次 Framework 精确绑定（推荐）”。原问答在主根 `.echo-semantic/local/sqlite-goal-20261113-r01/authorization.json`，SHA256 `1b86a0f0462dd84afca6fc3d90cb849141aefda4b6c6239a7d7d0ceb27492fc2`。

本次仅采用 Framework 锁 `15f262c3cf6b751300df08afdc01ac6762aea76c158c38ef41915be46ce4b11c`（677包）；仍49组108个完整name/version/source身份，唯一替换hashlink 0.9.1→0.12.2，来源均为`registry+https://github.com/rust-lang/crates.io-index`，其余107身份保持。正式baseline仅更新锁和该身份，SHA256 `abe6a706091d4d4f69881da908659938bbe75157e9cac48a9309a90b41bd9a5c`；deny.toml、cargo-deny0.20.2、原四类命令、原strict parser、14控制及原4个audit ignore保持，不增加ignore/allow、不关闭fresh/yanked。rusqlite0.42.0/libsqlite3-sys0.40.0替换受影响绑定，sqlx-sqlite退出解析图；rustix精确修复1.1.6。下方旧锁、失败及授权保留历史切点，不冒作本次新采用。

采用前actual/canonical默认fresh audit（额外deny warnings）均自然0、原4ignore下0漏洞/0额外warning；原四类scanner0，旧正式gate1和候选比较0分别保留。采用后仍须实际执行原14控制，并用同一完整官方raw/receipt经原parser取得正式比较；实际结果另记。此授权不接受未来锁、版本、来源、风险或CLI/SDK变化，不授权GUI、用户数据采用、提交、推送、合并或发布；后续Goal各结果、完整本地门禁和精确main CI分别验收。

正式采用后，原14项控制实际自然0，原未改strict parser对同一完整官方raw/receipt复核自然0，authorization=ACCEPTED_BY_HUMAN、matches_exact_baseline=true、49组108身份。原scanner0未重跑，raw为726150B/SHA256 `6a44afcf1899514283d3a16b799816ae7bcbdc5c7bb79eb88b3e5668ed831aab`，旧gate1与原失败保留。采用后执行在主根 `.echo-semantic/local/sqlite-goal-20261113-r01/formal-adoption-r01/execution.json`；执行后新锁、baseline、deny策略无漂移。

## 2026-11-09 本次整合交付范围

用户要求全部既有开发成果合入本仓 `main`，交付时仅保留主分支；`echo-agent-learning` 是本 workspace 的学习子项目，随框架一同验证、交付。经功能核对的 Exa 既有分支属于本次范围，覆盖旧迭代排除 Exa、保留 baseline 分支的限定；固定历史 tag 和必要恢复证据保留。

仍在任务分支通过适用本地门禁后 PR squash 合入 main，并核验精确 main CI；核对旧分支功能覆盖与最新远端 tip 后再清理。本次不扩张下文精确依赖风险接受，不以源码或 CI 通过代替消费者 GUI、真实 Provider 或手机验收。

## 当前 GUI 消费者名称：Echo

用户于 2026-11-15 明确确认 GUI 当前产品名为 **Echo**；2026-11-06 的原名称 Eclip 及历史授权保持原义。本文件中 EKO 为同一应用的历史称呼；新增对外产品说明使用 Echo，原产品边界与退役裁决不变。框架保持产品无关，产品 HTTP 身份由宿主注入，不在 framework 硬编码 Echo 品牌。`EKO_*`、`.eko`、`EkoConfig` 等既有技术标识不因品牌修正而自动迁移。

本文件是 AI agent 在本仓库工作时的**最高优先级约束**(优先级高于 agent 默认行为和任何技能),请严格遵守。本仓库可独立检出使用,本文件即完整约束,不依赖外部 superproject。

## 2026-11-05 新锁的用户精确裁决

用户在当前协调会话直接回答：“同意本次 Framework 8fb62e 与 CLI 48eece 新锁的精确绑定，不自动接受后续新风险。”原文回执为主根 `.echo-semantic/local/dependency-exact-binding-20261105-r01/authorization.json`，SHA256 `a2e324628e7ad1c11dc737405a48cb46a36e8333f109e15f66b4836810815a62`。

本仓仅接受锁 `8fb62e249fc8fa3114a51b85277f201a98bb190572a80293a91555d8a519e928`（677包）。原49组107个name/version/source身份完整保留，仅quick-xml组新增 `0.42.0`／`registry+https://github.com/rust-lang/crates.io-index`，现49组108身份；唯一机器权威仍为 `.cargo/cargo-deny-duplicate-baseline.json`。原deny策略、cargo-deny 0.20.2、完整四类命令和严格parser不变，所有其它变化继续阻断，不增加ignore/allow。正式rebound caller和原14控制必须实际通过，保留原scanner0、旧caller1和网络失败的原义。

本节更新下方历史绑定的当前时态，不改旧授权和失败事实，不预授未来锁、版本、来源或新风险，不向CLI/SDK继承。局部媒体、完整工程、App及main CI继续分别验收；不授权GUI、提交、推送、合并或发布。

## 本次 EKO 迭代的开发目录

用户指定唯一开发根 `/Users/ls/MyWork/code/ylp_agent_learn/lp-agent`。本仓在该根的 `echo-agent/` 内开发；源码、工程文档、构建产物、回执与恢复材料均写在主根内，不创建外部 worktree。已有外部工作树只作冻结迁移来源，备份、哈希回读和依赖核对完成后按授权回收。同一主根多会话按文件划分单一写权；验证期间冻结对应源码及依赖。后文 worktree 规则仅用于维护既有工作树，不取消本轮目录限制。

## 文档语言

后续新增或修改的设计、计划、说明、验收清单和交付报告统一使用中文，不再为形式新增英文副本。代码、命令、API/协议标识及原始日志保留原文；历史证据不因翻译而改写。

## 仓库定位

通用 Rust Agent 框架 Cargo workspace:根 crate `echo_agent` + 子 crate `echo_core` / `echo_macros` / `echo_execution` / `echo_integration` / `echo_tools` / `echo_state` / `echo_orchestration` / `echo-agent-learning`。SDK Host、protocol、合同和三语言 SDK 位于独立的 `echo-agent-sdk` 仓库；crate 名用下划线(`echo_agent`,`cargo check -p echo_agent`)。

**框架服务所有复用方,不是某个应用的私有库。** 任何"能放框架、也能放应用"的功能,动手前必须先回答分层问题(见下)。

### 已批准的 EKO 产品边界与具名能力退役

用户于 2026-10-24 确认:EKO 只保留 GUI 主入口,继续保留 IM 收发和 cron 后台触发,退役独立 TUI、REPL、CLI/JSONL 产品入口,不再扩张待退役入口的能力对等目标。GUI 内置终端、Agent shell、桌面启动所需最小系统参数、构建命令和独立 SDK Host stdio 不属于该退役范围。GUI、IM、cron 继续复用共享 Agent、Task/Subagent、工具、HITL、记忆和恢复权威;共享逻辑先按真实 owner 归位,不得按 `src/cli` 目录名连带删除 IM/调度或终端能力。

EKO 仍是本地个人产品,用户直接操作终端/MCP 与 Agent 自动执行的权限边界不变;应用的结构化持久化目标已由2026-11-13 Goal更新为SQLite，按当前设计实施；框架的合理File/InMemory存储实现与其它public API继续保留。自建业务表统一echo_agent_前缀，数据库工具执行用户给定SQL时不改写其目标表名。以上是已批准目标,当前入口、feature 和实现仍存在,本批规则/ADR不等于运行退役已经完成。

## 统一术语:只有 Subagent,没有 Worker(强制)

产品模型、领域模型、运行时模型和代码术语中都只有 `Subagent`,没有 `Worker` 概念。Framework 可选独立图消费者可使用正式编排关系；Echo 应用仅保主 Agent、Todo、独立子会话/调用与目标验收，不消费图节点或 claim。类型、trait、字段、函数、事件、注释、文档和 UI 文案均使用 subagent 命名;后续迭代中触及遗留 `worker` 命名必须随手迁移。仅第三方协议固定 wire name 可在最小适配边界保留,内部立即转换。

## Rust 编码硬性约束(最高优先级)

### 1. 字符串处理:UTF-8 安全,禁止字节级截断

`str::len()` 是字节数;字节索引切片(`&s[..n]`)在中文/emoji 上会切到字符中间 → **panic**。处理任意文本必须用字符迭代器:

```rust
// 正确(本项目既有 pattern)
let preview: String = s.chars().take(N).collect::<String>();
if s.chars().count() > N { ... }
// 禁止:&s[..100] / &s[100..] / s.len() > 100
```

### 2. 禁止任何会导致系统 panic 的 API

| 禁止 | 安全替代 |
|---|---|
| `.unwrap()` | `.ok_or(...)?` / `unwrap_or(default)` / `unwrap_or_else(...) \| ... \|` |
| `.expect("msg")` | 同上,带明确错误处理 |
| `arr[i]`(可能越界) | `arr.get(i)` + Option 处理 |
| `&s[..n]` 字节切片 | `.chars().take(n).collect()` |
| `"123".parse()` 不处理错误 | `.parse().map_err(...)?` |
| 整数运算可能溢出 | `checked_add` / `saturating_*` / `wrapping_*` |
| `panic!` / `unreachable!` / `todo!` | 返回 `Result` 或处理该分支 |

CI 对 lib/bins 强制 `-D clippy::unwrap_used -D clippy::expect_used -D clippy::panic -D clippy::unreachable`。每一处 unwrap/expect/直接索引都要质疑;只有逻辑上 100% 不可能失败的内部场景才可保留且须注释说明。

## 关键决策:这个功能放框架还是应用?(强制)

- **放框架**(全部满足):任何用 echo-agent 的 agent 都可能需要的通用能力、与产品形态无关、可独立编译测试文档化。不需要已有第二个消费者;"多项目可复用"是语义判断。
- **放应用**(满足任一):只服务于特定产品形态、依赖产品决策(本地优先、交互审批、特定 UI 字段)、换个产品不成立。
- **拿不准默认放应用层**:应用下沉容易,框架污染后清理难(YAGNI)。
- 把应用概念(产品专属并发模型、UI 投影表、approval gate)塞进框架的代价:框架被产品状态机绑架,复用方要先剥掉无关代码。

### 删除框架代码的判定(强制)

删任何 pub API 前,先 grep **整个仓库**确认无构造点/调用点,再判断它是不是 trait 的多实现之一 / 合理对外选项——**是的话,即使当前无调用也保留**(它是框架的能力菜单,不是死代码)。"echo-agent-cli 没用"不构成删除理由。拿不准时保留。被新实现明确取代且覆盖全部能力的旧机制才可删。

**具名退役例外仅限 A2A 与 LSP。** 用户明确批准从 framework/SDK/EKO 主线退役这两类能力,须按 [ADR 0090](docs/adr/0090-a2a-lsp-retirement-contract.md) 对账 feature、公开 facade、工具、插件/配置、实际消费者、accepted 身份/路由、示例、文档、条件矩阵与官网。ACP、MCP、channels、Subagent、其它合理工具/存储 API 继续保留,不得用此例外扩张删除范围,也不得保留宣告成功的空壳能力。

**撤销 API 必须消费者先去依赖,新增 API 仍由框架先交付。** A2A/LSP API 仍存在时,先让 EKO 与 SDK 主线解除依赖并通过适用验证,再物理删除框架实现;EKO CI 跟踪 framework main,每个中间主线必须保持受支持消费者可构建。SDK Host 的精确 framework pin 与顶层 gitlink 独立,不为指针整齐强迫升级 pin。保留 `chore/Echoyue/full-capabilities-baseline` 分支、`pre-retirement-2026-10-24` tag、必要历史 refs 和现有用户数据;不回写固定 tag。Exa 本机独立提交 `4343f0b736beb5c8606e31146528a2fe8be80510` 不在本轮推送/合并范围。

## 关键决策:动手前先查"是不是已经有了"(强制)

本仓库代码量大,框架和应用各有任务/存储/调度/工具实现,且历史迭代留过死代码。新增任何字段/函数/类型/模块/工具/表之前:

- 先按名称、概念、相邻命名风格 grep 整个仓库,分清哪个实现是活的、哪个是死的(`#[allow(dead_code)]`、只在 `#[cfg(test)]`、被永远 false 的 guard 挡住 = 死信号)。
- 能复用就不新建,能扩展就不另起。发现重复就归一,发现过时就删。
- 严禁平行实现同一语义:同一种动态 PlanTask 调度、DAG 校验、状态迁移只能有一个权威实现。迁移期可有薄 adapter(只做类型转换/注入,不得重新拥有 ready frontier、DAG 主循环、重试取消),每阶段必须切换至少一条真实主路径并删除被替代逻辑。
- Framework 继续提供独立可选 `task_create/task_update/task_list` 与 TaskSpec/TaskExecution/TaskClaim 唯一 DAG 内核及合理公开消费者；Echo 解除全部图消费，不应触发默认内存图工具旁路。普通 Todo、独立 Agent/子会话与一次调用是不同事实，宿主可用原业务存储保存，不强制节点/claim。Framework 不依赖 Echo 表，不因应用去图删除独立公共能力或另建调度器。

## 关键决策:先调研业界成熟实现(强制)

遇到关键决策(架构选型、状态机设计、API 形状、编排模式、数据流),动手前必须先搜索调研业界实现:必查 Claude Code(agent 编排/plan mode/subagent/工具权限模型)、Codex(事件流/任务生命周期/sandbox)、Cursor/Devin(plan-then-execute、approval gate),按相关度补充。提炼跨系统共性模式再结合本框架定位取舍。方案里要写明"参考了哪些实现、它们怎么做、为何这样取舍"。修 bug、改文案、加测试不需要。

> 反面教训:曾凭直觉把"plan 是否被批准"塞进 run 状态机做出 13 状态,与业界共识相悖,引入系统性 bug。先花 10 分钟查就能避开。

## 分支规范:任务在非 main 分支开发,按任务合并(强制)

- **新任务必须在非 main 分支开发**,分支命名 `<type>/<user>/<任务名>`。`<type>` 是任务事件类型,与 conventional commits 前缀对齐:`feature`(新功能)、`fix`(bug 修复)、`doc`(文档)、`debug`(排查/诊断类调查)、`refactor`(重构)、`test`(补测试)、`chore`(构建/工具/依赖)。如 `fix/Echoyue/journal-race`。worktree 场景见后文。main 保持随时可发布。
- 开发阶段可以细粒度拆分提交,每个 commit 只需通过 focused 快检(见"验证节奏"),**不要求每个 commit 跑全量门禁**。
- **合并粒度 = 任务**:任务完成后,先 `git merge main` 进任务分支,在任务分支上跑下节适用的本地全量门禁,全部通过后开 PR 并 **squash merge 成一个 commit 进 main**,commit message 用与分支一致的类型前缀(如 `fix: ...` / `feat: ...` / `docs: ...`)。任务分支 push 和 PR 不触发 CI,不免除合并前本地门禁;CI 仅由 main push 触发,合并后必须核验该精确 main 提交的 CI 全绿才能完成交付。合并后 `git branch -D` 删除任务分支。

## 全量提交门禁(合并到 main 前强制)

在任务分支(已 merge 最新 main)根目录依次执行,**全部通过(零失败、零警告、零 fmt diff)才能合并**;任何失败都必须修复,不允许跳过或绕过:

```bash
cargo fmt --all
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo clippy --workspace --lib --bins --all-features --locked -- \
  -D clippy::unwrap_used \
  -D clippy::expect_used \
  -D clippy::panic \
  -D clippy::unreachable
cargo test --workspace --all-targets --all-features --locked
cargo test -p echo-agent-learning --doc --all-features --locked
cargo check --workspace --lib --no-default-features --locked
```

`--all-targets` 不执行 doctest。上面的独立命令会编译 `echo-agent-learning` 的 `no_run` 入门片段，不调用真实模型；CI 的 learning 分组执行默认 feature 的 `--doc --locked`，不替代本地全 feature 的合并门禁。

等价快捷方式:`./scripts/verify.sh`(同一组命令,本地门禁入口)。


### framework 精确依赖诊断基线

framework 既有独立人类裁决接受的是49组、107个精确 crate/version/source
`warning[duplicate]` 身份；历史校验锁为
`4cdd98547fe19f58fb8d7fe0fe5c54b6342bf0b2f007f9d2591b47a993ad21d1`。
历史具名 **Tool＋Domain（679包）** 工作线的校验锁为
`a6c5630b41c2240dec5a90de65962678b3d3eccfc7e872e237408aac774ddf78`。
2026-10-28 已批准 A2A/LSP 退役后的本次676包校验锁为
`1442bf309239cca9354070fee0d6278bb53cb8aeee0cafa436e97c64a93324af`。Root仅授权精确c48→1442机械绑定维护；原官方scanner自然0，
完整raw逐项对账仍为同49组/107身份，原严格caller1保留；原未改checker复用同一
raw/receipt已实际自然0，原policy14项控制亦自然0。
此授权不扩原接受集合，也不预授未来锁、组、版本或来源变化。
这是协调者在原四类官方扫描与独立精确对账通过后，对同一原接受集作的验证绑定维护，
并非用户另行接受新 SHA 或新增风险；不扩张原49组/107身份、策略、工具、scope 或忽略集合。
唯一当前机器权威为
[精确基线](.cargo/cargo-deny-duplicate-baseline.json)，通过
`scripts/check-cargo-deny-baseline.py` 执行并比较官方 cargo-deny 四类检查；保留
`multiple-versions = "warn"`、完整原始输出及自然退出码，所有原命令仍须真实退出0。
原49组/107身份的接受来自 framework 既有独立人类裁决，不能由 SDK 例外自动继承；duplicate
诊断不是编译 warning。其它工具类别、其它 warning/error、新增或缺失组、版本或来源
变化、损坏/不完整输出一律阻断，不按49条数量放行，不添加 ignore 或改为 allow。
锁图、framework revision、manifest/features、检查范围、工具版本或策略变化须 fresh
扫描和独立复审，不自动改基线。旧扫描 natural0/严格 caller1 原件保留，不能重标为
新门禁成功；本次采用机器门禁后须重新真实执行既有 policy5。Rust、编译、audit、
advisory、license、source、配置及其它工具的零警告/零失败约束均不变。

### 条件矩阵(仅触及对应风险面时)

修改 `Cargo.toml`、feature 定义、`#[cfg(...)]` 分支、可选依赖或跨 crate 公共 API 时,额外逐个编译根 crate 的独立 feature:

```bash
for feature in acp mcp sqlite telemetry topology subagent web media \
  data statistics channels git database rag chart; do
  cargo check -p echo_agent --no-default-features --features "$feature" --locked || exit 1
done
```

### 验证节奏

开发阶段(非 main 分支)每个 commit 用 `cargo test -p <crate> <test_name>` / `cargo check -p <crate>` 做 focused 快检即可;完整 workspace 全量门禁只在任务合并到 main 前跑一次。延后全量 ≠ 延后修复:已知失败、编译错误、警告、格式错误必须在当前工作单元修掉。工具 schema budget(16_000 bytes / 4_000 tokens 首轮工具定义)是回归合同,大重构期间不为它提前设计 deferred load;超限记录为 residual,不抬阈值。

## 文档与示例同步(强制)

- 任何代码修改都同步检查 `docs/`、`examples/` 是否需要更新;不适用时在提交说明写明原因,不得静默跳过。
- 架构变更必须记录 ADR(背景、候选方案、决策、取舍、影响),放 `docs/adr/`。
- `examples` 必须纳入可执行的编译或测试链路,防止示例与 API 漂移。
- 注释写设计意图、关键约束和非显而易见逻辑;不写复述代码表面的无效注释。

## Worktree 并行开发

- worktree 放 `.worktrees/`(`.gitignore` 必须含 `.worktrees/`,合并前检查未被删除)。
- 合并前必须先 `git merge main`(merge commit 用 `--no-gpg-sign --no-edit`),验证 main 新改动未丢失,再 squash merge;之后 `git branch -D` 删分支、`git worktree remove --force` + `prune` 清理。
- Cargo.toml 里的绝对路径(worktree 临时的)合并前必须改回相对路径;`grep -rn "worktrees\|/Users/" */Cargo.toml` 必须零命中。

## 磁盘与清理

- 用户于 2026-10-24 明确要求:**每个编译/测试批次实际结束后及时 `cargo clean` 自有准确 target**,替代此前默认保留增量缓存的策略。相邻验证命令可组成同一批次,先保存必要日志、真实退出状态及需保留的 Host/制品到 target 外(原始日志放本仓 ignored `.echo-semantic/local/<task-id>/`),确认该 target 无活动 cargo/rustc/Host 或其它制品读取者后再清理;不得先删再声称证据或制品可恢复。
- 同机最多五条 focused Rust 构建/测试并发,完整 all-feature/GUI/语言矩阵同一时间只运行一套;每条 Rust 构建 `jobs <= 5`,dev/test debuginfo 关闭。每个 worktree 使用自有独立 target,禁止与其它聊天或 primary 共用 `CARGO_TARGET_DIR`。
- 构建批次及清理前后记录 `df`/`du`。在准确 workspace/manifest 下执行 `cargo clean`,使用自定义 target 时显式指定准确目录,记录命令与实际出口;清理失败必须处理或明确保留,不能报成已释放空间。可用空间低于 **5 GiB** 时停止新的重构建,先处理已验证且无活动进程使用的自有可重建缓存。
- 纯文档/只读任务未产生 Cargo 产物时明确报告不适用,不为形式重跑已通过的同源构建或清理无关目录。不清其它聊天或 primary 缓存;工作树、分支、未提交/未跟踪源码、stash、保留 tag 和原件的维护清理按独立授权及协调归属执行,不得借 `cargo clean` 扩大范围。

## 提交方式

- 本机 `commit.gpgsign=true` 会失败,提交必须显式关闭签名:`git -c commit.gpgsign=false commit -m "..."`,推送正常 `git push`。
- 注释和 commit message 可用中文;代码风格与周围一致。

## CI 职责边界(不要恢复完整门禁镜像或单一测试 job)

完整 all-feature 门禁由任务分支在合并前执行一次。CI 仅在 push 到 main 后运行,
不监听 master、任务分支 push 或 pull_request;PR 没有 CI 不代表没有合并前门禁。
CI 只补本地 macOS 无法等价覆盖的信号:Linux all-target/all-feature lint、分组的默认
feature 测试、Windows 编译与原子文件替换测试、依赖审计,以及 learning test 中的
semantic baseline target-main ancestry 合同。main push 使用 before SHA 并 checkout
完整历史,校验 baseline revision 属于此前 main 历史。交付验收必须核验合并后的
精确 main 提交 CI 全绿;同一 ref 的旧 run 由 concurrency gate 自动取消。

Linux 测试分组是资源下限:单一 workspace test job 在标准 runner 上会 OOM;逐包运行
all-feature 测试也曾令 `echo_agent`/`echo_tools` runner 失联。all-feature 测试属于本地
合并前门禁,CI 的默认 feature 测试只负责 Linux 运行时信号。不得为了远端资源限制放宽
产品测试契约或加入常驻诊断依赖。

## 2026-11-13 Agent 数据库工具的实现范围

用户说明Agent通常连接测试库或不敏感库，允许复杂的事务原子性、未知提交和取消资源处理采用简单实现。数据库工具使用原生驱动事务与普通错误回执，不建设跨引擎原子性证明、五态提交状态机、操作日志/恰好一次协议或专用取消清算协议；失败写入不自动重放。只读工具与任务自有文件清理归属仍保持，Echo内部持久化/CAS/journal的合同不受此简化影响。本次方向不扩张任何精确依赖风险接受。


## 2026-11-13 当前 SQLite Goal 的新格式与写权

用户最新明确无需后向兼容、不迁移现有用户数据。当前实现仅考虑新格式下的完整功能、事务、幂等、重启恢复和备份；不建设旧数据采用、旧字段/旧摘要/旧序列化字节兼容、旧二进制兼容或长期双写。允许直接整理类型化checkpoint与当前公开契约，并同步当前消费者和示例；合理File/Memory后端的功能继续保留。JSON容器按规范化逻辑值计摘要，opaque/signature字符串或二进制原值保持，不转浮点损坏大整数。既有数据不被自动覆盖、重置或删除；本规则不扩大任何依赖风险、GUI、SDK pin或Git交付授权。

本Goal并行写权：第二位AI独占echo-agent/echo-state/src/journal/（含mod.rs、SQLite后端、必要接口与测试），第三位AI独占echo-agent-cli/web-frontend/中本任务相关文件；后端分页IPC AI独占echo-agent-cli/src/tauri/commands/conversations.rs、tool_executions.rs本任务逻辑及同目录分页/正文辅助模块与专属测试。TaskRuntime接入会话01a1d4da-ad83-7861-8acb-46e1d8423a73独占echo-agent-cli/echo-agent-app-core/src/tasks/task_runtime/本任务持久化、读模型和测试；主AI不写或格式化该目录。ChatEventLog/presentation会话01a1d507-52fb-75d1-a26c-a3ba4542047c独占echo-agent-cli/echo-agent-app-core/src/chat_event_log/及相关测试，Main保留其中原有WIP且不并写或格式化；主AI负责其它存储、联合保存、类型化恢复、数据库创建与默认装配、共享schema/owner、Cargo和锁、命令注册、设计计划及最终集成验收。主AI不并写上述保留范围，也不在并行期执行会改写它们的全仓格式化；验证使用独立target与约定的依赖源码冻结窗口。两位AI的任务仅在交付后统一验收，不以协调代替主线实现。
