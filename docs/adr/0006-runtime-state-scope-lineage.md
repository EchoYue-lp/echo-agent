# ADR 0006: Durable Runtime-State Scope Lineage

- Status: Accepted; managed cleanup semantics amended by ADR 0056
- Date: 2026-08-25
- Owners: `state`, `agent/snapshot`

## Context

A stable product conversation can intentionally rotate through multiple model
contexts. Channel timeout/reset is one example: the user-visible transcript and
Task history remain under one stable conversation, while each handler
incarnation receives a different `RuntimeStateStore` checkpoint identity.

Separating those identities prevents a new model context from restoring the old
checkpoint, but identity separation alone leaves old checkpoints on disk. A
later product delete also cannot enumerate hashed/opaque runtime IDs after a
process restart.

This is a general checkpoint-retention problem, not an EKO policy. LangGraph
similarly distinguishes thread-scoped checkpointers from cross-thread stores,
provides `delete_thread` for all checkpoints/writes under a thread, and
recommends pruning or retention because checkpoints grow without bound:

- <https://docs.langchain.com/oss/python/langgraph/persistence>
- <https://github.com/langchain-ai/langgraph/blob/main/libs/checkpoint/langgraph/checkpoint/base/__init__.py>

## Options Considered

1. Leave retired checkpoints unreadable but never delete them. Runtime behavior
   is correct, but disk use grows indefinitely and product deletion is partial.
2. Scan backend paths/tables during deletion. This leaks concrete backend
   layouts into callers and cannot reliably recover opaque ownership.
3. Keep a product-specific index in each application. This duplicates
   persistence authority and makes framework backends incomplete.
4. Add a stable scope-to-runtime lineage to `RuntimeStateStore`, with exact and
   whole-scope deletion. This keeps checkpoint ownership in its existing store
   and remains reusable outside channels.

## Decision

`RuntimeStateStore` owns a durable mapping from one stable `scope_id` to every
globally unique `runtime_state_id` saved for that scope.

- `save_checkpoint_for_scope` binds the runtime ID and saves its checkpoint.
- `runtime_state_ids` returns the sorted durable lineage.
- `clear_runtime_state` deletes one exact incarnation and its binding. A reset
  calls this after old foreground/resource settlement and before admitting the
  replacement model context.
- `clear_runtime_state_scope` deletes all indexed incarnations. It is
  idempotent and also reclaims a legacy checkpoint whose ID equals the scope.
- For a legacy unmanaged Store pair, `clear_persisted_runtime_incarnation` also
  deletes a transcript written under the incarnation ID. For a managed pair it
  settles pending projection and retires runtime authority only; it does not
  guess a separate transcript delete identity that could target a recreated
  epoch.
- Legacy `delete_persisted_conversation` retains the unmanaged cleanup path.
  Managed product deletion uses a caller-retained `ManagedConversationDelete`
  with `delete_persisted_conversation_managed`, a durable scope manifest, and
  an epoch-fenced receipt.

The framework does not derive product IDs, decide when a product reset is
allowed, or delete Task/application journals. Callers supply the stable scope
and exact runtime identity already carried by their invocation lifecycle.
Callers must close admission and settle foreground/resource owners before reset
or product deletion; that product admission barrier prevents a new incarnation
from being created between cross-store cleanup steps.

File storage has one authoritative record per runtime ID. `Active` records own
the scope binding and checkpoint in the same atomic JSON replacement;
`Deleting` records retain the exact cleanup obligation without checkpoint
payload. A retry can therefore finish every crash cut without choosing between
separate owner/index/checkpoint files. Scope-index files are rebuildable
projections and never decide ownership or whether an operation succeeded;
projection write/delete/fsync failure cannot block authoritative enumeration or
deletion.
Writes use temp-file fsync + rename + parent-directory fsync, deletions fsync the
parent even on an idempotent retry, and first directory creation publishes every
ancestor durably. One store-root lease plus a fixed set of in-process shards
replaces per-incarnation lock files, so lock metadata cannot grow with runtime
IDs. SQLite performs binding/checkpoint mutations in one transaction; all async
trait methods submit their complete connection/transaction closure to the
bounded keyed blocking owner. A foreign scope owning a runtime ID that equals
another scope's name disables only the legacy same-ID fallback; it cannot block
cleanup of rows genuinely owned by that other scope.

## Consequences

Reset remains a new empty model context, not a product-history wipe. Managed
reset retires the exact runtime checkpoint while preserving transcript facts;
legacy reset also removes its unmanaged incarnation transcript. Managed product
delete removes the stable transcript and retires the runtime lineage using its
explicit stable request. See ADR 0056 for the crash-recoverable settlement and
delete-fence contract.

The `RuntimeStateStore` public contract grows by four scope operations. Built-in
File and SQLite backends implement the same semantics; custom implementations
must provide durable indexing rather than an in-memory approximation.

Scope operations require runtime IDs to be globally unique. This matches UUID
and stable-hash invocation IDs and avoids ambiguous cross-scope ownership.

## 2026-11-10 补充：同一 authority 内的暖态目录与恢复准入

`FileRuntimeStateAuthority` 在同一个规范化 root 的共享 lease 下持有一份可重建内存目录，
只保存 runtime → scope 定位与每个 scope 的 revision/epoch/lifecycle 聚合，不保存正文、
不序列化，也不从 `_scope_index` 初始化。进程重启后冷恢复仍核对真实 owner。

锁序为 recovery 准入 → scope 分片 → runtime 分片 → 目录元数据短临界区：

- 暖态操作取得共享 recovery 准入，scope 与目标 owner 仍来自真实文件；不同 scope 可并发。
- 初始化/失效后的 managed 操作先独占 recovery 准入，再扫描并校验所有 owner。扫描期间不持
  目录锁，所有正式 writer/remove 通过同一准入，因此不能发布与并发变更相冲突的目录。
- 完整扫描成功且原绝对 deadline 尚有效才发布目录。首个冷操作保留独占准入至操作结束，
  直接复用本次扫描已校验的目标与解析结果；非目标解析正文在逐项校验后立即释放，
  不叠加全库 messages 的驻留，目标正文在操作结束后丢弃。
- 后续正常 load/CAS/ACK 不扫描无关 scope；scope authority 准入读取只核对该 scope 的
  generation，仍拒绝其损坏 payload，不把缓存命中当作验证成功。
- owner-first crash cut 仍从真实记录恢复较新的 scope revision 和退休 manifest 逐项状态。
  任何写入/删除结果不明确都会使目录失效；回调撤回不取消原 blocking owner 的更新/失效。
- 只有 raw Unmanaged owner 而无 scope record 时，继续返回原 `Some(revision=0)` 观察，
  保持 File/SQLite 一致；暖态从真实本 scope owner 派生，冷态复用刚完成的权威扫描。
- generation 文件缺失不会删除已有稳定 scope authority，也不会许可旧 Managed CAS 复活它；
  该定位被失效，下一次恢复从实际文件重建。
- prepare 与 ACK 的成功回执不等待 `_scope_index`。枚举/其它原恢复入口按需物化该投影；
  索引缺失、坏内容或不可写不改变已提交的权威事实。

冷扫描可能等待在途 writer 结束，等待与扫描计入原调用预算；取得准入及分片锁后再次检查
原 deadline，不给迟到操作续期。正常暖态确认不在提交后等待无关会话的目录扫描。

## Verification

Coverage includes multiple senders and incarnations, restart persistence,
sender-local exact reset, reset transcript retention, full product deletion,
every File `Active`/`Deleting`/unlink crash cut, competing scope claims, corrupt
projection repair, durable unlink retry, SQLite transactional lineage and Tokio
heartbeat, cross-backend same-name scope parity, invocation-aware checkpoint
restore/save symmetry, and snapshot checkpoint registration under distinct
product/runtime identities.
