# ADR 0125 内容池只读盘点与隔离回收试验

2026-12-19

## 背景与候选

共享 SQLite 内容池（`echo_agent_content_blob` 与 `echo_agent_content_hash_window`）只有
写入与按 id 读取路径：`get_content` 会校验长度、整块 SHA-256 与全部哈希窗口，
`SqliteBackupReceipt::inspect` 在备份检查时也整池校验并跑 `PRAGMA foreign_key_check`。
但盘点（08c / C10）还需要：受作用域约束、与调用方读事务同一快照的只读访问；实际内容外键
集合与注册集合（含 `on_delete`）的对照；按表批读的直接根集合；以及“任何校验失败都不缩小
集合、整轮不得清理”的匿名报告。生产代码中没有任何删除内容块的入口，也不能为了让清理
可复用而新增一个生产自动删除 API。

候选：

1. 给 `SqliteDatabase` 增加跨语句的全局只读句柄或按路径开第二个只读连接：破坏单 owner
   约束，WAL 只读连接在缺少 `-shm` 时还可能打不开；02c 也要求“08b/08c 只从同一已验证
   快照提供读取、禁止按路径重新开库”。
2. 只复用 `SqliteBackupReceipt::inspect`：只有整库 yes/no（首错即止），没有根/匿名报告/
   visitor，也不能与 08b 枚举域行的读事务共用快照。
3. 逐候选逐列回溯 33 个内容外键：成本 O(候选 × 列)，design 07 明确禁止。
4. 提供生产清理入口（带“可丢弃副本”令牌）：没有生产调用方，且会把删除语义带进公共 API。
5. **新增只读快照原语 + `#[cfg(test)]` 隔离副本试验（采纳）**：只暴露读；清理只在可丢弃的
   合成副本上验证，不进入生产入口。

## 决策

### 1. 作用域绑定的只读快照

新增 `echo_state::sqlite::content_inventory`（经 `echo_agent::sqlite::*` 重导出）：

- `ContentInventoryScope { database_id, database_kind, workspace_id, product_data_generation,
  format_version }` 是调用方的期望持久坐标；`with_content_inventory_snapshot` 在同一 owner
  的单个连接上开 `DEFERRED` 读事务，`PRAGMA query_only=ON`，逐项比对 metadata 与
  `OwnerSchema::inspect` 的 schema 事实；退出时 `ROLLBACK` 并恢复 `query_only`。若
  `PRAGMA data_version` 前后不同（其它连接在扫描期间提交），回调结果整体作废并报错。
- `VerifiedSnapshot::from_transaction(&Transaction<'_>, &ContentInventoryScope)` 是 08b 的
  **同一快照**入口：借用调用方已打开的读事务，不新开连接/事务、不改 PRAGMA、不读
  `data_version`；只绑 metadata 身份，schema 由调用方的 32 列 `SchemaDrift` 自检。
- `VerifiedSnapshot::owner_instance()` 用 `SHA-256(main_file ‖ 0 ‖ database_id)` 前 16 字节
  hex 区分同 `database_id` 的物理副本（`main_file` 取自 `PRAGMA database_list`，内存库为空）。

### 2. 四项校验与直接根

- `verify_content()` 复用 `get_content` 的既有判定（记录长度、整块 SHA-256、全部
  `content_hash_window`），整池计数并保留至多 8 条 fault 样本（只含不透明 content id、
  类别与错误摘要，**不含 payload**）；`fault_count > 0` 即不 clean。
- `validate_foreign_keys()` 跑一次 `PRAGMA foreign_key_check`。
- `validate_content_reference_columns(expected_business_columns)` 把 live schema 的
  `pragma_foreign_key_list` 内容外键集（含 `echo_agent_content_hash_window.content_id`）
  与注册集逐项对照：`unregistered` / `missing` / `action_mismatch` / `target_mismatch`。
  `on_delete` 必须与注册一致（框架格式 10 有两条 `CASCADE`：hash window 与
  `metadata_node.root_content_id`；应用格式 11 只有 hash window）。
- `content_roots()` 把实际业务内容外键按表聚合，每表一条
  `SELECT cols FROM table WHERE col IS NOT NULL OR ...` 批读得到直接根、按列计数与
  扫描表/列数；hash window 不是业务根。无逐块 × 列反查。
- `audit(registered)` 合并四项并给出 `is_clean()`；这是清理门禁的必要条件（08b 的
  pinned/unknown/unknown codec 判定另并）。

### 3. visitor 合同（与 08b 对齐）

- `ContentView<'a> { content_id, codec, byte_length, sha256, payload }`，其中 `payload`
  是经完整长度/SHA/窗口校验后的完整字节借用。
- `ContentVisitor::visit(&mut self, item: ContentView<'_>) -> Result<()>`。
- `visit(snapshot, scope, codec, visitor) -> Result<ContentVisitStats>` 按**存储 codec**
  枚举（未知 codec 同样可传，F 不按已知 codec 白名单过滤），每个 content 恰好一次；
  `scope` 必须等于 `snapshot.scope()`。另有全 codec 的 `visit_content(snapshot, visitor)`。
- `snapshot.connection()` 提供快照内的只读连接（`with_...` 路径 `query_only` 已开），
  供同快照的行内读取；08b 在自己的读事务里也可直接持有 `&Transaction`。

### 4. 隔离副本试验；无生产自动删除入口

- 清理只存在于 `content_inventory.rs` 的 `#[cfg(test)]`：系统临时目录的合成源库经
  `SqliteDatabase::backup_to`（`VACUUM INTO`）生成与源同 `database_id`、不同
  `owner_instance` 的副本。预检（audit clean、候选存在且不重复、候选 ∩ 直接根为空）后，
  每 32 个候选一个事务：按内容外键列 `IN` 重查 → `DELETE ... IN`（`changes()` 必须等于
  批长）→ `PRAGMA foreign_key_check` → 提交；失败只回滚该批。随后丢弃句柄并
  `open_workspace_core` 重开，核对 `integrity_check=ok`、FK、SHA/窗口、根不变、行数守恒、
  窗口级联、逻辑读取、去重/碰撞拒绝与再备份 inspect。
- 成本对照（仅测试、单次墙钟样本、无阈值结论）：全量扫描 `audit`；逐项删除（每候选 × 列
  EXISTS + 单事务 + `foreign_key_check`）；分批删除（每批 1 事务）。语句/事务数为测试自记，
  结构断言只要求分批少于逐项。
- 生产 `echo_state` / `echo_agent` 不导出任何内容删除/清理函数，不接 Tauri/Agent 工具/UI，
  不按年龄/配额自动删。格式 11 的 08b candidate → 清理端到端留给 08d/Q/X2；08c 只在框架
  格式 10 的合成副本上验证（08b 的 app-core 扫描不是 F1 可调用的接口）。

## 后果与边界

- 无 DDL/索引/格式版本/表注册变化；不改 `put_content`/`get_content`/`backup_to` 的既有行为。
  新增公开面全是增量导出，回退只需删除 `content_inventory.rs` 与 `mod.rs` 的
  `mod`/`pub use` 两处。
- `with_content_inventory_snapshot` 在回调期间占用 owner 的单连接互斥锁，不应在回合中
  高频调用；`from_transaction` 则由调用方的读事务负责快照与只读性。
- F 不依赖应用表名：应用格式 11 的 32 条业务内容外键注册列由 08b 在 app 层提供
  （`ROOT_COLUMNS` 为权威，可映射成 `ContentReferenceColumn` 传给 `audit`）。
- 未验证：真实用户库、跨进程竞争（测试以第二连接模拟）、应用格式 11 端到端清理、
  V15 性能口径。成本只是单次样本，不构成性能结论。
