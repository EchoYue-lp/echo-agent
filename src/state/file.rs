//! File-backed [`RuntimeStateStore`] — a no-dependency JSON-file backend.
//!
//! One record per runtime identity under
//! `<base>/runtime_state/_runtime_owners/<safe_id>.json`. The record owns the
//! stable scope binding, lifecycle phase, and checkpoint atomically. The
//! `_scope_index` files are rebuildable projections, never deletion authority.
//!
//! This is the no-SQLite alternative to `SqliteRuntimeStateStore` (feature
//! `sqlite`). Suitable for a single-process local agent (typical
//! echo-agent consumer). For multi-process concurrency, use the SQLite backend.
//!
//! ## Robustness
//!
//! - **Path-safe ids.** Conversation ids are sanitized before joining into the
//!   path (rejecting `/`, `\`, `..`, empty) to prevent directory escapes.
//! - **Corrupt JSON is an error.** A malformed owner record surfaces as a
//!   typed runtime-state serialization error rather than silently returning
//!   `None`.
//! - **Unique temp names.** Each atomic write uses a uuid-suffixed temp file
//!   (no cross-write collisions; multi-process belt-and-suspenders).
//!
//! Atomic writes use tmp + fsync + rename so a crash never leaves a
//! half-written file.

use echo_core::error::ReactError;
use echo_core::utils::blocking::{
    BlockingFileOperationKey, BlockingFileOperationScope, run_keyed_file_operation,
};
use echo_core::utils::canonical_json::canonical_json_bytes;
use echo_core::utils::fs::{
    ExclusiveFileLease, create_dir_all_durable, remove_file_durable, try_exclusive_file_lease,
};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

use super::{
    AgentCheckpoint, ManagedRuntimeStateSnapshot, RuntimeCheckpointCasReceipt,
    RuntimeCheckpointCasRequest, RuntimeCheckpointCasStatus, RuntimeGenerationRetireReceipt,
    RuntimeGenerationRetireRequest, RuntimeGenerationRetireStatus, RuntimeScopeAuthority,
    RuntimeScopeLifecycle, RuntimeStateCapability, RuntimeStateClearReceipt,
    RuntimeStateExpectedVersion, RuntimeStateScopeClearReceipt, RuntimeStateStore,
    RuntimeStateVersion, RuntimeTranscriptAckRequest, ScopeRetirementAdvance, ScopeRetirementItem,
    ScopeRetirementItemStatus, ScopeRetirementManifest, ScopeRetirementReceipt,
    ScopeRetirementRequest, ScopeRetirementStatus,
};

const SCOPE_INDEX_VERSION: u8 = 1;
const RUNTIME_STATE_RECORD_VERSION: u8 = 2;
const RUNTIME_SCOPE_RECORD_VERSION: u8 = 1;
const RUNTIME_STATE_SHARDS: usize = 64;
const MAX_CONVERSATION_EPOCH: u64 = i64::MAX as u64;

#[derive(Debug, Serialize, Deserialize)]
struct RuntimeStateScopeIndex {
    version: u8,
    scope_id: String,
    runtime_state_ids: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RuntimeStatePhase {
    #[default]
    Active,
    Deleting,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RuntimeStateOwner {
    version: u8,
    runtime_state_id: String,
    scope_id: String,
    phase: RuntimeStatePhase,
    checkpoint: Option<AgentCheckpoint>,
    /// 当前模式必须显式持久化；Unmanaged/Managed/Retired复用同一版本枚举。
    state_version: RuntimeStateVersion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conversation_epoch: Option<u64>,
    scope_revision: u64,
    scope_lifecycle: RuntimeScopeLifecycle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cas_expected_state_version: Option<RuntimeStateExpectedVersion>,
    cas_expected_scope_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript_ack_proof: Option<RuntimeTranscriptAckProof>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct RuntimeTranscriptAckProof {
    operation_id: String,
    payload_digest: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RuntimeScopeOwner {
    version: u8,
    authority: RuntimeScopeAuthority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_retirement: Option<ScopeRetirementManifest>,
    #[serde(default)]
    completed_retirements: Vec<ScopeRetirementReceipt>,
}

/// 仅在同次 blocking 操作中传递已校验的正文；不进入暖态目录或持久化格式。
struct DecodedRuntimeOwner {
    owner: RuntimeStateOwner,
    payload: Option<super::ManagedAgentCheckpointPayload>,
}

/// 冷恢复在分片锁之前独占准入；暖态操作共享准入，目录锁只保护元数据。
enum RuntimeRecoveryAdmission<'a> {
    Warm { _guard: RwLockReadGuard<'a, ()> },
    Cold { _guard: RwLockWriteGuard<'a, ()> },
}

/// 暖态目录里一个 scope 的聚合视图。
///
/// 只保存 `_runtime_owners` 中该 scope 见到的最高 `scope_revision` 及对应
/// epoch/lifecycle，作用等同于扫描时对 owners 求出的 `synthetic_scope_authority`。
/// 它不含退休 manifest 的逐条状态，所以永远不能替代 scope owner 记录的权威读取。
#[derive(Clone, Copy, Debug)]
struct WarmScope {
    revision: u64,
    conversation_epoch: Option<u64>,
    lifecycle: RuntimeScopeLifecycle,
}

/// 暖态目录里一个 runtime 的定位信息：它属于哪个 scope。
///
/// 这里刻意不保存 revision：revision 聚合只在 [`WarmScope`] 上维护，
/// runtime 条目只用于"这个 runtime 属于哪个 scope"的定位与失效。
#[derive(Clone, Debug)]
struct WarmRuntime {
    scope_id: String,
}

/// 只存在于内存的暖态目录，随 [`FileRuntimeStateAuthority`] 生命周期存活。
///
/// 设计约束：
/// - 不落盘、不 serde、不公开；重启（authority 重建）即空，冷启动第一次操作
///   仍会做一次全量 owner 扫描。
/// - 只用于 scope 聚合与 runtime 定位。目标 owner 的正文与校验永远走
///   `read_runtime_owner_sync`，目录绝不代替目标校验。
/// - `_scope_index` 是可重建投影，永远不能反过来用于初始化本目录。
/// - `poisoned` 表示目录不再可信（删除/写入结果无法确认时的保守处置）；
///   置位后任何 scope 都不得命中，下一次操作回退权威扫描并重建。
#[derive(Default)]
struct WarmDirectory {
    initialized: bool,
    scopes: HashMap<String, WarmScope>,
    runtimes: HashMap<String, WarmRuntime>,
    poisoned: bool,
}

impl WarmDirectory {
    /// 合并一个 scope 聚合。只有更新的 revision 才能覆盖，避免并发吸收把
    /// 目录倒退；revision 相同时采用后写入者的 epoch/lifecycle。
    fn merge_scope(
        &mut self,
        scope_id: String,
        revision: u64,
        conversation_epoch: Option<u64>,
        lifecycle: RuntimeScopeLifecycle,
    ) {
        let entry = self.scopes.entry(scope_id).or_insert(WarmScope {
            revision: 0,
            conversation_epoch: None,
            lifecycle: RuntimeScopeLifecycle::Active,
        });
        if revision >= entry.revision {
            entry.revision = revision;
            entry.conversation_epoch = conversation_epoch;
            entry.lifecycle = lifecycle;
        }
    }

    /// 吸收一次成功的 owner 写入；后续热路径可直接据此定位与聚合。
    fn absorb_owner(&mut self, owner: &RuntimeStateOwner) {
        self.runtimes.insert(
            owner.runtime_state_id.clone(),
            WarmRuntime {
                scope_id: owner.scope_id.clone(),
            },
        );
        self.merge_scope(
            owner.scope_id.clone(),
            owner.scope_revision,
            owner.conversation_epoch,
            owner.scope_lifecycle,
        );
    }

    /// 吸收一次成功的 scope owner 写入。
    fn absorb_scope_owner(&mut self, owner: &RuntimeScopeOwner) {
        self.merge_scope(
            owner.authority.scope_id.clone(),
            owner.authority.revision,
            owner.authority.conversation_epoch,
            owner.authority.lifecycle,
        );
    }

    /// 使一个 scope 失效：移除聚合与它名下的全部 runtime 定位。
    fn invalidate_scope(&mut self, scope_id: &str) {
        self.initialized = false;
        self.scopes.remove(scope_id);
        self.runtimes
            .retain(|_, runtime| runtime.scope_id != scope_id);
    }

    /// 冷恢复独占准入期间扫描完成后，短时锁内只发布已校验的元数据。
    fn rebuild_from_records<'a>(
        &mut self,
        records: impl IntoIterator<Item = &'a RuntimeStateOwner>,
    ) {
        let mut scopes = HashMap::new();
        let mut runtimes = HashMap::new();
        for record in records {
            runtimes.insert(
                record.runtime_state_id.clone(),
                WarmRuntime {
                    scope_id: record.scope_id.clone(),
                },
            );
            let entry = scopes.entry(record.scope_id.clone()).or_insert(WarmScope {
                revision: 0,
                conversation_epoch: None,
                lifecycle: RuntimeScopeLifecycle::Active,
            });
            if record.scope_revision >= entry.revision {
                entry.revision = record.scope_revision;
                entry.conversation_epoch = record.conversation_epoch;
                entry.lifecycle = record.scope_lifecycle;
            }
        }
        self.scopes = scopes;
        self.runtimes = runtimes;
        self.poisoned = false;
        self.initialized = true;
    }
}

/// File-backed runtime state store.
///
/// [`Self::new`] performs synchronous directory bootstrap. Construct the store
/// before entering latency-sensitive async work, or call it from a blocking
/// setup task. The [`RuntimeStateStore`] methods offload their file operations.
struct FileRuntimeStateAuthority {
    recovery: RwLock<()>,
    scope_shards: [Mutex<()>; RUNTIME_STATE_SHARDS],
    shards: [Mutex<()>; RUNTIME_STATE_SHARDS],
    /// 锁序：recovery 准入 → scope → runtime → warm。warm 不跨正文 I/O，
    /// 冷恢复只能在取得 scope/runtime 分片之前进入，禁止锁升级。
    warm: Mutex<WarmDirectory>,
    _lease: ExclusiveFileLease,
}

impl FileRuntimeStateAuthority {
    fn new(lease: ExclusiveFileLease) -> Self {
        Self {
            recovery: RwLock::new(()),
            scope_shards: std::array::from_fn(|_| Mutex::new(())),
            shards: std::array::from_fn(|_| Mutex::new(())),
            warm: Mutex::new(WarmDirectory::default()),
            _lease: lease,
        }
    }
}

fn runtime_state_authorities() -> &'static Mutex<HashMap<PathBuf, Weak<FileRuntimeStateAuthority>>>
{
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<FileRuntimeStateAuthority>>>> =
        OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Clone)]
pub struct FileRuntimeStateStore {
    base: PathBuf,
    authority: Arc<FileRuntimeStateAuthority>,
    call_context: Option<crate::memory::PersistenceCallContext>,
    /// Test-only observation of how many full owner scans one operation costs.
    /// It is not a production counter and never affects behaviour.
    #[cfg(test)]
    runtime_scans: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(test)]
    scan_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl FileRuntimeStateStore {
    /// Create a file-backed state store rooted at `base/runtime_state/`.
    ///
    /// This synchronous bootstrap creates and canonicalizes the directory.
    pub fn new(base: impl AsRef<Path>) -> Result<Self, ReactError> {
        let base = base.as_ref().join("runtime_state");
        create_dir_all_durable(&base)
            .map_err(|error| Self::to_react_err(format!("create runtime_state dir: {error}")))?;
        create_dir_all_durable(&base.join("_runtime_owners"))
            .map_err(|error| Self::to_react_err(format!("create runtime owners dir: {error}")))?;
        create_dir_all_durable(&base.join("_scope_index"))
            .map_err(|error| Self::to_react_err(format!("create runtime scope dir: {error}")))?;
        create_dir_all_durable(&base.join("_scope_owners")).map_err(|error| {
            Self::to_react_err(format!("create runtime scope owners dir: {error}"))
        })?;
        let base = std::fs::canonicalize(&base).map_err(|error| {
            Self::to_react_err(format!("canonicalize runtime_state dir: {error}"))
        })?;
        let mut registry = runtime_state_authorities()
            .lock()
            .map_err(|error| Self::to_react_err(format!("runtime authority poisoned: {error}")))?;
        let authority = match registry.get(&base).and_then(Weak::upgrade) {
            Some(authority) => authority,
            None => {
                let lease = try_exclusive_file_lease(&base).map_err(Self::to_react_err)?;
                let authority = Arc::new(FileRuntimeStateAuthority::new(lease));
                registry.insert(base.clone(), Arc::downgrade(&authority));
                authority
            }
        };
        Ok(Self {
            base,
            authority,
            call_context: None,
            #[cfg(test)]
            runtime_scans: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            #[cfg(test)]
            scan_hook: None,
        })
    }

    #[cfg(test)]
    fn checkpoint_path(&self, conversation_id: &str) -> Result<PathBuf, ReactError> {
        self.runtime_owner_path(conversation_id)
    }

    /// Number of full `_runtime_owners` scans this store performed so far.
    #[cfg(test)]
    fn runtime_scans_for_test(&self) -> u64 {
        self.runtime_scans.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Test-only view of the warm directory: (scopes, runtimes, poisoned).
    #[cfg(test)]
    fn warm_directory_snapshot_for_test(&self) -> (usize, usize, bool) {
        let warm = self.lock_warm_directory();
        (warm.scopes.len(), warm.runtimes.len(), warm.poisoned)
    }

    /// 获取暖态目录锁（叶子锁）。
    ///
    /// 目录所在互斥量若因其它线程 panic 而中毒，不把中毒扩散为业务错误：
    /// 取回内部值并整体标记为不可信，后续调用会回退权威扫描并重建。
    fn lock_warm_directory(&self) -> std::sync::MutexGuard<'_, WarmDirectory> {
        match self.authority.warm.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                guard.poisoned = true;
                guard
            }
        }
    }

    /// 吸收一次已落盘的 owner 写入。
    fn warm_directory_absorb_owner(&self, owner: &RuntimeStateOwner) {
        self.lock_warm_directory().absorb_owner(owner);
    }

    /// 吸收一次已落盘的 scope owner 写入。
    fn warm_directory_absorb_scope_owner(&self, owner: &RuntimeScopeOwner) {
        self.lock_warm_directory().absorb_scope_owner(owner);
    }

    /// 使单个 scope 的目录信息失效。
    fn warm_directory_invalidate_scope(&self, scope_id: &str) {
        self.lock_warm_directory().invalidate_scope(scope_id);
    }

    /// 删除一个 runtime 后使它的 scope 失效；scope 无法判定时失效整个目录。
    ///
    /// 删除成功、`Ok(false)`（文件本就不在）与删除报错走同一处置：删除结果
    /// 无法确认时宁可多一次权威扫描，也不能让目录继续声称旧身份集合。
    fn warm_directory_invalidate_runtime(&self, runtime_state_id: &str) {
        let scope_id = self
            .lock_warm_directory()
            .runtimes
            .remove(runtime_state_id)
            .map(|runtime| runtime.scope_id);
        match scope_id {
            Some(scope_id) => self.warm_directory_invalidate_scope(&scope_id),
            // 目录里没有该 runtime，无法判定它属于哪个 scope：整个目录失效。
            None => self.warm_directory_invalidate_all(),
        }
    }

    /// 使整个目录失效（结果无法确认、范围无法判定时的保守处置）。
    fn warm_directory_invalidate_all(&self) {
        let mut warm = self.lock_warm_directory();
        warm.poisoned = true;
        warm.initialized = false;
        warm.scopes.clear();
        warm.runtimes.clear();
    }

    /// 读/CAS/ACK 热路径的 scope reconcile：目录命中即用，否则回退一次权威扫描。
    ///
    /// 目录只保存聚合，不含退休 manifest 的逐条状态，因此它只能回答"持久化的
    /// scope owner 记录是否已经不落后"：聚合不高于记录时记录就是权威，无需修复；
    /// 聚合更高说明记录落后（典型为 owner 已落盘、scope owner 未落盘的崩溃切点），
    /// 修复必须基于完整 records 与 manifest 逐条状态，目录无法安全推导，一律回退
    /// 权威扫描，绝不猜测。
    fn reconcile_scope_owner_hot_path_sync(
        &self,
        scope_id: &str,
    ) -> crate::error::Result<Option<RuntimeScopeOwner>> {
        let record = self.read_scope_owner_sync(scope_id)?;
        let warm_scope = {
            let warm = self.lock_warm_directory();
            if warm.poisoned {
                None
            } else {
                warm.scopes.get(scope_id).copied()
            }
        };
        let record_revision = record
            .as_ref()
            .map(|record| record.authority.revision)
            .unwrap_or(0);
        let known_absent = {
            let warm = self.lock_warm_directory();
            warm.initialized && !warm.poisoned && !warm.scopes.contains_key(scope_id)
        };
        if known_absent
            || warm_scope.is_some_and(|warm_scope| warm_scope.revision <= record_revision)
        {
            return Ok(record);
        }
        let owners = self.runtime_records_sync()?;
        self.reconcile_scope_owner_from_records_sync(scope_id, &owners)
    }

    fn managed_recovery_admission(
        &self,
        target: &str,
    ) -> crate::error::Result<(
        RuntimeRecoveryAdmission<'_>,
        Option<Vec<DecodedRuntimeOwner>>,
    )> {
        let guard = self.authority.recovery.read().map_err(|error| {
            Self::to_react_err(format!("runtime recovery admission poisoned: {error}"))
        })?;
        self.ensure_active_deadline("runtime recovery read admission")?;
        let ready = {
            let warm = self.lock_warm_directory();
            warm.initialized && !warm.poisoned
        };
        if ready {
            return Ok((RuntimeRecoveryAdmission::Warm { _guard: guard }, None));
        }
        drop(guard);
        let guard = self.authority.recovery.write().map_err(|error| {
            Self::to_react_err(format!("runtime recovery admission poisoned: {error}"))
        })?;
        self.ensure_active_deadline("runtime recovery write admission")?;
        let ready = {
            let warm = self.lock_warm_directory();
            warm.initialized && !warm.poisoned
        };
        let recovered = if ready {
            None
        } else {
            let recovered = self.runtime_records_with_payload_sync(Some(target))?;
            self.ensure_active_deadline("runtime recovery scan completion")?;
            // 所有真实变更都在 recovery 共享准入内；独占恢复时没有并发 writer。
            // 正文离开此冷操作即丢弃，只把小元数据发布到目录。
            self.lock_warm_directory()
                .rebuild_from_records(recovered.iter().map(|record| &record.owner));
            Some(recovered)
        };
        // 冷操作保持独占准入直到原操作完成，允许复用刚校验的目标且不出现失效窗口。
        Ok((RuntimeRecoveryAdmission::Cold { _guard: guard }, recovered))
    }

    fn run_managed_blocking<'a, T, F>(
        &'a self,
        runtime_state_id: String,
        operation: F,
    ) -> BoxFuture<'a, crate::error::Result<T>>
    where
        T: Send + 'static,
        F: FnOnce(Self, String, Option<DecodedRuntimeOwner>, bool) -> crate::error::Result<T>
            + Send
            + 'static,
    {
        let store = self.clone();
        Box::pin(async move {
            store.ensure_active_deadline("managed runtime admission")?;
            let safe = safe_segment(&runtime_state_id)?;
            let key = BlockingFileOperationKey::new(
                "runtime-state",
                store.base.clone(),
                BlockingFileOperationScope::Entity(safe),
            );
            run_keyed_file_operation(key, move || {
                let authority = store.clone();
                let (_admission, recovered) =
                    authority.managed_recovery_admission(&runtime_state_id)?;
                store.ensure_active_deadline("managed runtime durable work")?;
                let cold = recovered.is_some();
                let target = recovered.and_then(|records| {
                    records
                        .into_iter()
                        .find(|record| record.owner.runtime_state_id == runtime_state_id)
                });
                operation(store, runtime_state_id, target, cold)
            })
            .await
            .map_err(Self::to_react_err)?
        })
    }

    fn commit_checkpoint_cas<'a>(
        &'a self,
        request: RuntimeCheckpointCasRequest,
    ) -> BoxFuture<'a, crate::error::Result<RuntimeCheckpointCasReceipt>> {
        let runtime_state_id = request.runtime_state_id.clone();
        self.run_managed_blocking(runtime_state_id, move |store, runtime_state_id, recovered, _cold| {
            let validation = store.call_context.map(|context| super::PersistenceStage::new(context, "cas_validate"));
            let request_payload = Self::validate_checkpoint_cas_request(&request)?;
            drop(validation);
            let span = tracing::debug_span!("runtime_checkpoint_cas", scope_hash = %format!("{:x}", Sha256::digest(request.scope_id.as_bytes())), runtime_hash = %format!("{:x}", Sha256::digest(runtime_state_id.as_bytes())));
            let _entered = span.enter();
            let _scope = store.lock_scope(&request.scope_id)?;
            let _runtime = store.lock_runtime(&runtime_state_id)?;
            store.ensure_active_deadline("runtime checkpoint CAS after lock")?;
            let _cas_stage = store
                .call_context
                .map(|context| super::PersistenceStage::new(context, "cas_physical"));
            // 暖态只读取目标；冷恢复借用同次扫描已经校验的目标与 payload。
            // 目录只保元数据，不能替代真实 owner 校验或提交回执。
            let mut scope_record =
                store.reconcile_scope_owner_hot_path_sync(&request.scope_id)?;
            let decoded = store.read_live_runtime_owner_with_payload_sync(&runtime_state_id, recovered)?;
            let owner = decoded.as_ref().map(|record| &record.owner);
            if let Some(owner) = owner
                && owner.scope_id != request.scope_id
            {
                return Err(Self::invalid_state(format!(
                    "runtime state {runtime_state_id} already belongs to scope {}",
                    owner.scope_id
                )));
            }
            let scope = Self::authority_or_unmanaged_owner(
                &request.scope_id,
                scope_record.as_ref(),
                owner,
            );
            let current_version = owner.map(Self::owner_state_version).transpose()?;
            if let Some(RuntimeStateVersion::Retired { .. }) = current_version.as_ref() {
                return Ok(RuntimeCheckpointCasReceipt {
                    scope,
                    runtime_state_id,
                    version: current_version.ok_or_else(|| {
                        Self::invalid_state("retired runtime state lost its version")
                    })?,
                    status: RuntimeCheckpointCasStatus::GenerationRetired,
                });
            }
            let epoch_matches = scope.conversation_epoch == request.conversation_epoch;
            let can_bind_epoch = scope.revision == 0 && scope.conversation_epoch.is_none();
            let can_bind_import = request.managed_import.as_ref().is_some_and(|import| {
                scope.lifecycle == RuntimeScopeLifecycle::Active
                    && scope.conversation_epoch == Some(import.request.expected_epoch)
            });
            let can_reopen = scope.lifecycle == RuntimeScopeLifecycle::Tombstoned
                && request.conversation_epoch.is_some()
                && request.conversation_epoch > scope.conversation_epoch;
            let fenced = match scope.lifecycle {
                RuntimeScopeLifecycle::Active => {
                    !epoch_matches && !can_bind_epoch && !can_bind_import
                }
                RuntimeScopeLifecycle::Retiring => true,
                RuntimeScopeLifecycle::Tombstoned => !can_reopen,
            };
            if fenced {
                let version = current_version.unwrap_or(RuntimeStateVersion::Absent);
                return Ok(RuntimeCheckpointCasReceipt {
                    scope,
                    runtime_state_id,
                    version,
                    status: RuntimeCheckpointCasStatus::ScopeFenced,
                });
            }
            if let Some(owner) = owner
                && Self::is_direct_cas_replay(owner, &request)?
            {
                return Ok(RuntimeCheckpointCasReceipt {
                    scope,
                    runtime_state_id,
                    version: current_version.ok_or_else(|| {
                        Self::invalid_state("current runtime state lost its version")
                    })?,
                    status: RuntimeCheckpointCasStatus::AlreadyCurrent,
                });
            }
            if scope.revision != request.expected_scope_revision
                || !Self::state_matches_expected(
                    current_version.as_ref(),
                    &request.expected_state_version,
                )
            {
                let version = current_version.unwrap_or(RuntimeStateVersion::Absent);
                return Ok(RuntimeCheckpointCasReceipt {
                    scope,
                    runtime_state_id,
                    version,
                    status: RuntimeCheckpointCasStatus::RevisionConflict,
                });
            }
            Self::validate_pending_transition(
                owner,
                &request.checkpoint,
                &request_payload,
                decoded.as_ref().and_then(|record| record.payload.as_ref()),
            )?;
            let current_state_revision = current_version
                .as_ref()
                .map(Self::state_revision)
                .unwrap_or(0);
            let state_revision = Self::next_revision(current_state_revision, &runtime_state_id)?;
            let scope_revision = Self::next_revision(scope.revision, &request.scope_id)?;
            let version = RuntimeStateVersion::Managed {
                revision: state_revision,
            };
            let authority = RuntimeScopeAuthority {
                scope_id: request.scope_id.clone(),
                conversation_epoch: request.conversation_epoch,
                revision: scope_revision,
                lifecycle: RuntimeScopeLifecycle::Active,
            };
            store.write_runtime_owner_with_payload_sync(
                &RuntimeStateOwner {
                    version: RUNTIME_STATE_RECORD_VERSION,
                    runtime_state_id: runtime_state_id.clone(),
                    scope_id: request.scope_id.clone(),
                    phase: RuntimeStatePhase::Active,
                    checkpoint: Some(request.checkpoint),
                    state_version: version.clone(),
                    conversation_epoch: request.conversation_epoch,
                    scope_revision,
                    scope_lifecycle: RuntimeScopeLifecycle::Active,
                    cas_expected_state_version: Some(request.expected_state_version),
                    cas_expected_scope_revision: request.expected_scope_revision,
                    transcript_ack_proof: None,
                },
                Some(&request_payload),
            )?;
            let completed_retirements = scope_record
                .take()
                .map(|record| record.completed_retirements)
                .unwrap_or_default();
            store.write_scope_owner_sync(&RuntimeScopeOwner {
                version: RUNTIME_SCOPE_RECORD_VERSION,
                authority: authority.clone(),
                current_retirement: None,
                completed_retirements,
            })?;
            // 辅助索引由枚举/恢复按需物化，不进入 prepare 的提交回执路径。
            Ok(RuntimeCheckpointCasReceipt {
                scope: authority,
                runtime_state_id,
                version,
                status: RuntimeCheckpointCasStatus::Applied,
            })
        })
    }

    fn scope_index_path(&self, scope_id: &str) -> Result<PathBuf, ReactError> {
        let safe = safe_segment(scope_id)?;
        Ok(self.base.join("_scope_index").join(format!("{safe}.json")))
    }

    fn scope_owner_path(&self, scope_id: &str) -> Result<PathBuf, ReactError> {
        let safe = safe_segment(scope_id)?;
        Ok(self.base.join("_scope_owners").join(format!("{safe}.json")))
    }

    fn runtime_owner_path(&self, runtime_state_id: &str) -> Result<PathBuf, ReactError> {
        let safe = safe_segment(runtime_state_id)?;
        Ok(self
            .base
            .join("_runtime_owners")
            .join(format!("{safe}.json")))
    }

    fn shard(identity: &str) -> usize {
        let hash = identity.as_bytes().iter().fold(0_u64, |hash, byte| {
            hash.wrapping_mul(1099511628211)
                .wrapping_add(u64::from(*byte))
        });
        usize::try_from(hash % u64::try_from(RUNTIME_STATE_SHARDS).unwrap_or(1)).unwrap_or(0)
    }

    fn lock_scope(&self, scope_id: &str) -> crate::error::Result<std::sync::MutexGuard<'_, ()>> {
        self.authority
            .scope_shards
            .get(Self::shard(scope_id))
            .ok_or_else(|| Self::to_react_err("scope shard index is out of bounds"))?
            .lock()
            .map_err(|error| Self::to_react_err(format!("scope shard poisoned: {error}")))
    }

    fn lock_runtime(
        &self,
        runtime_state_id: &str,
    ) -> crate::error::Result<std::sync::MutexGuard<'_, ()>> {
        self.authority
            .shards
            .get(Self::shard(runtime_state_id))
            .ok_or_else(|| Self::to_react_err("runtime shard index is out of bounds"))?
            .lock()
            .map_err(|error| Self::to_react_err(format!("runtime shard poisoned: {error}")))
    }

    fn lock_all_runtime_shards(&self) -> crate::error::Result<Vec<std::sync::MutexGuard<'_, ()>>> {
        let mut guards = Vec::with_capacity(RUNTIME_STATE_SHARDS);
        for shard in &self.authority.shards {
            guards.push(
                shard.lock().map_err(|error| {
                    Self::to_react_err(format!("runtime shard poisoned: {error}"))
                })?,
            );
        }
        Ok(guards)
    }

    fn to_react_err(e: impl std::fmt::Display) -> ReactError {
        echo_core::error::RuntimeStateError::Io(format!("FileRuntimeStateStore: {e}")).into()
    }

    fn invalid_state(message: impl Into<String>) -> ReactError {
        echo_core::error::RuntimeStateError::SerializationError(message.into()).into()
    }

    fn managed_state_error(message: impl Into<String>) -> ReactError {
        echo_core::error::RuntimeStateError::ManagedStateRequiresCas(message.into()).into()
    }

    fn revision_exhausted(message: impl Into<String>) -> ReactError {
        echo_core::error::RuntimeStateError::RevisionExhausted(message.into()).into()
    }

    fn with_call_context(&self, context: crate::memory::PersistenceCallContext) -> Self {
        let mut store = self.clone();
        store.call_context = Some(context);
        store
    }

    fn ensure_call_deadline(
        context: crate::memory::PersistenceCallContext,
        operation: &str,
    ) -> crate::error::Result<()> {
        context.ensure_not_expired().map_err(|error| match error {
            echo_core::error::MemoryError::DeadlineExceeded(_) => {
                echo_core::error::RuntimeStateError::DeadlineExceeded(operation.to_string()).into()
            }
            other => Self::invalid_state(format!(
                "invalid persistence deadline for {operation}: {other}"
            )),
        })
    }

    fn ensure_active_deadline(&self, operation: &str) -> crate::error::Result<()> {
        self.call_context.map_or(Ok(()), |context| {
            Self::ensure_call_deadline(context, operation)
        })
    }

    fn next_revision(current: u64, identity: &str) -> crate::error::Result<u64> {
        current
            .checked_add(1)
            .ok_or_else(|| Self::revision_exhausted(identity.to_string()))
    }

    fn checkpoint_digest(checkpoint: &AgentCheckpoint) -> crate::error::Result<String> {
        let encoded = canonical_json_bytes(checkpoint).map_err(|error| {
            echo_core::error::RuntimeStateError::SerializationError(format!(
                "failed to encode checkpoint identity: {error}"
            ))
        })?;
        Ok(format!("{:x}", Sha256::digest(encoded)))
    }

    fn serialized_eq<T: Serialize>(left: &T, right: &T) -> crate::error::Result<bool> {
        let left = canonical_json_bytes(left).map_err(|error| {
            Self::invalid_state(format!("failed to serialize runtime payload: {error}"))
        })?;
        let right = canonical_json_bytes(right).map_err(|error| {
            Self::invalid_state(format!("failed to serialize runtime payload: {error}"))
        })?;
        Ok(left == right)
    }

    fn validate_unmanaged_checkpoint(checkpoint: &AgentCheckpoint) -> crate::error::Result<()> {
        let payload = checkpoint.restore_managed_runtime_payload()?;
        if payload.pending_transcript_projection.is_some() {
            return Err(Self::managed_state_error(
                "pending checkpoint payload requires compare-and-save",
            ));
        }
        Ok(())
    }

    /// Validate one owner record.
    ///
    /// `restored` is the already decoded checkpoint payload of `owner` when the
    /// caller produced it in this operation; passing it avoids decoding the same
    /// multi-megabyte payload a second time. Every check stays identical.
    fn validate_runtime_owner_payload_with(
        owner: &RuntimeStateOwner,
        restored: Option<&super::ManagedAgentCheckpointPayload>,
    ) -> crate::error::Result<()> {
        if owner.version != RUNTIME_STATE_RECORD_VERSION {
            return Err(Self::invalid_state(
                "unsupported current runtime owner record version",
            ));
        }
        // Decode at most once per record: every arm below only needs the
        // pending projection plus the projection cursor. Retired records must
        // not carry a checkpoint at all, so they never reach a decode.
        let decoded = match restored {
            Some(_) => None,
            None => match owner.checkpoint.as_ref() {
                Some(checkpoint)
                    if !matches!(owner.state_version, RuntimeStateVersion::Retired { .. }) =>
                {
                    Some(checkpoint.restore_managed_runtime_payload()?)
                }
                _ => None,
            },
        };
        let payload = restored.or(decoded);
        match &owner.state_version {
            RuntimeStateVersion::Unmanaged { digest } => {
                if owner.scope_revision != 0
                    || owner.conversation_epoch.is_some()
                    || owner.scope_lifecycle != RuntimeScopeLifecycle::Active
                    || owner.cas_expected_state_version.is_some()
                    || owner.cas_expected_scope_revision != 0
                    || owner.transcript_ack_proof.is_some()
                    || digest.len() != 64
                    || !digest
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                {
                    return Err(Self::invalid_state(
                        "unmanaged runtime state has invalid explicit metadata",
                    ));
                }
                if let Some(checkpoint) = owner.checkpoint.as_ref() {
                    if Self::checkpoint_digest(checkpoint)? != *digest {
                        return Err(Self::invalid_state(
                            "unmanaged runtime checkpoint digest mismatch",
                        ));
                    }
                    if payload
                        .is_some_and(|payload| payload.pending_transcript_projection.is_some())
                    {
                        return Err(Self::managed_state_error(
                            "pending checkpoint payload requires compare-and-save",
                        ));
                    }
                }
            }
            RuntimeStateVersion::Managed { revision } => {
                if *revision == 0 || owner.scope_revision == 0 {
                    return Err(Self::invalid_state(
                        "managed runtime state lacks current revision metadata",
                    ));
                }
                owner.checkpoint.as_ref().ok_or_else(|| {
                    Self::invalid_state(format!(
                        "managed runtime state {} lost its checkpoint",
                        owner.runtime_state_id
                    ))
                })?;
                if payload
                    .and_then(|payload| payload.pending_transcript_projection.as_ref())
                    .is_some_and(|pending| pending.base_runtime_revision != *revision)
                {
                    return Err(Self::invalid_state(
                        "pending transcript base revision does not match managed state",
                    ));
                }
            }
            RuntimeStateVersion::Retired { revision, .. } => {
                if *revision == 0 || owner.scope_revision == 0 {
                    return Err(Self::invalid_state(
                        "retired runtime state lacks current revision metadata",
                    ));
                }
                if owner.checkpoint.is_some() || owner.transcript_ack_proof.is_some() {
                    return Err(Self::invalid_state(
                        "retired runtime state retained checkpoint or acknowledgement proof",
                    ));
                }
            }
            RuntimeStateVersion::Absent => {
                return Err(Self::invalid_state(
                    "runtime state persisted an absent version",
                ));
            }
        }
        if let Some(proof) = owner.transcript_ack_proof.as_ref() {
            owner.checkpoint.as_ref().ok_or_else(|| {
                Self::invalid_state("acknowledged runtime state is missing checkpoint")
            })?;
            let payload_known = payload.ok_or_else(|| {
                Self::invalid_state("acknowledged runtime state lost its checkpoint payload")
            })?;
            if proof.payload_digest.len() != 64
                || !proof
                    .payload_digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                || proof.operation_id
                    != format!("transcript-projection-v2:{}", proof.payload_digest)
                || !matches!(owner.state_version, RuntimeStateVersion::Managed { .. })
                || payload_known.pending_transcript_projection.is_some()
                || payload_known.transcript_projection.is_none()
            {
                return Err(Self::invalid_state(
                    "runtime transcript acknowledgement proof is corrupt",
                ));
            }
        }
        Ok(())
    }

    fn owner_state_version(owner: &RuntimeStateOwner) -> crate::error::Result<RuntimeStateVersion> {
        Ok(owner.state_version.clone())
    }

    fn state_revision(version: &RuntimeStateVersion) -> u64 {
        match version {
            RuntimeStateVersion::Absent => 0,
            RuntimeStateVersion::Unmanaged { .. } => 0,
            RuntimeStateVersion::Managed { revision }
            | RuntimeStateVersion::Retired { revision, .. } => *revision,
        }
    }

    fn state_matches_expected(
        current: Option<&RuntimeStateVersion>,
        expected: &RuntimeStateExpectedVersion,
    ) -> bool {
        match (current, expected) {
            (None, RuntimeStateExpectedVersion::Absent) => true,
            (
                Some(RuntimeStateVersion::Unmanaged { digest: current }),
                RuntimeStateExpectedVersion::Unmanaged { digest: expected },
            ) => current == expected,
            (
                Some(RuntimeStateVersion::Managed { revision: current }),
                RuntimeStateExpectedVersion::Managed { revision: expected },
            ) => current == expected,
            _ => false,
        }
    }

    fn epoch_is_valid(epoch: Option<u64>) -> bool {
        epoch.is_none_or(|epoch| (1..=MAX_CONVERSATION_EPOCH).contains(&epoch))
    }

    /// Validate one CAS request and return its decoded payload so the same
    /// decode can be reused by the transition check and the owner write.
    fn validate_checkpoint_cas_request(
        request: &RuntimeCheckpointCasRequest,
    ) -> crate::error::Result<super::ManagedAgentCheckpointPayload> {
        let _safe_scope = safe_segment(&request.scope_id)?;
        let _safe_runtime = safe_segment(&request.runtime_state_id)?;
        if request.checkpoint.conversation_id != request.runtime_state_id {
            return Err(Self::invalid_state(
                "checkpoint identity does not match CAS runtime identity",
            ));
        }
        if !Self::epoch_is_valid(request.conversation_epoch) {
            return Err(Self::invalid_state(
                "conversation epoch is outside the supported range",
            ));
        }
        if let Some(import) = request.managed_import.as_ref() {
            import.validate_for(request)?;
        }
        let payload = request.checkpoint.restore_managed_runtime_payload()?;
        if let Some(pending) = payload.pending_transcript_projection.as_ref()
            && (pending.batch.conversation_id != request.scope_id
                || Some(pending.batch.conversation_epoch) != request.conversation_epoch
                || payload.transcript_projection.as_ref() != Some(&pending.cursor_before))
        {
            return Err(Self::invalid_state(
                "pending transcript projection does not match CAS scope, epoch, and cursor",
            ));
        }
        Ok(payload.clone())
    }

    fn validate_pending_transition(
        owner: Option<&RuntimeStateOwner>,
        checkpoint: &AgentCheckpoint,
        next: &super::ManagedAgentCheckpointPayload,
        current: Option<&super::ManagedAgentCheckpointPayload>,
    ) -> crate::error::Result<()> {
        let current_revision = owner
            .map(|owner| Self::state_revision(&owner.state_version))
            .unwrap_or(0);
        let resulting_revision =
            Self::next_revision(current_revision, &checkpoint.conversation_id)?;
        if let (Some(owner), Some(current_pending)) = (
            owner,
            current
                .as_ref()
                .and_then(|payload| payload.pending_transcript_projection.as_ref()),
        ) && current_pending.base_runtime_revision != Self::state_revision(&owner.state_version)
        {
            return Err(Self::invalid_state(
                "current pending transcript revision does not match runtime authority",
            ));
        }
        // Comparing ~4 MB message vectors costs two full serializations, and the
        // result is only consumed by the pending→pending arm. Compute it only
        // when that arm can be reached; every other arm keeps the same outcome.
        let messages_match = if current
            .as_ref()
            .and_then(|payload| payload.pending_transcript_projection.as_ref())
            .is_some()
            && next.pending_transcript_projection.is_some()
        {
            match current.as_ref() {
                Some(current) => Self::serialized_eq(&current.messages, &next.messages)?,
                None => true,
            }
        } else {
            true
        };
        match (
            current
                .as_ref()
                .and_then(|payload| payload.pending_transcript_projection.as_ref()),
            next.pending_transcript_projection.as_ref(),
        ) {
            (None, None) => Ok(()),
            (None, Some(next_pending))
                if next_pending.base_runtime_revision == resulting_revision =>
            {
                Ok(())
            }
            (None, Some(_)) => Err(Self::invalid_state(
                "new pending transcript revision does not match resulting runtime revision",
            )),
            (Some(_), None) => Err(Self::managed_state_error(
                "pending transcript projection requires proof-carrying acknowledgement",
            )),
            (Some(current_pending), Some(next_pending))
                if current_pending.batch == next_pending.batch
                    && current_pending.cursor_before == next_pending.cursor_before
                    && current_pending.cursor_after == next_pending.cursor_after
                    && next_pending.base_runtime_revision == resulting_revision
                    && current_pending.prepared_at == next_pending.prepared_at
                    && Self::valid_pending_attempt_transition(current_pending, next_pending)
                    && messages_match
                    && owner.is_some_and(|owner| {
                        owner.checkpoint.as_ref().is_some_and(|current_checkpoint| {
                            current_checkpoint.active_skills == checkpoint.active_skills
                                && current_checkpoint.blocked_reason == checkpoint.blocked_reason
                                && current_checkpoint.working_dir == checkpoint.working_dir
                        })
                    })
                    && current.as_ref().is_some_and(|current| {
                        current.transcript_projection == next.transcript_projection
                    }) =>
            {
                Ok(())
            }
            (Some(_), Some(_)) => Err(Self::managed_state_error(
                "pending transcript projection identity is immutable until acknowledgement",
            )),
        }
    }

    fn valid_pending_attempt_transition(
        current: &super::PendingTranscriptProjection,
        next: &super::PendingTranscriptProjection,
    ) -> bool {
        let next_has_failure = next.last_attempt_class.is_some()
            && next
                .last_error
                .as_deref()
                .is_some_and(|error| !error.trim().is_empty());
        let same_attempt_failure = next.attempt == current.attempt
            && current.last_attempt_class.is_none()
            && current.last_error.is_none()
            && next_has_failure;
        let retry_dispatch = current
            .attempt
            .checked_add(1)
            .is_some_and(|attempt| next.attempt == attempt)
            && next.last_attempt_class.is_none()
            && next.last_error.is_none()
            && current
                .last_attempt_class
                .as_ref()
                .is_none_or(Self::retryable_attempt_class);
        same_attempt_failure || retry_dispatch
    }

    fn retryable_attempt_class(class: &super::TranscriptProjectionAttemptClass) -> bool {
        matches!(
            class,
            super::TranscriptProjectionAttemptClass::OutcomeUnknown
                | super::TranscriptProjectionAttemptClass::TransientNoCommit
                | super::TranscriptProjectionAttemptClass::RevisionConflict
                | super::TranscriptProjectionAttemptClass::DeadlineExceeded
        )
    }

    /// Validate one transcript acknowledgement against the current pending
    /// projection.
    ///
    /// Both checkpoints were decoded once by the caller for this operation and
    /// are passed in: this check only compares values, so it must not decode a
    /// multi-megabyte payload a second time. Every identity, cursor and
    /// preservation check stays identical.
    fn validate_transcript_ack(
        owner: &RuntimeStateOwner,
        request: &RuntimeTranscriptAckRequest,
        current: &super::ManagedAgentCheckpointPayload,
        acknowledged: &super::ManagedAgentCheckpointPayload,
    ) -> crate::error::Result<()> {
        let checkpoint = owner.checkpoint.as_ref().ok_or_else(|| {
            Self::invalid_state(format!(
                "managed runtime state {} lost its checkpoint",
                owner.runtime_state_id
            ))
        })?;
        let pending = current
            .pending_transcript_projection
            .as_ref()
            .ok_or_else(|| {
                Self::managed_state_error(
                    "runtime transcript acknowledgement has no current pending projection",
                )
            })?;
        let current_revision = Self::state_revision(&owner.state_version);
        if pending.base_runtime_revision != current_revision {
            return Err(Self::invalid_state(
                "current pending transcript revision does not match runtime authority",
            ));
        }
        let messages_match = Self::serialized_eq(&acknowledged.messages, &current.messages)?;
        if pending.batch.operation_id != request.projection_receipt.operation_id
            || pending.batch.payload_digest != request.projection_receipt.payload_digest
            || pending.batch.conversation_id != request.scope_id
            || pending.batch.generation_id != request.runtime_state_id
            || pending.batch.conversation_epoch != request.conversation_epoch
            || acknowledged.transcript_projection.as_ref() != Some(&pending.cursor_after)
            || !messages_match
            || request.checkpoint.active_skills != checkpoint.active_skills
            || request.checkpoint.blocked_reason != checkpoint.blocked_reason
            || request.checkpoint.working_dir != checkpoint.working_dir
        {
            return Err(Self::managed_state_error(
                "runtime transcript acknowledgement does not match current pending projection",
            ));
        }
        Ok(())
    }

    fn is_direct_cas_replay(
        owner: &RuntimeStateOwner,
        request: &RuntimeCheckpointCasRequest,
    ) -> crate::error::Result<bool> {
        Ok(
            matches!(owner.state_version, RuntimeStateVersion::Managed { .. })
                && owner.cas_expected_state_version.as_ref()
                    == Some(&request.expected_state_version)
                && owner.cas_expected_scope_revision == request.expected_scope_revision
                && request.expected_scope_revision.checked_add(1) == Some(owner.scope_revision)
                && Self::checkpoint_is_current(owner, &request.checkpoint)?,
        )
    }

    fn is_direct_retirement_replay(
        owner: &RuntimeStateOwner,
        request: &RuntimeGenerationRetireRequest,
    ) -> bool {
        matches!(
            &owner.state_version,
            RuntimeStateVersion::Retired { operation_id, .. }
                if operation_id == &request.operation_id
        ) && owner.cas_expected_state_version.as_ref() == Some(&request.expected_state_version)
            && owner.cas_expected_scope_revision == request.expected_scope_revision
            && request.expected_scope_revision.checked_add(1) == Some(owner.scope_revision)
    }

    #[cfg(test)]
    fn save_checkpoint_sync(&self, checkpoint: &AgentCheckpoint) -> crate::error::Result<()> {
        self.write_runtime_owner_sync(&RuntimeStateOwner {
            version: RUNTIME_STATE_RECORD_VERSION,
            runtime_state_id: checkpoint.conversation_id.clone(),
            scope_id: checkpoint.conversation_id.clone(),
            phase: RuntimeStatePhase::Active,
            checkpoint: Some(checkpoint.clone()),
            state_version: RuntimeStateVersion::Unmanaged {
                digest: Self::checkpoint_digest(checkpoint)?,
            },
            conversation_epoch: None,
            scope_revision: 0,
            scope_lifecycle: RuntimeScopeLifecycle::Active,
            cas_expected_state_version: None,
            cas_expected_scope_revision: 0,
            transcript_ack_proof: None,
        })
    }

    fn write_scope_index_sync(&self, index: &RuntimeStateScopeIndex) -> crate::error::Result<()> {
        let path = self.scope_index_path(&index.scope_id)?;
        if index.runtime_state_ids.is_empty() {
            return remove_file_durable(&path)
                .map(|_removed| ())
                .map_err(Self::to_react_err);
        }
        let parent = path
            .parent()
            .ok_or_else(|| Self::invalid_state("runtime state scope index has no parent"))?;
        create_dir_all_durable(parent).map_err(Self::to_react_err)?;
        let raw = serde_json::to_vec_pretty(index)
            .map_err(|error| Self::invalid_state(format!("serialize scope index: {error}")))?;
        echo_core::utils::fs::atomic_write(&path, &raw).map_err(Self::to_react_err)
    }

    fn read_scope_owner_sync(
        &self,
        scope_id: &str,
    ) -> crate::error::Result<Option<RuntimeScopeOwner>> {
        let path = self.scope_owner_path(scope_id)?;
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Self::to_react_err(error)),
        };
        let owner: RuntimeScopeOwner = serde_json::from_str(&raw)
            .map_err(|error| Self::invalid_state(format!("parse {}: {error}", path.display())))?;
        if owner.version != RUNTIME_SCOPE_RECORD_VERSION || owner.authority.scope_id != scope_id {
            return Err(Self::invalid_state(format!(
                "runtime scope owner identity mismatch at {}",
                path.display()
            )));
        }
        if owner.authority.revision == 0 {
            return Err(Self::invalid_state(format!(
                "managed runtime scope has zero revision at {}",
                path.display()
            )));
        }
        if !Self::epoch_is_valid(owner.authority.conversation_epoch) {
            return Err(Self::invalid_state(format!(
                "runtime scope has an invalid conversation epoch at {}",
                path.display()
            )));
        }
        Self::validate_scope_owner(&owner)?;
        self.validate_retirement_tombstones_sync(&owner)?;
        Ok(Some(owner))
    }

    fn write_scope_owner_sync(&self, owner: &RuntimeScopeOwner) -> crate::error::Result<()> {
        let written: crate::error::Result<()> = (|| {
            Self::validate_scope_owner(owner)?;
            self.validate_retirement_tombstones_sync(owner)?;
            let path = self.scope_owner_path(&owner.authority.scope_id)?;
            let parent = path.parent().ok_or_else(|| {
                Self::invalid_state("runtime scope owner path has no parent directory")
            })?;
            create_dir_all_durable(parent).map_err(Self::to_react_err)?;
            let raw = serde_json::to_vec_pretty(owner).map_err(|error| {
                Self::invalid_state(format!("serialize runtime scope: {error}"))
            })?;
            echo_core::utils::fs::atomic_write(&path, &raw).map_err(Self::to_react_err)
        })();
        match written {
            Ok(()) => {
                self.warm_directory_absorb_scope_owner(owner);
                Ok(())
            }
            Err(error) => {
                // scope owner 是聚合权威来源：写入结果无法确认时整个 scope 失效。
                self.warm_directory_invalidate_scope(&owner.authority.scope_id);
                Err(error)
            }
        }
    }

    fn validate_scope_owner(owner: &RuntimeScopeOwner) -> crate::error::Result<()> {
        match (owner.authority.lifecycle, owner.current_retirement.as_ref()) {
            (RuntimeScopeLifecycle::Retiring, Some(manifest)) => {
                if owner.authority.conversation_epoch != Some(manifest.expected_conversation_epoch)
                {
                    return Err(Self::invalid_state(
                        "retiring runtime scope manifest epoch does not match its authority",
                    ));
                }
                manifest.validate(&owner.authority.scope_id)?;
            }
            (RuntimeScopeLifecycle::Retiring, None) => {
                return Err(Self::invalid_state(
                    "retiring runtime scope is missing its manifest",
                ));
            }
            (RuntimeScopeLifecycle::Active | RuntimeScopeLifecycle::Tombstoned, Some(_)) => {
                return Err(Self::invalid_state(
                    "non-retiring runtime scope must not retain a retirement manifest",
                ));
            }
            (RuntimeScopeLifecycle::Active | RuntimeScopeLifecycle::Tombstoned, None) => {}
        }
        for receipt in &owner.completed_retirements {
            if receipt.scope.scope_id != owner.authority.scope_id {
                return Err(Self::invalid_state(
                    "completed retirement receipt belongs to a different scope",
                ));
            }
            if receipt.status != ScopeRetirementStatus::Completed
                || receipt.scope.lifecycle != RuntimeScopeLifecycle::Tombstoned
                || receipt.scope.conversation_epoch
                    != Some(receipt.manifest.expected_conversation_epoch)
            {
                return Err(Self::invalid_state(
                    "completed retirement history contains a non-completed receipt",
                ));
            }
            receipt.validate()?;
        }
        Ok(())
    }

    fn validate_retirement_tombstones_sync(
        &self,
        owner: &RuntimeScopeOwner,
    ) -> crate::error::Result<()> {
        let manifests = owner.current_retirement.iter().chain(
            owner
                .completed_retirements
                .iter()
                .map(|receipt| &receipt.manifest),
        );
        for manifest in manifests {
            for item in manifest
                .items
                .iter()
                .filter(|item| item.status == ScopeRetirementItemStatus::DroppedByDelete)
            {
                let runtime = self
                    .read_runtime_owner_sync(&item.runtime_state_id)?
                    .ok_or_else(|| {
                        Self::invalid_state(format!(
                            "dropped runtime state {} is missing its retirement tombstone",
                            item.runtime_state_id
                        ))
                    })?;
                if runtime.scope_id != owner.authority.scope_id
                    || runtime.phase != RuntimeStatePhase::Deleting
                    || !matches!(
                        &runtime.state_version,
                        RuntimeStateVersion::Retired { operation_id, .. }
                            if operation_id == &manifest.delete_operation_id
                    )
                {
                    return Err(Self::invalid_state(format!(
                        "dropped runtime state {} lacks the matching retirement tombstone",
                        item.runtime_state_id
                    )));
                }
            }
        }
        Ok(())
    }

    fn synthetic_scope_authority(
        scope_id: &str,
        owners: &[RuntimeStateOwner],
    ) -> Option<RuntimeScopeAuthority> {
        owners
            .iter()
            .filter(|owner| owner.scope_id == scope_id)
            .max_by_key(|owner| owner.scope_revision)
            .map(|owner| RuntimeScopeAuthority {
                scope_id: scope_id.to_string(),
                conversation_epoch: owner.conversation_epoch,
                revision: owner.scope_revision,
                lifecycle: owner.scope_lifecycle,
            })
    }

    fn reconcile_scope_owner_sync(
        &self,
        scope_id: &str,
    ) -> crate::error::Result<Option<RuntimeScopeOwner>> {
        let owners = self.runtime_records_sync()?;
        self.reconcile_scope_owner_from_records_sync(scope_id, &owners)
    }

    /// Reconcile one scope from an owner scan the caller already performed.
    ///
    /// A checkpoint CAS needs the same scan twice (reconcile, then the scope
    /// index projection). Sharing one scan keeps that operation at a single
    /// read and decode per owner while the recovery authority is unchanged: the
    /// scan still validates every record it returns, and `_scope_index` is still
    /// only rewritten from that scan, never trusted.
    fn reconcile_scope_owner_from_records_sync(
        &self,
        scope_id: &str,
        owners: &[RuntimeStateOwner],
    ) -> crate::error::Result<Option<RuntimeScopeOwner>> {
        let mut record = self.read_scope_owner_sync(scope_id)?;
        let Some(recovered) = Self::synthetic_scope_authority(scope_id, owners) else {
            return Ok(record);
        };
        if recovered.revision == 0 {
            return Ok(record);
        }
        match record.as_mut() {
            Some(record) if recovered.revision > record.authority.revision => {
                record.authority.revision = recovered.revision;
                record.authority.conversation_epoch = recovered.conversation_epoch;
                record.authority.lifecycle = recovered.lifecycle;
                if let Some(manifest) = record.current_retirement.as_mut()
                    && recovered.lifecycle == RuntimeScopeLifecycle::Retiring
                {
                    let delete_operation_id = manifest.delete_operation_id.clone();
                    for item in &mut manifest.items {
                        let dropped = owners.iter().any(|owner| {
                            owner.runtime_state_id == item.runtime_state_id
                                && matches!(
                                    &owner.state_version,
                                    RuntimeStateVersion::Retired { operation_id, .. }
                                        if operation_id == &delete_operation_id
                                )
                        });
                        if dropped {
                            item.status = ScopeRetirementItemStatus::DroppedByDelete;
                        }
                    }
                }
                self.write_scope_owner_sync(record)?;
            }
            None => {
                let recovered = RuntimeScopeOwner {
                    version: RUNTIME_SCOPE_RECORD_VERSION,
                    authority: recovered,
                    current_retirement: None,
                    completed_retirements: Vec::new(),
                };
                self.write_scope_owner_sync(&recovered)?;
                record = Some(recovered);
            }
            _ => {}
        }
        Ok(record)
    }

    fn read_runtime_owner_sync(
        &self,
        runtime_state_id: &str,
    ) -> crate::error::Result<Option<RuntimeStateOwner>> {
        Ok(self
            .read_runtime_owner_with_payload_sync(runtime_state_id)?
            .map(|record| record.owner))
    }

    fn read_runtime_owner_with_payload_sync(
        &self,
        runtime_state_id: &str,
    ) -> crate::error::Result<Option<DecodedRuntimeOwner>> {
        let path = self.runtime_owner_path(runtime_state_id)?;
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Self::to_react_err(error)),
        };
        let owner: RuntimeStateOwner = serde_json::from_str(&raw)
            .map_err(|error| Self::invalid_state(format!("parse {}: {error}", path.display())))?;
        if owner.runtime_state_id != runtime_state_id {
            return Err(Self::invalid_state(format!(
                "runtime state owner identity mismatch at {}",
                path.display()
            )));
        }
        Self::validate_loaded_runtime_owner_with_payload(owner, &path).map(Some)
    }

    /// Validate one already-decoded owner record.
    ///
    /// Splitting decode from validation is what keeps a directory scan to one
    /// read and one decode per record: the scan previously re-read and re-parsed
    /// every file it had just decoded. The checks themselves are unchanged, so
    /// every record a caller may act on is still fully validated.
    fn validate_loaded_runtime_owner_with_payload(
        owner: RuntimeStateOwner,
        path: &std::path::Path,
    ) -> crate::error::Result<DecodedRuntimeOwner> {
        if owner.version != RUNTIME_STATE_RECORD_VERSION {
            return Err(Self::invalid_state(format!(
                "unsupported runtime state owner record version at {}",
                path.display()
            )));
        }
        let _safe = safe_segment(&owner.scope_id)?;
        if !Self::epoch_is_valid(owner.conversation_epoch) {
            return Err(Self::invalid_state(format!(
                "runtime state has an invalid conversation epoch at {}",
                path.display()
            )));
        }
        let payload = owner
            .checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.restore_managed_runtime_payload().cloned())
            .transpose()?;
        match owner.phase {
            RuntimeStatePhase::Active => {
                if owner
                    .checkpoint
                    .as_ref()
                    .is_none_or(|checkpoint| checkpoint.conversation_id != owner.runtime_state_id)
                {
                    return Err(Self::invalid_state(format!(
                        "active runtime state record is missing checkpoint at {}",
                        path.display()
                    )));
                }
            }
            RuntimeStatePhase::Deleting => {
                if owner.checkpoint.is_some() {
                    return Err(Self::invalid_state(format!(
                        "deleting runtime state record retained checkpoint at {}",
                        path.display()
                    )));
                }
                if !matches!(
                    owner.state_version,
                    RuntimeStateVersion::Retired { .. } | RuntimeStateVersion::Unmanaged { .. }
                ) {
                    return Err(Self::invalid_state(format!(
                        "managed deleting runtime state is missing a retirement tombstone at {}",
                        path.display()
                    )));
                }
            }
        }
        Self::validate_runtime_owner_payload_with(&owner, payload.as_ref())?;
        Ok(DecodedRuntimeOwner { owner, payload })
    }

    /// 当前Unmanaged清除崩溃切点；模式显式存在，不从旧version推断删除许可。
    fn read_live_runtime_owner_sync(
        &self,
        runtime_state_id: &str,
    ) -> crate::error::Result<Option<RuntimeStateOwner>> {
        Ok(self
            .read_live_runtime_owner_with_payload_sync(runtime_state_id, None)?
            .map(|record| record.owner))
    }

    fn read_live_runtime_owner_with_payload_sync(
        &self,
        runtime_state_id: &str,
        recovered: Option<DecodedRuntimeOwner>,
    ) -> crate::error::Result<Option<DecodedRuntimeOwner>> {
        let record = match recovered {
            Some(record) => Some(record),
            None => self.read_runtime_owner_with_payload_sync(runtime_state_id)?,
        };
        if record.is_none()
            && self
                .lock_warm_directory()
                .runtimes
                .contains_key(runtime_state_id)
        {
            self.warm_directory_invalidate_runtime(runtime_state_id);
        }
        if record.as_ref().is_some_and(|record| {
            matches!(
                record.owner.state_version,
                RuntimeStateVersion::Unmanaged { .. }
            ) && record.owner.phase == RuntimeStatePhase::Deleting
        }) {
            let _removed = self.remove_runtime_record_sync(runtime_state_id)?;
            return Ok(None);
        }
        Ok(record)
    }

    fn write_runtime_owner_sync(&self, owner: &RuntimeStateOwner) -> crate::error::Result<()> {
        self.write_runtime_owner_with_payload_sync(owner, None)
    }

    /// Write one owner record, reusing an already decoded payload when the
    /// caller validated it earlier in the same operation.
    fn write_runtime_owner_with_payload_sync(
        &self,
        owner: &RuntimeStateOwner,
        payload: Option<&super::ManagedAgentCheckpointPayload>,
    ) -> crate::error::Result<()> {
        let written: crate::error::Result<()> = (|| {
            Self::validate_runtime_owner_payload_with(owner, payload)?;
            let _safe_scope = safe_segment(&owner.scope_id)?;
            let path = self.runtime_owner_path(&owner.runtime_state_id)?;
            let parent = path
                .parent()
                .ok_or_else(|| Self::invalid_state("runtime state owner path has no parent"))?;
            create_dir_all_durable(parent).map_err(Self::to_react_err)?;
            let serialize = self
                .call_context
                .map(|context| super::PersistenceStage::new(context, "owner_serialize"));
            let raw = serde_json::to_vec_pretty(owner).map_err(|error| {
                Self::invalid_state(format!("serialize runtime owner: {error}"))
            })?;
            drop(serialize);
            let _write = self
                .call_context
                .map(|context| super::PersistenceStage::new(context, "owner_atomic_write"));
            echo_core::utils::fs::atomic_write(&path, &raw).map_err(Self::to_react_err)
        })();
        match written {
            Ok(()) => {
                // 正文已落盘并校验通过：目录只需吸收定位与聚合，不保存正文。
                self.warm_directory_absorb_owner(owner);
                Ok(())
            }
            Err(error) => {
                // 写入/校验失败意味着落盘结果无法确认（可能已 rename），
                // 该 scope 的目录信息不可再信，下一次操作回退权威扫描。
                self.warm_directory_invalidate_scope(&owner.scope_id);
                Err(error)
            }
        }
    }

    fn mark_runtime_deleting_sync(
        &self,
        scope_id: &str,
        runtime_state_id: &str,
    ) -> crate::error::Result<bool> {
        let marked = self.mark_runtime_deleting_inner_sync(scope_id, runtime_state_id);
        match &marked {
            // 已发生写入：由 owner 写入点吸收进目录。
            Ok(true) => {}
            // 没有写入（runtime 不存在）或结果无法确认：该 scope 的目录不可信。
            Ok(false) | Err(_) => self.warm_directory_invalidate_scope(scope_id),
        }
        marked
    }

    fn mark_runtime_deleting_inner_sync(
        &self,
        scope_id: &str,
        runtime_state_id: &str,
    ) -> crate::error::Result<bool> {
        let Some(owner) = self.read_runtime_owner_sync(runtime_state_id)? else {
            return Ok(false);
        };
        if owner.scope_id != scope_id {
            return Err(Self::invalid_state(format!(
                "runtime state {runtime_state_id} belongs to scope {}, not {scope_id}",
                owner.scope_id
            )));
        }
        if owner.phase == RuntimeStatePhase::Active {
            self.write_runtime_owner_sync(&RuntimeStateOwner {
                version: owner.version,
                runtime_state_id: runtime_state_id.to_string(),
                scope_id: scope_id.to_string(),
                phase: RuntimeStatePhase::Deleting,
                checkpoint: None,
                state_version: owner.state_version,
                conversation_epoch: owner.conversation_epoch,
                scope_revision: owner.scope_revision,
                scope_lifecycle: owner.scope_lifecycle,
                cas_expected_state_version: owner.cas_expected_state_version,
                cas_expected_scope_revision: owner.cas_expected_scope_revision,
                transcript_ack_proof: owner.transcript_ack_proof,
            })?;
        }
        Ok(true)
    }

    fn remove_runtime_record_sync(&self, runtime_state_id: &str) -> crate::error::Result<bool> {
        let removed = self
            .runtime_owner_path(runtime_state_id)
            .and_then(|path| remove_file_durable(&path).map_err(Self::to_react_err));
        // 删除成功、文件本就不存在（Ok(false)）与报错都让该 runtime 的目录
        // 信息失效：结果无法确认时下一次操作回退权威扫描重建。
        self.warm_directory_invalidate_runtime(runtime_state_id);
        removed
    }

    fn runtime_records_sync(&self) -> crate::error::Result<Vec<RuntimeStateOwner>> {
        Ok(self
            .runtime_records_with_payload_sync(None)?
            .into_iter()
            .map(|record| record.owner)
            .collect())
    }

    fn runtime_records_with_payload_sync(
        &self,
        retain_payload_for: Option<&str>,
    ) -> crate::error::Result<Vec<DecodedRuntimeOwner>> {
        #[cfg(test)]
        self.runtime_scans
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // 扫描不持目录锁；只有原准入层的独占冷恢复会发布完整目录。
        let _scan = self
            .call_context
            .map(|context| super::PersistenceStage::new(context, "owner_scan"));
        #[cfg(test)]
        if let Some(hook) = self.scan_hook.as_ref() {
            hook();
        }
        let root = self.base.join("_runtime_owners");
        let mut records = Vec::new();
        for entry in std::fs::read_dir(&root).map_err(Self::to_react_err)? {
            let entry = entry.map_err(Self::to_react_err)?;
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let read = self
                .call_context
                .map(|context| super::PersistenceStage::new(context, "owner_read"));
            let raw = std::fs::read_to_string(&path).map_err(Self::to_react_err)?;
            drop(read);
            let decode = self
                .call_context
                .map(|context| super::PersistenceStage::new(context, "owner_decode"));
            let record: RuntimeStateOwner = serde_json::from_str(&raw).map_err(|error| {
                Self::invalid_state(format!("parse {}: {error}", path.display()))
            })?;
            drop(decode);
            if self.runtime_owner_path(&record.runtime_state_id)? != path {
                return Err(Self::invalid_state(format!(
                    "runtime state record filename does not match identity: {}",
                    path.display()
                )));
            }
            // Validate the decoded record instead of re-reading the file it came
            // from: one read and one decode per owner per scan.
            let validation = self
                .call_context
                .map(|context| super::PersistenceStage::new(context, "owner_payload_validate"));
            let mut validated = Self::validate_loaded_runtime_owner_with_payload(record, &path)?;
            drop(validation);
            if matches!(
                validated.owner.state_version,
                RuntimeStateVersion::Unmanaged { .. }
            ) && validated.owner.phase == RuntimeStatePhase::Deleting
            {
                continue;
            }
            // 非目标正文校验后立即释放；恢复集合只保留原 owner/raw checkpoint。
            // 只有同次冷操作的目标保留解析结果，避免叠加全库 decoded messages。
            if retain_payload_for != Some(validated.owner.runtime_state_id.as_str()) {
                validated.payload = None;
            }
            records.push(validated);
        }
        records.sort_by(|left, right| {
            left.owner
                .runtime_state_id
                .cmp(&right.owner.runtime_state_id)
        });
        tracing::debug!(
            owner_reads = records.len(),
            owner_decodes = records.len(),
            "runtime owner scan validated"
        );
        Ok(records)
    }

    fn scope_runtime_state_ids(scope_id: &str, records: &[RuntimeStateOwner]) -> Vec<String> {
        records
            .iter()
            .filter(|record| record.scope_id == scope_id)
            .map(|record| record.runtime_state_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn reconcile_scope_index_sync(
        &self,
        scope_id: &str,
        records: &[RuntimeStateOwner],
    ) -> crate::error::Result<()> {
        let runtime_state_ids = Self::scope_runtime_state_ids(scope_id, records);
        self.write_scope_index_sync(&RuntimeStateScopeIndex {
            version: SCOPE_INDEX_VERSION,
            scope_id: scope_id.to_string(),
            runtime_state_ids: runtime_state_ids.into_iter().collect(),
        })
    }

    fn repair_scope_index_best_effort(&self, scope_id: &str) {
        self.repair_scope_index_with_records_best_effort(scope_id, None);
    }

    /// Rewrite the scope index from `records` when the caller already has a
    /// scan that still reflects the on-disk identity set; otherwise scan.
    fn repair_scope_index_with_records_best_effort(
        &self,
        scope_id: &str,
        records: Option<&[RuntimeStateOwner]>,
    ) {
        let repaired = match records {
            Some(records) => self.reconcile_scope_index_sync(scope_id, records),
            None => self
                .runtime_records_sync()
                .and_then(|records| self.reconcile_scope_index_sync(scope_id, &records)),
        };
        if let Err(error) = repaired {
            tracing::warn!(
                %scope_id,
                %error,
                "runtime scope projection repair failed; owner records remain authoritative"
            );
        }
    }

    fn authority_or_unmanaged(
        scope_id: &str,
        record: Option<&RuntimeScopeOwner>,
        owners: &[RuntimeStateOwner],
    ) -> RuntimeScopeAuthority {
        record
            .map(|record| record.authority.clone())
            .or_else(|| Self::synthetic_scope_authority(scope_id, owners))
            .unwrap_or(RuntimeScopeAuthority {
                scope_id: scope_id.to_string(),
                conversation_epoch: None,
                revision: 0,
                lifecycle: RuntimeScopeLifecycle::Active,
            })
    }

    /// Scope authority for an operation that already holds its target owner.
    ///
    /// The caller validated that owner in this operation, so the synthetic
    /// fallback is derived from it instead of cloning the owner into a
    /// one-element slice. The record, when present, still wins exactly as in
    /// [`Self::authority_or_unmanaged`].
    fn authority_or_unmanaged_owner(
        scope_id: &str,
        record: Option<&RuntimeScopeOwner>,
        owner: Option<&RuntimeStateOwner>,
    ) -> RuntimeScopeAuthority {
        record
            .map(|record| record.authority.clone())
            .or_else(|| {
                owner.map(|owner| RuntimeScopeAuthority {
                    scope_id: scope_id.to_string(),
                    conversation_epoch: owner.conversation_epoch,
                    revision: owner.scope_revision,
                    lifecycle: owner.scope_lifecycle,
                })
            })
            .unwrap_or(RuntimeScopeAuthority {
                scope_id: scope_id.to_string(),
                conversation_epoch: None,
                revision: 0,
                lifecycle: RuntimeScopeLifecycle::Active,
            })
    }

    /// Validate one transcript acknowledgement request and return its decoded
    /// payload so one decode feeds the transition check and the owner write.
    ///
    /// The checks match [`RuntimeTranscriptAckRequest::validate`]; this variant
    /// exists only to keep the decoded payload instead of discarding it.
    fn validate_transcript_ack_request(
        request: &RuntimeTranscriptAckRequest,
    ) -> crate::error::Result<super::ManagedAgentCheckpointPayload> {
        super::validate_runtime_operation_identity(&request.scope_id, &request.runtime_state_id)?;
        let _safe_scope = safe_segment(&request.scope_id)?;
        let _safe_runtime = safe_segment(&request.runtime_state_id)?;
        if request.conversation_epoch == 0
            || !Self::epoch_is_valid(Some(request.conversation_epoch))
            || request.checkpoint.conversation_id != request.runtime_state_id
        {
            return Err(super::invalid_runtime_operation(
                "invalid transcript acknowledgement identity",
            ));
        }
        if !matches!(
            request.projection_receipt.status,
            crate::memory::TranscriptProjectionApplyStatus::Applied
                | crate::memory::TranscriptProjectionApplyStatus::AlreadyApplied
        ) || request.projection_receipt.authority.conversation_id != request.scope_id
            || request.projection_receipt.authority.epoch != request.conversation_epoch
        {
            return Err(super::invalid_runtime_operation(
                "transcript acknowledgement lacks a matching applied receipt",
            ));
        }
        let payload = request.checkpoint.restore_managed_runtime_payload()?;
        if payload.pending_transcript_projection.is_some() {
            return Err(super::invalid_runtime_operation(
                "transcript acknowledgement checkpoint still contains pending debt",
            ));
        }
        Ok(payload.clone())
    }

    fn checkpoint_is_current(
        owner: &RuntimeStateOwner,
        checkpoint: &AgentCheckpoint,
    ) -> crate::error::Result<bool> {
        match owner.checkpoint.as_ref() {
            Some(current) => {
                Ok(Self::checkpoint_digest(current)? == Self::checkpoint_digest(checkpoint)?)
            }
            None => Ok(false),
        }
    }

    fn pending_operation_id(owner: &RuntimeStateOwner) -> crate::error::Result<Option<String>> {
        let Some(checkpoint) = owner.checkpoint.as_ref() else {
            return Ok(None);
        };
        Ok(checkpoint
            .restore_managed_runtime_payload()?
            .pending_transcript_projection
            .as_ref()
            .map(|pending| pending.batch.operation_id.clone()))
    }

    fn retirement_receipt(
        scope: RuntimeScopeAuthority,
        manifest: ScopeRetirementManifest,
        status: ScopeRetirementStatus,
    ) -> ScopeRetirementReceipt {
        let mut dropped_operation_ids = manifest
            .items
            .iter()
            .filter(|item| item.status == ScopeRetirementItemStatus::DroppedByDelete)
            .filter_map(|item| item.pending_operation_id.clone())
            .collect::<Vec<_>>();
        dropped_operation_ids.sort();
        dropped_operation_ids.dedup();
        let retention_floor_epoch = manifest
            .conversation_delete_receipt
            .as_ref()
            .map(|receipt| receipt.retention_floor_epoch)
            .unwrap_or(0);
        ScopeRetirementReceipt {
            scope,
            manifest,
            dropped_operation_ids,
            retention_floor_epoch,
            status,
        }
    }

    fn completed_retirement(
        record: &RuntimeScopeOwner,
        delete_operation_id: &str,
    ) -> Option<ScopeRetirementReceipt> {
        let retention_floor_epoch = record
            .completed_retirements
            .iter()
            .map(|receipt| receipt.retention_floor_epoch)
            .chain(
                record
                    .current_retirement
                    .as_ref()
                    .and_then(|manifest| manifest.conversation_delete_receipt.as_ref())
                    .map(|receipt| receipt.retention_floor_epoch),
            )
            .max()
            .unwrap_or(0);
        record
            .completed_retirements
            .iter()
            .find(|receipt| receipt.manifest.delete_operation_id == delete_operation_id)
            .cloned()
            .map(|mut receipt| {
                receipt.retention_floor_epoch = retention_floor_epoch;
                receipt.status =
                    if retention_floor_epoch >= receipt.manifest.expected_conversation_epoch {
                        ScopeRetirementStatus::ReceiptExpired
                    } else {
                        ScopeRetirementStatus::AlreadyCompleted
                    };
                receipt
            })
    }

    fn successful_conversation_delete(
        receipt: &crate::memory::ManagedConversationDeleteReceipt,
    ) -> bool {
        matches!(
            receipt.status,
            crate::memory::ManagedConversationDeleteStatus::Deleted
                | crate::memory::ManagedConversationDeleteStatus::AlreadyDeleted
        ) && receipt.retention_floor_epoch < receipt.deleted_epoch
    }

    fn conversation_delete_failure_status(
        receipt: &crate::memory::ManagedConversationDeleteReceipt,
    ) -> Option<ScopeRetirementStatus> {
        match receipt.status {
            crate::memory::ManagedConversationDeleteStatus::Deleted
            | crate::memory::ManagedConversationDeleteStatus::AlreadyDeleted => None,
            crate::memory::ManagedConversationDeleteStatus::EpochConflict => {
                Some(ScopeRetirementStatus::EpochConflict)
            }
            crate::memory::ManagedConversationDeleteStatus::ReceiptExpired => {
                Some(ScopeRetirementStatus::ReceiptExpired)
            }
            crate::memory::ManagedConversationDeleteStatus::IdentityConflict => {
                Some(ScopeRetirementStatus::IdentityConflict)
            }
        }
    }

    fn same_conversation_delete_effect(
        left: &crate::memory::ManagedConversationDeleteReceipt,
        right: &crate::memory::ManagedConversationDeleteReceipt,
    ) -> bool {
        left.operation_id == right.operation_id
            && left.payload_digest == right.payload_digest
            && left.deleted_epoch == right.deleted_epoch
            && Self::successful_conversation_delete(left)
            && Self::successful_conversation_delete(right)
    }

    fn run_blocking<'a, T, F>(
        &'a self,
        conversation_id: String,
        operation: F,
    ) -> BoxFuture<'a, crate::error::Result<T>>
    where
        T: Send + 'static,
        F: FnOnce(Self, String) -> crate::error::Result<T> + Send + 'static,
    {
        let store = self.clone();
        Box::pin(async move {
            store.ensure_active_deadline("runtime-state entity admission")?;
            let safe = safe_segment(&conversation_id)?;
            let key = BlockingFileOperationKey::new(
                "runtime-state",
                store.base.clone(),
                BlockingFileOperationScope::Entity(safe),
            );
            run_keyed_file_operation(key, move || {
                let authority = store.authority.clone();
                let _admission = authority.recovery.read().map_err(Self::to_react_err)?;
                store.ensure_active_deadline("runtime-state entity durable work")?;
                operation(store, conversation_id)
            })
            .await
            .map_err(Self::to_react_err)?
        })
    }

    fn run_scope_blocking<'a, T, F>(
        &'a self,
        scope_id: String,
        operation: F,
    ) -> BoxFuture<'a, crate::error::Result<T>>
    where
        T: Send + 'static,
        F: FnOnce(Self, String) -> crate::error::Result<T> + Send + 'static,
    {
        let store = self.clone();
        Box::pin(async move {
            store.ensure_active_deadline("runtime-state scope admission")?;
            let safe = safe_segment(&scope_id)?;
            let key = BlockingFileOperationKey::new(
                "runtime-state",
                store.base.clone(),
                BlockingFileOperationScope::Collection(safe),
            );
            run_keyed_file_operation(key, move || {
                let authority = store.authority.clone();
                let _admission = authority.recovery.read().map_err(Self::to_react_err)?;
                store.ensure_active_deadline("runtime-state scope durable work")?;
                operation(store, scope_id)
            })
            .await
            .map_err(Self::to_react_err)?
        })
    }
}

impl RuntimeStateStore for FileRuntimeStateStore {
    fn runtime_state_capability(&self) -> RuntimeStateCapability {
        RuntimeStateCapability::RevisionedV1
    }

    fn persistence_call_capability(&self) -> crate::memory::PersistenceCallCapability {
        crate::memory::PersistenceCallCapability::AbsoluteDeadlineV1
    }

    fn load_runtime_state_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        scope_id: &'a str,
        runtime_state_id: &'a str,
    ) -> BoxFuture<'a, crate::error::Result<Option<ManagedRuntimeStateSnapshot>>> {
        if let Err(error) = Self::ensure_call_deadline(context, "runtime-state load") {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        let scope_id = scope_id.to_string();
        let runtime_state_id = runtime_state_id.to_string();
        Box::pin(async move { store.load_runtime_state(&scope_id, &runtime_state_id).await })
    }

    fn load_retired_runtime_epoch_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        scope_id: &'a str,
        runtime_state_id: &'a str,
    ) -> BoxFuture<'a, crate::error::Result<Option<u64>>> {
        if let Err(error) = Self::ensure_call_deadline(context, "retired runtime epoch load") {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        let scope_id = scope_id.to_string();
        let runtime_state_id = runtime_state_id.to_string();
        Box::pin(async move {
            store
                .run_managed_blocking(runtime_state_id, move |store, runtime_state_id, recovered, _| {
                    let _scope = store.lock_scope(&scope_id)?;
                    let _runtime = store.lock_runtime(&runtime_state_id)?;
                    store.ensure_active_deadline("retired runtime epoch load after lock")?;
                    let state = store
                        .read_live_runtime_owner_with_payload_sync(&runtime_state_id, recovered)?
                        .ok_or_else(|| {
                            echo_core::error::RuntimeStateError::NotFound(runtime_state_id.clone())
                        })?
                        .owner;
                    if state.scope_id != scope_id
                        || !matches!(state.state_version, RuntimeStateVersion::Retired { .. })
                    {
                        return Err(Self::invalid_state(format!(
                            "runtime state {runtime_state_id} is not retired in scope {scope_id}"
                        )));
                    }
                    Ok(state.conversation_epoch)
                })
                .await
        })
    }

    fn load_scope_authority_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        scope_id: &'a str,
    ) -> BoxFuture<'a, crate::error::Result<Option<RuntimeScopeAuthority>>> {
        if let Err(error) = Self::ensure_call_deadline(context, "runtime scope load") {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        let scope_id = scope_id.to_string();
        Box::pin(async move { store.load_scope_authority(&scope_id).await })
    }

    fn load_completed_scope_retirement<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        scope_id: &'a str,
        deleted_epoch: u64,
    ) -> BoxFuture<'a, crate::error::Result<Option<ScopeRetirementReceipt>>> {
        if let Err(error) =
            Self::ensure_call_deadline(context, "completed runtime scope retirement load")
        {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        let scope_id = scope_id.to_string();
        Box::pin(async move {
            store
                .run_blocking(scope_id, move |store, scope_id| {
                    let _scope = store.lock_scope(&scope_id)?;
                    store.ensure_active_deadline(
                        "completed runtime scope retirement load after lock",
                    )?;
                    let delete = crate::memory::ManagedConversationDelete::prepare(
                        &scope_id,
                        deleted_epoch,
                    )?;
                    Ok(store
                        .read_scope_owner_sync(&scope_id)?
                        .and_then(|owner| Self::completed_retirement(&owner, &delete.operation_id)))
                })
                .await
        })
    }

    fn compare_and_save_checkpoint_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        request: RuntimeCheckpointCasRequest,
    ) -> BoxFuture<'a, crate::error::Result<RuntimeCheckpointCasReceipt>> {
        if let Err(error) = Self::ensure_call_deadline(context, "runtime checkpoint CAS") {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        Box::pin(async move { store.compare_and_save_checkpoint(request).await })
    }

    fn acknowledge_transcript_projection_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        request: RuntimeTranscriptAckRequest,
    ) -> BoxFuture<'a, crate::error::Result<RuntimeCheckpointCasReceipt>> {
        if let Err(error) =
            Self::ensure_call_deadline(context, "runtime transcript acknowledgement")
        {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        Box::pin(async move { store.acknowledge_transcript_projection(request).await })
    }

    fn retire_runtime_generation_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        request: RuntimeGenerationRetireRequest,
    ) -> BoxFuture<'a, crate::error::Result<RuntimeGenerationRetireReceipt>> {
        if let Err(error) = Self::ensure_call_deadline(context, "runtime generation retirement") {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        Box::pin(async move { store.retire_runtime_generation(request).await })
    }

    fn begin_scope_retirement_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        request: ScopeRetirementRequest,
    ) -> BoxFuture<'a, crate::error::Result<ScopeRetirementReceipt>> {
        if let Err(error) = Self::ensure_call_deadline(context, "runtime scope retirement begin") {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        Box::pin(async move { store.begin_scope_retirement(request).await })
    }

    fn continue_scope_retirement_with_context<'a>(
        &'a self,
        context: crate::memory::PersistenceCallContext,
        scope_id: &'a str,
        delete_operation_id: &'a str,
        expected_scope_revision: u64,
        advance: ScopeRetirementAdvance,
    ) -> BoxFuture<'a, crate::error::Result<ScopeRetirementReceipt>> {
        if let Err(error) = Self::ensure_call_deadline(context, "runtime scope retirement advance")
        {
            return Box::pin(async move { Err(error) });
        }
        let store = self.with_call_context(context);
        let scope_id = scope_id.to_string();
        let delete_operation_id = delete_operation_id.to_string();
        Box::pin(async move {
            store
                .continue_scope_retirement(
                    &scope_id,
                    &delete_operation_id,
                    expected_scope_revision,
                    advance,
                )
                .await
        })
    }

    fn load_runtime_state<'a>(
        &'a self,
        scope_id: &'a str,
        runtime_state_id: &'a str,
    ) -> BoxFuture<'a, crate::error::Result<Option<ManagedRuntimeStateSnapshot>>> {
        let scope_id = scope_id.to_string();
        let runtime_state_id = runtime_state_id.to_string();
        self.run_managed_blocking(
            runtime_state_id,
            move |store, runtime_state_id, recovered, _cold| {
                let _scope = store.lock_scope(&scope_id)?;
                let _runtime = store.lock_runtime(&runtime_state_id)?;
                store.ensure_active_deadline("runtime-state load after lock")?;
                // 暖态目录命中时只读目标 owner；目录缺失/不可用时回退一次权威扫描。
                // 目标 owner 的正文与全量校验始终走真实读取，目录不代替它。
                let scope_record = store.reconcile_scope_owner_hot_path_sync(&scope_id)?;
                let Some(decoded) = store
                    .read_live_runtime_owner_with_payload_sync(&runtime_state_id, recovered)?
                else {
                    return Ok(None);
                };
                let owner = decoded.owner;
                if owner.scope_id != scope_id {
                    return Err(Self::invalid_state(format!(
                        "runtime state {runtime_state_id} belongs to scope {}, not {scope_id}",
                        owner.scope_id
                    )));
                }
                let scope = Self::authority_or_unmanaged_owner(
                    &scope_id,
                    scope_record.as_ref(),
                    Some(&owner),
                );
                let version = Self::owner_state_version(&owner)?;
                Ok(Some(ManagedRuntimeStateSnapshot {
                    scope,
                    runtime_state_id,
                    version,
                    checkpoint: owner.checkpoint,
                }))
            },
        )
    }

    fn load_scope_authority<'a>(
        &'a self,
        scope_id: &'a str,
    ) -> BoxFuture<'a, crate::error::Result<Option<RuntimeScopeAuthority>>> {
        self.run_managed_blocking(scope_id.to_string(), move |store, scope_id, _, cold| {
            let _scope = store.lock_scope(&scope_id)?;
            store.ensure_active_deadline("runtime scope load after lock")?;
            let authority = store.reconcile_scope_owner_hot_path_sync(&scope_id)?;
            let mut synthetic: Option<RuntimeScopeAuthority> = None;
            if cold && authority.is_none() {
                // 冷扫描已经验证真实 owner；raw Unmanaged scope 保留原 revision=0 观察。
                synthetic = store
                    .lock_warm_directory()
                    .scopes
                    .get(&scope_id)
                    .map(|scope| RuntimeScopeAuthority {
                        scope_id: scope_id.clone(),
                        conversation_epoch: scope.conversation_epoch,
                        revision: scope.revision,
                        lifecycle: scope.lifecycle,
                    });
            }
            if !cold {
                // Scope 准入只验证其自身 generation；无关 scope 的正文被排除。
                let ids: Vec<_> = {
                    let warm = store.lock_warm_directory();
                    warm.runtimes
                        .iter()
                        .filter(|(_, runtime)| runtime.scope_id == scope_id)
                        .map(|(id, _)| id.clone())
                        .collect()
                };
                for id in ids {
                    let Some(owner) = store.read_runtime_owner_sync(&id)? else {
                        // 缺失 generation 不删除稳定 scope，也不许可旧 Managed CAS 复活。
                        store.warm_directory_invalidate_runtime(&id);
                        continue;
                    };
                    if owner.scope_id != scope_id {
                        store.warm_directory_invalidate_scope(&scope_id);
                        return Err(Self::invalid_state(
                            "runtime scope directory no longer matches its owner",
                        ));
                    }
                    if synthetic
                        .as_ref()
                        .is_none_or(|current| owner.scope_revision >= current.revision)
                    {
                        synthetic = Some(RuntimeScopeAuthority {
                            scope_id: scope_id.clone(),
                            conversation_epoch: owner.conversation_epoch,
                            revision: owner.scope_revision,
                            lifecycle: owner.scope_lifecycle,
                        });
                    }
                }
            }
            Ok(authority.map(|record| record.authority).or(synthetic))
        })
    }

    fn compare_and_save_checkpoint<'a>(
        &'a self,
        request: RuntimeCheckpointCasRequest,
    ) -> BoxFuture<'a, crate::error::Result<RuntimeCheckpointCasReceipt>> {
        self.commit_checkpoint_cas(request)
    }

    fn acknowledge_transcript_projection<'a>(
        &'a self,
        request: RuntimeTranscriptAckRequest,
    ) -> BoxFuture<'a, crate::error::Result<RuntimeCheckpointCasReceipt>> {
        let runtime_state_id = request.runtime_state_id.clone();
        self.run_managed_blocking(
            runtime_state_id,
            move |store, runtime_state_id, recovered, _cold| {
                let request_payload = Self::validate_transcript_ack_request(&request)?;
                let _scope = store.lock_scope(&request.scope_id)?;
                let _runtime = store.lock_runtime(&runtime_state_id)?;
                store.ensure_active_deadline("runtime transcript acknowledgement after lock")?;
                // 暖态目录命中时不做全库扫描；目标 owner 仍逐次真实读取并全量校验。
                // 目标缺失时也走权威读取，Unmanaged deleting tombstone 因此照旧被清理，
                // 不会被目录掩盖。
                let mut scope_record =
                    store.reconcile_scope_owner_hot_path_sync(&request.scope_id)?;
                let decoded = store
                    .read_live_runtime_owner_with_payload_sync(&runtime_state_id, recovered)?;
                let owner = decoded.as_ref().map(|record| &record.owner);
                if let Some(owner) = owner
                    && owner.scope_id != request.scope_id
                {
                    return Err(Self::invalid_state(format!(
                        "runtime state {runtime_state_id} belongs to scope {}, not {}",
                        owner.scope_id, request.scope_id
                    )));
                }
                let scope = Self::authority_or_unmanaged_owner(
                    &request.scope_id,
                    scope_record.as_ref(),
                    owner,
                );
                let current_version = owner.map(Self::owner_state_version).transpose()?;
                if matches!(current_version, Some(RuntimeStateVersion::Retired { .. })) {
                    return Ok(RuntimeCheckpointCasReceipt {
                        scope,
                        runtime_state_id,
                        version: current_version.unwrap_or(RuntimeStateVersion::Absent),
                        status: RuntimeCheckpointCasStatus::GenerationRetired,
                    });
                }
                if scope.lifecycle != RuntimeScopeLifecycle::Active
                    || scope.conversation_epoch != Some(request.conversation_epoch)
                {
                    return Ok(RuntimeCheckpointCasReceipt {
                        scope,
                        runtime_state_id,
                        version: current_version.unwrap_or(RuntimeStateVersion::Absent),
                        status: RuntimeCheckpointCasStatus::ScopeFenced,
                    });
                }
                if let Some(owner) = owner
                    && owner.cas_expected_state_version.as_ref()
                        == Some(&request.expected_state_version)
                    && owner.cas_expected_scope_revision == request.expected_scope_revision
                    && request.expected_scope_revision.checked_add(1) == Some(owner.scope_revision)
                    && owner.transcript_ack_proof.as_ref()
                        == Some(&RuntimeTranscriptAckProof {
                            operation_id: request.projection_receipt.operation_id.clone(),
                            payload_digest: request.projection_receipt.payload_digest.clone(),
                        })
                    && Self::checkpoint_is_current(owner, &request.checkpoint)?
                {
                    return Ok(RuntimeCheckpointCasReceipt {
                        scope,
                        runtime_state_id,
                        version: current_version.ok_or_else(|| {
                            Self::invalid_state("acknowledged runtime state lost its version")
                        })?,
                        status: RuntimeCheckpointCasStatus::AlreadyCurrent,
                    });
                }
                if scope.revision != request.expected_scope_revision
                    || !Self::state_matches_expected(
                        current_version.as_ref(),
                        &request.expected_state_version,
                    )
                {
                    return Ok(RuntimeCheckpointCasReceipt {
                        scope,
                        runtime_state_id,
                        version: current_version.unwrap_or(RuntimeStateVersion::Absent),
                        status: RuntimeCheckpointCasStatus::RevisionConflict,
                    });
                }
                let owner = owner.ok_or_else(|| {
                    echo_core::error::RuntimeStateError::NotFound(format!(
                        "runtime state {runtime_state_id} is absent"
                    ))
                })?;
                let owner_payload = decoded
                    .as_ref()
                    .and_then(|record| record.payload.as_ref())
                    .ok_or_else(|| {
                        Self::invalid_state("managed runtime state lost its decoded payload")
                    })?;
                Self::validate_transcript_ack(owner, &request, owner_payload, &request_payload)?;
                let state_revision = Self::next_revision(
                    current_version
                        .as_ref()
                        .map(Self::state_revision)
                        .unwrap_or(0),
                    &runtime_state_id,
                )?;
                let scope_revision = Self::next_revision(scope.revision, &request.scope_id)?;
                let version = RuntimeStateVersion::Managed {
                    revision: state_revision,
                };
                let authority = RuntimeScopeAuthority {
                    scope_id: request.scope_id.clone(),
                    conversation_epoch: Some(request.conversation_epoch),
                    revision: scope_revision,
                    lifecycle: RuntimeScopeLifecycle::Active,
                };
                store.write_runtime_owner_with_payload_sync(
                    &RuntimeStateOwner {
                        version: RUNTIME_STATE_RECORD_VERSION,
                        runtime_state_id: runtime_state_id.clone(),
                        scope_id: request.scope_id.clone(),
                        phase: RuntimeStatePhase::Active,
                        checkpoint: Some(request.checkpoint),
                        state_version: version.clone(),
                        conversation_epoch: Some(request.conversation_epoch),
                        scope_revision,
                        scope_lifecycle: RuntimeScopeLifecycle::Active,
                        cas_expected_state_version: Some(request.expected_state_version),
                        cas_expected_scope_revision: request.expected_scope_revision,
                        transcript_ack_proof: Some(RuntimeTranscriptAckProof {
                            operation_id: request.projection_receipt.operation_id,
                            payload_digest: request.projection_receipt.payload_digest,
                        }),
                    },
                    Some(&request_payload),
                )?;
                let completed_retirements = scope_record
                    .take()
                    .map(|record| record.completed_retirements)
                    .unwrap_or_default();
                store.write_scope_owner_sync(&RuntimeScopeOwner {
                    version: RUNTIME_SCOPE_RECORD_VERSION,
                    authority: authority.clone(),
                    current_retirement: None,
                    completed_retirements,
                })?;
                // `_scope_index` is a rebuildable projection. Acknowledgement does
                // not rescan or rewrite it: the durable owner and scope records are
                // the authority, and enumeration rebuilds the projection on demand.
                // A stale or unwritable projection can therefore never turn a
                // committed save into a reported failure or a second scan.
                Ok(RuntimeCheckpointCasReceipt {
                    scope: authority,
                    runtime_state_id,
                    version,
                    status: RuntimeCheckpointCasStatus::Applied,
                })
            },
        )
    }

    fn retire_runtime_generation<'a>(
        &'a self,
        request: RuntimeGenerationRetireRequest,
    ) -> BoxFuture<'a, crate::error::Result<RuntimeGenerationRetireReceipt>> {
        if let Err(error) = request.validate() {
            return Box::pin(async move { Err(error) });
        }
        let runtime_state_id = request.runtime_state_id.clone();
        self.run_blocking(runtime_state_id, move |store, runtime_state_id| {
            let _safe_scope = safe_segment(&request.scope_id)?;
            let _scope = store.lock_scope(&request.scope_id)?;
            let _runtime = store.lock_runtime(&runtime_state_id)?;
            store.ensure_active_deadline("runtime generation retirement after lock")?;
            let mut scope_record = store.reconcile_scope_owner_sync(&request.scope_id)?;
            let owner = store.read_live_runtime_owner_sync(&runtime_state_id)?;
            if let Some(owner) = owner.as_ref()
                && owner.scope_id != request.scope_id
            {
                return Err(Self::invalid_state(format!(
                    "runtime state {runtime_state_id} belongs to scope {}",
                    owner.scope_id
                )));
            }
            let owners = owner.iter().cloned().collect::<Vec<_>>();
            let scope =
                Self::authority_or_unmanaged(&request.scope_id, scope_record.as_ref(), &owners);
            let current_version = owner.as_ref().map(Self::owner_state_version).transpose()?;
            if matches!(current_version, Some(RuntimeStateVersion::Retired { .. })) {
                return Ok(RuntimeGenerationRetireReceipt {
                    scope,
                    runtime_state_id,
                    version: current_version.clone().ok_or_else(|| {
                        Self::invalid_state("retired runtime state lost its version")
                    })?,
                    status: if owner
                        .as_ref()
                        .is_some_and(|owner| Self::is_direct_retirement_replay(owner, &request))
                    {
                        RuntimeGenerationRetireStatus::AlreadyRetired
                    } else {
                        RuntimeGenerationRetireStatus::Conflict
                    },
                });
            }
            if scope.lifecycle != RuntimeScopeLifecycle::Active {
                let version = current_version.unwrap_or(RuntimeStateVersion::Absent);
                return Ok(RuntimeGenerationRetireReceipt {
                    scope,
                    runtime_state_id,
                    version,
                    status: RuntimeGenerationRetireStatus::ScopeFenced,
                });
            }
            if let Some(owner) = owner.as_ref()
                && Self::pending_operation_id(owner)?.is_some()
            {
                return Ok(RuntimeGenerationRetireReceipt {
                    scope,
                    runtime_state_id,
                    version: current_version.ok_or_else(|| {
                        Self::invalid_state("pending runtime state lost its version")
                    })?,
                    status: RuntimeGenerationRetireStatus::PendingProjection,
                });
            }
            if scope.revision != request.expected_scope_revision
                || !Self::state_matches_expected(
                    current_version.as_ref(),
                    &request.expected_state_version,
                )
            {
                let version = current_version.unwrap_or(RuntimeStateVersion::Absent);
                return Ok(RuntimeGenerationRetireReceipt {
                    scope,
                    runtime_state_id,
                    version,
                    status: RuntimeGenerationRetireStatus::Conflict,
                });
            }
            let state_revision = Self::next_revision(
                current_version
                    .as_ref()
                    .map(Self::state_revision)
                    .unwrap_or(0),
                &runtime_state_id,
            )?;
            let scope_revision = Self::next_revision(scope.revision, &request.scope_id)?;
            let version = RuntimeStateVersion::Retired {
                revision: state_revision,
                operation_id: request.operation_id,
            };
            store.write_runtime_owner_sync(&RuntimeStateOwner {
                version: RUNTIME_STATE_RECORD_VERSION,
                runtime_state_id: runtime_state_id.clone(),
                scope_id: request.scope_id.clone(),
                phase: RuntimeStatePhase::Deleting,
                checkpoint: None,
                state_version: version.clone(),
                conversation_epoch: scope.conversation_epoch,
                scope_revision,
                scope_lifecycle: RuntimeScopeLifecycle::Active,
                cas_expected_state_version: Some(request.expected_state_version),
                cas_expected_scope_revision: request.expected_scope_revision,
                transcript_ack_proof: None,
            })?;
            let mut record = scope_record.take().unwrap_or(RuntimeScopeOwner {
                version: RUNTIME_SCOPE_RECORD_VERSION,
                authority: scope,
                current_retirement: None,
                completed_retirements: Vec::new(),
            });
            record.authority.revision = scope_revision;
            store.write_scope_owner_sync(&record)?;
            store.repair_scope_index_best_effort(&request.scope_id);
            Ok(RuntimeGenerationRetireReceipt {
                scope: record.authority,
                runtime_state_id,
                version,
                status: RuntimeGenerationRetireStatus::Retired,
            })
        })
    }

    fn begin_scope_retirement<'a>(
        &'a self,
        request: ScopeRetirementRequest,
    ) -> BoxFuture<'a, crate::error::Result<ScopeRetirementReceipt>> {
        if let Err(error) = request.validate() {
            return Box::pin(async move { Err(error) });
        }
        self.run_scope_blocking(request.scope_id.clone(), move |store, scope_id| {
            let _scope = store.lock_scope(&scope_id)?;
            let _runtime_shards = store.lock_all_runtime_shards()?;
            store.ensure_active_deadline("runtime scope retirement begin after lock")?;
            let mut record = store.reconcile_scope_owner_sync(&scope_id)?;
            if let Some(record) = record.as_ref() {
                if let Some(mut receipt) =
                    Self::completed_retirement(record, &request.delete_operation_id)
                {
                    if receipt.manifest.payload_digest != request.payload_digest
                        || receipt.manifest.expected_conversation_epoch
                            != request.expected_conversation_epoch
                    {
                        receipt.status = ScopeRetirementStatus::IdentityConflict;
                    }
                    return Ok(receipt);
                }
                if let Some(manifest) = record.current_retirement.as_ref()
                    && manifest.delete_operation_id == request.delete_operation_id
                {
                    let status = if manifest.payload_digest == request.payload_digest
                        && manifest.expected_conversation_epoch
                            == request.expected_conversation_epoch
                    {
                        ScopeRetirementStatus::InProgress
                    } else {
                        ScopeRetirementStatus::IdentityConflict
                    };
                    return Ok(Self::retirement_receipt(
                        record.authority.clone(),
                        manifest.clone(),
                        status,
                    ));
                }
            }
            let owners = store.runtime_records_sync()?;
            let authority = Self::authority_or_unmanaged(&scope_id, record.as_ref(), &owners);
            if authority.conversation_epoch.is_some()
                && authority.conversation_epoch != Some(request.expected_conversation_epoch)
            {
                return Ok(Self::retirement_receipt(
                    authority,
                    ScopeRetirementManifest {
                        delete_operation_id: request.delete_operation_id,
                        payload_digest: request.payload_digest,
                        expected_conversation_epoch: request.expected_conversation_epoch,
                        items: Vec::new(),
                        conversation_delete_receipt: None,
                    },
                    ScopeRetirementStatus::EpochConflict,
                ));
            }
            if authority.lifecycle != RuntimeScopeLifecycle::Active {
                let status = if authority.lifecycle == RuntimeScopeLifecycle::Retiring {
                    ScopeRetirementStatus::IdentityConflict
                } else {
                    ScopeRetirementStatus::EpochConflict
                };
                return Ok(Self::retirement_receipt(
                    authority,
                    ScopeRetirementManifest {
                        delete_operation_id: request.delete_operation_id,
                        payload_digest: request.payload_digest,
                        expected_conversation_epoch: request.expected_conversation_epoch,
                        items: Vec::new(),
                        conversation_delete_receipt: None,
                    },
                    status,
                ));
            }
            if authority.revision != request.expected_scope_revision {
                return Ok(Self::retirement_receipt(
                    authority,
                    ScopeRetirementManifest {
                        delete_operation_id: request.delete_operation_id,
                        payload_digest: request.payload_digest,
                        expected_conversation_epoch: request.expected_conversation_epoch,
                        items: Vec::new(),
                        conversation_delete_receipt: None,
                    },
                    ScopeRetirementStatus::RevisionConflict,
                ));
            }
            let mut items = Vec::new();
            for owner in owners.iter().filter(|owner| owner.scope_id == scope_id) {
                let state_version = Self::owner_state_version(owner)?;
                if matches!(state_version, RuntimeStateVersion::Retired { .. }) {
                    continue;
                }
                items.push(ScopeRetirementItem {
                    runtime_state_id: owner.runtime_state_id.clone(),
                    state_version,
                    pending_operation_id: Self::pending_operation_id(owner)?,
                    status: ScopeRetirementItemStatus::Pending,
                });
            }
            items.sort_by(|left, right| left.runtime_state_id.cmp(&right.runtime_state_id));
            let manifest = ScopeRetirementManifest {
                delete_operation_id: request.delete_operation_id,
                payload_digest: request.payload_digest,
                expected_conversation_epoch: request.expected_conversation_epoch,
                items,
                conversation_delete_receipt: None,
            };
            let revision = Self::next_revision(authority.revision, &scope_id)?;
            let authority = RuntimeScopeAuthority {
                scope_id: scope_id.clone(),
                conversation_epoch: Some(request.expected_conversation_epoch),
                revision,
                lifecycle: RuntimeScopeLifecycle::Retiring,
            };
            let completed_retirements = record
                .take()
                .map(|record| record.completed_retirements)
                .unwrap_or_default();
            store.write_scope_owner_sync(&RuntimeScopeOwner {
                version: RUNTIME_SCOPE_RECORD_VERSION,
                authority: authority.clone(),
                current_retirement: Some(manifest.clone()),
                completed_retirements,
            })?;
            Ok(Self::retirement_receipt(
                authority,
                manifest,
                ScopeRetirementStatus::Begun,
            ))
        })
    }

    fn continue_scope_retirement<'a>(
        &'a self,
        scope_id: &'a str,
        delete_operation_id: &'a str,
        expected_scope_revision: u64,
        advance: ScopeRetirementAdvance,
    ) -> BoxFuture<'a, crate::error::Result<ScopeRetirementReceipt>> {
        let scope_id = scope_id.to_string();
        let delete_operation_id = delete_operation_id.to_string();
        self.run_scope_blocking(scope_id, move |store, scope_id| {
            let _scope = store.lock_scope(&scope_id)?;
            let _runtime_shards = store.lock_all_runtime_shards()?;
            store.ensure_active_deadline("runtime scope retirement advance after lock")?;
            let mut record = store
                .reconcile_scope_owner_sync(&scope_id)?
                .ok_or_else(|| {
                    echo_core::error::RuntimeStateError::NotFound(format!(
                        "runtime scope {scope_id} is absent"
                    ))
                })?;
            if let Some(receipt) = Self::completed_retirement(&record, &delete_operation_id) {
                return Ok(receipt);
            }
            let Some(mut manifest) = record.current_retirement.take() else {
                return Ok(Self::retirement_receipt(
                    record.authority.clone(),
                    ScopeRetirementManifest {
                        delete_operation_id,
                        payload_digest: String::new(),
                        expected_conversation_epoch: record
                            .authority
                            .conversation_epoch
                            .unwrap_or(0),
                        items: Vec::new(),
                        conversation_delete_receipt: None,
                    },
                    ScopeRetirementStatus::IdentityConflict,
                ));
            };
            if manifest.delete_operation_id != delete_operation_id {
                return Ok(Self::retirement_receipt(
                    record.authority,
                    manifest,
                    ScopeRetirementStatus::IdentityConflict,
                ));
            }
            if let ScopeRetirementAdvance::ConversationDeleted { receipt } = &advance {
                if receipt.operation_id != manifest.delete_operation_id
                    || receipt.payload_digest != manifest.payload_digest
                    || receipt.deleted_epoch != manifest.expected_conversation_epoch
                {
                    return Ok(Self::retirement_receipt(
                        record.authority,
                        manifest,
                        ScopeRetirementStatus::IdentityConflict,
                    ));
                }
                if let Some(status) = Self::conversation_delete_failure_status(receipt) {
                    let mut result = Self::retirement_receipt(
                        record.authority,
                        manifest,
                        status,
                    );
                    if status == ScopeRetirementStatus::ReceiptExpired {
                        result.retention_floor_epoch = receipt.retention_floor_epoch;
                    }
                    return Ok(result);
                }
            }
            if let ScopeRetirementAdvance::ConversationDeleted { receipt } = &advance
                && let Some(current_floor) = manifest
                    .conversation_delete_receipt
                    .as_ref()
                    .filter(|current| Self::same_conversation_delete_effect(current, receipt))
                    .map(|current| current.retention_floor_epoch)
            {
                if receipt.retention_floor_epoch > current_floor {
                    if let Some(current) = manifest.conversation_delete_receipt.as_mut() {
                        current.retention_floor_epoch = receipt.retention_floor_epoch;
                    }
                    record.authority.revision =
                        Self::next_revision(record.authority.revision, &scope_id)?;
                    record.current_retirement = Some(manifest.clone());
                    store.write_scope_owner_sync(&record)?;
                }
                return Ok(Self::retirement_receipt(
                    record.authority,
                    manifest,
                    ScopeRetirementStatus::InProgress,
                ));
            }
            match &advance {
                ScopeRetirementAdvance::ConversationDeleted { .. } => {}
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id,
                    pending_operation_id,
                } if manifest.items.iter().any(|item| {
                    item.runtime_state_id == *runtime_state_id
                        && item.pending_operation_id == *pending_operation_id
                        && item.status == ScopeRetirementItemStatus::DroppedByDelete
                }) => {
                    return Ok(Self::retirement_receipt(
                        record.authority,
                        manifest,
                        ScopeRetirementStatus::InProgress,
                    ));
                }
                _ => {}
            }
            if record.authority.revision != expected_scope_revision {
                return Ok(Self::retirement_receipt(
                    record.authority,
                    manifest,
                    ScopeRetirementStatus::RevisionConflict,
                ));
            }

            let mut changed_runtime: Option<RuntimeStateOwner> = None;
            let completing = matches!(&advance, ScopeRetirementAdvance::Complete);
            let can_complete = match advance {
                ScopeRetirementAdvance::ConversationDeleted { receipt } => {
                    if receipt.operation_id != manifest.delete_operation_id
                        || receipt.payload_digest != manifest.payload_digest
                        || receipt.deleted_epoch != manifest.expected_conversation_epoch
                        || !Self::successful_conversation_delete(&receipt)
                    {
                        return Ok(Self::retirement_receipt(
                            record.authority,
                            manifest,
                            ScopeRetirementStatus::IdentityConflict,
                        ));
                    }
                    if let Some(current) = manifest.conversation_delete_receipt.as_ref() {
                        if !Self::same_conversation_delete_effect(current, &receipt) {
                            return Ok(Self::retirement_receipt(
                                record.authority,
                                manifest,
                                ScopeRetirementStatus::IdentityConflict,
                            ));
                        }
                        return Ok(Self::retirement_receipt(
                            record.authority,
                            manifest,
                            ScopeRetirementStatus::InProgress,
                        ));
                    } else {
                        manifest.conversation_delete_receipt = Some(receipt);
                    }
                    false
                }
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id,
                    pending_operation_id,
                } => {
                    if manifest.conversation_delete_receipt.is_none() {
                        return Ok(Self::retirement_receipt(
                            record.authority,
                            manifest,
                            ScopeRetirementStatus::InProgress,
                        ));
                    }
                    let item = manifest
                        .items
                        .iter_mut()
                        .find(|item| item.runtime_state_id == runtime_state_id)
                        .ok_or_else(|| {
                            echo_core::error::RuntimeStateError::NotFound(format!(
                                "runtime state {runtime_state_id} is absent from retirement manifest"
                            ))
                        })?;
                    if item.pending_operation_id != pending_operation_id {
                        return Ok(Self::retirement_receipt(
                            record.authority,
                            manifest,
                            ScopeRetirementStatus::IdentityConflict,
                        ));
                    }
                    if item.status == ScopeRetirementItemStatus::DroppedByDelete {
                        return Ok(Self::retirement_receipt(
                            record.authority,
                            manifest,
                            ScopeRetirementStatus::InProgress,
                        ));
                    } else {
                        let owner = store
                            .read_runtime_owner_sync(&runtime_state_id)?
                            .ok_or_else(|| {
                                echo_core::error::RuntimeStateError::NotFound(format!(
                                    "runtime state {runtime_state_id} disappeared during retirement"
                                ))
                            })?;
                        if owner.scope_id != scope_id
                            || Self::owner_state_version(&owner)? != item.state_version
                        {
                            return Ok(Self::retirement_receipt(
                                record.authority,
                                manifest,
                                ScopeRetirementStatus::IdentityConflict,
                            ));
                        }
                        changed_runtime = Some(RuntimeStateOwner {
                            version: RUNTIME_STATE_RECORD_VERSION,
                            runtime_state_id: runtime_state_id.clone(),
                            scope_id: scope_id.clone(),
                            phase: RuntimeStatePhase::Deleting,
                            checkpoint: None,
                            state_version: RuntimeStateVersion::Retired {
                                revision: Self::next_revision(
                                    Self::state_revision(&item.state_version),
                                    &runtime_state_id,
                                )?,
                                operation_id: delete_operation_id.clone(),
                            },
                            conversation_epoch: record.authority.conversation_epoch,
                            scope_revision: 0,
                            scope_lifecycle: RuntimeScopeLifecycle::Retiring,
                            cas_expected_state_version: None,
                            cas_expected_scope_revision: 0,
                            transcript_ack_proof: None,
                        });
                        item.status = ScopeRetirementItemStatus::DroppedByDelete;
                    }
                    false
                }
                ScopeRetirementAdvance::Complete => {
                    manifest.conversation_delete_receipt.is_some()
                        && manifest.items.iter().all(|item| {
                            item.status == ScopeRetirementItemStatus::DroppedByDelete
                        })
                }
            };
            if completing && !can_complete {
                return Ok(Self::retirement_receipt(
                    record.authority,
                    manifest,
                    ScopeRetirementStatus::InProgress,
                ));
            }
            let revision = Self::next_revision(record.authority.revision, &scope_id)?;
            if let Some(mut owner) = changed_runtime {
                owner.scope_revision = revision;
                store.write_runtime_owner_sync(&owner)?;
            }
            record.authority.revision = revision;
            if can_complete {
                record.authority.lifecycle = RuntimeScopeLifecycle::Tombstoned;
                let completed = Self::retirement_receipt(
                    record.authority.clone(),
                    manifest.clone(),
                    ScopeRetirementStatus::Completed,
                );
                record.completed_retirements.push(completed.clone());
                record.current_retirement = None;
                store.write_scope_owner_sync(&record)?;
                return Ok(completed);
            }
            record.current_retirement = Some(manifest.clone());
            store.write_scope_owner_sync(&record)?;
            Ok(Self::retirement_receipt(
                record.authority,
                manifest,
                ScopeRetirementStatus::InProgress,
            ))
        })
    }

    fn get_checkpoint<'a>(
        &'a self,
        conversation_id: &'a str,
    ) -> BoxFuture<'a, crate::error::Result<Option<AgentCheckpoint>>> {
        self.run_blocking(
            conversation_id.to_string(),
            move |store, conversation_id| {
                let _runtime = store.lock_runtime(&conversation_id)?;
                let Some(record) = store.read_runtime_owner_sync(&conversation_id)? else {
                    return Ok(None);
                };
                match record.phase {
                    RuntimeStatePhase::Active => Ok(record.checkpoint),
                    RuntimeStatePhase::Deleting => {
                        if matches!(record.state_version, RuntimeStateVersion::Unmanaged { .. }) {
                            let _removed = store.remove_runtime_record_sync(&conversation_id)?;
                        }
                        Ok(None)
                    }
                }
            },
        )
    }

    fn save_checkpoint<'a>(
        &'a self,
        checkpoint: &'a AgentCheckpoint,
    ) -> BoxFuture<'a, crate::error::Result<()>> {
        self.save_checkpoint_for_scope(&checkpoint.conversation_id, checkpoint)
    }

    fn save_checkpoint_for_scope<'a>(
        &'a self,
        scope_id: &'a str,
        checkpoint: &'a AgentCheckpoint,
    ) -> BoxFuture<'a, crate::error::Result<()>> {
        if let Err(error) = Self::validate_unmanaged_checkpoint(checkpoint) {
            return Box::pin(async move { Err(error) });
        }
        let checkpoint = checkpoint.clone();
        let runtime_state_id = checkpoint.conversation_id.clone();
        let scope_id = scope_id.to_string();
        self.run_blocking(runtime_state_id, move |store, runtime_state_id| {
            let _safe_scope = safe_segment(&scope_id)?;
            let _scope = store.lock_scope(&scope_id)?;
            let _runtime = store.lock_runtime(&runtime_state_id)?;
            if store.reconcile_scope_owner_sync(&scope_id)?.is_some() {
                return Err(Self::managed_state_error(format!(
                    "scope {scope_id} is revision managed"
                )));
            }
            if let Some(record) = store.read_runtime_owner_sync(&runtime_state_id)? {
                if !matches!(record.state_version, RuntimeStateVersion::Unmanaged { .. }) {
                    return Err(Self::managed_state_error(format!(
                        "runtime state {runtime_state_id} is revision managed"
                    )));
                }
                match record.phase {
                    RuntimeStatePhase::Active if record.scope_id != scope_id => {
                        return Err(Self::invalid_state(format!(
                            "runtime state {runtime_state_id} already belongs to scope {}",
                            record.scope_id
                        )));
                    }
                    RuntimeStatePhase::Deleting => {
                        let _removed = store.remove_runtime_record_sync(&runtime_state_id)?;
                    }
                    RuntimeStatePhase::Active => {}
                }
            }
            store.write_runtime_owner_sync(&RuntimeStateOwner {
                version: RUNTIME_STATE_RECORD_VERSION,
                runtime_state_id: runtime_state_id.clone(),
                scope_id: scope_id.clone(),
                phase: RuntimeStatePhase::Active,
                state_version: RuntimeStateVersion::Unmanaged {
                    digest: Self::checkpoint_digest(&checkpoint)?,
                },
                checkpoint: Some(checkpoint),
                conversation_epoch: None,
                scope_revision: 0,
                scope_lifecycle: RuntimeScopeLifecycle::Active,
                cas_expected_state_version: None,
                cas_expected_scope_revision: 0,
                transcript_ack_proof: None,
            })?;
            store.repair_scope_index_best_effort(&scope_id);
            Ok(())
        })
    }

    fn runtime_state_ids<'a>(
        &'a self,
        scope_id: &'a str,
    ) -> BoxFuture<'a, crate::error::Result<Vec<String>>> {
        self.run_scope_blocking(scope_id.to_string(), move |store, scope_id| {
            let _scope = store.lock_scope(&scope_id)?;
            let _runtime_shards = store.lock_all_runtime_shards()?;
            let records = store.runtime_records_sync()?;
            let runtime_state_ids = Self::scope_runtime_state_ids(&scope_id, &records);
            if let Err(error) = store.reconcile_scope_index_sync(&scope_id, &records) {
                tracing::warn!(
                    %scope_id,
                    %error,
                    "runtime scope projection repair failed during authoritative enumeration"
                );
            }
            Ok(runtime_state_ids)
        })
    }

    fn clear_runtime_state<'a>(
        &'a self,
        scope_id: &'a str,
        runtime_state_id: &'a str,
    ) -> BoxFuture<'a, crate::error::Result<RuntimeStateClearReceipt>> {
        let runtime_state_id = runtime_state_id.to_string();
        let scope_id = scope_id.to_string();
        self.run_blocking(runtime_state_id, move |store, runtime_state_id| {
            let _safe_scope = safe_segment(&scope_id)?;
            let _scope = store.lock_scope(&scope_id)?;
            let _runtime = store.lock_runtime(&runtime_state_id)?;
            if store.reconcile_scope_owner_sync(&scope_id)?.is_some() {
                return Err(Self::managed_state_error(format!(
                    "scope {scope_id} is revision managed"
                )));
            }
            if store
                .read_runtime_owner_sync(&runtime_state_id)?
                .is_some_and(|owner| {
                    !matches!(owner.state_version, RuntimeStateVersion::Unmanaged { .. })
                })
            {
                return Err(Self::managed_state_error(format!(
                    "runtime state {runtime_state_id} is revision managed"
                )));
            }
            let checkpoint_removed =
                store.mark_runtime_deleting_sync(&scope_id, &runtime_state_id)?;
            let _removed = store.remove_runtime_record_sync(&runtime_state_id)?;
            store.repair_scope_index_best_effort(&scope_id);
            Ok(RuntimeStateClearReceipt {
                scope_id,
                runtime_state_id,
                checkpoint_removed,
            })
        })
    }

    fn clear_runtime_state_scope<'a>(
        &'a self,
        scope_id: &'a str,
    ) -> BoxFuture<'a, crate::error::Result<RuntimeStateScopeClearReceipt>> {
        self.run_scope_blocking(scope_id.to_string(), move |store, scope_id| {
            let _scope = store.lock_scope(&scope_id)?;
            let _runtime_shards = store.lock_all_runtime_shards()?;
            if store.reconcile_scope_owner_sync(&scope_id)?.is_some() {
                return Err(Self::managed_state_error(format!(
                    "scope {scope_id} is revision managed"
                )));
            }
            let records = store.runtime_records_sync()?;
            let runtime_state_ids = records
                .iter()
                .filter(|record| record.scope_id == scope_id)
                .map(|record| record.runtime_state_id.clone())
                .collect::<Vec<_>>();
            for runtime_state_id in &runtime_state_ids {
                let _marked = store.mark_runtime_deleting_sync(&scope_id, runtime_state_id)?;
            }
            for runtime_state_id in &runtime_state_ids {
                let _removed = store.remove_runtime_record_sync(runtime_state_id)?;
            }
            store.repair_scope_index_best_effort(&scope_id);
            Ok(RuntimeStateScopeClearReceipt {
                scope_id,
                runtime_state_ids,
            })
        })
    }

    fn clear_conversation<'a>(
        &'a self,
        conversation_id: &'a str,
    ) -> BoxFuture<'a, crate::error::Result<()>> {
        Box::pin(async move {
            self.clear_runtime_state(conversation_id, conversation_id)
                .await
                .map(|_receipt| ())
        })
    }
}

/// Validate an id and encode its exact UTF-8 bytes as one safe path segment.
fn safe_segment(id: &str) -> Result<String, ReactError> {
    echo_core::utils::fs::encode_path_segment_identity(id).map_err(|error| {
        echo_core::error::RuntimeStateError::SerializationError(error.to_string()).into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::time::Duration;

    fn tmp_base() -> PathBuf {
        std::env::temp_dir().join(format!(
            "echo-file-runtime-state-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ))
    }

    fn checkpoint(runtime_state_id: &str, marker: &str) -> AgentCheckpoint {
        AgentCheckpoint {
            conversation_id: runtime_state_id.to_string(),
            payload: crate::state::ManagedAgentCheckpointPayload {
                schema_version: 4,
                messages: vec![crate::llm::types::Message::user(marker.to_string())],
                transcript_projection: None,
                pending_transcript_projection: None,
            },

            active_skills: Vec::new(),
            blocked_reason: None,
            working_dir: None,
            timestamp: Utc::now(),
        }
    }

    fn managed_checkpoint(
        runtime_state_id: &str,
        marker: &str,
    ) -> crate::error::Result<AgentCheckpoint> {
        let mut checkpoint = checkpoint(runtime_state_id, marker);
        checkpoint.payload = AgentCheckpoint::prepare_payload(
            vec![crate::llm::types::Message::user(marker.to_string())],
            None,
        )?;
        Ok(checkpoint)
    }

    fn pending_checkpoint(
        runtime_state_id: &str,
        scope_id: &str,
    ) -> crate::error::Result<AgentCheckpoint> {
        pending_checkpoint_at_revision(runtime_state_id, scope_id, 1)
    }

    fn pending_checkpoint_at_revision(
        runtime_state_id: &str,
        scope_id: &str,
        base_runtime_revision: u64,
    ) -> crate::error::Result<AgentCheckpoint> {
        let messages = vec![crate::llm::types::Message::user("pending".to_string())];
        let projected = crate::memory::project_messages(scope_id, &messages)?;
        let batch = crate::memory::TranscriptProjectionBatch::prepare(
            scope_id,
            1,
            runtime_state_id,
            0,
            projected,
        )?;
        let cursor_before = super::super::TranscriptProjectionCheckpoint {
            context_only: None,
            generation_id: runtime_state_id.to_string(),
            next_ordinal: 0,
            projected: Vec::new(),
        };
        let projected = batch
            .items
            .iter()
            .map(|item| {
                Ok(super::super::TranscriptProjectionMessage {
                    ordinal: item.ordinal,
                    digest: crate::memory::transcript_projection_message_digest(&item.message)?,
                })
            })
            .collect::<crate::error::Result<Vec<_>>>()?;
        let cursor_after = super::super::TranscriptProjectionCheckpoint {
            context_only: None,
            generation_id: runtime_state_id.to_string(),
            next_ordinal: 1,
            projected,
        };
        Ok(AgentCheckpoint {
            conversation_id: runtime_state_id.to_string(),
            payload: AgentCheckpoint::prepare_managed_payload(
                messages,
                Some(cursor_before.clone()),
                Some(super::super::PendingTranscriptProjection {
                    batch,
                    cursor_before,
                    cursor_after,
                    base_runtime_revision,
                    prepared_at: Utc::now(),
                    attempt: 1,
                    last_attempt_class: None,
                    last_error: None,
                }),
            )?,

            active_skills: Vec::new(),
            blocked_reason: None,
            working_dir: None,
            timestamp: Utc::now(),
        })
    }

    fn transcript_ack_request(
        checkpoint: &AgentCheckpoint,
        scope_revision: u64,
        state_revision: u64,
        status: crate::memory::TranscriptProjectionApplyStatus,
    ) -> crate::error::Result<RuntimeTranscriptAckRequest> {
        let payload = checkpoint.restore_managed_runtime_payload()?.clone();
        let pending = payload.pending_transcript_projection.ok_or_else(|| {
            echo_core::error::RuntimeStateError::NotFound(
                "test checkpoint has no pending transcript projection".to_string(),
            )
        })?;
        let mut acknowledged = checkpoint.clone();
        acknowledged.payload = AgentCheckpoint::prepare_managed_payload(
            payload.messages,
            Some(pending.cursor_after.clone()),
            None,
        )?;
        acknowledged.timestamp = Utc::now();
        Ok(RuntimeTranscriptAckRequest {
            scope_id: pending.batch.conversation_id.clone(),
            runtime_state_id: pending.batch.generation_id.clone(),
            conversation_epoch: pending.batch.conversation_epoch,
            expected_scope_revision: scope_revision,
            expected_state_version: RuntimeStateExpectedVersion::Managed {
                revision: state_revision,
            },
            projection_receipt: crate::memory::TranscriptProjectionApplyReceipt {
                operation_id: pending.batch.operation_id,
                payload_digest: pending.batch.payload_digest,
                authority: crate::memory::ConversationProjectionAuthority {
                    conversation_id: pending.batch.conversation_id,
                    epoch: pending.batch.conversation_epoch,
                    revision: 1,
                    lifecycle: crate::memory::ConversationProjectionLifecycle::Live,
                    delete_receipt_retention_floor_epoch: 0,
                },
                status,
            },
            checkpoint: acknowledged,
        })
    }

    fn update_pending_checkpoint(
        checkpoint: &AgentCheckpoint,
        update: impl FnOnce(&mut super::super::PendingTranscriptProjection),
    ) -> crate::error::Result<AgentCheckpoint> {
        let payload = checkpoint.restore_managed_runtime_payload()?.clone();
        let mut pending = payload.pending_transcript_projection.ok_or_else(|| {
            echo_core::error::RuntimeStateError::NotFound("pending debt".to_string())
        })?;
        update(&mut pending);
        let mut updated = checkpoint.clone();
        updated.payload = AgentCheckpoint::prepare_managed_payload(
            payload.messages,
            payload.transcript_projection,
            Some(pending),
        )?;
        updated.timestamp = Utc::now();
        Ok(updated)
    }

    fn retirement_manifest(
        scope_id: &str,
        epoch: u64,
    ) -> crate::error::Result<ScopeRetirementManifest> {
        let delete = crate::memory::ManagedConversationDelete::prepare(scope_id, epoch)?;
        Ok(ScopeRetirementManifest {
            delete_operation_id: delete.operation_id,
            payload_digest: delete.payload_digest,
            expected_conversation_epoch: epoch,
            items: Vec::new(),
            conversation_delete_receipt: None,
        })
    }

    #[tokio::test]
    async fn revisioned_runtime_state_contract_is_supported() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;

        assert_eq!(
            store.runtime_state_capability(),
            super::super::RuntimeStateCapability::RevisionedV1
        );
        assert!(store.load_scope_authority("scope-a").await?.is_none());

        for epoch in [0, MAX_CONVERSATION_EPOCH.saturating_add(1)] {
            assert!(
                store
                    .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                        managed_import: None,
                        scope_id: "scope-a".to_string(),
                        runtime_state_id: "runtime-a".to_string(),
                        conversation_epoch: Some(epoch),
                        expected_scope_revision: 0,
                        expected_state_version: RuntimeStateExpectedVersion::Absent,
                        checkpoint: managed_checkpoint("runtime-a", "invalid-epoch")?,
                    })
                    .await
                    .is_err()
            );
        }
        assert!(store.load_scope_authority("scope-a").await?.is_none());

        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn revisioned_cas_replays_and_fences_raw_mutators() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let initial = managed_checkpoint("runtime-a", "initial")?;
        let create = RuntimeCheckpointCasRequest {
            managed_import: None,
            scope_id: "scope-a".to_string(),
            runtime_state_id: "runtime-a".to_string(),
            conversation_epoch: Some(1),
            expected_scope_revision: 0,
            expected_state_version: RuntimeStateExpectedVersion::Absent,
            checkpoint: initial.clone(),
        };

        let applied = store.compare_and_save_checkpoint(create.clone()).await?;
        assert_eq!(applied.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(applied.scope.revision, 1);
        assert_eq!(
            applied.version,
            RuntimeStateVersion::Managed { revision: 1 }
        );
        let replayed = store.compare_and_save_checkpoint(create).await?;
        assert_eq!(replayed.status, RuntimeCheckpointCasStatus::AlreadyCurrent);
        assert_eq!(replayed.scope.revision, 1);
        let false_replay = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-a".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 99,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 99 },
                checkpoint: initial.clone(),
            })
            .await?;
        assert_eq!(
            false_replay.status,
            RuntimeCheckpointCasStatus::RevisionConflict
        );
        assert!(store.save_checkpoint(&initial).await.is_err());
        assert!(
            store
                .clear_runtime_state("scope-a", "runtime-a")
                .await
                .is_err()
        );

        let updated = managed_checkpoint("runtime-a", "updated")?;
        let stale = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-a".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                checkpoint: updated.clone(),
            })
            .await?;
        assert_eq!(stale.status, RuntimeCheckpointCasStatus::RevisionConflict);
        let update = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-a".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 1,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                checkpoint: updated,
            })
            .await?;
        assert_eq!(update.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(update.version, RuntimeStateVersion::Managed { revision: 2 });

        let retired = store
            .retire_runtime_generation(RuntimeGenerationRetireRequest::prepare(
                "scope-a",
                "runtime-a",
                2,
                RuntimeStateExpectedVersion::Managed { revision: 2 },
            )?)
            .await?;
        assert_eq!(retired.status, RuntimeGenerationRetireStatus::Retired);
        assert_eq!(retired.scope.revision, 3);
        assert!(store.get_checkpoint("runtime-a").await?.is_none());
        let replayed = store
            .retire_runtime_generation(RuntimeGenerationRetireRequest::prepare(
                "scope-a",
                "runtime-a",
                2,
                RuntimeStateExpectedVersion::Managed { revision: 2 },
            )?)
            .await?;
        assert_eq!(
            replayed.status,
            RuntimeGenerationRetireStatus::AlreadyRetired
        );
        let false_replay = store
            .retire_runtime_generation(RuntimeGenerationRetireRequest::prepare(
                "scope-a",
                "runtime-a",
                1,
                RuntimeStateExpectedVersion::Managed { revision: 1 },
            )?)
            .await?;
        assert_eq!(false_replay.status, RuntimeGenerationRetireStatus::Conflict);

        drop(store);
        let restarted = FileRuntimeStateStore::new(&tmp)?;
        let snapshot = restarted
            .load_runtime_state("scope-a", "runtime-a")
            .await?
            .ok_or_else(|| ReactError::Other("retirement tombstone missing".to_string()))?;
        assert!(matches!(
            snapshot.version,
            RuntimeStateVersion::Retired { .. }
        ));
        assert!(snapshot.checkpoint.is_none());

        let legacy = checkpoint("runtime-b", "legacy");
        restarted
            .save_checkpoint_for_scope("scope-b", &legacy)
            .await?;
        let unmanaged = restarted
            .load_runtime_state("scope-b", "runtime-b")
            .await?
            .ok_or_else(|| ReactError::Other("unmanaged checkpoint missing".to_string()))?;
        let RuntimeStateVersion::Unmanaged { digest } = unmanaged.version else {
            return Err(ReactError::Other(
                "legacy checkpoint was not reported as unmanaged".to_string(),
            ));
        };
        let adopted = restarted
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-b".to_string(),
                runtime_state_id: "runtime-b".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Unmanaged { digest },
                checkpoint: managed_checkpoint("runtime-b", "adopted")?,
            })
            .await?;
        assert_eq!(adopted.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            adopted.version,
            RuntimeStateVersion::Managed { revision: 1 }
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn managed_import_receipt_rebinds_runtime_epoch() -> crate::error::Result<()> {
        use crate::memory::{ConversationStore, FileConversationStore};

        let tmp = tmp_base();
        let transcript = FileConversationStore::new(tmp.join("transcript"))?;
        let runtime = FileRuntimeStateStore::new(tmp.join("runtime"))?;
        let conversation_id = "import-rebind";
        let acquired = transcript
            .ensure_projection_epoch(crate::memory::EnsureConversationProjectionRequest {
                conversation: crate::memory::NewConversation {
                    conversation_id: conversation_id.to_string(),
                    user_id: "test".to_string(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await?;
        let initial = runtime
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: conversation_id.to_string(),
                runtime_state_id: conversation_id.to_string(),
                conversation_epoch: Some(acquired.authority.epoch),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint(conversation_id, "before")?,
            })
            .await?;
        let message = crate::llm::types::Message::user("imported".to_string());
        let stored = crate::memory::project_message(conversation_id, &message)?;
        let import = crate::memory::ManagedConversationImport::prepare_for_generation(
            conversation_id,
            acquired.authority.epoch,
            acquired.authority.revision,
            conversation_id,
            vec![stored],
        )?;
        let receipt = transcript.import_managed_messages(import.clone()).await?;
        let digests =
            crate::memory::managed_import_projection_digests(conversation_id, &import.messages)?;
        let cursor = super::super::TranscriptProjectionCheckpoint {
            context_only: None,
            generation_id: conversation_id.to_string(),
            next_ordinal: u64::try_from(digests.len()).map_err(|error| {
                FileRuntimeStateStore::invalid_state(format!("import cursor overflow: {error}"))
            })?,
            projected: digests
                .into_iter()
                .enumerate()
                .map(|(ordinal, digest)| {
                    u64::try_from(ordinal)
                        .map(|ordinal| super::super::TranscriptProjectionMessage {
                            ordinal,
                            digest,
                        })
                        .map_err(|error| {
                            FileRuntimeStateStore::invalid_state(format!(
                                "import ordinal overflow: {error}"
                            ))
                        })
                })
                .collect::<crate::error::Result<Vec<_>>>()?,
        };
        let mut checkpoint = managed_checkpoint(conversation_id, "imported")?;
        checkpoint.payload = AgentCheckpoint::prepare_payload(vec![message], Some(cursor))?;
        let mut request = RuntimeCheckpointCasRequest {
            managed_import: None,
            scope_id: conversation_id.to_string(),
            runtime_state_id: conversation_id.to_string(),
            conversation_epoch: Some(receipt.authority.epoch),
            expected_scope_revision: initial.scope.revision,
            expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
            checkpoint,
        };
        assert_eq!(
            runtime
                .compare_and_save_checkpoint(request.clone())
                .await?
                .status,
            RuntimeCheckpointCasStatus::ScopeFenced
        );
        request.managed_import = Some(super::super::ManagedImportEpochTransition {
            request: import,
            receipt,
        });
        let mut mismatched = request.clone();
        mismatched.checkpoint.payload = AgentCheckpoint::prepare_payload(
            vec![crate::llm::types::Message::user("wrong".to_string())],
            mismatched.checkpoint.restore_transcript_projection()?,
        )?;
        assert!(
            runtime
                .compare_and_save_checkpoint(mismatched)
                .await
                .is_err()
        );
        let rebound = runtime.compare_and_save_checkpoint(request.clone()).await?;
        assert_eq!(rebound.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(rebound.scope.conversation_epoch, Some(2));
        assert_eq!(
            runtime.compare_and_save_checkpoint(request).await?.status,
            RuntimeCheckpointCasStatus::AlreadyCurrent
        );
        std::fs::remove_dir_all(tmp)?;
        Ok(())
    }

    fn payload_restores(id: &str) -> usize {
        super::super::managed_payload_restore_counts_for_test(|counts| {
            counts.get(id).copied().unwrap_or_default()
        })
    }

    #[tokio::test]
    async fn review_fix_prepare_does_not_materialize_scope_index() -> crate::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = FileRuntimeStateStore::new(temp.path())?;
        let path = store.scope_index_path("review-prepare-scope")?;
        std::fs::write(&path, b"original auxiliary index")?;
        let result = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "review-prepare-scope".to_string(),
                runtime_state_id: "review-prepare-runtime".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint("review-prepare-runtime", "fact")?,
            })
            .await?;
        assert_eq!(result.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(std::fs::read(path)?, b"original auxiliary index");
        Ok(())
    }

    #[test]
    fn review_fix_scan_releases_directory_mutex_before_io() -> crate::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let mut store = FileRuntimeStateStore::new(temp.path())?;
        let authority = store.authority.clone();
        let unlocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = unlocked.clone();
        store.scan_hook = Some(Arc::new(move || {
            observed.store(
                authority.warm.try_lock().is_ok(),
                std::sync::atomic::Ordering::SeqCst,
            );
        }));
        store.runtime_records_sync()?;
        assert!(
            unlocked.load(std::sync::atomic::Ordering::SeqCst),
            "scan held global directory lock across I/O"
        );
        Ok(())
    }

    #[tokio::test]
    async fn review_fix_ack_reuses_decoded_owner_payload() -> crate::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = FileRuntimeStateStore::new(temp.path())?;
        let runtime = format!("review-decode-{}", uuid::Uuid::new_v4());
        let scope = "review-decode-scope";
        let checkpoint = pending_checkpoint(&runtime, scope)?;
        let prepared = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: scope.to_string(),
                runtime_state_id: runtime.clone(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: checkpoint.clone(),
            })
            .await?;
        let ack = transcript_ack_request(
            &checkpoint,
            prepared.scope.revision,
            1,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        let before = payload_restores(&runtime);
        let future = store.acknowledge_transcript_projection(ack.clone());
        assert_eq!(
            payload_restores(&runtime),
            before,
            "request decode must wait for blocking admission"
        );
        assert_eq!(future.await?.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            payload_restores(&runtime) - before,
            2,
            "one request and one target decode"
        );
        let next_checkpoint = ack.checkpoint.clone();
        let before = payload_restores(&runtime);
        assert_eq!(
            store.acknowledge_transcript_projection(ack).await?.status,
            RuntimeCheckpointCasStatus::AlreadyCurrent
        );
        assert_eq!(
            payload_restores(&runtime) - before,
            2,
            "proof replay also decodes each payload once"
        );
        let before = payload_restores(&runtime);
        let future = store.compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
            managed_import: None,
            scope_id: scope.to_string(),
            runtime_state_id: runtime.clone(),
            conversation_epoch: Some(1),
            expected_scope_revision: 2,
            expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 2 },
            checkpoint: next_checkpoint,
        });
        assert_eq!(
            payload_restores(&runtime),
            before,
            "CAS request decode waits for blocking admission"
        );
        assert_eq!(future.await?.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            payload_restores(&runtime) - before,
            2,
            "CAS reuses decoded proof owner"
        );
        drop(store);
        let reopened = FileRuntimeStateStore::new(temp.path())?;
        let before = payload_restores(&runtime);
        assert!(
            reopened
                .load_runtime_state(scope, &runtime)
                .await?
                .is_some()
        );
        assert_eq!(
            payload_restores(&runtime) - before,
            1,
            "cold scan lends its checked target to the same operation"
        );
        Ok(())
    }

    #[tokio::test]
    async fn review_fix_warm_scope_admission_skips_unrelated_payloads() -> crate::error::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let store = FileRuntimeStateStore::new(temp.path())?;
        let runtime = "review-admission-runtime";
        let scope = "review-admission-scope";
        store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: scope.to_string(),
                runtime_state_id: runtime.to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint(runtime, "fact")?,
            })
            .await?;
        std::fs::write(
            store.runtime_owner_path("unrelated-corrupt")?,
            b"{broken unrelated owner",
        )?;
        let before = store.runtime_scans_for_test();
        assert_eq!(
            store.load_scope_authority(scope).await?.map(|v| v.revision),
            Some(1)
        );
        assert_eq!(store.runtime_scans_for_test(), before);
        Ok(())
    }

    #[tokio::test]
    async fn review_fix_unrelated_scan_does_not_delay_ack_receipt() -> crate::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = FileRuntimeStateStore::new(temp.path())?;
        let pending = pending_checkpoint("concurrent-ack-runtime", "concurrent-ack-scope")?;
        let prepared = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "concurrent-ack-scope".to_string(),
                runtime_state_id: "concurrent-ack-runtime".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: pending.clone(),
            })
            .await?;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let entered = Mutex::new(Some(entered_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = Mutex::new(release_rx);
        let mut scanner = store.clone();
        scanner.scan_hook = Some(Arc::new(move || {
            if let Some(entered) = entered.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = entered.send(());
                let _ = release
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .recv_timeout(Duration::from_secs(5));
            }
        }));
        // 原 raw writer 的恢复扫描与 managed ACK 共用同一 lease，但 scope/runtime 不同。
        let scan = tokio::spawn(async move {
            scanner
                .save_checkpoint_for_scope(
                    "concurrent-scan-scope",
                    &checkpoint("concurrent-scan-runtime", "other"),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .map_err(FileRuntimeStateStore::to_react_err)?
            .map_err(FileRuntimeStateStore::to_react_err)?;
        let ack = transcript_ack_request(
            &pending,
            prepared.scope.revision,
            1,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            store.acknowledge_transcript_projection(ack),
        )
        .await;
        // 先解除原扫描并等物理操作结束，再断言；失败也不留下被闸住的线程。
        let _ = release_tx.send(());
        scan.await.map_err(FileRuntimeStateStore::to_react_err)??;
        assert_eq!(
            result.map_err(FileRuntimeStateStore::to_react_err)??.status,
            RuntimeCheckpointCasStatus::Applied,
            "unrelated scan must not delay an ACK receipt"
        );
        Ok(())
    }

    #[tokio::test]
    async fn review_fix_real_agent_admission_uses_warm_directory() -> crate::error::Result<()> {
        use crate::memory::ConversationStore;
        let temp = tempfile::tempdir()?;
        let store = FileRuntimeStateStore::new(temp.path())?;
        let conversations = Arc::new(crate::memory::FileConversationStore::new(temp.path())?);
        let scope = "review-real-admission";
        conversations
            .ensure_projection_epoch(crate::memory::EnsureConversationProjectionRequest {
                conversation: crate::memory::NewConversation {
                    conversation_id: scope.to_string(),
                    user_id: "default".to_string(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await?;
        store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: scope.to_string(),
                runtime_state_id: scope.to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: pending_checkpoint(scope, scope)?,
            })
            .await?;
        let agent = crate::agent::ReactAgentBuilder::new()
            .conversation_id(scope)
            .state_store(Arc::new(store.clone()))
            .conversation_store(conversations)
            .build()?;
        std::fs::write(
            store.runtime_owner_path("corrupt-unrelated-admission")?,
            b"{ unrelated invalid",
        )?;
        let scans_before = store.runtime_scans_for_test();
        for attempt in 0..2 {
            let snapshot = crate::agent::snapshot::AgentRunSnapshot::from_agent(&agent);
            let result = snapshot.reconcile_pending_transcript_projection().await?;
            assert_eq!(
                result.map(|value| value.status),
                (attempt == 0)
                    .then_some(crate::memory::TranscriptProjectionSettlementStatus::Settled)
            );
        }
        assert_eq!(
            store.runtime_scans_for_test(),
            scans_before,
            "real admission must not inspect unrelated payloads"
        );
        Ok(())
    }

    #[tokio::test]
    async fn review_fix_raw_scope_authority_and_bounded_decoded_scan() -> crate::error::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = FileRuntimeStateStore::new(temp.path())?;
        let scope = "review-raw-authority";
        let id = "review-raw-runtime";
        store
            .save_checkpoint_for_scope(scope, &checkpoint(id, "raw"))
            .await?;
        for _ in 0..2 {
            let authority = store.load_scope_authority(scope).await?.ok_or_else(|| {
                FileRuntimeStateStore::invalid_state("raw scope authority missing")
            })?;
            assert_eq!(authority.revision, 0);
            assert_eq!(authority.conversation_epoch, None);
            assert_eq!(authority.lifecycle, RuntimeScopeLifecycle::Active);
        }
        let records = store.runtime_records_with_payload_sync(Some(id))?;
        assert!(
            records
                .iter()
                .any(|record| record.owner.runtime_state_id == id && record.payload.is_some())
        );
        store
            .save_checkpoint_for_scope(
                "review-raw-other",
                &checkpoint("review-raw-other-id", "other"),
            )
            .await?;
        let records = store.runtime_records_with_payload_sync(Some(id))?;
        assert_eq!(
            records
                .iter()
                .filter(|record| record.payload.is_some())
                .count(),
            1
        );
        assert!(
            store
                .runtime_records_with_payload_sync(None)?
                .iter()
                .all(|record| record.payload.is_none()),
            "ordinary enumeration releases parsed bodies as it scans"
        );
        drop(store);
        let reopened = FileRuntimeStateStore::new(temp.path())?;
        assert_eq!(
            reopened
                .load_scope_authority(scope)
                .await?
                .map(|value| value.revision),
            Some(0)
        );
        Ok(())
    }

    #[tokio::test]
    async fn acknowledgement_keeps_rebuildable_projection_and_one_owner_scan()
    -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        // 冷态：authority 新建，目录为空；第一次操作必须做一次权威扫描并据此建目录。
        assert_eq!(store.warm_directory_snapshot_for_test(), (0, 0, false));
        let cold_scans_before = store.runtime_scans_for_test();
        let checkpoint = pending_checkpoint("runtime-ack-scan", "scope-ack-scan")?;
        let prepared = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-ack-scan".to_string(),
                runtime_state_id: "runtime-ack-scan".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: checkpoint.clone(),
            })
            .await?;
        assert_eq!(prepared.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            store.runtime_scans_for_test() - cold_scans_before,
            1,
            "冷态第一次操作必须做一次权威扫描"
        );
        assert_eq!(
            store.warm_directory_snapshot_for_test(),
            (1, 1, false),
            "冷态扫描与写入之后目录应包含该 scope/runtime"
        );
        // 投影是可重建派生数据：换成哨兵内容后，ACK 成功必须逐字节保留它，
        // 且暖态确认不再做全库 owner 扫描（目录命中 + 目标 owner 真实读取）。
        let projection = store.scope_index_path("scope-ack-scan")?;
        std::fs::write(&projection, b"{\"sentinel\":\"kept\"}")
            .map_err(FileRuntimeStateStore::to_react_err)?;
        let scans_before = store.runtime_scans_for_test();
        let ack = transcript_ack_request(
            &checkpoint,
            prepared.scope.revision,
            1,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        let applied = store.acknowledge_transcript_projection(ack).await?;
        assert_eq!(applied.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            std::fs::read(&projection).map_err(FileRuntimeStateStore::to_react_err)?,
            b"{\"sentinel\":\"kept\"}",
            "acknowledgement must not rewrite the rebuildable projection"
        );
        assert_eq!(
            store.runtime_scans_for_test() - scans_before,
            0,
            "暖态确认必须命中目录，不得再做全库 owner 扫描"
        );
        drop(store);
        let reopened = FileRuntimeStateStore::new(&tmp)?;
        assert_eq!(reopened.warm_directory_snapshot_for_test(), (0, 0, false));
        let reopen_scans_before = reopened.runtime_scans_for_test();
        let loaded = reopened
            .load_runtime_state("scope-ack-scan", "runtime-ack-scan")
            .await?
            .ok_or_else(|| {
                echo_core::error::RuntimeStateError::NotFound("runtime-ack-scan".to_string())
            })?;
        assert_eq!(
            reopened.runtime_scans_for_test() - reopen_scans_before,
            1,
            "重开后目录为空，第一次读取必须回退权威扫描并重建"
        );
        // 重开后只从 owner 权威读取，状态与 ACK 落盘结果逐字段一致。
        assert_eq!(loaded.version, RuntimeStateVersion::Managed { revision: 2 });
        assert!(
            loaded
                .checkpoint
                .as_ref()
                .ok_or_else(|| echo_core::error::RuntimeStateError::NotFound(
                    "runtime-ack-scan checkpoint".to_string(),
                ))?
                .restore_managed_runtime_payload()?
                .clone()
                .pending_transcript_projection
                .is_none()
        );
        drop(reopened);
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn warm_directory_skips_unrelated_scope_owner() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let pending = pending_checkpoint("runtime-warm-target", "scope-warm-target")?;
        let first = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-warm-target".to_string(),
                runtime_state_id: "runtime-warm-target".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: pending.clone(),
            })
            .await?;
        assert_eq!(first.status, RuntimeCheckpointCasStatus::Applied);
        // 第二个 scope 也建立目录条目（它的创建本身是一次冷态扫描）。
        let unrelated = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-warm-other".to_string(),
                runtime_state_id: "runtime-warm-other".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint("runtime-warm-other", "other")?,
            })
            .await?;
        assert_eq!(unrelated.status, RuntimeCheckpointCasStatus::Applied);
        // 先确认首个 pending，让目标 owner 回到无欠账状态，便于下一轮新建 pending。
        let first_ack = transcript_ack_request(
            &pending,
            first.scope.revision,
            1,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        assert_eq!(
            store
                .acknowledge_transcript_projection(first_ack)
                .await?
                .status,
            RuntimeCheckpointCasStatus::Applied
        );
        // 破坏无关 scope 的 owner 正文：此后任何全库扫描都会失败。下面的成功
        // 与零扫描增量正好证明暖态既没有扫描，也没有读取无关正文。
        let unrelated_path = store.runtime_owner_path("runtime-warm-other")?;
        std::fs::write(&unrelated_path, b"{ corrupt unrelated owner")
            .map_err(FileRuntimeStateStore::to_react_err)?;
        let scans_before = store.runtime_scans_for_test();
        let next = pending_checkpoint_at_revision("runtime-warm-target", "scope-warm-target", 3)?;
        let warmed = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-warm-target".to_string(),
                runtime_state_id: "runtime-warm-target".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 2,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 2 },
                checkpoint: next.clone(),
            })
            .await?;
        assert_eq!(warmed.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(warmed.version, RuntimeStateVersion::Managed { revision: 3 });
        let ack = transcript_ack_request(
            &next,
            warmed.scope.revision,
            3,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        let acknowledged = store.acknowledge_transcript_projection(ack).await?;
        assert_eq!(acknowledged.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            acknowledged.version,
            RuntimeStateVersion::Managed { revision: 4 }
        );
        assert_eq!(
            store.runtime_scans_for_test() - scans_before,
            0,
            "暖态 CAS/ACK 不得扫描，否则会读到无关 scope 的损坏正文"
        );
        // 收尾不依赖全扫描：损坏的无关 owner 会让任何全扫描失败。
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn warm_directory_rebuilds_after_reopen_and_invalidates_on_unknown_write()
    -> crate::error::Result<()> {
        let tmp = tmp_base();
        {
            let store = FileRuntimeStateStore::new(&tmp)?;
            let pending = pending_checkpoint("runtime-reopen", "scope-reopen")?;
            let created = store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-reopen".to_string(),
                    runtime_state_id: "runtime-reopen".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: 0,
                    expected_state_version: RuntimeStateExpectedVersion::Absent,
                    checkpoint: pending.clone(),
                })
                .await?;
            assert_eq!(created.status, RuntimeCheckpointCasStatus::Applied);
            let ack = transcript_ack_request(
                &pending,
                created.scope.revision,
                1,
                crate::memory::TranscriptProjectionApplyStatus::Applied,
            )?;
            let scans_before = store.runtime_scans_for_test();
            assert_eq!(
                store.acknowledge_transcript_projection(ack).await?.status,
                RuntimeCheckpointCasStatus::Applied
            );
            assert_eq!(
                store.runtime_scans_for_test() - scans_before,
                0,
                "首进程暖态确认不应扫描"
            );
        }
        // 重启：目录随 authority 重建为空，第一次操作回退扫描并重建目录。
        let reopened = FileRuntimeStateStore::new(&tmp)?;
        assert_eq!(reopened.warm_directory_snapshot_for_test(), (0, 0, false));
        let cold_scans_before = reopened.runtime_scans_for_test();
        let next = pending_checkpoint_at_revision("runtime-reopen", "scope-reopen", 3)?;
        let warmed = reopened
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-reopen".to_string(),
                runtime_state_id: "runtime-reopen".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 2,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 2 },
                checkpoint: next.clone(),
            })
            .await?;
        assert_eq!(warmed.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            reopened.runtime_scans_for_test() - cold_scans_before,
            1,
            "重开后第一次操作必须回退一次权威扫描"
        );
        assert_eq!(
            reopened.warm_directory_snapshot_for_test(),
            (1, 1, false),
            "权威扫描后目录必须重建"
        );
        // 已扫描之后，暖态 ACK 的扫描增量为 0。
        let scans_before = reopened.runtime_scans_for_test();
        let ack = transcript_ack_request(
            &next,
            warmed.scope.revision,
            3,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        assert_eq!(
            reopened
                .acknowledge_transcript_projection(ack)
                .await?
                .status,
            RuntimeCheckpointCasStatus::Applied
        );
        assert_eq!(
            reopened.runtime_scans_for_test() - scans_before,
            0,
            "暖态确认必须命中目录"
        );
        // 未知删除：目录无法判定该 runtime 属于哪个 scope，整个目录失效，
        // 下一次操作回退权威扫描并重建，而不是在未知范围上继续命中。
        assert!(!reopened.remove_runtime_record_sync("runtime-never-recorded")?);
        assert_eq!(reopened.warm_directory_snapshot_for_test(), (0, 0, true));
        let scans_before = reopened.runtime_scans_for_test();
        let loaded = reopened
            .load_runtime_state("scope-reopen", "runtime-reopen")
            .await?
            .ok_or_else(|| {
                echo_core::error::RuntimeStateError::NotFound("runtime-reopen".to_string())
            })?;
        assert_eq!(
            reopened.runtime_scans_for_test() - scans_before,
            1,
            "未知删除使整个目录失效，下一次操作必须回退权威扫描"
        );
        assert_eq!(reopened.warm_directory_snapshot_for_test(), (1, 1, false));
        assert_eq!(loaded.version, RuntimeStateVersion::Managed { revision: 4 });
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn warm_directory_rejects_corrupt_target_owner() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let pending = pending_checkpoint("runtime-corrupt-target", "scope-corrupt-target")?;
        let created = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-corrupt-target".to_string(),
                runtime_state_id: "runtime-corrupt-target".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: pending.clone(),
            })
            .await?;
        assert_eq!(created.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(store.warm_directory_snapshot_for_test(), (1, 1, false));
        // 目标 owner 正文损坏：目录虽然命中，load/CAS/ACK 仍必须逐次真实读取
        // 并全量校验，报错而不是用目录缓存返回成功。
        let path = store.runtime_owner_path("runtime-corrupt-target")?;
        std::fs::write(&path, b"{ corrupt target owner")
            .map_err(FileRuntimeStateStore::to_react_err)?;
        let scans_before = store.runtime_scans_for_test();
        assert!(
            store
                .load_runtime_state("scope-corrupt-target", "runtime-corrupt-target")
                .await
                .is_err()
        );
        let ack = transcript_ack_request(
            &pending,
            created.scope.revision,
            1,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        assert!(store.acknowledge_transcript_projection(ack).await.is_err());
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-corrupt-target".to_string(),
                    runtime_state_id: "runtime-corrupt-target".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: created.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: pending_checkpoint_at_revision(
                        "runtime-corrupt-target",
                        "scope-corrupt-target",
                        1,
                    )?,
                })
                .await
                .is_err()
        );
        assert_eq!(
            store.runtime_scans_for_test() - scans_before,
            0,
            "目录命中时不得靠重新扫描掩盖损坏的目标 owner"
        );
        assert_eq!(
            std::fs::read(&path).map_err(FileRuntimeStateStore::to_react_err)?,
            b"{ corrupt target owner",
            "损坏的目标正文不得被自动修补"
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn pending_transcript_requires_proof_carrying_acknowledgement() -> crate::error::Result<()>
    {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let pending = pending_checkpoint("runtime-pending", "scope-pending")?;
        let created = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-pending".to_string(),
                runtime_state_id: "runtime-pending".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: pending.clone(),
            })
            .await?;

        let clear = transcript_ack_request(
            &pending,
            created.scope.revision,
            1,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?
        .checkpoint;
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-pending".to_string(),
                    runtime_state_id: "runtime-pending".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: created.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: clear,
                })
                .await
                .is_err()
        );
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-pending".to_string(),
                    runtime_state_id: "runtime-pending".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: created.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: pending_checkpoint("runtime-pending", "scope-pending")?,
                })
                .await
                .is_err()
        );

        let payload = pending.restore_managed_runtime_payload()?.clone();
        let mut retry_debt = payload.pending_transcript_projection.ok_or_else(|| {
            echo_core::error::RuntimeStateError::NotFound("pending debt".to_string())
        })?;
        retry_debt.base_runtime_revision = 2;
        let mut invalid_retry = pending.clone();
        invalid_retry.payload = AgentCheckpoint::prepare_managed_payload(
            payload.messages.clone(),
            Some(retry_debt.cursor_before.clone()),
            Some(retry_debt.clone()),
        )?;
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-pending".to_string(),
                    runtime_state_id: "runtime-pending".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: created.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: invalid_retry,
                })
                .await
                .is_err()
        );
        retry_debt.last_attempt_class =
            Some(super::super::TranscriptProjectionAttemptClass::TransientNoCommit);
        retry_debt.last_error = Some("retryable".to_string());
        let mut recorded = pending.clone();
        recorded.payload = AgentCheckpoint::prepare_managed_payload(
            payload.messages.clone(),
            Some(retry_debt.cursor_before.clone()),
            Some(retry_debt.clone()),
        )?;
        recorded.timestamp = Utc::now();
        let mut jumped = recorded.clone();
        let mut jumped_debt = retry_debt.clone();
        jumped_debt.attempt = 3;
        jumped.payload = AgentCheckpoint::prepare_managed_payload(
            payload.messages.clone(),
            Some(jumped_debt.cursor_before.clone()),
            Some(jumped_debt),
        )?;
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-pending".to_string(),
                    runtime_state_id: "runtime-pending".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: created.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: jumped,
                })
                .await
                .is_err()
        );
        let mut metadata_rewrites = Vec::new();
        let mut changed_skills = recorded.clone();
        changed_skills.active_skills = vec!["forged-skill".to_string()];
        metadata_rewrites.push(changed_skills);
        let mut changed_block = recorded.clone();
        changed_block.blocked_reason = Some("forged block".to_string());
        metadata_rewrites.push(changed_block);
        let mut changed_workdir = recorded.clone();
        changed_workdir.working_dir = Some(PathBuf::from("/forged"));
        metadata_rewrites.push(changed_workdir);
        for checkpoint in metadata_rewrites {
            assert!(
                store
                    .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                        managed_import: None,
                        scope_id: "scope-pending".to_string(),
                        runtime_state_id: "runtime-pending".to_string(),
                        conversation_epoch: Some(1),
                        expected_scope_revision: created.scope.revision,
                        expected_state_version: RuntimeStateExpectedVersion::Managed {
                            revision: 1,
                        },
                        checkpoint,
                    })
                    .await
                    .is_err()
            );
        }
        let failure = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-pending".to_string(),
                runtime_state_id: "runtime-pending".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: created.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                checkpoint: recorded.clone(),
            })
            .await?;
        assert_eq!(failure.status, RuntimeCheckpointCasStatus::Applied);
        let recorded_payload = recorded.restore_managed_runtime_payload()?.clone();
        let mut dispatch_debt =
            recorded_payload
                .pending_transcript_projection
                .ok_or_else(|| {
                    echo_core::error::RuntimeStateError::NotFound("recorded debt".to_string())
                })?;
        dispatch_debt.attempt = 2;
        dispatch_debt.base_runtime_revision = 3;
        let mut carried = recorded.clone();
        carried.payload = AgentCheckpoint::prepare_managed_payload(
            recorded_payload.messages.clone(),
            Some(dispatch_debt.cursor_before.clone()),
            Some(dispatch_debt.clone()),
        )?;
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-pending".to_string(),
                    runtime_state_id: "runtime-pending".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: failure.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 2 },
                    checkpoint: carried,
                })
                .await
                .is_err()
        );
        dispatch_debt.last_attempt_class = None;
        dispatch_debt.last_error = None;
        let mut retried = recorded;
        retried.payload = AgentCheckpoint::prepare_managed_payload(
            recorded_payload.messages,
            Some(dispatch_debt.cursor_before.clone()),
            Some(dispatch_debt),
        )?;
        retried.timestamp = Utc::now();
        let retry = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-pending".to_string(),
                runtime_state_id: "runtime-pending".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: failure.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 2 },
                checkpoint: retried.clone(),
            })
            .await?;
        assert_eq!(retry.status, RuntimeCheckpointCasStatus::Applied);

        let mut forged = transcript_ack_request(
            &retried,
            retry.scope.revision,
            3,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        forged.projection_receipt.payload_digest = "forged".to_string();
        assert!(
            store
                .acknowledge_transcript_projection(forged)
                .await
                .is_err()
        );
        let unchanged = store
            .load_runtime_state("scope-pending", "runtime-pending")
            .await?
            .ok_or_else(|| {
                echo_core::error::RuntimeStateError::NotFound("runtime-pending".to_string())
            })?;
        assert_eq!(
            unchanged.version,
            RuntimeStateVersion::Managed { revision: 3 }
        );
        assert!(
            unchanged
                .checkpoint
                .as_ref()
                .ok_or_else(|| {
                    echo_core::error::RuntimeStateError::NotFound(
                        "runtime-pending checkpoint".to_string(),
                    )
                })?
                .restore_managed_runtime_payload()?
                .clone()
                .pending_transcript_projection
                .is_some()
        );

        let ack = transcript_ack_request(
            &retried,
            retry.scope.revision,
            3,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        let mut forged_replay = ack.clone();
        forged_replay.projection_receipt.payload_digest = "forged-after-apply".to_string();
        let applied = store.acknowledge_transcript_projection(ack.clone()).await?;
        assert_eq!(applied.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            store
                .acknowledge_transcript_projection(forged_replay)
                .await?
                .status,
            RuntimeCheckpointCasStatus::RevisionConflict
        );
        let replay = store.acknowledge_transcript_projection(ack).await?;
        assert_eq!(replay.status, RuntimeCheckpointCasStatus::AlreadyCurrent);
        assert_eq!(replay.scope, applied.scope);
        assert_eq!(replay.version, applied.version);

        let second = pending_checkpoint("runtime-pending-2", "scope-pending")?;
        let generic_checkpoint = managed_checkpoint("runtime-generic", "generic")?;
        let generic = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-pending".to_string(),
                runtime_state_id: "runtime-generic".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: applied.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: generic_checkpoint.clone(),
            })
            .await?;
        let mut impersonation = transcript_ack_request(
            &second,
            applied.scope.revision,
            1,
            crate::memory::TranscriptProjectionApplyStatus::Applied,
        )?;
        impersonation.runtime_state_id = "runtime-generic".to_string();
        impersonation.checkpoint = generic_checkpoint;
        assert_eq!(
            store
                .acknowledge_transcript_projection(impersonation)
                .await?
                .status,
            RuntimeCheckpointCasStatus::RevisionConflict
        );
        let prepared = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-pending".to_string(),
                runtime_state_id: "runtime-pending-2".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: generic.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: second.clone(),
            })
            .await?;
        let already_applied = store
            .acknowledge_transcript_projection(transcript_ack_request(
                &second,
                prepared.scope.revision,
                1,
                crate::memory::TranscriptProjectionApplyStatus::AlreadyApplied,
            )?)
            .await?;
        assert_eq!(already_applied.status, RuntimeCheckpointCasStatus::Applied);

        let owner = store
            .read_runtime_owner_sync("runtime-pending")?
            .ok_or_else(|| {
                echo_core::error::RuntimeStateError::NotFound("runtime-pending".to_string())
            })?;
        // 先经当前raw writer得到合法owner，再只附原ack proof，避免其它元数据遮蔽负控。
        store
            .save_checkpoint_for_scope(
                "raw-proof-scope",
                &managed_checkpoint("raw-proof-owner", "current raw checkpoint")?,
            )
            .await?;
        let mut unmanaged_proof = store
            .read_runtime_owner_sync("raw-proof-owner")?
            .ok_or_else(|| ReactError::Other("raw proof control missing".to_string()))?;
        let raw_proof_path = store.runtime_owner_path("raw-proof-owner")?;
        let raw_proof_before =
            std::fs::read(&raw_proof_path).map_err(FileRuntimeStateStore::to_react_err)?;
        unmanaged_proof.transcript_ack_proof = owner.transcript_ack_proof.clone();
        assert!(store.write_runtime_owner_sync(&unmanaged_proof).is_err());
        assert_eq!(
            std::fs::read(&raw_proof_path).map_err(FileRuntimeStateStore::to_react_err)?,
            raw_proof_before
        );
        let mut uppercase_proof = owner;
        let proof = uppercase_proof
            .transcript_ack_proof
            .as_mut()
            .ok_or_else(|| {
                echo_core::error::RuntimeStateError::NotFound(
                    "runtime transcript acknowledgement proof".to_string(),
                )
            })?;
        proof.payload_digest = proof.payload_digest.to_ascii_uppercase();
        proof.operation_id = format!("transcript-projection-v2:{}", proof.payload_digest);
        let path = store.runtime_owner_path("runtime-pending")?;
        let raw = serde_json::to_vec_pretty(&uppercase_proof)
            .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
        echo_core::utils::fs::atomic_write(&path, &raw)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        assert!(
            store
                .load_runtime_state("scope-pending", "runtime-pending")
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(path).map_err(FileRuntimeStateStore::to_react_err)?,
            raw
        );

        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn raw_pending_is_rejected_without_side_effects() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let pending = pending_checkpoint("legacy-pending", "legacy-scope")?;
        assert!(
            store
                .save_checkpoint_for_scope("legacy-scope", &pending)
                .await
                .is_err()
        );
        let checkpoint_only = managed_checkpoint("legacy-v2", "managed")?;
        store.save_checkpoint(&checkpoint_only).await?;
        assert!(!store.runtime_owner_path("legacy-pending")?.exists());
        let restored = store
            .get_checkpoint("legacy-v2")
            .await?
            .ok_or_else(|| echo_core::error::RuntimeStateError::NotFound("legacy-v2".to_string()))?
            .restore_messages()?;
        assert!(FileRuntimeStateStore::serialized_eq(
            &restored,
            &checkpoint_only.restore_messages()?
        )?);
        let cursor = super::super::TranscriptProjectionCheckpoint {
            context_only: None,
            generation_id: "legacy-cursor".to_string(),
            next_ordinal: 0,
            projected: Vec::new(),
        };
        let mut cursor_checkpoint = checkpoint("legacy-cursor", "cursor");
        cursor_checkpoint.payload = AgentCheckpoint::prepare_payload(
            vec![crate::llm::types::Message::user("cursor".to_string())],
            Some(cursor.clone()),
        )?;
        store.save_checkpoint(&cursor_checkpoint).await?;
        assert_eq!(
            store
                .get_checkpoint("legacy-cursor")
                .await?
                .ok_or_else(|| {
                    echo_core::error::RuntimeStateError::NotFound("legacy-cursor".to_string())
                })?
                .restore_transcript_projection()?,
            Some(cursor)
        );
        assert!(store.runtime_state_ids("legacy-scope").await?.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_pending_base_revision_fails_closed() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let pending = pending_checkpoint("runtime-base-corrupt", "scope-base-corrupt")?;
        store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-base-corrupt".to_string(),
                runtime_state_id: "runtime-base-corrupt".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: pending,
            })
            .await?;
        let mut owner = store
            .read_runtime_owner_sync("runtime-base-corrupt")?
            .ok_or_else(|| {
                echo_core::error::RuntimeStateError::NotFound("runtime-base-corrupt".to_string())
            })?;
        let checkpoint = owner.checkpoint.as_mut().ok_or_else(|| {
            echo_core::error::RuntimeStateError::NotFound(
                "runtime-base-corrupt checkpoint".to_string(),
            )
        })?;
        let payload = checkpoint.restore_managed_runtime_payload()?.clone();
        let mut debt = payload.pending_transcript_projection.ok_or_else(|| {
            echo_core::error::RuntimeStateError::NotFound("pending debt".to_string())
        })?;
        debt.base_runtime_revision = 99;
        checkpoint.payload = AgentCheckpoint::prepare_managed_payload(
            payload.messages,
            payload.transcript_projection,
            Some(debt),
        )?;
        let path = store.runtime_owner_path("runtime-base-corrupt")?;
        let raw = serde_json::to_vec_pretty(&owner)
            .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
        echo_core::utils::fs::atomic_write(&path, &raw)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        assert!(
            store
                .load_runtime_state("scope-base-corrupt", "runtime-base-corrupt")
                .await
                .is_err()
        );
        assert!(store.get_checkpoint("runtime-base-corrupt").await.is_err());
        assert!(
            store
                .load_scope_authority("scope-base-corrupt")
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(&path).map_err(FileRuntimeStateStore::to_react_err)?,
            raw
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn retry_terminal_failure_remains_durably_blocked() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let initial = pending_checkpoint("runtime-terminal", "scope-terminal")?;
        let created = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-terminal".to_string(),
                runtime_state_id: "runtime-terminal".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: initial.clone(),
            })
            .await?;
        let failure = update_pending_checkpoint(&initial, |pending| {
            pending.base_runtime_revision = 2;
            pending.last_attempt_class =
                Some(super::super::TranscriptProjectionAttemptClass::DeadlineExceeded);
            pending.last_error = Some("attempt one deadline".to_string());
        })?;
        let failed = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-terminal".to_string(),
                runtime_state_id: "runtime-terminal".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: created.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                checkpoint: failure.clone(),
            })
            .await?;
        let dispatch = update_pending_checkpoint(&failure, |pending| {
            pending.attempt = 2;
            pending.base_runtime_revision = 3;
            pending.last_attempt_class = None;
            pending.last_error = None;
        })?;
        let dispatched = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-terminal".to_string(),
                runtime_state_id: "runtime-terminal".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: failed.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 2 },
                checkpoint: dispatch.clone(),
            })
            .await?;
        let terminal = update_pending_checkpoint(&dispatch, |pending| {
            pending.base_runtime_revision = 4;
            pending.last_attempt_class =
                Some(super::super::TranscriptProjectionAttemptClass::SemanticConflict);
            pending.last_error = Some("attempt two semantic conflict".to_string());
        })?;
        let terminal_receipt = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-terminal".to_string(),
                runtime_state_id: "runtime-terminal".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: dispatched.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 3 },
                checkpoint: terminal.clone(),
            })
            .await?;
        let loaded = store
            .load_runtime_state("scope-terminal", "runtime-terminal")
            .await?
            .ok_or_else(|| {
                echo_core::error::RuntimeStateError::NotFound("runtime-terminal".to_string())
            })?;
        let debt = loaded
            .checkpoint
            .ok_or_else(|| {
                echo_core::error::RuntimeStateError::NotFound(
                    "runtime-terminal checkpoint".to_string(),
                )
            })?
            .restore_managed_runtime_payload()?
            .clone()
            .pending_transcript_projection
            .ok_or_else(|| {
                echo_core::error::RuntimeStateError::NotFound("terminal debt".to_string())
            })?;
        assert_eq!(debt.attempt, 2);
        assert_eq!(
            debt.last_attempt_class,
            Some(super::super::TranscriptProjectionAttemptClass::SemanticConflict)
        );
        let retry = update_pending_checkpoint(&terminal, |pending| {
            pending.attempt = 3;
            pending.base_runtime_revision = 5;
            pending.last_attempt_class = None;
            pending.last_error = None;
        })?;
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-terminal".to_string(),
                    runtime_state_id: "runtime-terminal".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: terminal_receipt.scope.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 4 },
                    checkpoint: retry,
                })
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn managed_deadline_expires_in_queue_without_side_effects() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        assert_eq!(
            store.persistence_call_capability(),
            crate::memory::PersistenceCallCapability::AbsoluteDeadlineV1
        );
        let blocker_store = store.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocker = tokio::spawn(async move {
            blocker_store
                .run_blocking("deadline-runtime".to_string(), move |_store, _| {
                    let _ignored = entered_tx.send(());
                    release_rx
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(FileRuntimeStateStore::to_react_err)?;
                    Ok(())
                })
                .await
        });
        entered_rx
            .await
            .map_err(FileRuntimeStateStore::to_react_err)?;
        let context =
            crate::memory::PersistenceCallContext::with_timeout(Duration::from_millis(25))?;
        let queued_store = store.clone();
        let queued = tokio::spawn(async move {
            queued_store
                .compare_and_save_checkpoint_with_context(
                    context,
                    RuntimeCheckpointCasRequest {
                        managed_import: None,
                        scope_id: "deadline-scope".to_string(),
                        runtime_state_id: "deadline-runtime".to_string(),
                        conversation_epoch: Some(1),
                        expected_scope_revision: 0,
                        expected_state_version: RuntimeStateExpectedVersion::Absent,
                        checkpoint: managed_checkpoint("deadline-runtime", "deadline")?,
                    },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        release_tx
            .send(())
            .map_err(FileRuntimeStateStore::to_react_err)?;
        blocker
            .await
            .map_err(FileRuntimeStateStore::to_react_err)??;
        let error = queued
            .await
            .map_err(FileRuntimeStateStore::to_react_err)?
            .err()
            .ok_or_else(|| {
                FileRuntimeStateStore::invalid_state("expired runtime write was accepted")
            })?;
        assert!(matches!(
            error,
            ReactError::RuntimeState(error)
                if matches!(
                    error.as_ref(),
                    echo_core::error::RuntimeStateError::DeadlineExceeded(_)
                )
        ));
        assert!(
            store
                .load_runtime_state("deadline-scope", "deadline-runtime")
                .await?
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_runtime_state_requests_have_no_durable_side_effects()
    -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let applied = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-validation".to_string(),
                runtime_state_id: "runtime-validation".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint("runtime-validation", "original")?,
            })
            .await?;
        let authority_before = applied.scope;

        let mut invalid_retirement = RuntimeGenerationRetireRequest::prepare(
            "scope-validation",
            "runtime-validation",
            authority_before.revision,
            RuntimeStateExpectedVersion::Managed { revision: 1 },
        )?;
        invalid_retirement.payload_digest = "tampered".to_string();
        assert!(
            store
                .retire_runtime_generation(invalid_retirement)
                .await
                .is_err()
        );

        let delete = crate::memory::ManagedConversationDelete::prepare("scope-validation", 1)?;
        let mut invalid_scope_retirement = ScopeRetirementRequest::prepare(
            "scope-validation",
            authority_before.revision,
            &delete,
        )?;
        invalid_scope_retirement.payload_digest = "tampered".to_string();
        assert!(
            store
                .begin_scope_retirement(invalid_scope_retirement)
                .await
                .is_err()
        );

        let mut malformed_checkpoint = managed_checkpoint("runtime-validation", "invalid")?;
        malformed_checkpoint.payload.schema_version = 0;
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-validation".to_string(),
                    runtime_state_id: "runtime-validation".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: authority_before.revision,
                    expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                    checkpoint: malformed_checkpoint,
                })
                .await
                .is_err()
        );

        assert_eq!(
            store.load_scope_authority("scope-validation").await?,
            Some(authority_before)
        );
        let state = store
            .load_runtime_state("scope-validation", "runtime-validation")
            .await?
            .ok_or_else(|| FileRuntimeStateStore::to_react_err("runtime state disappeared"))?;
        assert_eq!(state.version, RuntimeStateVersion::Managed { revision: 1 });
        assert!(
            state
                .checkpoint
                .is_some_and(
                    |checkpoint| checkpoint.payload.messages.iter().any(|message| message
                        .text_content()
                        .is_some_and(|text| text.contains("original")))
                )
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_runtime_scope_saga_fails_closed() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let path = store.scope_owner_path("scope-corrupt")?;
        let active_with_manifest = RuntimeScopeOwner {
            version: RUNTIME_SCOPE_RECORD_VERSION,
            authority: RuntimeScopeAuthority {
                scope_id: "scope-corrupt".to_string(),
                conversation_epoch: Some(1),
                revision: 1,
                lifecycle: RuntimeScopeLifecycle::Active,
            },
            current_retirement: Some(retirement_manifest("scope-corrupt", 1)?),
            completed_retirements: Vec::new(),
        };
        let raw = serde_json::to_vec_pretty(&active_with_manifest)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        echo_core::utils::fs::atomic_write(&path, &raw)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        assert!(store.load_scope_authority("scope-corrupt").await.is_err());
        assert!(
            store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-corrupt".to_string(),
                    runtime_state_id: "runtime-corrupt".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: 1,
                    expected_state_version: RuntimeStateExpectedVersion::Absent,
                    checkpoint: managed_checkpoint("runtime-corrupt", "must not persist")?,
                })
                .await
                .is_err()
        );
        assert!(!store.runtime_owner_path("runtime-corrupt")?.exists());

        let retiring_epoch_mismatch = RuntimeScopeOwner {
            version: RUNTIME_SCOPE_RECORD_VERSION,
            authority: RuntimeScopeAuthority {
                scope_id: "scope-corrupt".to_string(),
                conversation_epoch: Some(1),
                revision: 1,
                lifecycle: RuntimeScopeLifecycle::Retiring,
            },
            current_retirement: Some(retirement_manifest("scope-corrupt", 2)?),
            completed_retirements: Vec::new(),
        };
        let raw = serde_json::to_vec_pretty(&retiring_epoch_mismatch)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        echo_core::utils::fs::atomic_write(&path, &raw)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        assert!(store.load_scope_authority("scope-corrupt").await.is_err());

        let mut identity_mismatch = retirement_manifest("scope-corrupt", 1)?;
        identity_mismatch.payload_digest = "tampered".to_string();
        let retiring_identity_mismatch = RuntimeScopeOwner {
            version: RUNTIME_SCOPE_RECORD_VERSION,
            authority: RuntimeScopeAuthority {
                scope_id: "scope-corrupt".to_string(),
                conversation_epoch: Some(1),
                revision: 1,
                lifecycle: RuntimeScopeLifecycle::Retiring,
            },
            current_retirement: Some(identity_mismatch),
            completed_retirements: Vec::new(),
        };
        let raw = serde_json::to_vec_pretty(&retiring_identity_mismatch)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        echo_core::utils::fs::atomic_write(&path, &raw)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        assert!(store.load_scope_authority("scope-corrupt").await.is_err());

        let checkpoint = managed_checkpoint("runtime-false-drop", "still-active")?;
        let created = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-false-drop".to_string(),
                runtime_state_id: "runtime-false-drop".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint,
            })
            .await?;
        let delete = crate::memory::ManagedConversationDelete::prepare("scope-false-drop", 1)?;
        let dropped_item = ScopeRetirementItem {
            runtime_state_id: "runtime-false-drop".to_string(),
            state_version: RuntimeStateVersion::Managed { revision: 1 },
            pending_operation_id: None,
            status: ScopeRetirementItemStatus::DroppedByDelete,
        };
        let manifest = ScopeRetirementManifest {
            delete_operation_id: delete.operation_id.clone(),
            payload_digest: delete.payload_digest.clone(),
            expected_conversation_epoch: 1,
            items: vec![dropped_item.clone()],
            conversation_delete_receipt: None,
        };
        let false_drop_path = store.scope_owner_path("scope-false-drop")?;
        let false_drop = RuntimeScopeOwner {
            version: RUNTIME_SCOPE_RECORD_VERSION,
            authority: RuntimeScopeAuthority {
                lifecycle: RuntimeScopeLifecycle::Retiring,
                revision: created.scope.revision.saturating_add(1),
                ..created.scope.clone()
            },
            current_retirement: Some(manifest.clone()),
            completed_retirements: Vec::new(),
        };
        let raw = serde_json::to_vec_pretty(&false_drop)
            .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
        echo_core::utils::fs::atomic_write(&false_drop_path, &raw)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        let runtime_path = store.runtime_owner_path("runtime-false-drop")?;
        let runtime_before =
            std::fs::read(&runtime_path).map_err(FileRuntimeStateStore::to_react_err)?;
        assert!(
            store
                .continue_scope_retirement(
                    "scope-false-drop",
                    &delete.operation_id,
                    false_drop.authority.revision,
                    ScopeRetirementAdvance::Complete,
                )
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(&runtime_path).map_err(FileRuntimeStateStore::to_react_err)?,
            runtime_before
        );

        let mut duplicate = false_drop.clone();
        duplicate
            .current_retirement
            .as_mut()
            .ok_or_else(|| {
                echo_core::error::RuntimeStateError::NotFound(
                    "test retirement manifest".to_string(),
                )
            })?
            .items
            .push(dropped_item);
        let raw = serde_json::to_vec_pretty(&duplicate)
            .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
        echo_core::utils::fs::atomic_write(&false_drop_path, &raw)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        assert!(
            store
                .load_scope_authority("scope-false-drop")
                .await
                .is_err()
        );

        let mut forged_receipt = manifest;
        forged_receipt.conversation_delete_receipt =
            Some(crate::memory::ManagedConversationDeleteReceipt {
                operation_id: delete.operation_id,
                payload_digest: delete.payload_digest,
                deleted_epoch: 1,
                retention_floor_epoch: 0,
                status: crate::memory::ManagedConversationDeleteStatus::EpochConflict,
            });
        let forged = RuntimeScopeOwner {
            current_retirement: Some(forged_receipt),
            ..false_drop.clone()
        };
        let raw = serde_json::to_vec_pretty(&forged)
            .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
        echo_core::utils::fs::atomic_write(&false_drop_path, &raw)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        assert!(
            store
                .load_scope_authority("scope-false-drop")
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(&runtime_path).map_err(FileRuntimeStateStore::to_react_err)?,
            runtime_before
        );

        let incomplete_manifest = retirement_manifest("scope-false-drop", 1)?;
        let incomplete_history = RuntimeScopeOwner {
            version: RUNTIME_SCOPE_RECORD_VERSION,
            authority: RuntimeScopeAuthority {
                scope_id: "scope-false-drop".to_string(),
                conversation_epoch: Some(1),
                revision: false_drop.authority.revision.saturating_add(1),
                lifecycle: RuntimeScopeLifecycle::Active,
            },
            current_retirement: None,
            completed_retirements: vec![ScopeRetirementReceipt {
                scope: RuntimeScopeAuthority {
                    scope_id: "scope-false-drop".to_string(),
                    conversation_epoch: Some(1),
                    revision: false_drop.authority.revision,
                    lifecycle: RuntimeScopeLifecycle::Tombstoned,
                },
                manifest: incomplete_manifest,
                dropped_operation_ids: Vec::new(),
                retention_floor_epoch: 0,
                status: ScopeRetirementStatus::InProgress,
            }],
        };
        let raw = serde_json::to_vec_pretty(&incomplete_history)
            .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
        echo_core::utils::fs::atomic_write(&false_drop_path, &raw)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        assert!(
            store
                .load_scope_authority("scope-false-drop")
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn runtime_state_scope_retirement_replays_and_isolates_new_incarnation()
    -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let first_request = RuntimeCheckpointCasRequest {
            managed_import: None,
            scope_id: "scope-a".to_string(),
            runtime_state_id: "runtime-a1".to_string(),
            conversation_epoch: Some(10),
            expected_scope_revision: 0,
            expected_state_version: RuntimeStateExpectedVersion::Absent,
            checkpoint: managed_checkpoint("runtime-a1", "one")?,
        };
        let first = store
            .compare_and_save_checkpoint(first_request.clone())
            .await?;
        let second = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-a2".to_string(),
                conversation_epoch: Some(10),
                expected_scope_revision: first.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint("runtime-a2", "two")?,
            })
            .await?;
        assert_eq!(
            store
                .compare_and_save_checkpoint(first_request)
                .await?
                .status,
            RuntimeCheckpointCasStatus::AlreadyCurrent
        );
        let delete = crate::memory::ManagedConversationDelete::prepare("scope-a", 10)?;
        let request = ScopeRetirementRequest::prepare("scope-a", second.scope.revision, &delete)?;
        let begun = store.begin_scope_retirement(request.clone()).await?;
        assert_eq!(begun.status, ScopeRetirementStatus::Begun);
        assert_eq!(begun.manifest.items.len(), 2);
        assert_eq!(begun.retention_floor_epoch, 0);

        let premature_drop = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                begun.scope.revision,
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id: "runtime-a1".to_string(),
                    pending_operation_id: None,
                },
            )
            .await?;
        assert_eq!(premature_drop.status, ScopeRetirementStatus::InProgress);
        assert_eq!(premature_drop.scope.revision, begun.scope.revision);
        assert_eq!(premature_drop.retention_floor_epoch, 0);
        assert!(store.get_checkpoint("runtime-a1").await?.is_some());

        let expired = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                begun.scope.revision,
                ScopeRetirementAdvance::ConversationDeleted {
                    receipt: crate::memory::ManagedConversationDeleteReceipt {
                        operation_id: request.delete_operation_id.clone(),
                        payload_digest: request.payload_digest.clone(),
                        deleted_epoch: 10,
                        retention_floor_epoch: 11,
                        status: crate::memory::ManagedConversationDeleteStatus::ReceiptExpired,
                    },
                },
            )
            .await?;
        assert_eq!(expired.status, ScopeRetirementStatus::ReceiptExpired);
        assert_eq!(expired.retention_floor_epoch, 11);

        let conversation = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                begun.scope.revision,
                ScopeRetirementAdvance::ConversationDeleted {
                    receipt: crate::memory::ManagedConversationDeleteReceipt {
                        operation_id: request.delete_operation_id.clone(),
                        payload_digest: request.payload_digest.clone(),
                        deleted_epoch: 10,
                        retention_floor_epoch: 1,
                        status: crate::memory::ManagedConversationDeleteStatus::Deleted,
                    },
                },
            )
            .await?;
        let conversation_replay = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                begun.scope.revision,
                ScopeRetirementAdvance::ConversationDeleted {
                    receipt: crate::memory::ManagedConversationDeleteReceipt {
                        operation_id: request.delete_operation_id.clone(),
                        payload_digest: request.payload_digest.clone(),
                        deleted_epoch: 10,
                        retention_floor_epoch: 2,
                        status: crate::memory::ManagedConversationDeleteStatus::AlreadyDeleted,
                    },
                },
            )
            .await?;
        assert_eq!(
            conversation_replay.scope.revision,
            conversation.scope.revision.saturating_add(1)
        );
        assert_eq!(conversation_replay.retention_floor_epoch, 2);
        let dropped_first = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                conversation_replay.scope.revision,
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id: "runtime-a1".to_string(),
                    pending_operation_id: None,
                },
            )
            .await?;
        let replayed = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                conversation_replay.scope.revision,
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id: "runtime-a1".to_string(),
                    pending_operation_id: None,
                },
            )
            .await?;
        assert_eq!(replayed.scope.revision, dropped_first.scope.revision);
        let dropped_second = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                dropped_first.scope.revision,
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id: "runtime-a2".to_string(),
                    pending_operation_id: None,
                },
            )
            .await?;
        let completed = store
            .continue_scope_retirement(
                "scope-a",
                &request.delete_operation_id,
                dropped_second.scope.revision,
                ScopeRetirementAdvance::Complete,
            )
            .await?;
        assert_eq!(completed.status, ScopeRetirementStatus::Completed);
        assert_eq!(completed.scope.lifecycle, RuntimeScopeLifecycle::Tombstoned);

        let old_epoch_reopen = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-old-epoch".to_string(),
                conversation_epoch: Some(10),
                expected_scope_revision: completed.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint("runtime-old-epoch", "stale")?,
            })
            .await?;
        assert_eq!(
            old_epoch_reopen.status,
            RuntimeCheckpointCasStatus::ScopeFenced
        );

        let next = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-a3".to_string(),
                conversation_epoch: Some(11),
                expected_scope_revision: completed.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint("runtime-a3", "three")?,
            })
            .await?;
        assert_eq!(next.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(next.scope.lifecycle, RuntimeScopeLifecycle::Active);
        assert_eq!(next.scope.conversation_epoch, Some(11));
        let lost_ack = store.begin_scope_retirement(request.clone()).await?;
        assert_eq!(lost_ack.status, ScopeRetirementStatus::AlreadyCompleted);
        assert_eq!(lost_ack.scope, completed.scope);
        lost_ack.validate()?;

        let second_delete = crate::memory::ManagedConversationDelete::prepare("scope-a", 11)?;
        let second_request =
            ScopeRetirementRequest::prepare("scope-a", next.scope.revision, &second_delete)?;
        let second_begun = store.begin_scope_retirement(second_request.clone()).await?;
        assert_eq!(second_begun.status, ScopeRetirementStatus::Begun);
        assert_eq!(second_begun.manifest.items.len(), 1);
        let second_conversation = store
            .continue_scope_retirement(
                "scope-a",
                &second_request.delete_operation_id,
                second_begun.scope.revision,
                ScopeRetirementAdvance::ConversationDeleted {
                    receipt: crate::memory::ManagedConversationDeleteReceipt {
                        operation_id: second_request.delete_operation_id.clone(),
                        payload_digest: second_request.payload_digest.clone(),
                        deleted_epoch: 11,
                        retention_floor_epoch: 10,
                        status: crate::memory::ManagedConversationDeleteStatus::Deleted,
                    },
                },
            )
            .await?;
        let second_dropped = store
            .continue_scope_retirement(
                "scope-a",
                &second_request.delete_operation_id,
                second_conversation.scope.revision,
                ScopeRetirementAdvance::GenerationDropped {
                    runtime_state_id: "runtime-a3".to_string(),
                    pending_operation_id: None,
                },
            )
            .await?;
        let second_completed = store
            .continue_scope_retirement(
                "scope-a",
                &second_request.delete_operation_id,
                second_dropped.scope.revision,
                ScopeRetirementAdvance::Complete,
            )
            .await?;
        assert_eq!(second_completed.status, ScopeRetirementStatus::Completed);
        let authority_before_old_replay = store
            .load_scope_authority("scope-a")
            .await?
            .ok_or_else(|| FileRuntimeStateStore::to_react_err("scope authority disappeared"))?;
        let expired_old_receipt = store.begin_scope_retirement(request.clone()).await?;
        assert_eq!(
            expired_old_receipt.status,
            ScopeRetirementStatus::ReceiptExpired
        );
        assert_eq!(expired_old_receipt.retention_floor_epoch, 10);
        assert_eq!(expired_old_receipt.scope, completed.scope);
        expired_old_receipt.validate()?;
        assert_eq!(
            store.load_scope_authority("scope-a").await?,
            Some(authority_before_old_replay.clone())
        );

        let mut invalid_request = request;
        invalid_request.payload_digest = "different-digest".to_string();
        assert!(store.begin_scope_retirement(invalid_request).await.is_err());
        assert_eq!(
            store.load_scope_authority("scope-a").await?,
            Some(authority_before_old_replay)
        );
        let stale_delete = crate::memory::ManagedConversationDelete::prepare("scope-a", 9)?;
        let stale_delete = store
            .begin_scope_retirement(ScopeRetirementRequest::prepare(
                "scope-a",
                second_completed.scope.revision,
                &stale_delete,
            )?)
            .await?;
        assert_eq!(stale_delete.status, ScopeRetirementStatus::EpochConflict);
        assert_eq!(
            store
                .load_scope_authority("scope-a")
                .await?
                .map(|scope| scope.conversation_epoch),
            Some(Some(11))
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn owner_first_crash_cut_repairs_scope_revision() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let applied = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-a".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint("runtime-a", "one")?,
            })
            .await?;
        assert_eq!(applied.scope.revision, 1);

        let mut owner = store
            .read_runtime_owner_sync("runtime-a")?
            .ok_or_else(|| ReactError::Other("runtime owner missing".to_string()))?;
        owner.state_version = RuntimeStateVersion::Managed { revision: 2 };
        owner.scope_revision = 2;
        owner.checkpoint = Some(managed_checkpoint("runtime-a", "two")?);
        store.write_runtime_owner_sync(&owner)?;
        drop(store);

        let restarted = FileRuntimeStateStore::new(&tmp)?;
        let authority = restarted
            .load_scope_authority("scope-a")
            .await?
            .ok_or_else(|| ReactError::Other("scope authority missing".to_string()))?;
        assert_eq!(authority.revision, 2);
        let snapshot = restarted
            .load_runtime_state("scope-a", "runtime-a")
            .await?
            .ok_or_else(|| ReactError::Other("runtime state missing".to_string()))?;
        assert_eq!(
            snapshot.version,
            RuntimeStateVersion::Managed { revision: 2 }
        );
        assert_eq!(
            snapshot.checkpoint.map(|checkpoint| checkpoint.payload),
            Some(managed_checkpoint("runtime-a", "two")?.payload)
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn current_unmanaged_deleting_cut_is_absent_to_revisioned_authority()
    -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        store
            .save_checkpoint_for_scope("scope-a", &checkpoint("legacy-cut", "legacy"))
            .await?;
        assert!(store.mark_runtime_deleting_sync("scope-a", "legacy-cut")?);
        let legacy_path = store.runtime_owner_path("legacy-cut")?;
        drop(store);

        let restarted = FileRuntimeStateStore::new(&tmp)?;
        let applied = restarted
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-a".to_string(),
                runtime_state_id: "runtime-new".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint("runtime-new", "new")?,
            })
            .await?;
        assert_eq!(applied.status, RuntimeCheckpointCasStatus::Applied);
        assert!(
            restarted
                .load_runtime_state("scope-a", "legacy-cut")
                .await?
                .is_none()
        );
        assert!(!legacy_path.exists());
        assert_eq!(
            restarted.runtime_state_ids("scope-a").await?,
            vec!["runtime-new".to_string()]
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn authoritative_scan_never_unlinks_current_unmanaged_reclaim() -> crate::error::Result<()>
    {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        store
            .save_checkpoint_for_scope("scope-a", &checkpoint("shared", "legacy"))
            .await?;
        assert!(store.mark_runtime_deleting_sync("scope-a", "shared")?);
        let owner_path = store.runtime_owner_path("shared")?;
        assert!(store.runtime_records_sync()?.is_empty());
        assert!(owner_path.exists());

        store
            .save_checkpoint_for_scope("scope-b", &checkpoint("shared", "reclaimed"))
            .await?;
        let scanned = store.runtime_records_sync()?;
        assert_eq!(scanned.len(), 1);
        assert_eq!(
            scanned.first().map(|owner| owner.scope_id.as_str()),
            Some("scope-b")
        );
        assert_eq!(
            store
                .get_checkpoint("shared")
                .await?
                .map(|checkpoint| checkpoint.payload),
            Some(checkpoint("shared", "reclaimed").payload)
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn generation_retirement_waits_for_pending_projection() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let initial = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-p".to_string(),
                runtime_state_id: "runtime-p".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Absent,
                checkpoint: managed_checkpoint("runtime-p", "initial")?,
            })
            .await?;
        let pending = store
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                managed_import: None,
                scope_id: "scope-p".to_string(),
                runtime_state_id: "runtime-p".to_string(),
                conversation_epoch: Some(1),
                expected_scope_revision: initial.scope.revision,
                expected_state_version: RuntimeStateExpectedVersion::Managed { revision: 1 },
                checkpoint: pending_checkpoint_at_revision("runtime-p", "scope-p", 2)?,
            })
            .await?;
        let retirement = store
            .retire_runtime_generation(RuntimeGenerationRetireRequest::prepare(
                "scope-p",
                "runtime-p",
                pending.scope.revision,
                RuntimeStateExpectedVersion::Managed { revision: 2 },
            )?)
            .await?;
        assert_eq!(
            retirement.status,
            RuntimeGenerationRetireStatus::PendingProjection
        );
        assert!(store.get_checkpoint("runtime-p").await?.is_some());
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_generation_writers_cannot_overwrite_each_other() -> crate::error::Result<()>
    {
        let tmp = tmp_base();
        let first_store = FileRuntimeStateStore::new(&tmp)?;
        let second_store = FileRuntimeStateStore::new(&tmp)?;
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let first_barrier = Arc::clone(&barrier);
        let first = tokio::spawn(async move {
            first_barrier.wait().await;
            first_store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-c".to_string(),
                    runtime_state_id: "runtime-c".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: 0,
                    expected_state_version: RuntimeStateExpectedVersion::Absent,
                    checkpoint: managed_checkpoint("runtime-c", "first")?,
                })
                .await
        });
        let second_barrier = Arc::clone(&barrier);
        let second = tokio::spawn(async move {
            second_barrier.wait().await;
            second_store
                .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                    managed_import: None,
                    scope_id: "scope-c".to_string(),
                    runtime_state_id: "runtime-c".to_string(),
                    conversation_epoch: Some(1),
                    expected_scope_revision: 0,
                    expected_state_version: RuntimeStateExpectedVersion::Absent,
                    checkpoint: managed_checkpoint("runtime-c", "second")?,
                })
                .await
        });
        barrier.wait().await;
        let first = first.await.map_err(FileRuntimeStateStore::to_react_err)??;
        let second = second
            .await
            .map_err(FileRuntimeStateStore::to_react_err)??;
        let statuses = [first.status, second.status];
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == RuntimeCheckpointCasStatus::Applied)
                .count(),
            1
        );
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == RuntimeCheckpointCasStatus::RevisionConflict)
                .count(),
            1
        );
        let authority = FileRuntimeStateStore::new(&tmp)?
            .load_scope_authority("scope-c")
            .await?
            .ok_or_else(|| ReactError::Other("concurrent scope missing".to_string()))?;
        assert_eq!(authority.revision, 1);
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn file_runtime_state_lifecycle() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;

        let checkpoint = AgentCheckpoint {
            conversation_id: "conv-1".to_string(),
            payload: AgentCheckpoint::prepare_payload(Vec::new(), None)?,

            active_skills: vec!["coding".to_string()],
            blocked_reason: None,
            working_dir: None,
            timestamp: Utc::now(),
        };
        store.save_checkpoint(&checkpoint).await?;
        let cp = store
            .get_checkpoint("conv-1")
            .await?
            .ok_or_else(|| ReactError::Other("checkpoint missing after save".to_string()))?;
        assert_eq!(cp.active_skills, vec!["coding"]);

        store.clear_conversation("conv-1").await?;
        assert!(store.get_checkpoint("conv-1").await?.is_none());

        // clear on a never-existing conversation is a no-op.
        store.clear_conversation("never").await?;

        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn scoped_incarnations_survive_restart_and_reset_is_sender_local()
    -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        store
            .save_checkpoint_for_scope("alice", &checkpoint("alice-1", "alice one"))
            .await?;
        store
            .save_checkpoint_for_scope("alice", &checkpoint("alice-2", "alice two"))
            .await?;
        store
            .save_checkpoint_for_scope("bob", &checkpoint("bob-1", "bob one"))
            .await?;
        assert!(
            store
                .save_checkpoint_for_scope("bob", &checkpoint("alice-2", "wrong owner"))
                .await
                .is_err()
        );
        drop(store);

        let restarted = FileRuntimeStateStore::new(&tmp)?;
        assert_eq!(
            restarted.runtime_state_ids("alice").await?,
            vec!["alice-1".to_string(), "alice-2".to_string()]
        );
        assert!(
            restarted
                .clear_runtime_state("alice", "bob-1")
                .await
                .is_err()
        );
        assert!(
            restarted
                .clear_runtime_state("bob-1", "bob-1")
                .await
                .is_err()
        );
        assert!(
            restarted
                .clear_runtime_state_scope("bob-1")
                .await?
                .runtime_state_ids
                .is_empty()
        );
        assert!(restarted.clear_conversation("bob-1").await.is_err());
        assert!(restarted.get_checkpoint("bob-1").await?.is_some());
        let reset = restarted.clear_runtime_state("alice", "alice-1").await?;
        assert!(reset.checkpoint_removed);
        assert_eq!(
            restarted.runtime_state_ids("alice").await?,
            vec!["alice-2".to_string()]
        );
        assert!(restarted.get_checkpoint("alice-1").await?.is_none());
        assert!(restarted.get_checkpoint("alice-2").await?.is_some());
        assert_eq!(
            restarted
                .get_checkpoint("alice-2")
                .await?
                .map(|checkpoint| checkpoint.payload),
            Some(checkpoint("alice-2", "alice two").payload)
        );
        assert!(restarted.get_checkpoint("bob-1").await?.is_some());
        assert_eq!(
            restarted.runtime_state_ids("bob").await?,
            vec!["bob-1".to_string()]
        );

        restarted
            .save_checkpoint_for_scope("scope-a", &checkpoint("scope-a-1", "owned by a"))
            .await?;
        restarted
            .save_checkpoint_for_scope("scope-b", &checkpoint("scope-a", "owned by b"))
            .await?;
        let same_name = restarted.clear_runtime_state_scope("scope-a").await?;
        assert_eq!(same_name.runtime_state_ids, vec!["scope-a-1".to_string()]);
        assert!(restarted.get_checkpoint("scope-a-1").await?.is_none());
        assert!(restarted.get_checkpoint("scope-a").await?.is_some());
        assert_eq!(
            restarted.runtime_state_ids("scope-b").await?,
            vec!["scope-a".to_string()]
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_scopes_cannot_claim_one_runtime_identity() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(3));
        let first_store = store.clone();
        let first_barrier = std::sync::Arc::clone(&barrier);
        let first = tokio::spawn(async move {
            first_barrier.wait().await;
            first_store
                .save_checkpoint_for_scope("scope-a", &checkpoint("shared-runtime", "a"))
                .await
        });
        // A separately constructed handle for the same canonical root must
        // share the fixed process authority, not create per-ID lock files.
        let second_store = FileRuntimeStateStore::new(&tmp)?;
        let second_barrier = std::sync::Arc::clone(&barrier);
        let second = tokio::spawn(async move {
            second_barrier.wait().await;
            second_store
                .save_checkpoint_for_scope("scope-b", &checkpoint("shared-runtime", "b"))
                .await
        });
        barrier.wait().await;
        let first = first.await.map_err(FileRuntimeStateStore::to_react_err)?;
        let second = second.await.map_err(FileRuntimeStateStore::to_react_err)?;
        assert_ne!(first.is_ok(), second.is_ok());

        let scope_a = store.runtime_state_ids("scope-a").await?;
        let scope_b = store.runtime_state_ids("scope-b").await?;
        assert_eq!(scope_a.len().saturating_add(scope_b.len()), 1);
        assert!(
            scope_a.first().map(String::as_str) == Some("shared-runtime")
                || scope_b.first().map(String::as_str) == Some("shared-runtime")
        );
        assert!(store.get_checkpoint("shared-runtime").await?.is_some());
        assert!(!tmp.join("runtime_state").join("_locks").exists());
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn managed_reset_retires_runtime_without_guessing_incarnation_delete()
    -> crate::error::Result<()> {
        use crate::memory::{
            ConversationStore, EnsureConversationProjectionRequest, FileConversationStore,
            NewConversation,
        };

        let tmp = tmp_base();
        let runtime = FileRuntimeStateStore::new(&tmp)?;
        let conversations = FileConversationStore::new(&tmp)?;
        for conversation_id in ["alice", "bob"] {
            conversations
                .ensure_conversation(NewConversation {
                    conversation_id: conversation_id.to_string(),
                    user_id: "default".to_string(),
                    agent_type: None,
                    title: None,
                })
                .await?;
            let messages = crate::memory::project_messages(
                conversation_id,
                &[crate::llm::types::Message::user(format!(
                    "{conversation_id} transcript"
                ))],
            )?;
            conversations
                .save_messages(conversation_id, &messages)
                .await?;
        }
        runtime
            .save_checkpoint_for_scope("alice", &checkpoint("alice-1", "one"))
            .await?;
        runtime
            .save_checkpoint_for_scope("alice", &checkpoint("alice-2", "two"))
            .await?;
        runtime
            .save_checkpoint_for_scope("bob", &checkpoint("bob-1", "bob"))
            .await?;

        for runtime_state_id in ["alice-1", "bob-1"] {
            conversations
                .ensure_conversation(NewConversation {
                    conversation_id: runtime_state_id.to_string(),
                    user_id: "default".to_string(),
                    agent_type: None,
                    title: None,
                })
                .await?;
            let incarnation_messages = crate::memory::project_messages(
                runtime_state_id,
                &[crate::llm::types::Message::user(format!(
                    "{runtime_state_id} incarnation-only transcript"
                ))],
            )?;
            conversations
                .save_messages(runtime_state_id, &incarnation_messages)
                .await?;
        }

        assert!(
            super::super::clear_persisted_runtime_incarnation(
                &conversations,
                &runtime,
                "alice",
                "bob-1",
            )
            .await
            .is_err()
        );
        assert!(conversations.get_conversation("bob-1").await?.is_some());

        super::super::clear_persisted_runtime_incarnation(
            &conversations,
            &runtime,
            "alice",
            "alice-1",
        )
        .await?;
        assert_eq!(conversations.count_messages("alice").await?, 1);
        assert!(conversations.get_conversation("alice-1").await?.is_some());

        let authority = conversations
            .ensure_projection_epoch(EnsureConversationProjectionRequest {
                conversation: NewConversation {
                    conversation_id: "alice".to_string(),
                    user_id: "default".to_string(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await?;
        let delete =
            crate::memory::ManagedConversationDelete::prepare("alice", authority.authority.epoch)?;
        let deleted =
            super::super::delete_persisted_conversation_managed(&conversations, &runtime, delete)
                .await?;
        assert_eq!(deleted.runtime_state_ids, vec!["alice-2".to_string()]);
        assert!(conversations.get_conversation("alice").await?.is_none());
        assert!(conversations.get_conversation("alice-1").await?.is_some());
        assert!(runtime.get_checkpoint("alice-1").await?.is_none());
        assert!(runtime.get_checkpoint("alice-2").await?.is_none());
        assert_eq!(
            runtime.runtime_state_ids("alice").await?,
            vec!["alice-1".to_string(), "alice-2".to_string()]
        );
        assert!(conversations.get_conversation("bob").await?.is_some());
        assert!(conversations.get_conversation("bob-1").await?.is_some());
        assert!(runtime.get_checkpoint("bob-1").await?.is_some());

        drop(conversations);
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn current_raw_owner_is_explicit_and_can_be_cas_adopted_after_reopen()
    -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let checkpoint = checkpoint("current-owner", "中文记录");
        store
            .save_checkpoint_for_scope("current-scope", &checkpoint)
            .await?;
        let raw = std::fs::read(store.runtime_owner_path("current-owner")?)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        let value: serde_json::Value = serde_json::from_slice(&raw)
            .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
        assert_eq!(value.get("version"), Some(&serde_json::json!(2)));
        assert!(
            value
                .get("state_version")
                .and_then(|value| value.get("unmanaged"))
                .is_some()
        );
        let index: serde_json::Value = serde_json::from_slice(
            &std::fs::read(store.scope_index_path("current-scope")?)
                .map_err(FileRuntimeStateStore::to_react_err)?,
        )
        .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
        assert_eq!(
            index.get("version"),
            Some(&serde_json::json!(1)),
            "scope index当前版本不随owner格式退役"
        );
        drop(store);
        let reopened = FileRuntimeStateStore::new(&tmp)?;
        let observed = reopened
            .load_runtime_state("current-scope", "current-owner")
            .await?
            .ok_or_else(|| ReactError::Other("current raw owner missing".into()))?;
        let RuntimeStateVersion::Unmanaged { digest } = observed.version else {
            return Err(ReactError::Other("current raw mode changed".into()));
        };
        let adopted = reopened
            .compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
                scope_id: "current-scope".into(),
                runtime_state_id: "current-owner".into(),
                conversation_epoch: Some(1),
                expected_scope_revision: 0,
                expected_state_version: RuntimeStateExpectedVersion::Unmanaged { digest },
                checkpoint: managed_checkpoint("current-owner", "new typed state")?,
                managed_import: None,
            })
            .await?;
        assert_eq!(adopted.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            adopted.version,
            RuntimeStateVersion::Managed { revision: 1 }
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn current_owner_decoder_rejects_implicit_mode_and_old_version_without_mutation()
    -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        store
            .save_checkpoint_for_scope("current-scope", &checkpoint("strict-owner", "record"))
            .await?;
        let path = store.runtime_owner_path("strict-owner")?;
        let original = std::fs::read(&path).map_err(FileRuntimeStateStore::to_react_err)?;
        let value: serde_json::Value = serde_json::from_slice(&original)
            .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
        for corruption in 0..4 {
            let mut invalid = value.clone();
            let object = invalid
                .as_object_mut()
                .ok_or_else(|| ReactError::Other("fixture owner not object".into()))?;
            match corruption {
                0 => {
                    object.remove("state_version");
                }
                1 => {
                    object.insert("version".into(), serde_json::json!(1));
                }
                2 => {
                    object.insert("state_version".into(), serde_json::Value::Null);
                }
                _ => {
                    let unmanaged = object
                        .get_mut("state_version")
                        .and_then(serde_json::Value::as_object_mut)
                        .and_then(|version| version.get_mut("unmanaged"))
                        .and_then(serde_json::Value::as_object_mut)
                        .ok_or_else(|| ReactError::Other("raw digest control missing".into()))?;
                    let digest = unmanaged
                        .get("digest")
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| ReactError::Other("raw digest value missing".into()))?;
                    let wrong_digest = digest
                        .chars()
                        .enumerate()
                        .map(|(position, character)| {
                            if position == 0 {
                                if character == '0' { '1' } else { '0' }
                            } else {
                                character
                            }
                        })
                        .collect::<String>();
                    unmanaged.insert("digest".into(), serde_json::json!(wrong_digest));
                }
            }
            let bad = serde_json::to_vec(&invalid)
                .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
            echo_core::utils::fs::atomic_write(&path, &bad)
                .map_err(FileRuntimeStateStore::to_react_err)?;
            assert!(store.get_checkpoint("strict-owner").await.is_err());
            assert_eq!(
                std::fs::read(&path).map_err(FileRuntimeStateStore::to_react_err)?,
                bad,
                "拒绝不自动迁移或修补原记录"
            );
            echo_core::utils::fs::atomic_write(&path, &original)
                .map_err(FileRuntimeStateStore::to_react_err)?;
        }
        assert!(store.get_checkpoint("strict-owner").await?.is_some());
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn every_phase_cut_recovers_and_preserves_exact_owner() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let active = checkpoint("active-cut", "active");
        store.write_runtime_owner_sync(&RuntimeStateOwner {
            version: RUNTIME_STATE_RECORD_VERSION,
            runtime_state_id: "active-cut".to_string(),
            scope_id: "scope-a".to_string(),
            phase: RuntimeStatePhase::Active,
            state_version: RuntimeStateVersion::Unmanaged {
                digest: FileRuntimeStateStore::checkpoint_digest(&active)?,
            },
            checkpoint: Some(active),
            conversation_epoch: None,
            scope_revision: 0,
            scope_lifecycle: RuntimeScopeLifecycle::Active,
            cas_expected_state_version: None,
            cas_expected_scope_revision: 0,
            transcript_ack_proof: None,
        })?;
        drop(store);

        let restarted = FileRuntimeStateStore::new(&tmp)?;
        assert_eq!(
            restarted.runtime_state_ids("scope-a").await?,
            vec!["active-cut".to_string()]
        );
        assert!(
            restarted
                .save_checkpoint_for_scope("scope-b", &checkpoint("active-cut", "wrong"))
                .await
                .is_err()
        );

        restarted
            .save_checkpoint_for_scope("scope-a", &checkpoint("deleting-cut", "delete"))
            .await?;
        restarted.mark_runtime_deleting_sync("scope-a", "deleting-cut")?;
        drop(restarted);
        let after_delete_mark = FileRuntimeStateStore::new(&tmp)?;
        assert!(
            after_delete_mark
                .get_checkpoint("deleting-cut")
                .await?
                .is_none()
        );
        assert_eq!(
            after_delete_mark.runtime_state_ids("scope-a").await?,
            vec!["active-cut".to_string()]
        );
        after_delete_mark
            .save_checkpoint_for_scope("scope-b", &checkpoint("deleting-cut", "reclaimed"))
            .await?;

        after_delete_mark
            .save_checkpoint_for_scope("scope-a", &checkpoint("deleting-claim", "delete"))
            .await?;
        after_delete_mark.mark_runtime_deleting_sync("scope-a", "deleting-claim")?;
        drop(after_delete_mark);
        let after_deleting_claim = FileRuntimeStateStore::new(&tmp)?;
        after_deleting_claim
            .save_checkpoint_for_scope("scope-b", &checkpoint("deleting-claim", "direct reclaim"))
            .await?;

        after_deleting_claim
            .save_checkpoint_for_scope("scope-a", &checkpoint("unlinked-cut", "unlink"))
            .await?;
        assert!(after_deleting_claim.remove_runtime_record_sync("unlinked-cut")?);
        drop(after_deleting_claim);
        let after_unlink = FileRuntimeStateStore::new(&tmp)?;
        assert_eq!(
            after_unlink.runtime_state_ids("scope-a").await?,
            vec!["active-cut".to_string()]
        );
        after_unlink
            .save_checkpoint_for_scope("scope-b", &checkpoint("unlinked-cut", "new owner"))
            .await?;
        assert!(after_unlink.get_checkpoint("active-cut").await?.is_some());
        assert!(after_unlink.get_checkpoint("deleting-cut").await?.is_some());
        assert!(
            after_unlink
                .get_checkpoint("deleting-claim")
                .await?
                .is_some()
        );
        assert!(after_unlink.get_checkpoint("unlinked-cut").await?.is_some());
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_scope_projection_never_overrides_owner_authority() -> crate::error::Result<()>
    {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        store
            .save_checkpoint_for_scope("scope-a", &checkpoint("runtime-a", "a"))
            .await?;
        let projection = store.scope_index_path("scope-a")?;
        echo_core::utils::fs::atomic_write(&projection, b"{ corrupt projection")
            .map_err(FileRuntimeStateStore::to_react_err)?;

        store
            .save_checkpoint_for_scope("scope-a", &checkpoint("runtime-b", "b"))
            .await?;
        assert_eq!(
            store.runtime_state_ids("scope-a").await?,
            vec!["runtime-a".to_string(), "runtime-b".to_string()]
        );

        echo_core::utils::fs::atomic_write(&projection, b"{ corrupt projection")
            .map_err(FileRuntimeStateStore::to_react_err)?;
        assert!(
            store
                .clear_runtime_state("scope-a", "runtime-a")
                .await?
                .checkpoint_removed
        );
        assert_eq!(
            store.runtime_state_ids("scope-a").await?,
            vec!["runtime-b".to_string()]
        );
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn unwritable_scope_projection_cannot_block_enumeration_or_delete()
    -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        store
            .save_checkpoint_for_scope("scope-a", &checkpoint("runtime-a", "a"))
            .await?;
        let projection = store.scope_index_path("scope-a")?;
        let _removed =
            remove_file_durable(&projection).map_err(FileRuntimeStateStore::to_react_err)?;
        std::fs::create_dir(&projection).map_err(FileRuntimeStateStore::to_react_err)?;

        assert_eq!(
            store.runtime_state_ids("scope-a").await?,
            vec!["runtime-a".to_string()]
        );
        assert!(
            store
                .clear_runtime_state("scope-a", "runtime-a")
                .await?
                .checkpoint_removed
        );
        assert!(store.runtime_state_ids("scope-a").await?.is_empty());
        assert!(store.get_checkpoint("runtime-a").await?.is_none());
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_checkpoint_surfaces_as_error() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let path = store.checkpoint_path("c1")?;
        let parent = path.parent().ok_or_else(|| {
            ReactError::Other("checkpoint path has no parent directory".to_string())
        })?;
        std::fs::create_dir_all(parent).map_err(|error| ReactError::Other(error.to_string()))?;
        std::fs::write(path, b"{ not valid json")
            .map_err(|error| ReactError::Other(error.to_string()))?;
        let err = store
            .get_checkpoint("c1")
            .await
            .err()
            .ok_or_else(|| ReactError::Other("corrupt checkpoint was accepted".to_string()))?;
        assert!(err.to_string().contains("parse"));
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn path_traversal_conversation_id_is_rejected() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let err = store
            .get_checkpoint("../escape")
            .await
            .err()
            .ok_or_else(|| ReactError::Other("unsafe conversation id was accepted".to_string()))?;
        assert!(err.to_string().contains("path segment") || err.to_string().contains("unsafe"));
        assert!(
            store
                .save_checkpoint_for_scope("../scope", &checkpoint("safe-runtime", "state"))
                .await
                .is_err()
        );
        assert!(
            store
                .clear_runtime_state("../scope", "safe-runtime")
                .await
                .is_err()
        );
        // No directory was created outside base.
        let parent = tmp
            .parent()
            .ok_or_else(|| ReactError::Other("temporary path has no parent".to_string()))?;
        assert!(!parent.join("escape").exists());
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn exact_utf8_ids_do_not_alias_on_case_folding_filesystems() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let upper = checkpoint("A", "upper");
        let lower = checkpoint("a", "lower");
        let composed = checkpoint("é", "composed");
        let decomposed = checkpoint("e\u{301}", "decomposed");
        let paths = [
            store.checkpoint_path(&upper.conversation_id)?,
            store.checkpoint_path(&lower.conversation_id)?,
            store.checkpoint_path(&composed.conversation_id)?,
            store.checkpoint_path(&decomposed.conversation_id)?,
        ];
        let unique = paths.iter().collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), paths.len());

        tokio::try_join!(
            store.save_checkpoint(&upper),
            store.save_checkpoint(&lower),
            store.save_checkpoint(&composed),
            store.save_checkpoint(&decomposed),
        )?;
        for expected in [&upper, &lower, &composed, &decomposed] {
            let loaded = store
                .get_checkpoint(&expected.conversation_id)
                .await?
                .ok_or_else(|| ReactError::Other("aliased checkpoint is missing".to_string()))?;
            assert_eq!(loaded.conversation_id, expected.conversation_id);
            assert_eq!(loaded.payload, expected.payload);
        }
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn aborted_caller_does_not_cancel_accepted_checkpoint_write() -> crate::error::Result<()>
    {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let caller_store = store.clone();
        let checkpoint = checkpoint("abort", "committed");
        let checkpoint_for_write = checkpoint.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let caller = tokio::spawn(async move {
            caller_store
                .run_blocking("abort".to_string(), move |store, _| {
                    let _ignored = entered_tx.send(());
                    release_rx
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(|error| {
                            ReactError::Other(format!("release checkpoint write: {error}"))
                        })?;
                    store.save_checkpoint_sync(&checkpoint_for_write)
                })
                .await
        });
        entered_rx
            .await
            .map_err(FileRuntimeStateStore::to_react_err)?;
        caller.abort();
        release_tx
            .send(())
            .map_err(FileRuntimeStateStore::to_react_err)?;

        let loaded = tokio::time::timeout(
            Duration::from_secs(2),
            store.get_checkpoint(&checkpoint.conversation_id),
        )
        .await
        .map_err(|_| ReactError::Other("accepted checkpoint write did not settle".to_string()))??
        .ok_or_else(|| ReactError::Other("accepted checkpoint write disappeared".to_string()))?;
        assert_eq!(loaded.payload, checkpoint.payload);
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn save_clear_save_preserves_exact_fifo_after_caller_abort() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let first_checkpoint = checkpoint("aba", "first");
        let final_checkpoint = checkpoint("aba", "final");
        let first_store = store.clone();
        let first_for_operation = first_checkpoint.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let first = tokio::spawn(async move {
            first_store
                .run_blocking("aba".to_string(), move |store, _| {
                    let _ignored = entered_tx.send(());
                    release_rx
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(FileRuntimeStateStore::to_react_err)?;
                    store.save_checkpoint_sync(&first_for_operation)
                })
                .await
        });
        entered_rx
            .await
            .map_err(FileRuntimeStateStore::to_react_err)?;
        first.abort();

        let clear_store = store.clone();
        let clear = tokio::spawn(async move { clear_store.clear_conversation("aba").await });
        tokio::task::yield_now().await;
        assert!(!clear.is_finished());
        let final_store = store.clone();
        let final_for_operation = final_checkpoint.clone();
        let final_save =
            tokio::spawn(async move { final_store.save_checkpoint(&final_for_operation).await });
        tokio::task::yield_now().await;
        assert!(!clear.is_finished());
        assert!(!final_save.is_finished());

        release_tx
            .send(())
            .map_err(FileRuntimeStateStore::to_react_err)?;
        clear.await.map_err(FileRuntimeStateStore::to_react_err)??;
        final_save
            .await
            .map_err(FileRuntimeStateStore::to_react_err)??;
        let loaded = store
            .get_checkpoint("aba")
            .await?
            .ok_or_else(|| ReactError::Other("final checkpoint is missing".to_string()))?;
        assert_eq!(loaded.payload, final_checkpoint.payload);
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        let stable = store
            .get_checkpoint("aba")
            .await?
            .ok_or_else(|| ReactError::Other("stable checkpoint is missing".to_string()))?;
        assert_eq!(stable.payload, final_checkpoint.payload);
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn corrupt_read_and_clear_are_ordered_for_one_conversation() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let path = store.checkpoint_path("corrupt")?;
        let parent = path.parent().ok_or_else(|| {
            ReactError::Other("checkpoint path has no parent directory".to_string())
        })?;
        std::fs::create_dir_all(parent).map_err(FileRuntimeStateStore::to_react_err)?;
        std::fs::write(&path, b"{ invalid json").map_err(FileRuntimeStateStore::to_react_err)?;

        let blocker_store = store.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocker = tokio::spawn(async move {
            blocker_store
                .run_blocking("corrupt".to_string(), move |_, _| {
                    let _ignored = entered_tx.send(());
                    release_rx
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(FileRuntimeStateStore::to_react_err)
                })
                .await
        });
        entered_rx
            .await
            .map_err(FileRuntimeStateStore::to_react_err)?;
        let read_store = store.clone();
        let read = tokio::spawn(async move { read_store.get_checkpoint("corrupt").await });
        tokio::task::yield_now().await;
        let clear_store = store.clone();
        let clear = tokio::spawn(async move { clear_store.clear_conversation("corrupt").await });
        tokio::task::yield_now().await;
        release_tx
            .send(())
            .map_err(FileRuntimeStateStore::to_react_err)?;

        blocker
            .await
            .map_err(FileRuntimeStateStore::to_react_err)??;
        let read_error = read
            .await
            .map_err(FileRuntimeStateStore::to_react_err)?
            .err()
            .ok_or_else(|| ReactError::Other("corrupt checkpoint was accepted".to_string()))?;
        assert!(read_error.to_string().contains("parse"));
        let clear_error = clear
            .await
            .map_err(FileRuntimeStateStore::to_react_err)?
            .err()
            .ok_or_else(|| ReactError::Other("corrupt clear was accepted".to_string()))?;
        assert!(clear_error.to_string().contains("parse"));
        assert!(store.get_checkpoint("corrupt").await.is_err());
        let _removed = remove_file_durable(&path).map_err(FileRuntimeStateStore::to_react_err)?;
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn different_conversations_can_use_distinct_blocking_slots() -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        let first_store = store.clone();
        let second_store = store.clone();
        let (first_entered_tx, first_entered_rx) = tokio::sync::oneshot::channel();
        let (second_entered_tx, second_entered_rx) = tokio::sync::oneshot::channel();
        let (first_release_tx, first_release_rx) = std::sync::mpsc::channel();
        let (second_release_tx, second_release_rx) = std::sync::mpsc::channel();
        let first = tokio::spawn(async move {
            first_store
                .run_blocking("first".to_string(), move |_, _| {
                    let _ignored = first_entered_tx.send(());
                    first_release_rx
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(FileRuntimeStateStore::to_react_err)
                })
                .await
        });
        let second = tokio::spawn(async move {
            second_store
                .run_blocking("second".to_string(), move |_, _| {
                    let _ignored = second_entered_tx.send(());
                    second_release_rx
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(FileRuntimeStateStore::to_react_err)
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            first_entered_rx
                .await
                .map_err(FileRuntimeStateStore::to_react_err)?;
            second_entered_rx
                .await
                .map_err(FileRuntimeStateStore::to_react_err)
        })
        .await
        .map_err(|_| ReactError::Other("distinct conversations were serialized".to_string()))??;
        first_release_tx
            .send(())
            .map_err(FileRuntimeStateStore::to_react_err)?;
        second_release_tx
            .send(())
            .map_err(FileRuntimeStateStore::to_react_err)?;
        first.await.map_err(FileRuntimeStateStore::to_react_err)??;
        second
            .await
            .map_err(FileRuntimeStateStore::to_react_err)??;
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    /// 固定目标上下文、不同无关 owner 数量的冷/暖扫描计数与耗时。
    ///
    /// debug profile、单机同构建内相对比较；不用于 release 生产数值。它验证的是
    /// 目标性质：暖态 load/CAS 的 owner 扫描次数与无关 owner 数量无关（恒为 0），
    /// 冷态仍是一次 O(N) 权威扫描。
    #[tokio::test]
    #[ignore = "profile measurement; run explicitly with --ignored"]
    async fn owner_count_scaling_profile() -> crate::error::Result<()> {
        fn managed_owner(
            runtime_state_id: &str,
            scope_id: &str,
        ) -> crate::error::Result<RuntimeStateOwner> {
            Ok(RuntimeStateOwner {
                version: RUNTIME_STATE_RECORD_VERSION,
                runtime_state_id: runtime_state_id.to_string(),
                scope_id: scope_id.to_string(),
                phase: RuntimeStatePhase::Active,
                checkpoint: Some(managed_checkpoint(runtime_state_id, "scaling")?),
                state_version: RuntimeStateVersion::Managed { revision: 1 },
                conversation_epoch: Some(1),
                scope_revision: 1,
                scope_lifecycle: RuntimeScopeLifecycle::Active,
                cas_expected_state_version: None,
                cas_expected_scope_revision: 0,
                transcript_ack_proof: None,
            })
        }
        for owners in [1_usize, 10, 100] {
            let temp = tempfile::tempdir().map_err(FileRuntimeStateStore::to_react_err)?;
            let store = FileRuntimeStateStore::new(temp.path())?;
            let scope_id = "scaling-scope".to_string();
            let target_id = "scaling-target".to_string();
            let bytes = serde_json::to_vec_pretty(&managed_owner(&target_id, &scope_id)?)
                .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
            std::fs::write(store.runtime_owner_path(&target_id)?, &bytes)
                .map_err(FileRuntimeStateStore::to_react_err)?;
            for index in 1..owners {
                let id = format!("scaling-owner-{index}");
                let bytes = serde_json::to_vec_pretty(&managed_owner(&id, &scope_id)?)
                    .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
                std::fs::write(store.runtime_owner_path(&id)?, &bytes)
                    .map_err(FileRuntimeStateStore::to_react_err)?;
            }
            let mut samples = Vec::new();
            for phase in ["cold", "warm"] {
                let started = std::time::Instant::now();
                let before = store.runtime_scans_for_test();
                let call =
                    crate::memory::PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
                let loaded = store
                    .load_runtime_state_with_context(call, &scope_id, &target_id)
                    .await?
                    .ok_or_else(|| {
                        FileRuntimeStateStore::invalid_state("scaling target owner missing")
                    })?;
                let expected_state_version = match loaded.version {
                    RuntimeStateVersion::Managed { revision } => {
                        RuntimeStateExpectedVersion::Managed { revision }
                    }
                    _ => {
                        return Err(FileRuntimeStateStore::invalid_state(
                            "scaling target must be managed",
                        ));
                    }
                };
                let mut checkpoint = loaded.checkpoint.ok_or_else(|| {
                    FileRuntimeStateStore::invalid_state("scaling target checkpoint missing")
                })?;
                checkpoint.timestamp += chrono::Duration::milliseconds(1);
                let receipt = store
                    .compare_and_save_checkpoint_with_context(
                        call,
                        RuntimeCheckpointCasRequest {
                            managed_import: None,
                            scope_id: scope_id.clone(),
                            runtime_state_id: target_id.clone(),
                            conversation_epoch: Some(1),
                            expected_scope_revision: loaded.scope.revision,
                            expected_state_version,
                            checkpoint,
                        },
                    )
                    .await?;
                assert_eq!(receipt.status, RuntimeCheckpointCasStatus::Applied);
                samples.push((
                    phase,
                    started.elapsed(),
                    store.runtime_scans_for_test() - before,
                ));
            }
            for (phase, elapsed, scans) in samples {
                eprintln!(
                    "OWNER_SCALING owners={owners} phase={phase} elapsed_ms={} scans={scans}",
                    elapsed.as_millis()
                );
            }
        }
        Ok(())
    }

    /// 显式选择的脱敏观测：只复制原 owner 到临时 Store，原文件全程只读。
    #[tokio::test]
    #[ignore = "requires explicit ECHO_RELIABILITY_SAMPLE, runs only in a frozen profile window"]
    async fn isolated_real_checkpoint_cold_warm_profile() -> crate::error::Result<()> {
        let sample = std::env::var("ECHO_RELIABILITY_SAMPLE")
            .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
        let bytes = std::fs::read(sample).map_err(FileRuntimeStateStore::to_react_err)?;
        assert!(bytes.len() >= 9_500_000);
        let source: RuntimeStateOwner = serde_json::from_slice(&bytes)
            .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
        let original_payload = source
            .checkpoint
            .as_ref()
            .ok_or_else(|| FileRuntimeStateStore::invalid_state("sample checkpoint missing"))?
            .payload
            .clone();
        let temp = tempfile::tempdir().map_err(FileRuntimeStateStore::to_react_err)?;
        let store = FileRuntimeStateStore::new(temp.path())?;
        std::fs::write(store.runtime_owner_path(&source.runtime_state_id)?, &bytes)
            .map_err(FileRuntimeStateStore::to_react_err)?;
        for label in ["cold", "warm"] {
            let started = std::time::Instant::now();
            let call =
                crate::memory::PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
            let loaded = store
                .load_runtime_state_with_context(call, &source.scope_id, &source.runtime_state_id)
                .await?
                .ok_or_else(|| FileRuntimeStateStore::invalid_state("sample owner missing"))?;
            let mut checkpoint = loaded
                .checkpoint
                .ok_or_else(|| FileRuntimeStateStore::invalid_state("sample checkpoint missing"))?;
            checkpoint.timestamp += chrono::Duration::milliseconds(1);
            let expected_state_version = match loaded.version {
                RuntimeStateVersion::Managed { revision } => {
                    RuntimeStateExpectedVersion::Managed { revision }
                }
                _ => {
                    return Err(FileRuntimeStateStore::invalid_state(
                        "sample must be managed",
                    ));
                }
            };
            let receipt = store
                .compare_and_save_checkpoint_with_context(
                    call,
                    RuntimeCheckpointCasRequest {
                        managed_import: None,
                        scope_id: source.scope_id.clone(),
                        runtime_state_id: source.runtime_state_id.clone(),
                        conversation_epoch: source.conversation_epoch,
                        expected_scope_revision: loaded.scope.revision,
                        expected_state_version,
                        checkpoint,
                    },
                )
                .await?;
            assert_eq!(receipt.status, RuntimeCheckpointCasStatus::Applied);
            let elapsed = started.elapsed();
            eprintln!(
                "REAL_CHECKPOINT_PROFILE phase={label} bytes={} elapsed_ms={}",
                bytes.len(),
                elapsed.as_millis()
            );
            assert!(elapsed < Duration::from_secs(10));
            let saved = store
                .get_checkpoint(&source.runtime_state_id)
                .await?
                .ok_or_else(|| FileRuntimeStateStore::invalid_state("saved checkpoint missing"))?;
            assert!(
                saved.payload == original_payload,
                "raw/approved payload changed"
            );
        }
        // 完整 coordinator 的新 scope 不继承原投影 Store；只加载原消息，
        // 不执行其中任何工具。raw/approved 原件应逐字段保持。
        let full = tempfile::tempdir().map_err(FileRuntimeStateStore::to_react_err)?;
        let runtime = Arc::new(FileRuntimeStateStore::new(full.path())?);
        let conversations = Arc::new(crate::memory::FileConversationStore::new(
            full.path().join("conversations"),
        )?);
        let messages = source
            .checkpoint
            .as_ref()
            .ok_or_else(|| FileRuntimeStateStore::invalid_state("sample checkpoint missing"))?
            .restore_runtime_payload()?
            .messages;
        let original_messages = serde_json::to_value(&messages)
            .map_err(|e| FileRuntimeStateStore::invalid_state(e.to_string()))?;
        let mut agent = crate::agent::ReactAgent::new(
            crate::agent::AgentConfig::new("fixture", "fixture", "fixture")
                .conversation_id(&source.runtime_state_id),
        );
        agent.set_state_store(runtime.clone());
        agent.set_conversation_store(conversations);
        agent.memory.context.lock().await.set_messages(messages);
        let snapshot = crate::agent::AgentRunSnapshot::from_agent(&agent);
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_ansi(false)
                .with_writer(std::io::stderr)
                .finish(),
        )
        .map_err(|error| FileRuntimeStateStore::invalid_state(error.to_string()))?;
        for label in ["coordinator-cold", "coordinator-warm"] {
            let started = std::time::Instant::now();
            let result = snapshot
                .save_transcript_projection(&agent.memory.context, None)
                .await?;
            eprintln!(
                "REAL_CHECKPOINT_PROFILE phase={label} bytes={} elapsed_ms={} status={:?}",
                bytes.len(),
                started.elapsed().as_millis(),
                result.status
            );
            assert_eq!(
                result.status,
                crate::memory::TranscriptProjectionSettlementStatus::Settled
            );
            assert!(started.elapsed() < Duration::from_secs(10));
            let saved = runtime
                .get_checkpoint(&source.runtime_state_id)
                .await?
                .ok_or_else(|| FileRuntimeStateStore::invalid_state("saved checkpoint missing"))?;
            assert!(
                serde_json::to_value(saved.restore_runtime_payload()?.messages)
                    .map_err(|e| FileRuntimeStateStore::invalid_state(e.to_string()))?
                    == original_messages,
                "raw/approved message fields changed"
            );
        }
        Ok(())
    }

    /// Synthesize a checkpoint with the production sample's rough shape: 130
    /// messages whose payload reaches several megabytes, plus a transcript
    /// cursor with many projected entries. Content is synthetic so the test
    /// carries no user text.
    fn large_checkpoint(
        runtime_state_id: &str,
        generation: usize,
    ) -> crate::error::Result<AgentCheckpoint> {
        let mut messages = Vec::with_capacity(130);
        messages.push(crate::llm::types::Message::system(
            "large-context-fixture".to_string(),
        ));
        for index in 0..129_usize {
            let body = format!("{index:04}").repeat(20_000);
            messages.push(if index % 2 == 0 {
                crate::llm::types::Message::user(body)
            } else {
                crate::llm::types::Message::assistant(body)
            });
        }
        let payload_bytes: usize = messages
            .iter()
            .filter_map(|message| serde_json::to_string(message).ok())
            .map(|encoded| encoded.len())
            .sum();
        assert!(
            payload_bytes >= 9_500_000,
            "large-context fixture is too small: {payload_bytes} bytes"
        );
        let mut checkpoint = checkpoint(runtime_state_id, "large");
        checkpoint.payload = AgentCheckpoint::prepare_payload(messages, None)?;
        // Keep successive generations distinguishable without changing shape.
        checkpoint.timestamp += chrono::Duration::milliseconds(
            i64::try_from(generation)
                .map_err(|e| FileRuntimeStateStore::invalid_state(e.to_string()))?,
        );
        Ok(checkpoint)
    }

    fn cas_request(
        scope_id: &str,
        runtime_state_id: &str,
        checkpoint: AgentCheckpoint,
        expected_scope_revision: u64,
        expected_state_version: RuntimeStateExpectedVersion,
    ) -> RuntimeCheckpointCasRequest {
        RuntimeCheckpointCasRequest {
            managed_import: None,
            scope_id: scope_id.to_string(),
            runtime_state_id: runtime_state_id.to_string(),
            conversation_epoch: Some(1),
            expected_scope_revision,
            expected_state_version,
            checkpoint,
        }
    }

    /// Representative large-context save: create plus update of a multi-megabyte
    /// checkpoint must stay inside the declared ten-second save budget, and the
    /// scope projection must still describe exactly the owners on disk.
    #[tokio::test]
    async fn large_context_checkpoint_cas_settles_within_the_save_budget()
    -> crate::error::Result<()> {
        let tmp = tmp_base();
        let store = FileRuntimeStateStore::new(&tmp)?;
        // Unrelated scopes stay large too: the scan must decode them once, not
        // reject or skip them silently.
        for unrelated in ["scope-b", "scope-c"] {
            let checkpoint = large_checkpoint(unrelated, 0)?;
            let receipt = store
                .compare_and_save_checkpoint(cas_request(
                    unrelated,
                    unrelated,
                    checkpoint,
                    0,
                    RuntimeStateExpectedVersion::Absent,
                ))
                .await?;
            assert_eq!(receipt.status, RuntimeCheckpointCasStatus::Applied);
        }

        let created_at = std::time::Instant::now();
        let created = store
            .compare_and_save_checkpoint(cas_request(
                "scope-a",
                "runtime-a",
                large_checkpoint("runtime-a", 0)?,
                0,
                RuntimeStateExpectedVersion::Absent,
            ))
            .await?;
        let create_elapsed = created_at.elapsed();
        assert_eq!(created.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(created.scope.revision, 1);

        let update_started_at = std::time::Instant::now();
        let updated = store
            .compare_and_save_checkpoint(cas_request(
                "scope-a",
                "runtime-a",
                large_checkpoint("runtime-a", 1)?,
                created.scope.revision,
                RuntimeStateExpectedVersion::Managed { revision: 1 },
            ))
            .await?;
        let update_elapsed = update_started_at.elapsed();
        assert_eq!(updated.status, RuntimeCheckpointCasStatus::Applied);
        assert_eq!(
            updated.version,
            RuntimeStateVersion::Managed { revision: 2 }
        );

        // The declared budget is ten seconds under the stated hardware/load.
        assert!(
            create_elapsed + update_elapsed < Duration::from_secs(10),
            "large-context save took {create_elapsed:?} + {update_elapsed:?}"
        );
        eprintln!("large-context save: create={create_elapsed:?} update={update_elapsed:?}");

        // 正常保存不维护索引；真正枚举时才从原 owner 权威物化相同身份集合。
        assert!(
            !store.scope_index_path("scope-a")?.exists(),
            "prepare/update must not publish a derived index"
        );
        assert_eq!(
            store.runtime_state_ids("scope-a").await?,
            vec!["runtime-a".to_string()]
        );
        let index: RuntimeStateScopeIndex = serde_json::from_slice(
            &std::fs::read(store.scope_index_path("scope-a")?)
                .map_err(FileRuntimeStateStore::to_react_err)?,
        )
        .map_err(|error| {
            FileRuntimeStateStore::invalid_state(format!("parse scope index: {error}"))
        })?;
        assert_eq!(
            index.runtime_state_ids,
            BTreeSet::from(["runtime-a".to_string()])
        );

        assert_eq!(store.runtime_records_sync()?.len(), 3);
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }
}
