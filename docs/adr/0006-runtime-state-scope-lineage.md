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

## Amendment 2026-11-10: in-process warm directory over the same authority

`FileRuntimeStateStore` now keeps a rebuildable, in-memory directory of
runtime identity → scope plus one `scope_revision`/epoch/lifecycle aggregate per
scope. It lives only inside the `FileRuntimeStateAuthority` shared by every
store of the same canonical root, so all in-process callers observe one copy; a
restart drops it and the first operation for a scope takes the authoritative
scan.

Constraints that keep it a cache and never a second authority:

- The directory is never serialized and is never derived from `_scope_index`.
- Scope reconcile: a stored scope-owner record that is not behind the warm
  aggregate is authoritative without a scan. A warm aggregate above the record
  means the owner-first crash cut happened; recovery needs the full owner set
  and per-item retirement state, so the hot path falls back to one validated
  scan instead of guessing.
- The target owner is always re-read and fully validated; the directory only
  locates it and answers the scope aggregate.
- Every create, CAS, ACK, raw save, retire, clear and unlink passes through the
  same writer/removal points; success absorbs into the directory inside the
  existing locks. An error, an unknown result, or an unconfirmed removal
  invalidates that scope (the whole directory when the scope cannot be
  determined), and the next operation rescans.
- `_scope_index` repair may take identities from the warm directory;
  `_scope_index` itself remains a rebuildable projection with no read path in
  the framework.
- Lock order is fixed at scope shard → runtime shard → directory, so the
  directory stays a leaf lock. A full rebuild holds it across the scan so no
  half-rebuilt state is published.

Known cost: while a rebuild scan runs, other operations' directory absorption
waits for it. That trades warm-path latency right after a cold start or an
invalidation for a consistent snapshot; durability semantics are unchanged.

## Verification

Coverage includes multiple senders and incarnations, restart persistence,
sender-local exact reset, reset transcript retention, full product deletion,
every File `Active`/`Deleting`/unlink crash cut, competing scope claims, corrupt
projection repair, durable unlink retry, SQLite transactional lineage and Tokio
heartbeat, cross-backend same-name scope parity, invocation-aware checkpoint
restore/save symmetry, and snapshot checkpoint registration under distinct
product/runtime identities.
