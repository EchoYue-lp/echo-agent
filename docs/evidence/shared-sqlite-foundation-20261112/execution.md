# 共享 SQLite 基础层实施证据（2026-11-12）

源码切点：`echo-agent` HEAD `8248cfc7da40b40a3f815ec47730afffef0c6681`，分支
`fix/Echoyue/im-delivery-observation-20261112`（工作树含并行 IM 未提交改动；本层未触碰
`echo-state/src/journal/segmented.rs`，其 mtime 17:48:25 早于本次操作，diff 为逻辑改动）。

新增/修改：
- 新增 `echo-state/src/sqlite/{mod,db,schema,content}.rs`
- 修改 `echo-state/src/lib.rs`（`#[cfg(feature = "sqlite")] pub mod sqlite;`）
- 新增 `docs/adr/0111-shared-sqlite-persistence-foundation.md`

## 命令与结果

| 命令 | 出口 | 结果 |
| --- | --- | --- |
| `cargo check -p echo_state --features sqlite` | 0 | 通过 |
| `cargo clippy -p echo_state --features sqlite --lib -- -D warnings -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic -D clippy::unreachable` | 0 | 零警告 |
| `cargo test -p echo_state --features sqlite --lib` | 0 | 437 通过 / 0 失败（新增 14，既有 423 零回归） |
| `cargo fmt -p echo_state` | 0 | 无 diff 遗留 |

构建使用独立 `CARGO_TARGET_DIR=<主根>/.target-sqlite-foundation`，批次结束后清理。

## 依赖阻断证据

隔离探针目录 `/tmp/dep-probe`（已删除）：
- `rusqlite 0.42.0` + `sqlx 0.9 default-features=false` → 解析通过；
- 加 `features=["any"]` → `failed to select a version for libsqlite3-sys`，
  `sqlx-sqlite v0.9.0` 要求 `>=0.30.1, <0.38.0`，与 `rusqlite 0.42.0` 需要的 `^0.40.0`
  触发 `links = "sqlite3"` 冲突；
- `sqlx-sqlite 0.9.0` 索引元数据：`libsqlite3-sys >=0.30.1, <0.38.0`；修复版 `>=0.39.0`。

结论：`database` 工具保留 sqlx `any` 时无法升级 rusqlite；本轮未修改依赖、未新增 ignore。

## 未覆盖

适配器接入既有 store、SQLite journal、类型化 hydrate、分页、应用接入、采用工具、性能与
GUI 人工验收均未执行；本文只证明基础层单元行为。
