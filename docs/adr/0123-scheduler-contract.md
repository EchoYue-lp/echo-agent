# ADR 0123 调度时间合同、按行定义更新与同事务宿主扩展点

2026-12-19

## 背景与候选

调度器已有标准星期/时区解析（[ADR 0119](0119-scheduler-weekday-timezone-metadata.md)），
但时区解析与单次/间隔转换只在框架私有函数和应用调用点里各写一份；定义变更仍通过
`CronTaskStore` 的聚合 `Store::get/put` 全量读取并重写全部定义，没有“只读写目标行”
的版本化写入，也没有在触发接纳（occurrence admission）的同一 SQLite 事务里调用宿主
绑定/版本写入的扩展点。Echo 的格式 11 只能靠应用进程内的指纹表和分步提交兜底，
重启或并发时无法保证“新正文不会落到旧目标”。

候选：

1. 继续用 `CronTaskStore` 聚合接口并让应用自己加锁：仍然全量反序列化全部定义，
   跨进程/重启后无同事务保证。
2. 给 `ScheduleStore` 增加必实现方法：会破坏所有旧 store 与嵌入方，且很多旧后端
   没有 SQLite 事务语义。
3. 新增一个只在 SQLite 后端可选启用的按行定义权威（本决策）：旧路径原样保留，新
   路径显式开启；没有 SQLite 或旧 store 的嵌入方不受影响。

## 决策

### 1. 时间与预览合同

新增 `scheduler::timezone`，把 `TaskTimezone`、时区解析和 `normalize_cron_expression`
迁入并公开。`CronTask::validate_cron` / `validate_timezone` / `next_run_after` 签名与
行为不变，改调同一实现。新增：

```rust
pub enum ScheduleInput<'a> { Cron(&'a str), At(&'a str), EveryMinutes(u64) }
pub struct SchedulePreview {
    pub kind: ScheduleKind,          // Cron | Once | Interval，as_str() == 既有 schedule_kind 值
    pub cron_expr: String,           // 要写入 CronTask::cron_expr
    pub timezone: String,            // 要写入 CronTask::timezone
    pub display_timezone: String,    // 请求的展示时区
    pub next_utc: DateTime<Utc>,     // 严格晚于 now_utc
    pub next_local: DateTime<FixedOffset>,
    pub offset_seconds: i32,
}
pub fn preview(input: ScheduleInput<'_>, timezone: &str, now_utc: DateTime<Utc>)
    -> Result<SchedulePreview, PreviewError>;
```

- `Cron` 保留调用方原文（trim），语法非法为 `InvalidCron`，合法但无未来时刻为
  `Expired`；`EveryMinutes` 沿用既有对齐集合（30→`*/30 * * * *`、120→`0 */2 * * *`，
  90 拒绝且不改写）；`At` 接受 RFC 3339（绝对时刻）和既有 4 种无偏移格式（在显式
  timezone 解释）。
- 无偏移 `local` 时间的 DST 空隙/重叠分别返回 `NonexistentLocalTime` /
  `AmbiguousLocalTime`，要求显式偏移，不移动时刻。带偏移 `at` 的请求时区墙上时间
  重叠、无法唯一表达时，持久化 UTC 7 段表达式（`timezone == "UTC"`），
  `display_timezone`/`next_local`/`offset_seconds` 仍按请求时区；生成后回验求值。
  秒以下精度不静默截断。`local` 的 Cron 求值继续沿用 chrono 的 `single()` 行为
  （空隙/重叠的墙上时间会跳过），这以测试固定。
- 应用 `management::parse_timezone`、`one_off_cron`、`interval_cron` 本轮**不删**，
  由 S/U 在后续卡切换；`preview` 是新的单一实现。

### 2. 按行定义更新与同事务扩展点（仅 `sqlite` feature）

新增 `scheduler::definition_sqlite`：

- `SqliteDefinitionStore`：`open` / `load(id)` / `list()` / `update_last_run(expected,
  result)` / `compare_and_apply::<T,H>(change, cancel, apply)`。`load` 与
  `compare_and_apply` 只解码目标行；`update_last_run` 只重写目标行的 payload，不推进
  control revision。`impl echo_core::memory::Store` 只保留旧的读/重载兼容：`get`
  返回全量定义的聚合视图，`put`/`delete` 明确 `Unsupported`（新模式下不允许聚合写）。
- `ExpectedDefinition { id, generation, control_revision }`（generation 用既有
  `definition_generation` 规则）、`DefinitionChange::{Create, Update{expected, edit,
  status}, Retire}`、`HostChange::{Unchanged, Changed}`、`DefinitionReceipt<T>`、
  `DefinitionError`。
- `compare_and_apply` 在 `BEGIN IMMEDIATE` 单事务内：比较期望身份 → 计算候选（Create
  分配新 UUID、同 ID 退休行之后 revision 继续；定义编辑才换新 generation 并清摘要；
  只改状态或只有宿主变更时保留 generation）→ 先写候选行（让宿主 FK 可见）→ 调用一次
  宿主闭包 `FnOnce(&Transaction<'_>, &str, Option<&CronTask>, Option<&CronTask>) ->
  Result<(HostChange, T), DefinitionError>` → 统一提交。任何 typed error（冲突、校验、
  宿主拒绝、提交前取消）回滚整笔，零写入。无任何差异且宿主 Unchanged 时零写；否则
  `control_revision` 恰好加一（复合变化只加一）；checked 防溢出。提交观察不明返回
  `CommitOutcomeUnknown`。
- `SqliteScheduleStore::with_admission_host(Arc<dyn ScheduleAdmissionHost>)` 增加触发
  接纳扩展点：`snapshot(tx, scope, draft)` 在定义校验之后、写 occurrence 与内部
  delivery 之前被调用；返回的 JSON 以保留键 `host_snapshot` 同时写入两份 payload。
  `None` 不写字段，无宿主时 payload 与旧字节一致；draft 自带的 `host_snapshot` 一律
  被移除，宿主结果才可信。`OccurrencePayload` 增可选 `host_snapshot`（`None` 省略、
  旧记录缺省），`SchedulerInvocation::host_snapshot()` 读取；`SchedulerOccurrenceSnapshot`
  等公开历史 DTO 不加字段。`host_snapshot` 不是列、不改 DDL，不升格式版本。
- `SchedulerRunner::new_with_sqlite_definitions(store: SqliteScheduleStore, cancel,
  fire_fn, host)` 打开新模式：用 `SqliteDefinitionStore` 作 `CronTaskStore` 的读/重载
  适配（同一数据库、`with_path` 锚点），store 打上 `with_authoritative_definitions`；
  该模式的旧 `add_task`/`edit_task`/`set_status`/`remove_task_exact` 明确拒绝，只有
  `SchedulerRunner::compare_and_apply` 写定义（`control_lock` + 事务 + 提交后单条
  缓存更新；CommitOutcomeUnknown 时 poison 权威并清空缓存，`reload()` 才能恢复）。
  旧构造器与旧 store 路径行为完全不变。
- `SchedulerManualCause::DefinitionConflict` 与
  `SchedulerRunner::run_once_if_current(expected)`：在 `admit_manual` 的同一
  `control_lock` 内比较 `id/generation/control_revision`，失配零副作用返回；旧
  `run_once_with_receipt` 不查 expected。

## 取舍与影响

- 这是**增量**路径：没有 SQLite 的嵌入方、旧 `CronTaskStore`、旧
  `ScheduleStore` trait（没有新增必实现方法）、旧 `SchedulerRunner` 构造器与旧
  `add_task`/`edit_task`/`set_status`/`remove_task_exact`/`run_once_with_receipt`
  全部保留。允许新路径与旧路径并存，但同一 runner 实例内互斥（新模式下旧写入口拒绝）。
- 不新增表、列、依赖或格式版本：仍复用 `echo_agent_schedule` 与共享内容/投递行；
  `host_snapshot` 只在私有 payload JSON 内，旧读者按 serde 默认忽略未知字段。代价是
  旧程序若重写该 payload 会丢字段——已在版本规则中禁止旧程序处理新快照记录。
- `SqliteDefinitionStore` 的 `Store::put` 明确 Unsupported；任何绕行聚合写的调用
  会失败而不是静默全量重写。`reload()` 的 `Store::get` 仍做全量读，只用于启动/
  恢复；单条更新不触发全量解码（有“无关行损坏仍可更新”的测试）。
- `local` 的 DST 行为依赖宿主时区与 chrono；测试在单独进程中设置 POSIX `TZ`
  （`EST5EDT,M3.2.0,M11.1.0`）固定边界，不新增时区依赖。
- 应用接线（`ScheduleService`、`BindingStore`、`tools`）留给 05b/05d；本 ADR 不改
  `echo-agent-cli`。

## 验证

实施后由 lead 的统一窗口运行（本 ADR 写于实施完成前，命令结果见 05a handoff）：
`echo_orchestration` 的 `scheduler::timezone::tests`、`scheduler::definition_sqlite::tests`、
`scheduler::runner::sqlite_definition_mode_tests`、既有 `scheduler::*` 测试，
`echo_agent` 的 `tests/scheduler_sqlite_facade.rs`（`--features sqlite`）与
`tests/scheduler_contract.rs`（默认配置），以及 `echo-agent-learning` 的
`demo70_scheduler` 编译。未取得上述运行证据前，本 ADR 的实现状态为待验。
