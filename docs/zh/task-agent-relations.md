# 工作安排、Agent 调用与显式编排

本页说明当前调用合同和实现边界。相关实现仍在当前 SQLite Goal 的功能开发阶段；文档同步、类型检查、定向行为、固定源码统一功能验收与性能验收分别取证。

2026-11-16 最新产品边界：Echo 采用主 Agent、普通 Todo、按需委派和目标验收，退出应用通用 DAG。Framework 仍保留独立可选图能力；本页涉及正式图、claim、CurrentAgent 节点和执行投影的合同只面向相应独立消费者，不是 Echo 的产品要求。当前去图实现与统一功能验收尚未完成。

## 独立职责

| 层 | 负责的事实 | 默认关系 |
| --- | --- | --- |
| 工作安排 | 主模型理解目标、形成可选方案、维护 Todo、选择自行执行或委派并读取结果 | 普通 Todo 不要求执行者、依赖、claim；一项可由主 Agent 或多个子调用完成 |
| 实际执行 | 原运行时管理输入、模型/工具、HITL、消息、取消、物理 EOF、结果与恢复 | 角色定义、Agent/子会话和一次 execution 分别有身份；普通委派不要求正式节点 |
| 目标验收 | 核对实际目标修订、结果来源、必要产物/observed/review与效果结算 | 不要求节点或 claim，不调度下一工作项；证据不足/异常/UNKNOWN不能完成 |
| Framework 可选图 | 独立消费者明确选择的依赖、逐节点验收和受控重试 | 复用 TaskSpec/TaskExecution/TaskClaim 唯一 DAG；Echo 不消费 |

Echo 不创建、调度或恢复 DAG，方案获批、Todo 更新、工作复杂或调用 Agent 都不恢复这个入口。普通 Todo completed 只是主模型更新的安排进度；Agent outcome、Turn 结束、TaskRun 结算、Goal 完成与投递送达分别表示真实事实。

Framework 独立消费者的正式图仍使用 [版本化任务图](09-tasks.md) 的服务与 CAS。Echo 保留原角色、工具、深度、证据及目标验收；requires_plan 若只要求方案正文沿原批准规则，若确需可执行图则在激活/调用前明确不支持，不能静默降为 Todo。节点工作性质与执行者选择分开；宿主选择原协调 Agent 或合法 Subagent 时，不能绕过原工具、角色、深度、依赖、证据和领域 requires_plan。

## 调用级宿主合同

宿主在原接纳/领取处捕获 owner、作用域/代际、会话/窗口、工具、Trace、可信根、模型/HITL 与生命周期，再经 `ExternalRunContext.delegation_scope` 传递。Framework 只消费 `DelegationScope`：

| 方法 | 调用位置与含义 |
| --- | --- |
| `admit` | 实际 selected registration 的完整 SubagentDefinition 与真实子上下文；factory 和模型副作用前准入，返回孩子自己的绑定 |
| `started` | 接收真实输入，宿主按需保存必要接纳/来源事实；不要求另存整份输入，也不表示模型或业务已完成 |
| `agent_ready` | factory 产出实际 Agent 后、模型前，提供中立的原 Agent 能力；宿主保留引用时避免强引用循环 |
| `tool_execution_scope` | 提供子调用自己的工具作用域；不继承父前台 task-local/responder |
| `scope_execution` | 在原工作 future 创建实际 factory/hooks/模型/工具前安装本次宿主作用域，默认透传；原类型化结果和错误留在原调用栈，不经 JSON 改写 |
| `settled` | 原物理执行结算后的实际 outcome；失败或 UNKNOWN 保留真实含义 |

除 `admit` 外都有默认实现；接口默认未注入，不要求独立宿主认识 Echo 或 SQLite。需要本次原 owner 的宿主在缺失或代际不符时必须于副作用前拒绝，不能从全局投影表、Pool 弱引用或 GUI 焦点重新猜测。`InvocationResourceGuard` 继续只承担保活及身份匹配。

工具层的 `ToolExecutionScope` 分开承载 `before_effect` 与 `terminal_result`：前者在真实物理尝试前消费最终 Hook/HITL invocation；后者在原 Framework 调用返回最终 typed 结果后、模型继续或事件通知前等待宿主保存。缓存调用终态回调而不进入物理准入；执行结果仍为 `ExecutionNotSettled` 时不伪造结果。两者共用一次捕获的原 scope，Framework 不读取 Echo SQL，`scope` 也不充当可读服务容器。最终结果保可序列化字段；`ToolResult.model_content` 遵守 live-only 的 `serde(skip)` 合同。详见[工具执行管线](02-tools.md#宿主的物理尝试前准入)。

流式工具由原 `ToolExecutionScope.stream_output` 保存可公开的 stdout/stderr/log；输出 Guard 存在时 raw 分块不进入可读仓库或提前通知，仅最终批准结果进入终态保存。捕获失败继续监督物理 EOF，持久结果另记 `stream_capture_complete=false`，运行成功或失败仍按真实结果；通知投影只容许该保留注释差异，其余字段须匹配原结果。

`ToolExecutionScope.resolve_artifact` 仅解析本次调用提供的 artifact 引用到已验证的只读包路径，继续由 Framework 使用相同的 SHA 和分页 cursor reader；scope 缺失时保持默认 artifact root，已捕获恢复包却没有该引用时必须显错，不能回退原 source 路径。

### 宿主绑定跨模型任务

流式 driver 与实际模型 producer 是两个 Rust 异步任务。调用快照已经保存原 `ExternalRunContext`，Framework 在 producer 内以其中的宿主 scope 包住真正模型循环，复用与原 Subagent 执行共用的私有 `scope_host_execution` 桥接；原类型化结果/错误及物理 owner 的 EOF、取消、UNKNOWN、preview 与最终结算分支不换成另一套执行流程。没有 scope 的独立消费者保持透传。

宿主应在接纳/有限 Turn 装配捕获一次绑定，模型前 projector 在真实请求处消费；不能只登记 caller 的 task-local，再假定它跨 spawn 可见。Root 不经此过程调用 child 的接纳/启动/结算钩子。真正 child 派生独立绑定，同调用 retry 复用原绑定；宿主公开提前捕获与最小无 scope embedding 沿其原合同，不伪造子会话或数据库。

`scope_execution` 可已有 HITL 行为，宿主须保原前台 fast path、每 execution 的 provider/cache 及生命周期，避免重入时重复请求或结算。快照预先捕获的 provider 仍由原权限阶段恢复，producer scope 接通不能独自证明权限/HITL 归属正确。验收应看实际模型请求的原上下文与并发隔离，再独立检查原 Root/child 请求身份、only-once 与原栈预算；不要求新增公开 projector override，也不从不透明 guard 读取服务。

## 子会话与一次调用

普通 `agent_tool` 的 `session_id` 表示可继续工作的子会话，本次返回的 `execution_id` 表示一次调用。后续调用可以明确携带原 session_id；相同角色名称的两次调用不自动等于同一会话，也不允许并发修改同一可变上下文。新子会话使用独立 conversation/窗口身份；原父 conversation/turn/message 和 lineage 用于定位来源。

`agent_session_resume` 明确区分续接与新建：显式 session_id 续接为 true，宿主先验证原持久会话和代际存在；新建或普通 Delegate 为 false。缓存不代替持久身份证明，缺失旧 session 不能被默认为新建。`ToolContext::external_run_context()` 只复制中立运行字段，不能通过它读取宿主服务。

前台等待原结果，后台返回 accepted；accepted 不是 completed。运行中消息只在原安全边界消费，入队不等于已读、完成或立即中断工具。已结算执行不能因 Todo 未完成自动重跑。

进程内 session 缓存复用实际 Agent 并沿原执行准入互斥，不是持久化 authority。需要跨重启继续时，宿主应注入原 ConversationStore 与 RuntimeStateStore，使用稳定 session/runtime window 身份并验证真实 owner/代际。独立子会话不意味着新数据库、工作区或 Git worktree。

隔离名称或保活 guard 不证明物理资源归属。可用产物由实际 isolation provider/finalizer 观测并声明；只有本次真实 execution 可以作为 producer，外来 producer 拒绝，缺原 execution 不合成身份。模型自报的产物保持未观测/不可用，不能因模型说已生成就补 SHA 或升级 available。宿主目标采纳和外部备份清单还须另核原来源、项目路径和完整摘要，不由 Framework 产物列表自动授 GoalReady。

正式编排尝试继续携带原 task/attempt/plan revision/claim；普通调用没有这些正式关联时保持缺席。不得填假节点满足 FK，也不得用父 Turn Completed、工具 success、Todo completed 或最终文字代替节点验收。

## Framework 独立执行投影（可选消费者）

CurrentAgent 指本次原协调 Agent。它在等待正式节点工具时仍持有前台执行锁，不能直接重入同一窗口，也不能换到另一个 global primary。异步 `fork_task_execution(runtime_state_id)` 从原协调者建立本次独立执行投影；Agent trait 默认明确 Unsupported，支持的 ReactAgent/AgentHandle 继续使用原 ReAct 和 AgentTurnDriver。

投影保留原模型、配置、工具实际 Arc、业务存储、Trace、MCP、权限/领域及自定义压缩策略，隔离消息窗口、执行锁、steer、hydration、cursor、快照历史和临时状态。宿主为正式节点显式传入原 scope、claim、深度、工具与 HITL，使用本次 TaskExecution 的 runtime/transcript 身份，不复制父前台 responder。只有实际原内置 agent_tool registration 才重绑投影 parent context，自定义替换不被覆盖。

投影关闭只排空本次执行，保留原宿主共享服务；每个已接纳执行同时持有父 close authority 的 lease。父关闭取消并等待投影物理结算，UNKNOWN 继续保留原债务，观察者退出不代替结算。

`Tool::is_execution_supervisor()` 默认 false。仅监督已有执行器的工具可显式 opt in，在等待子工作时不占自己的物理 read/write 工具槽；子工具仍消耗原共享配额，风险、权限、工具次数、超时、guard 与物理 EOF 规则不变。该能力解决父控制工具占满容量后等待子工具的死锁，不增加第二执行器或另一份并发配额。

## 当前验证边界

2026-11-17 宿主绑定接线的 r123 同源定向程序实际 237 通过、0 失败、1 原有 ignored，包含新私有桥接 3 项和实际 producer/模型请求 3 项；其余为原 Subagent、dispatch、registration、执行投影、pipeline 和类型模块。它只签该程序与原 feature/profile 的开发范围，不签完整 Framework/应用或栈问题已修复。应用 r124 类型检查为 0，实际 Root 请求/HITL、原栈复验和固定源码统一功能仍待取得。以下 r98/r100 结果与失败保原切点，不续签新源。

Framework r98 冻结切点的 lib/tests all-features 类型检查、定向 no-run 为 0，同一原程序实际通过 registration 18 项、投影 2 项及 close 生命周期 4 项。这是开发正确性证据，原 manifest test opt1 不签性能或新的 profile 采用；不代表完整 workspace 或应用统一功能通过。应用 r100 类型检查自然 101 与后继修复保留各自切点，修后尚须重新验证。

当前最终源码的普通无图协作、同子会话继续、消息、前后台、取消/暂停、冷恢复和正式图路径仍须分别取得实际结果。宿主行为回调必须同时用于生产及集成测试装配，测试专用假注册不签生产资格。公开接口变化应同步当前消费者、示例与 feature；SDK pin 不自动更新。

功能闭合后固定源码统一验收；备份与源路径不可用的独立恢复属于功能验收。之后才运行原规模及预算的性能矩阵。实现决策见 [ADR 0114](../adr/0114-invocation-delegation-scope.md)。
