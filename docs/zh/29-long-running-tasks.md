# 长时间运行任务

## 分离职责

echo-agent 提供两种互补机制：

| 机制 | 权威范围 | 用途 |
|------|----------|------|
| `TaskRevisionService` + `RuntimeTaskService` | 持久版本化任务图与依赖生命周期 | 多步骤 Agent 计划 |
| `TaskSpawner` + `BackgroundTask<T>` | 进程内异步句柄 | 轮询、等待或取消单个 Future |

`TaskSpawner` 明确不是持久任务图 store。重启恢复、依赖关系、claim、重试和
终态结算属于 `RevisionedTaskStore`/`RuntimeDagController` 实现。

## 后台 Future

`BackgroundTask<T>` 是单个已启动 Future 的可克隆句柄，支持非阻塞状态读取、
取消和带可选超时的可重试等待。Clone共享同一个生命周期和取消scope，不复制`T`。
第一个终态waiter消费result；后续waiter会立即得到永久保存的Completed、Failed或
Cancelled disposition，不会等待第二次通知。

```rust,ignore
use echo_agent::tasks::{TaskSpawner, TaskSpawnerConfig};
use std::time::Duration;

let spawner = TaskSpawner::new(TaskSpawnerConfig::default());
let handle = spawner.spawn("fetch-data", async {
    Ok("result".to_string())
});

println!("{:?}", handle.status().await);
let result = handle.wait(Some(Duration::from_secs(30))).await?;
```

进程内生命周期为：

```text
Pending -> Running -> Completed
                   -> Failed
                   -> Cancelled
```

spawner 通过 semaphore 限制并发，并可列出或取消当前进程仍存在的句柄。它不会
序列化 Future 闭包，也不宣称能够在重启后恢复它们。

`default_timeout_secs`是从spawn接纳开始、覆盖容量排队和执行的一次绝对预算。
取消和deadline在排队与运行阶段都会被观察；排队中取消的任务不会启动；
`max_concurrent = 0`产生Failed handle，而不是永久Pending。执行期间取消或超时会先
abort并join child task，再发布terminal status。Child task panic会转为Failed，并可由
`is_panicked()`观察。

每次`wait(timeout)`也只使用该次调用的一次绝对timeout；通知不会重置预算，wait
timeout也不会消费未来的task result。Status、result delivery、list和retention全部读取
同一个process-local terminal state。

## 持久 DAG 执行

需要跨重启恢复的 Agent 工作，应将任务图持久化在单一
`RevisionedTaskStore` 后，并实现窄接口 `RuntimeDagController`。框架执行器
统一负责：

- 完整快照校验和环检测；
- 依赖 ready frontier 计算；
- 有界 Subagent wave；
- attempt 级原子 claim 和 ABA 防护；
- 重试、跳过、暂停、传递阻塞与取消结算；
- 在执行 safe point 重载版本；
- 对非法快照和停滞图 fail closed。

应用在 controller 中负责产品特定的持久化、调度、review 和资源选择。
controller 返回已提交快照，并以 compare-and-set 完成 claim 与结果提交；它不
复制 DAG 主循环。

### 精确 Attempt 控制

每个已 claim 的任务都通过 `TaskClaim::execution_id(run_id, task_id)` 派生
Subagent execution identity。runtime 在容量接纳前预留该 identity，并让同一个
task child cancellation token 贯穿 dispatch、事件、终态结算和 live control。
取消整个 run 会传播到所有 child；`request_attempt_interrupt` 只取消 exact claim，
且在投影控制请求后再次检查持久 claim。

`TeamRuntimeHandle` 绑定同一个 Team run ID、任务 store、`RuntimeTaskService` 和
Subagent control registry。执行期间需要并发检查快照或精确取消时，应保留该 handle：

```rust,ignore
let handle = team.runtime_handle().await?;
let execution = team.execute("review the repository");

let snapshot = handle.snapshot().await?;
let task = snapshot.tasks.iter().find(|task| task.execution.claim.is_some())?;
let claim = task.execution.claim.as_ref()?;
handle
    .request_attempt_interrupt(&task.spec.id, claim)
    .await?;
```

live pending/reserved/active/settled 记录只是进程内投影。
`RuntimeTaskService::reconcile_attempt_control` 在恢复时依据持久 TaskClaim 重建其
有效性。持久 command replay 属于 Host；重放时必须携带 exact claim identity，
不能只依赖 execution name。
如果已 join 的 attempt 无法证明持久终态，等待者会收到类型化 authority error，
而不是无限等待。恢复先向 stale joined waiter 发布持久 supersede 并退休本地
supervisor 状态，再等待尽力而为的 live-controller cleanup；仍 active 的 attempt
继续保留 binding，直到 targeted abort 与 canonical join 完成。
自定义 Team 集成必须实现完整 `TeamDispatchController`，使 dispatch、reservation、
interrupt、cleanup 与 reconciliation 共用一个 live control scope。每个保留 runtime
都有唯一 `handle_id`；同一个业务 run 可持有多个 handle，不会由后创建者覆盖先前控制
权威。active handle 不受历史数量上限淘汰；只有已结算 handle 进入有界的 64 项保留集。
需要并发控制的 caller-supplied runtime 应构造单个
`TeamRuntimeServiceHandle<R>` 并传给 `execute_team_on_runtime_service`，从类型上阻止
graph/output authority 与 execution/CAS authority 来自不同 runtime 实例。

非 Team 的 `RuntimeDagController` adapter 使用
`SubagentExecutor::attempt_control_handle`，把 reservation、dispatch、interrupt 投影、
cleanup 与 reconciliation 绑定到同一个进程 scope。handle 只从
`TaskSubagentContext` 或 `TaskClaim` 派生 identity，不加载任务 store，也不判断 claim
是否 current。公开 command 仍必须进入同一个 `RuntimeTaskService`，由它完成持久
precondition 后再调用 controller 的 live hook。

## 进度

`PhasePlan` 和 `ProgressReporter` 提供任务内结构化进度。`ProgressBridge` 可将
Agent callback 投影为有损 `TaskEventBus` 上的 `TaskEvent::Progress`，供界面
展示。这些事件只是投影，不是任务状态权威；持久状态仍以已提交任务图为准。

## 定时触发

scheduler 模块提供 cron 触发器。定时 callback 可以启动后台 Future 或请求
版本化 run，但 schedule 本身不会创建另一套任务图或执行状态机。

已提交的 scheduler occurrence 复用 framework `DeliveryLedger` 持久记录 claim、
attempt、owner loss 恢复和 terminal settlement。Runner 启动后会在首个周期 tick 前
drain pending FIFO。旧的未受保护 callback 在 owner 丢失后仍沿原 `OutcomeUnknown` 恢复路径处理；
受 `PhysicalSettlementV1` 保护的 EffectStarted 不因观察者消失就自动重放。
callback 明确返回错误时形成已知
`Failed` 结算，通用 scheduler 不自动重试业务失败。物理完成与观察者返回 `ExecutionNotSettled` 是不同事实；本管理接口不新增崩溃重试政策。

`CronTaskStore` 每次 add 都分配不可变 `definition_id`，status control 则持久递增
`control_revision`。因此 remove 后重新 add exact task clone 仍是新 definition；旧 incarnation
的 queued callback 不能通过 admission，也不能写入 replacement 的 last-run projection。
Runner 存活期间应通过其管理 API 修改 task definition。保留的 `CronTaskStore` clone、
同一路径的其它 handle 或共享同一 Store backend 实例的 handle 若直接写入会返回错误；
Store 读取仍可用。Runner 及其进行中的
写入结束后，Store 可重新独立写入。

Callback 会产生外部副作用时，使用
`SchedulerRunner::new_with_occurrence_context` 与 `OccurrenceFireFn`。
`SchedulerInvocation::occurrence_id` 跨 crash replay 保持稳定，应作为幂等 key；
`attempt_id` 只标识一次物理 callback 执行。兼容入口 `FireFn(CronTask)` 仍走同一个
ledger，只是丢弃 durable context。

File-backed task store 使用完整 definition 文件名共置 journal。Store-backed
`CronTaskStore` 在构造 runner 前必须通过 `with_path()` 提供稳定且 backend-specific 的
anchor；Store trait 没有可由 framework 安全猜测的可移植 backend identity。

旧的未保护历史保留 callback at-least-once delivery：副作用成功后、terminal settlement
前发生 crash 时，该 legacy callback 可能再次执行。当前受保护的 `EffectStarted`
occurrence 在物理结算未知时不会自动重放。两条路径都不承诺 external effect
exactly-once。Cron polling 本身也仍是 approximate：runner 离线期间错过的 schedule
不会在没有明确 misfire policy 时自动补跑。

### Cron 星期、时区与宿主元数据

`CronTask::cron_expr` 支持标准 5 段（`分 时 日 月 星期`）表达式。星期字段采用标准
cron 语义：`0` 和 `7` 表示周日，`1` 表示周一，…，`6` 表示周六；支持 `*`、单值、
逗号列表、范围、步长和英文名（`SUN`..`SAT` 及全名，大小写不敏感）。框架在交给
内部 cron 解析器前把星期字段展开为规范化序号集合（cron crate 序号：周日=1、
周一=2、…、周六=7）；因此 `1` 始终是周一，`0`/`7` 是周日，`1-5` 是周一至周五，
`*/2` 是周日、周二、周四与周六。5 段表达式补全秒和年份；也接受 6 段
（`秒 分 时 日 月 星期`）或 7 段（`秒 分 时 日 月 星期 年`）cron-crate 表达式，
星期字段走同一规范化。7 段单年任务只在指定年份触发，超出该年份后
`next_run_after` 返回 `None`。

`CronTask.timezone` 决定 cron 在哪个时区求值，默认 `"local"`（新任务及缺少该字段
的旧记录均为 local；`local` 需小写，使用 `chrono::Local`，夏令时由 chrono 处理）。
可接受语法为：大小写不敏感的 `UTC` 或 `Z`；固定偏移 `±HH:MM` 或大小写不敏感的
`UTC±HH:MM`（`HH` 为 00–14、`MM` 为 00–59，范围 `-12:00..=+14:00`）。IANA 时区名
（如 `Asia/Shanghai`）与其它非法值被拒绝；需要非本机固定时区时由调用方换算为偏移。
`next_run`/`next_run_after` 在任务时区中计算 cron，并返回 UTC `DateTime<Utc>`；
`next_run_after` 严格晚于传入边界。`CronTask::validate_cron` 与
`CronTask::validate_timezone` 可分别校验表达式和时区。

`CronTask.metadata: Option<serde_json::Value>` 是宿主拥有的不透明数据，用于工作区
绑定、通知策略等应用语义；framework 只原样保存与返回，不解释其内容，`None` 时不
序列化，旧记录默认 `None`。`CronTaskEdit` 增加可选 `timezone` 与 `metadata`：编辑时
`None` 保留原值，`Some` 应用新值。`CronTaskStore::add`/`edit`（含 runner 的
`add_task`/`edit_task` 路径）在写入前统一校验 cron（含星期）与 timezone；非法时不得
写入任何 definition、revision 或文件内容。创建返回 `ReactError`；编辑分别返回
`SchedulerEditError::InvalidCron` 与 `SchedulerEditError::InvalidTimezone`。

### SQLite 业务后端

`SqliteScheduleStore` 及 `ensure_schedule_schema`、`open_schedule_store`、
`SCHEDULE_DDL` 位于 `echo_orchestration::scheduler`（`sqlite` feature，启用
`echo_state/sqlite`）；`echo_agent` 的 `sqlite` feature 透传该 feature，所以
`echo_agent::scheduler` 也重导出这些项。表名 `echo_agent_schedule`、
`echo_agent_schedule_occurrence` 与 DDL 保持不变；`scope_id` 始终由调用方传入，
store 不猜测工作区或用户划分。`with_authoritative_definitions()` 保留定义行权威语义：
缓存同步不能覆盖当前定义或禁用控制，occurrence admission 校验捕获的
`control_revision`。occurrence 的内部 delivery attempt 与调度业务行共享同一 SQLite
owner 事务。application 侧的薄适配与旧实现清理由后续任务完成。设计取舍见
[ADR 0119](../adr/0119-scheduler-weekday-timezone-metadata.md)。

### 编辑与观察同一次 occurrence

`edit_task(expected, CronTaskEdit { name, cron_expr, prompt, timezone, metadata })`
沿原Store/control owner执行，保留ID、创建时间与最新status；`timezone`与`metadata`
为`None`时保留原值、`Some`时应用新值，并在写入前校验cron（含星期）与timezone。
实际变更产生新definition和checked control revision，无变化不写入。陈旧definition
返回冲突，不把陈旧status回写。
已开始的callback继续使用旧快照；定义被替换/删除仅使摘要投影成为no-op，真实持久化错误仍上报。

`run_once_with_receipt(id)` 与 `run_once` 走同一个原始执行路径。回执包含occurrence、
attempt、未经解析的callback字符串及原terminal journal receipt。类型化错误分别保留
callback、物理未结算、投影和提交边界及已知身份。未知观察不授权再次执行任务。

`read_occurrence_history(cursor, limit)` 只读原journal的typed事件；`None`采用默认128，
显式limit为1..=512。cursor固定journal generation、retained floor与首屏snapshot上界。
读页不claim、不重放callback、不创建TaskRun；必须显式继续加载，未读页和热投影淘汰
不代表完成。poisoned file journal须沿原verified reopen恢复后才提供可信历史页。
应用run/artifact链接只能由应用真实owner提供，不解析callback文案。精确失败边界见[ADR0093](../adr/0093-cron-management-receipts.md)。
调度定义与 SQLite 后端边界见[ADR0119](../adr/0119-scheduler-weekday-timezone-metadata.md)。

### 类型化时间合同（`preview`）

同一套时区解析和星期规范化现在由 `scheduler::timezone` 单点持有；`CronTask` 的
`validate_cron`、`validate_timezone`、`next_run_after` 仍保持原签名和原行为，只是
委托给这一实现。面向调用方的新合同是：

```rust
pub enum ScheduleInput<'a> {
    Cron(&'a str),
    At(&'a str),
    EveryMinutes(u64),
}
pub fn preview(
    input: ScheduleInput<'_>,
    timezone: &str,
    now_utc: DateTime<Utc>,
) -> Result<SchedulePreview, PreviewError>;
```

`SchedulePreview` 给出 `kind`（`Cron`/`Once`/`Interval`，与现有 `schedule_kind`
元数据的 `cron`/`once`/`interval` 一致）、要写入 `CronTask::cron_expr` 的
`cron_expr`、要写入 `CronTask::timezone` 的 `timezone`、用于展示的
`display_timezone`，以及严格晚于 `now_utc` 的 `next_utc`、请求时区下的
`next_local` 和 `offset_seconds`。

- `Cron` 保持调用方原文（trim 后），只做已有 5/6/7 段与标准星期（0/7 周日、1 周一）
  规范化；语法非法为 `InvalidCron`，合法但之后没有下一次为 `Expired`（例如已过期的
  单年表达式或 `2 月 30 日`）。
- `EveryMinutes` 沿用既有对齐规则：`<=60` 且整除 60 的整分，或 `%60==0` 且整除 24
  的整小时；`30` → `*/30 * * * *`、`120` → `0 */2 * * *`，`90` 返回
  `UnsupportedInterval`，不再被改写成错误的 Cron。
- `At` 接受 RFC 3339（带偏移，按绝对时刻）或已有 4 种无偏移 ISO 格式（在显式
  `timezone` 中解释）。无偏移 `local` 时间落在 DST 空隙或重叠时分别返回
  `NonexistentLocalTime` / `AmbiguousLocalTime`，要求调用方给出明确偏移，不擅自
  移动时刻。带偏移的 `at` 若请求时区的墙上时间重叠、无法用该时区的 7 段 Cron 唯一
  表达，则改用 UTC 7 段表达式持久化（`preview.timezone == "UTC"`），
  `display_timezone`、`next_local` 和 `offset_seconds` 仍按请求时区展示。生成后用
  统一求值回验；秒以下精度不静默截断。
- 应用侧 `management::parse_timezone`、`one_off_cron`、`interval_cron` 在本轮保留，
  S/U 的后续切换再改为调用 `preview` / `TaskTimezone`；不要新增第三份解析实现。

### 按行定义更新与同事务宿主扩展点

`SqliteDefinitionStore`（`sqlite` feature）把一条定义当作 `echo_agent_schedule` 的
一行：`load` 只解码目标行，`list` 是启动/重载的显式全量读，`update_last_run` 只改写
该行 payload（不推进 revision）。版本化写入只有一个入口：

```rust
pub enum DefinitionChange {
    Create(CronTask),
    Update { expected: ExpectedDefinition, edit: Option<CronTaskEdit>,
             status: Option<CronTaskStatus> },
    Retire(ExpectedDefinition),
}
let receipt = store.compare_and_apply(change, &cancel, |tx, scope, before, proposed| {
    // 同一 SQLite 事务内写宿主绑定表/版本；禁止 await、另开库、联网、HITL
    Ok((HostChange::Changed, host_receipt))
})?;
```

`ExpectedDefinition` 携带 `id`、`generation` 与 `control_revision`；注意 generation
仍用既有 `definition_generation` 规则（空 `definition_id` 退回 `created_at`）。
`compare_and_apply` 在 `BEGIN IMMEDIATE` 单事务内比较期望版本、应用编辑/启停/退休、
调用一次宿主闭包，再统一提交；冲突、校验失败、宿主拒绝或提交前取消都回滚整笔
（定义、内容与宿主写入一起回滚），零写入。没有任何实际差异且宿主返回
`HostChange::Unchanged` 时零写；只有宿主变更时只推进一次 `control_revision`、不产生
新 `definition_id`；定义变更才赋予新 generation 并清空执行摘要。复合变化只加一。
提交观察不明返回 `DefinitionError::CommitOutcomeUnknown`，runner 会 poison 定义权威
并清空任务缓存，只允许 `reload()` 重读后恢复，调用方不得盲重试。

`SchedulerRunner::new_with_sqlite_definitions(store, cancel, fire_fn, host)` 打开该
模式；`SchedulerRunner::compare_and_apply` 负责 `control_lock`、事务与提交后的缓存
更新；`run_once_if_current(expected)` 在手工接纳的同一 `control_lock` 内比较期望
定义，失配返回 `SchedulerManualCause::DefinitionConflict` 且零副作用。该模式下的旧
`add_task`/`edit_task`/`set_status`/`remove_task_exact` 明确拒绝，避免绕过宿主校验；
旧构造器与旧 `CronTaskStore` 聚合路径完全不变。

触发接纳的同一事务扩展点由 `SqliteScheduleStore::with_admission_host` 注入：
`ScheduleAdmissionHost::snapshot(tx, scope, draft)` 在定义校验之后、写 occurrence 与
内部 delivery 之前调用。返回的 JSON 以保留键 `host_snapshot` 同时写入两类 payload；
`None` 不写该键，无宿主时 payload 与旧字节一致。回调方通过
`SchedulerInvocation::host_snapshot()` 读取；旧记录缺少该字段仍为 `None`，宿主必须按
“旧格式未知”保守处理。`SchedulerOccurrenceSnapshot` 等公开历史 DTO 不新增字段，
`host_snapshot` 不进入数据库列或 DDL，不改变格式版本。

### 规范与验证入口

上述设计见 [ADR 0123](../adr/0123-scheduler-contract.md)。`echo_agent` facade 的独立
消费者在 `tests/scheduler_sqlite_facade.rs`（`sqlite`）与
`tests/scheduler_contract.rs`（默认配置，含本地 DST 用例）；示例
`demo70_scheduler.rs` 展示 `preview` 与（开启 `sqlite` 时）一次行级版本化创建。
