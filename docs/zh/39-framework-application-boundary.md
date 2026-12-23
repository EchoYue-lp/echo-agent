# Framework 与应用边界

`echo-agent` 是通用的 Agent 开发框架和工具箱。EKO 是构建在 framework
之上的一个应用，而不是 framework 能提供什么能力的定义。产品无关能力不需要
等第二个外部用户出现后才能进入 framework。

## 归属规则

如果一项能力脱离 EKO 的 `AppState`、workspace identity、Tauri、UI DTO、
产品文件布局和 EKO policy 后仍然语义完整，它就可以归入 `echo-agent`。
它的公共类型必须表达可复用的 Agent 概念，依赖方向必须保持
framework 到 application，并且要有 framework 自己的测试、示例和文档。

当前采用量可以作为 API 成熟度和拆包收益的证据，但不是准入门槛。如果必须先等
用户采用才能建设工具箱，framework 就会依赖它本来要吸引的用户。

## 边界规则

应用可以解析用户或传输输入、选择产品 policy、注入产品 metadata，并把 framework
值投影到具体 surface。但通用 framework 类型本身必须保持唯一权威：应用不得再镜像
一份 framework DTO，也不得暴露 `to_framework_*`、`from_framework_*` 这类来源命名的
转换 helper。framework 缺少通用能力时，应先补到 framework，并让真实应用主路径切换
到该 API，再删除重复模型。

公开 facade 路径按能力命名，不按源码 crate 命名。例如 `echo_agent::llm` 直接导出 client
和配置，`echo_agent::llm::types` 是经过文档化的低层 wire surface；不保留
`llm::core`、`llm::integration` 这类 split-crate 迁移路径。

## 当前所有权

| Framework | EKO 应用 |
| --- | --- |
| Agent turn 执行、tracked receipt、Task DAG、retry 和取消 | workspace identity、文件任务事实、review/worktree policy |
| Tool 协议、ToolManager、artifact 和 permission 原语 | direct-user 可见性、保留策略和 UI/tool 投影 |
| Subagent 生命周期和 attempt-scoped control | EKO pool policy、workspace generation 和 surface command |
| Journal/checkpoint 原语和 immutable plugin preparation | Chat payload、retention、target publication 和 EKO preference |

`KeyedExecutionAdmission` 是可复用的 framework 原语，负责 opaque key 的 lease、每个
key 的 process permit、retirement fence、close 和 shutdown wait。EKO 的 `AgentPool`
在其上提供 wrapper，同时继续拥有 Agent 创建、capacity class、workspace transition
以及 plugin/model/tool publication policy。

因此 `AgentPool`、`AgentRouter`、`ChatEventLog`、`PluginRuntimeService` 和
`ExtensionControlService` 只能在产品无关的 seam 上评估 kernel 抽取，不批准整体迁移。
EKO 的 `AppState`、workspace registry、DomainProfile、research/analysis/browser policy、
review/worktree 行为和各 surface projection 继续属于应用层。

## 单一权威

`ExecutionAdmission` 是 `KeyedExecutionAdmission` 的组合入口，不携带 EKO 配额。
`max_concurrent_subagents` 仍是 standalone per-runtime width，
`max_concurrent_forks` 仍是无 shared admission 时的 fallback。

Framework 和应用必须对通用生命周期或 receipt 共享同一种语义。如果某个 adapter
需要自己的 DAG 遍历、status reducer、retry policy 或 durable input lifecycle，说明边界
不正确。应复用或扩展已有 framework authority；如果无法在不耦合产品的前提下形成更小的
kernel，就继续把能力留在 EKO。

决策记录见 [ADR 0014](../adr/0014-framework-capability-placement.md) 和
[ADR 0015](../adr/0015-keyed-execution-admission.md)，跨仓候选审计见
顶层 `docs/2026-08-30-framework-capability-placement-audit.md`。

## 执行回执与回放

应用捕获工作区、会话和权限，框架持有物理执行、资源许可、取消和可验证的终态。一次取消请求只说明已接纳请求。后台命令仍须等进程和管道结束。模型流须读到 EOF 才能确认完整结束。原生产者消失时，未启动的执行可取消，已启动却没有终态回执的执行保留 `unknown`。

| 场景 | 使用入口 |
| --- | --- |
| 在已有 SQLite 写者上登记通用执行 | `echo_agent::sqlite::ensure_execution_schema` 和 `SqliteExecutionStore`，需要 `sqlite` 特性 |
| 管理物理请求和子调用 | `execution::ExecutionScope`、`llm::AdmittedLlmClient`、`execution::agent_execution_id` |
| 按原租约提交输出与终态 | `ExecutionStore::append_output`、`SqliteExecutionStore::read_output_chunk` 和 `ExecutionStore::settle` |
| 观察命令或读取工具原文 | `BackgroundCommandManager::prepare_persisted`、`CommandCellWatcher::drain_retained`、`sqlite::tool_execution::read_page` |
| 限定回放范围 | `execution::replay::StreamAddress`、`StreamSnapshot::select` 和 `ReplayWindow::verify` |

宿主只在已取得原库独占恢复权后调用 `reconcile_after_restart`。同一进程内的句柄重开不能证明失主。读取工具时，结果中的失败类别、退出码与外部效果分开保存。可恢复的展示丢失只补投影。运行 `cargo run -p echo-agent-learning --features sqlite --example execution_receipts --locked` 可以观察本地取消、二进制输出、收尾及幂等重读。
