# ADR 0127　一个执行者与可恢复的执行回执

2026-12-21

执行身份、代次、运行租约、资源准入、命令管道与分页游标由框架维护。宿主提供作用域、配额、权限和产品投影。宿主可将产品表与执行表放入已有 SQLite 数据库，通过事务参与接口原子保存执行回执与投影，禁止嵌套开启同一写者。没有 SQLite 的消费者仍可使用原内存执行路径。

接纳为每次执行建立一个活动 owner，只有该 owner 能开始、请求取消、追加输出和结算。取消请求不能证明物理任务结束。命令由唯一的 BackgroundCommandManager 观察终态并排空管道，保留观察租约直至消费者完成交接。执行结果未知或失主时保留证据，禁止把未收到终态解释为可自动重发。进程独占准入与进程代次分别证明可恢复性和记录归属。

执行表仅含通用事实。执行和租约同事务推进，工具与命令表按执行身份关联。既有内容池仍由公共存储原语维护。框架不保存任务目标、页面、会话归属或通知目标，也不改变独立 SQLite 格式和其他可选后端。产品投影失败时依据已有回执修复，避免重放底层操作。

验证重点包括并发接纳、代次不匹配、终态重放、取消与收尾先后、丢失执行者、跨流游标、事务回滚、空库创建及只读备份检查。

## 2026-12-22 实现决定

- 公开执行类型位于 `echo_agent::execution`。开启 `sqlite` 后由 `SqliteExecutionStore` 使用宿主已有的物理写者。单独调用 `ensure_execution_schema` 时，新库建表，已有组件只校验。独立框架数据库版本保持 10。
- 每个执行只有一个租约。Agent 作用域内的本地调用号通过 `agent_execution_id` 形成可区分的持久键。租约中的随机身份和进程代次须同时匹配。独占恢复由宿主证明，当前代次不会被重开者接管。
- 模型排队时只登记接纳，确认物理许可后才标记开始。完整非流式响应或物理 EOF 才提供正常收尾凭证。读到最后一个内容块仍需排空。已登记调用收到明确限流拒绝时可在现有重试预算内申请新身份，未知的传输结果不能自动重发。
- 命令和工具使用专用的接纳、启动和结算入口。命令在原管理器内等待进程与管道，按终态保存有界摘要、制品引用及可用的 Unix 信号。失主后从原回执补投影，不再次启动命令。工具分块存储按调用和字段隔离，原始结果、外部效果、可读页边界分别验证。
- `execution::replay` 的 `StreamSnapshot` 和 `ReplayWindow` 只计算、核验当前读窗口。原有 `state::journal::JournalIdentity` 复用同一类型，宿主在自己的一个读快照内提供代次、头、保留起点、末行和实际返回位置。无需额外日志、回放线程或游标注册表。
- 调度和投递的独立 SQLite 后端保留默认表名，宿主也能静态指定 `SqliteScheduleTables` 及对应的 `SqliteDeliveryTables`。定义、实例和尝试始终参与同一原始事务。调用者使用绑定后的存储入口，不能混用两套布局。

## 验证入口

`echo-core/tests/event_replay_contracts.rs`、`echo-core/tests/execution_lifecycle.rs`、`echo-state/tests/*execution*contract.rs`、`echo-orchestration/tests/command_cell_contracts.rs` 分别覆盖回放、原资源回收、SQLite 回执与命令排空。可在框架根目录运行 `cargo run --locked -p echo-agent-learning --features sqlite --example execution_receipts` 查看不依赖外部服务的示例。
