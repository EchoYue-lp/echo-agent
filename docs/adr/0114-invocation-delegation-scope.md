# ADR 0114：调用级委派归属与独立子会话

- 状态：已确认方向，当前实现与验证中（2026-11-16）
- 相关：ADR 0097（实际 registration 的准入与消费）、ADR 0113（业务存储契约）；[工作安排与 Agent 调用](../zh/task-agent-relations.md)

2026-11-16 后继产品裁决：Echo 应用退出通用 DAG；Framework 的独立可选 DAG 与合理公开能力保留。本 ADR 的委派、独立窗口、监督槽和生命周期是中立框架机制，不要求 Echo 或其它宿主消费图。下文正式任务/claim/CurrentAgent 指独立图消费者或原开发切点，不是 Echo 当前产品入口。应用退役仍在实现，文档不宣称已经完成。

## 背景

普通 Todo 是主模型维护的安排，一次 Agent 调用是实际执行，正式任务图是显式选择的依赖与验收合同。将三者固定为一对一关系，会迫使普通委派创建不存在的节点和 claim，或把 Todo 勾选误当完成证据。

Framework 已有中立的 TaskSpec/TaskExecution/TaskClaim、SubagentRegistry/Executor、AgentTurnDriver、调用级工具上下文和原物理结算监督。宿主需要在实际选中的 registration 上验证本次原资源归属；通过全局投影注册表或缓存 Pool 弱引用重新寻找业务 owner，会丢失接纳时已选的作用域。InvocationResourceGuard 只负责保活和身份匹配，不能变成可读服务容器。

## 候选方案

1. 继续强制所有工作经正式图：不能表达普通 Todo、多委派或同子会话继续工作，拒绝。
2. 在 guard 中增加服务读取，或按 run_id 全局回查 owner：混淆生命周期与装配、允许深层重选归属，拒绝。
3. 由宿主在原接纳处捕获 owner，并通过默认关闭的调用级行为合同传递：保留原执行器与领域权威，采用。

## 决策

在 `echo_core::tools` 定义 `DelegationScope`。它是本次调用的行为接口，宿主实现捕获其自己的 owner；Framework 不读取 Echo 表、物理数据库或 GUI 焦点。

- `admit` 接收实际 selected registration 的完整序列化 SubagentDefinition，以及已生成的真实子调用 ExternalRunContext，在 factory、隔离和模型副作用前决定准入，并返回孩子自己的绑定。
- `started` 接收本次真实输入，宿主按需记录必要接纳和来源事实，不要求另存整份输入。它不证明 factory 或模型已经执行成功；接纳后的失败必须保留真实失败或未知结算。
- `agent_ready` 在原 factory 得到实际 Agent 后、模型前提供中立的 `Arc<dyn Agent>`。宿主如需引用该能力应保留 Weak，避免 Agent、工具 scope 与 owner 形成循环。
- `tool_execution_scope` 返回孩子自己的工具作用域，不复制父前台 task-local 或 responder。
- `scope_execution` 在原 future 创建实际 factory、hooks、模型或工具工作前安装本次宿主作用域，例如子调用自己的 HITL transport 和 journal 配对。它接收 `BoxFuture<Result<()>>` 并默认透传；原执行的类型化值或错误由原调用栈保留，不经 JSON 改写或丢弃。
- `settled` 在原物理执行结算后接收真实调用 outcome。观察者断开、后台 accepted、父 Turn Completed 和工具查询成功都不能替代该结果。

除 `admit` 外的方法有保守默认实现。未注入本接口的独立 Framework 使用者保留原行为；要求业务归属的宿主须在缺失时于副作用前明确拒绝。registry 仍校验原 registration/target 身份，不按名称再次选择另一个定义或 factory。

ExternalRunContext 和 ToolContext 值传递 `delegation_scope`、`agent_session_id`、`agent_session_resume` 以及原父 conversation/turn/message 身份。显式继续已有 session 时 `agent_session_resume=true`，宿主必须验证原持久会话存在；新建身份和普通 Delegate 路径为 false，不能把缓存命中或任意 session 字符串当作恢复证明。`ToolContext::external_run_context()` 只复制这些中立运行字段，不提供宿主服务读取。

普通委派的稳定子会话与每次 execution 分开；子会话继续调用沿同角色、原 registration、工具和准入合同串行处理。独立图消费者的正式 task/attempt/plan revision 只有真实存在时才传递；Echo 普通调用不带这些图身份，不制造 claim 或 task FK。

`agent_tool` 可以返回稳定 `session_id`，后续调用明确携带该身份继续工作；前台等待原结果，后台返回 accepted 与本次 execution_id。进程内 session 缓存和互斥只持有执行上下文，不成为持久化权威。冷恢复依赖宿主注入的原 ConversationStore/RuntimeStateStore、稳定窗口身份及其真实校验，不从父历史或文件重放伪造会话。独立子会话不要求新数据库、工作区或 worktree。

## 原协调者的独立执行投影

原 ReAct 在等待 `task_execute` 时仍持有其前台 execution mutex；直接重入同一可变窗口会死锁，也不能通过选取另一个 global primary 规避。`Agent::fork_task_execution(runtime_state_id)` 因此提供异步中立能力，返回 `Arc<dyn Agent>`；默认实现明确返回 Unsupported，不退回并发执行父窗口。ReactAgent 的同名异步方法返回 ReactAgent，AgentHandle 包装返回新的 handle，均使用原执行引擎。

投影继承原配置、模型/client、工具实际 Arc 与权限、registry/executor、MCP、Trace、业务 Store、HITL 权限策略及自定义压缩算法和预算。它隔离消息窗口、execution mutex、steer mailbox、hydration/version、transcript cursor、快照历史、临时投影和 hook cache。工具视图继续共享原物理配额、原 native/UNKNOWN 准入及缓存失效代次；仅原内置 `agent_tool` 的 registration 身份与实际 Arc 一致时重绑其 parent context，调用方自定义替换保持原样。

投影仍由原 AgentTurnDriver 驱动。宿主显式提供本次 owner、claim、工具范围、深度、HITL 和 runtime/transcript 身份；方法本身不接纳任务、不建图、不选角色。每个投影执行同时持有原父 close authority 的 lease：父关闭会取消并等待它的物理结算，UNKNOWN 保留原债务，不能按观察者退出释放。投影关闭只 drain 自己，`owns_shared_services=false` 防止它关闭父宿主的共享服务。

`Tool::is_execution_supervisor()` 默认 false，仅接纳并监督已有执行器的控制工具显式 opt in。Framework `agent_tool` 与应用 `task_execute` 等控制路径等待子执行时不占自己的 physical read/write 工具槽；实际子工具继续通过原 ToolManager、共享容量及准入。该标志不改变风险分级、权限、工具次数、超时合同或 guard/claim/物理 EOF 责任，也不是新增执行器或扩张并发配额。

## 保持的边界

- 唯一 TaskRuntime DAG、claim/CAS、领域 requires_plan、角色/工具/深度、证据与原物理 EOF/UNKNOWN 合同不变。
- 前台/后台、消息消费、取消、暂停及恢复沿原监督者；入队不等于已读或立即打断正在运行的工具。
- Framework 不新增宿主业务表、全局服务注册表、调度器或 TypeScript 编排引擎，不把任务进度、调用、Turn、Goal 与投递合成一个状态。
- 宿主独立决定持久化适配；Echo 复用原 SQLite owner。合理文件/内存存储选项仍可供其它宿主使用。

## 验证与影响

新增公共字段、宿主回调、同会话多调用及完整 definition 序列化需要当前源码的类型、feature、公开消费者、定向与完整功能验证。普通无图、多委派、同子会话继续、前后台/消息、失败/取消与物理结算、缺 owner 副作用前拒绝、显式图证据及冷恢复分别取证。

Framework r98 在其冻结切点取得 lib/tests all-features 类型检查和定向 no-run 自然 0，原同程序的 selected-registration 18 项、执行投影 2 项、close 生命周期 4 项均实际通过。原 manifest 的 test opt1 只用于这些开发正确性结果，不是新 profile 采用或性能证明；原失败保留。该切点不是完整 Framework/workspace、应用或当前最终源码统一资格。

本文同步开发中的公共合同；文档校验不证明应用生产接线或完整行为通过。应用 r100 类型检查仍自然 101，修复后须另取结果。SDK protocol/pin、人工 GUI、真实 Provider、手机、SDKHost、精确 main CI 和 Git 交付仍按各自边界处理，旧结果仅保原源码切点。
