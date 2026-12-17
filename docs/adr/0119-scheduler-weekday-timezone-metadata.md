# ADR 0119 调度器标准星期、时区、宿主元数据与 SQLite 后端下沉

2026-12-15

## 背景与候选

scheduler 原先将 5 段 cron 直接补成 7 段交给 `cron` crate。该 crate 的 `DaysOfWeek`
序号为 `1 = Sunday`、`2 = Monday`、…、`7 = Saturday`，而面向用户的 5 段 cron
约定是 `0`/`7 = Sunday`、`1 = Monday`、…、`6 = Saturday`。原实现把 `1` 原样交给
crate 会落到 Sunday，列表、范围、步长和英文名也没有转换。原 `next_run_after` 只以
`Utc` 调用 `Schedule::after`，任务没有时区；`CronTask` 也没有保存工作区或通知策略
等宿主数据的位置；`CronTaskStore::add` 写入前不校验 cron。与此同时，通用的
`SqliteScheduleStore` 位于应用仓，但它的存储契约、表名和 DDL 属于 framework，
应用只应提供业务 `scope_id` 与产品策略薄适配。

候选方案：

1. 只在调用处把 5 段星期数字整体加一或特判 `0`/`7`：无法覆盖列表、范围、步长和
   名称，`next_run` 与校验也容易各自漂移。
2. 引入 IANA 时区数据库以支持 `Asia/Shanghai` 等名称：需要新增依赖并改动锁文件，
   不符合当前依赖冻结；宿主可以用固定偏移表达非本机任务时区。
3. 保留 SQLite 后端在应用层：违反框架/应用分层，其它宿主会重复实现同一 DDL、
   事务和 occurrence 语义。

## 决策

### 1. 标准星期语义与单一规范化入口

`cron_expr` 的星期字段（5 段第 5 字段；6/7 段的第 6 字段）采用标准 cron 语义：
`0` 和 `7` 是周日，`1` 是周一，…，`6` 是周六。支持 `*`、`?`、单值、逗号列表、范围、
步长以及大小写不敏感的英文缩写（`SUN`..`SAT`）和全名；范围不允许回绕，步长必须
大于零。通配符和"单值 + 步长"在 `0..=7` 上展开：`*/2` 得到周日、周二、周四、
周六，`1/2` 得到周一、周三、周五、周日。展开结果统一映射为 `cron` crate 序号
（周日 = 1、周一 = 2、…、周六 = 7）并升序去重输出。

5 段表达式补全秒和年份为 `0 <min> <hour> <dom> <month> <dow-set> *`；6 段表达式
补 `*` 年；7 段表达式保留显式年份，仅规范化星期字段。`validate_cron`、创建校验、
编辑校验与 `next_run_after` 共用同一个规范化函数，避免各入口星期语义不一致。
7 段单年任务只在指定年份触发，超过该年份后没有下一次触发。

### 2. 任务时区

`CronTask.timezone: String` 默认 `"local"`（`serde(default = ...)`；`CronTask::new`
也设置为 `local`），旧记录缺少字段时同样按 `local` 反序列化。公开接受的语法为：

- `local`（要求小写）：使用 `chrono::Local`，跟随本机时区与夏令时规则；
- `UTC` 或 `Z`（大小写不敏感）：使用 `chrono::Utc`；
- 固定偏移 `±HH:MM` 或 `UTC±HH:MM`（`UTC` 前缀大小写不敏感）：`HH` 为两位 00–14，
  `MM` 为两位 00–59，偏移范围限制在 `-12:00..=+14:00`，使用 `chrono::FixedOffset`。

IANA 名称（如 `Asia/Shanghai`、`Etc/UTC`）、`GMT`、`UTC+8`、缺前导零、带秒或
越界偏移一律拒绝。`CronTask::validate_timezone(&self) -> bool` 提供校验 API。
`next_run_after` 在任务时区中调用 `Schedule::after`，再把触发时刻转换为 UTC 返回；
边界严格独占（cron crate 从边界后一秒开始查找）。`local` 下不存在的或歧义的本地
墙上时间由 chrono/cron 的既有解析行为跳过；需要确定性跨 DST 行为的任务应显式选择
UTC 或固定偏移，测试也使用 UTC 与固定偏移。

### 3. 宿主不透明元数据

`CronTask.metadata: Option<serde_json::Value>` 使用 `serde(default,
skip_serializing_if = "Option::is_none")`。framework 只保存、序列化和原样返回它，
不解释工作区、通知或任何产品语义；`None` 时不出现在 JSON 中。`CronTaskEdit` 增加
可选 `timezone` 与 `metadata`（`serde(default)`）：`None` 保留当前值，`Some` 应用
新值；编辑变更后仍走原有 definition/control revision 语义。

### 4. 写入前校验

`CronTaskStore::add_inner` 在加锁和写入前校验 cron 与 timezone；`edit_inner` 在应用
可选字段后校验 cron、星期与 timezone，再判断 no-op 或提交。非法输入不得写入
definition、`definition_id`、`control_revision` 或持久文件/Store 行。创建返回
`ReactError`；编辑返回 `SchedulerEditError::InvalidCron` 或新增的
`SchedulerEditError::InvalidTimezone`。

### 5. SQLite 调度后端下沉

`SqliteScheduleStore`、`ensure_schedule_schema`、`open_schedule_store`、
`with_authoritative_definitions` 与 `SCHEDULE_DDL` 迁移到
`echo_orchestration/src/scheduler/schedule_sqlite.rs`。`echo_orchestration` 新增
`sqlite` feature（启用 `echo_state/sqlite`），`scheduler/mod.rs` 在 cfg 下重导出；
`echo_agent` 的 `sqlite` feature 追加 `echo_orchestration/sqlite`，因此
`echo_agent::scheduler` 继续透出这些 API。表名 `echo_agent_schedule` /
`echo_agent_schedule_occurrence` 与 DDL 保持不变，`scope_id` 始终由调用方传入，
store 不猜测工作区或用户划分；`with_authoritative_definitions` 的定义行权威、
revision 校验和 occurrence/delivery 同事务语义原样保留，全部测试迁移为
`echo_state` 导入。`echo_state::sqlite` 额外重导出 `rusqlite`，使框架内迁移无需
新增直接依赖或改动锁文件。应用侧的 `business_scope_id` 推导与旧实现删除留给后续
薄适配任务，不在本次改动应用代码。

## 取舍与影响

- 统一按标准星期语义解释后，此前带名称/范围/步长的表达式会按用户预期执行；默认
  时区为 `local` 后，未显式设置时区的任务从此前隐式 UTC 改为本机时区。需要 UTC
  的任务必须设置 `"UTC"`；这是本次明确的产品语义变化。
- 不接受 IANA 名称换取零新增依赖和可预测的固定偏移行为；`local` 仍通过 chrono 使用
  本机 DST 数据。
- 时区字符串不强制规范化存储（`utc`、`Z`、`+00:00`、`UTC+00:00` 保留原输入），
  但语义相同；错误信息只报告输入字符串。
- `metadata` 保持不透明，避免 framework 感知工作区或通知策略；宿主负责其结构约定。
- SQLite 后端进入 framework 后，其它宿主可直接复用业务契约与 DDL；应用仍需提供
  scope 推导、定义存储适配与 runner 的 Agent 回调。
- 无新增 crate 依赖，`Cargo.lock` 不变；API 变更包括 `CronTask` 新字段、
  `validate_timezone`、`CronTaskEdit` 新字段、`SchedulerEditError::InvalidTimezone`、
  `echo_orchestration::scheduler` 的 `sqlite` 重导出和 `echo_state::sqlite::rusqlite`。
- `echo-agent-learning/examples/demo70_scheduler.rs` 同步 `CronTaskEdit` 新字段；
  `tests/scheduler_sqlite_facade.rs` 验证 `echo_agent` 门面在 `sqlite` feature 下的
  `echo_agent::scheduler` 重导出与 store 打开路径。
  CLI 的调用点与本地 SQLite 实现由后续任务迁移，不在本次修改。

## 验证

在独立 worktree 中使用自有 target 执行：

- `cargo fmt --all`（exit 0）、`cargo fmt --all -- --check`（exit 0）
- `cargo test -p echo_orchestration --all-features scheduler`：102 passed，0 failed
  （覆盖标准星期、时区、metadata、创建/编辑校验、7 段单次任务、authoritative
  definitions 及迁移的 SQLite 后端全部测试）
- `cargo test -p echo_agent --no-default-features --features sqlite --test
  scheduler_sqlite_facade`：1 passed，0 failed（验证门面重导出与 `sqlite` feature 透传）
- `cargo check -p echo_agent --no-default-features --features sqlite`（exit 0）
- `cargo check -p echo_agent --no-default-features`（exit 0）
- `cargo check -p echo-agent-learning --example demo70_scheduler`（exit 0）
- `cargo clippy -p echo_orchestration --all-features --all-targets -- -D warnings`
  （exit 0）
- `cargo clippy -p echo_orchestration --lib --all-features -- -D clippy::unwrap_used
  -D clippy::expect_used -D clippy::panic -D clippy::unreachable`（exit 0）
