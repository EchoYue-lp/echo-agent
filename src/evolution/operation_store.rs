//! Backend-independent current-state contract for resumable evolution operations.
//!
//! Payloads belong to the business owner; this contract carries no database,
//! path, event journal, replay cursor or global transaction requirement.

use chrono::{DateTime, Utc};
use echo_core::error::{MemoryError, ReactError};
use echo_core::utils::canonical_json::canonical_json_bytes;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

type Result<T> = std::result::Result<T, ReactError>;
fn invalid_input(message: impl Into<String>) -> ReactError {
    MemoryError::SerializationError(message.into()).into()
}

/// Current phase of a durable mutation operation.
///
/// `Prepared → Settled` is the two-phase lifecycle of a skill lifecycle batch
/// and of a skill candidate projection. `Prepared → EffectsApplied → Committed`
/// is the three-phase lifecycle of a rule promotion, where the rule projection,
/// the source-memory marker and the audit entry are separate effects that must
/// stay resumable across a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MutationPhase {
    /// The owner durably recorded intent but has not confirmed completion.
    Prepared,
    /// The owner applied every recoverable effect but has not acknowledged the
    /// final projection yet.
    EffectsApplied,
    /// The owner confirmed the final effect; the row is retained as history.
    Committed,
    /// The owner confirmed the effect; the row is retained as history.
    Settled,
}

impl MutationPhase {
    /// Stored spelling of this phase.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::EffectsApplied => "effects_applied",
            Self::Committed => "committed",
            Self::Settled => "settled",
        }
    }

    /// Whether the row records a confirmed effect rather than crash residue.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Committed | Self::Settled)
    }

    /// Legal forward transition for the owning lifecycle.
    ///
    /// A phase never moves backwards and never skips `EffectsApplied` on its way
    /// to `Committed`, so a crash residue cannot masquerade as a finished
    /// promotion.
    pub(crate) fn can_advance_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Prepared, Self::EffectsApplied)
                | (Self::Prepared, Self::Settled)
                | (Self::EffectsApplied, Self::Committed)
        )
    }

    #[cfg(any(test, feature = "sqlite"))]
    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "prepared" => Ok(Self::Prepared),
            "effects_applied" => Ok(Self::EffectsApplied),
            "committed" => Ok(Self::Committed),
            "settled" => Ok(Self::Settled),
            other => Err(invalid_input(format!(
                "unknown mutation operation phase {other:?}"
            ))),
        }
    }
}

/// One `echo_agent_mutation_operation` row with its decoded payload.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MutationOperationRecord {
    pub operation_id: String,
    pub mutation_kind: String,
    pub target_key: String,
    pub phase: MutationPhase,
    pub request_digest: [u8; 32],
    pub payload: serde_json::Value,
    pub updated_at: DateTime<Utc>,
    /// Stable insert order of this row (`rowid`).
    ///
    /// This is the generation the retired per-operation journals obtained from
    /// their append sequence: it is strictly increasing for new operations and
    /// unchanged by later phase or payload updates, so ordering survives a
    /// reopen and a rollback tip decision stays stable.
    pub sequence: u64,
}

/// Result of [`SqliteMutationOperations::claim`].
#[derive(Debug, Clone)]
pub enum ClaimOutcome {
    /// The caller created the prepared row.
    Claimed(MutationOperationRecord),
    /// The same operation identity and digest were already recorded; the
    /// original row is returned so a retry continues from durable state.
    AlreadyClaimed(MutationOperationRecord),
}

impl ClaimOutcome {
    /// The operation row in both cases.
    pub fn record(&self) -> &MutationOperationRecord {
        match self {
            Self::Claimed(record) | Self::AlreadyClaimed(record) => record,
        }
    }

    /// Whether this call created the row.
    pub fn is_claimed(&self) -> bool {
        matches!(self, Self::Claimed(_))
    }
}

/// Storage contract for one durable business-operation namespace.
/// Implementations serialize each mutation and return only after its commit.
pub trait MutationOperationStore: Send + Sync {
    fn durable_destination_identity(&self) -> String;
    fn prepare(
        &self,
        id: &str,
        kind: &str,
        target: &str,
        digest: [u8; 32],
        payload: &serde_json::Value,
    ) -> Result<bool>;
    fn claim(
        &self,
        id: &str,
        kind: &str,
        target: &str,
        digest: [u8; 32],
        payload: &serde_json::Value,
    ) -> Result<ClaimOutcome>;
    fn record(&self, id: &str) -> Result<Option<MutationOperationRecord>>;
    fn history(&self, kind: &str) -> Result<Vec<MutationOperationRecord>>;
    fn advance_phase(&self, id: &str, expected: MutationPhase, next: MutationPhase)
    -> Result<bool>;
    fn update_payload(
        &self,
        id: &str,
        expected: MutationPhase,
        payload: &serde_json::Value,
    ) -> Result<bool>;
    fn complete(&self, id: &str) -> Result<bool> {
        self.advance_phase(id, MutationPhase::Prepared, MutationPhase::Settled)
    }
    fn pending(&self, kind: Option<&str>) -> Result<Vec<MutationOperationRecord>>;
    fn incomplete(&self, kind: &str) -> Result<Vec<MutationOperationRecord>>;
    fn latest_by_target(
        &self,
        kind: &str,
        target: &str,
    ) -> Result<Option<MutationOperationRecord>> {
        Ok(self
            .history(kind)?
            .into_iter()
            .rev()
            .find(|row| row.target_key == target))
    }
}

/// Canonical logical JSON digest used by all operation-store implementations.
pub fn mutation_payload_digest(payload: &serde_json::Value) -> Result<[u8; 32]> {
    let bytes = canonical_json_bytes(payload)
        .map_err(|error| invalid_input(format!("encode mutation payload: {error}")))?;
    Ok(Sha256::digest(&bytes).into())
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
struct OperationState {
    sequence: u64,
    rows: BTreeMap<String, MutationOperationRecord>,
}

/// Explicit non-durable implementation for hosts that own their own lifecycle.
pub struct InMemoryMutationOperations {
    identity: String,
    state: Mutex<OperationState>,
}
impl Default for InMemoryMutationOperations {
    fn default() -> Self {
        Self::new()
    }
}
impl InMemoryMutationOperations {
    pub fn new() -> Self {
        Self {
            identity: format!("memory:{}", uuid::Uuid::new_v4()),
            state: Mutex::new(OperationState::default()),
        }
    }
    fn update<T>(&self, f: impl FnOnce(&mut OperationState) -> Result<T>) -> Result<T> {
        let mut state = self
            .state
            .lock()
            .map_err(|error| ReactError::Other(format!("operation store lock: {error}")))?;
        f(&mut state)
    }
}

fn insert(
    state: &mut OperationState,
    id: &str,
    kind: &str,
    target: &str,
    digest: [u8; 32],
    payload: &serde_json::Value,
    exclusive: bool,
) -> Result<bool> {
    if id.is_empty() || kind.is_empty() || target.is_empty() {
        return Err(invalid_input(
            "operation identity, kind and target are required",
        ));
    }
    if let Some(row) = state.rows.get(id) {
        if row.mutation_kind != kind
            || row.target_key != target
            || row.request_digest != digest
            || (!exclusive && row.payload != *payload)
        {
            return Err(ReactError::Other(format!(
                "evolution identity conflict: mutation operation {id}"
            )));
        }
        return Ok(false);
    }
    if exclusive
        && state.rows.values().any(|row| {
            row.mutation_kind == kind && row.target_key == target && !row.phase.is_terminal()
        })
    {
        return Err(ReactError::Other(format!(
            "mutation target {target} has an incomplete operation"
        )));
    }
    state.sequence = state
        .sequence
        .checked_add(1)
        .ok_or_else(|| invalid_input("operation sequence exhausted"))?;
    state.rows.insert(
        id.to_owned(),
        MutationOperationRecord {
            operation_id: id.to_owned(),
            mutation_kind: kind.to_owned(),
            target_key: target.to_owned(),
            phase: MutationPhase::Prepared,
            request_digest: digest,
            payload: payload.clone(),
            updated_at: Utc::now(),
            sequence: state.sequence,
        },
    );
    Ok(true)
}

impl MutationOperationStore for InMemoryMutationOperations {
    fn durable_destination_identity(&self) -> String {
        self.identity.clone()
    }
    fn prepare(
        &self,
        id: &str,
        kind: &str,
        target: &str,
        digest: [u8; 32],
        payload: &serde_json::Value,
    ) -> Result<bool> {
        self.update(|s| insert(s, id, kind, target, digest, payload, false))
    }
    fn claim(
        &self,
        id: &str,
        kind: &str,
        target: &str,
        digest: [u8; 32],
        payload: &serde_json::Value,
    ) -> Result<ClaimOutcome> {
        self.update(|s| {
            let added = insert(s, id, kind, target, digest, payload, true)?;
            let row = s
                .rows
                .get(id)
                .cloned()
                .ok_or_else(|| invalid_input("claimed row missing"))?;
            Ok(if added {
                ClaimOutcome::Claimed(row)
            } else {
                ClaimOutcome::AlreadyClaimed(row)
            })
        })
    }
    fn record(&self, id: &str) -> Result<Option<MutationOperationRecord>> {
        self.update(|s| Ok(s.rows.get(id).cloned()))
    }
    fn history(&self, kind: &str) -> Result<Vec<MutationOperationRecord>> {
        self.update(|s| {
            let mut rows: Vec<_> = s
                .rows
                .values()
                .filter(|r| r.mutation_kind == kind)
                .cloned()
                .collect();
            rows.sort_by_key(|r| r.sequence);
            Ok(rows)
        })
    }
    fn advance_phase(
        &self,
        id: &str,
        expected: MutationPhase,
        next: MutationPhase,
    ) -> Result<bool> {
        if !expected.can_advance_to(next) {
            return Err(invalid_input("illegal mutation phase transition"));
        }
        self.update(|s| {
            let row = s
                .rows
                .get_mut(id)
                .ok_or_else(|| invalid_input("unknown mutation operation"))?;
            if row.phase != expected {
                return Ok(false);
            }
            row.phase = next;
            row.updated_at = Utc::now();
            Ok(true)
        })
    }
    fn update_payload(
        &self,
        id: &str,
        expected: MutationPhase,
        payload: &serde_json::Value,
    ) -> Result<bool> {
        self.update(|s| {
            let row = s
                .rows
                .get_mut(id)
                .ok_or_else(|| invalid_input("unknown mutation operation"))?;
            if row.phase != expected {
                return Ok(false);
            }
            row.payload = payload.clone();
            row.updated_at = Utc::now();
            Ok(true)
        })
    }
    fn pending(&self, kind: Option<&str>) -> Result<Vec<MutationOperationRecord>> {
        self.update(|s| {
            let mut rows: Vec<_> = s
                .rows
                .values()
                .filter(|r| {
                    r.phase == MutationPhase::Prepared && kind.is_none_or(|k| r.mutation_kind == k)
                })
                .cloned()
                .collect();
            rows.sort_by_key(|r| r.sequence);
            Ok(rows)
        })
    }
    fn incomplete(&self, kind: &str) -> Result<Vec<MutationOperationRecord>> {
        Ok(self
            .history(kind)?
            .into_iter()
            .filter(|r| !r.phase.is_terminal())
            .collect())
    }
}

/// Explicit file adapter for non-SQL hosts. Each mutation replaces one complete
/// current-state snapshot under an OS lock; Echo never constructs this adapter.
pub struct FileMutationOperations {
    path: std::path::PathBuf,
    identity: String,
    serial: Arc<Mutex<()>>,
}
impl FileMutationOperations {
    pub fn open(path: impl Into<std::path::PathBuf>) -> Result<Self> {
        let path = path.into();
        let identity = format!("file-operations:{}", path.display());
        static LOCKS: std::sync::OnceLock<
            Mutex<std::collections::HashMap<String, std::sync::Weak<Mutex<()>>>>,
        > = std::sync::OnceLock::new();
        let mut locks = LOCKS
            .get_or_init(|| Mutex::new(std::collections::HashMap::new()))
            .lock()
            .map_err(|e| ReactError::Other(e.to_string()))?;
        let serial = locks
            .get(&identity)
            .and_then(std::sync::Weak::upgrade)
            .unwrap_or_else(|| {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(identity.clone(), Arc::downgrade(&lock));
                lock
            });
        Ok(Self {
            path,
            identity,
            serial,
        })
    }
    fn with_owner<T>(
        &self,
        write: bool,
        f: impl FnOnce(&InMemoryMutationOperations) -> Result<T>,
    ) -> Result<T> {
        use fs2::FileExt;
        let _serial = self
            .serial
            .lock()
            .map_err(|e| ReactError::Other(e.to_string()))?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.path.with_extension("operations-lock"))?;
        lock.lock_exclusive()?;
        let state = match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => OperationState::default(),
            Err(e) => return Err(e.into()),
        };
        let owner = InMemoryMutationOperations {
            identity: self.identity.clone(),
            state: Mutex::new(state),
        };
        let result = f(&owner)?;
        if write {
            let state = owner
                .state
                .lock()
                .map_err(|e| ReactError::Other(e.to_string()))?;
            crate::utils::fs::atomic_write(&self.path, &serde_json::to_vec(&*state)?)?;
        }
        Ok(result)
    }
}
impl MutationOperationStore for FileMutationOperations {
    fn durable_destination_identity(&self) -> String {
        self.identity.clone()
    }
    fn prepare(
        &self,
        id: &str,
        k: &str,
        t: &str,
        d: [u8; 32],
        p: &serde_json::Value,
    ) -> Result<bool> {
        self.with_owner(true, |s| s.prepare(id, k, t, d, p))
    }
    fn claim(
        &self,
        id: &str,
        k: &str,
        t: &str,
        d: [u8; 32],
        p: &serde_json::Value,
    ) -> Result<ClaimOutcome> {
        self.with_owner(true, |s| s.claim(id, k, t, d, p))
    }
    fn record(&self, id: &str) -> Result<Option<MutationOperationRecord>> {
        self.with_owner(false, |s| s.record(id))
    }
    fn history(&self, k: &str) -> Result<Vec<MutationOperationRecord>> {
        self.with_owner(false, |s| s.history(k))
    }
    fn advance_phase(&self, id: &str, e: MutationPhase, n: MutationPhase) -> Result<bool> {
        self.with_owner(true, |s| s.advance_phase(id, e, n))
    }
    fn update_payload(&self, id: &str, e: MutationPhase, p: &serde_json::Value) -> Result<bool> {
        self.with_owner(true, |s| s.update_payload(id, e, p))
    }
    fn pending(&self, k: Option<&str>) -> Result<Vec<MutationOperationRecord>> {
        self.with_owner(false, |s| s.pending(k))
    }
    fn incomplete(&self, k: &str) -> Result<Vec<MutationOperationRecord>> {
        self.with_owner(false, |s| s.incomplete(k))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutation_digest_matches_sqlite_canonical_bytes_regardless_of_input_order() -> Result<()> {
        let payload = serde_json::from_str(
            r#"{"key":"test","details":{"value":18446744073709551616,"type":"warm"}}"#,
        )?;
        let stored = br#"{"details":{"type":"warm","value":18446744073709551616},"key":"test"}"#;
        let expected: [u8; 32] = Sha256::digest(stored).into();
        assert_eq!(mutation_payload_digest(&payload)?, expected);
        assert_eq!(
            mutation_payload_digest(&serde_json::from_slice(stored)?)?,
            expected
        );
        Ok(())
    }

    fn assert_contract(store: &dyn MutationOperationStore) -> Result<()> {
        let payload = serde_json::json!({"value":"中文 😀", "id":u64::MAX});
        let digest = mutation_payload_digest(&payload)?;
        assert!(store.prepare("a", "skill", "target", digest, &payload)?);
        assert!(!store.prepare("a", "skill", "target", digest, &payload)?);
        assert!(
            store
                .prepare("a", "skill", "target", [0; 32], &payload)
                .is_err()
        );
        let original = store
            .record("a")?
            .ok_or_else(|| invalid_input("prepared row missing"))?;
        assert!(!store.update_payload("a", MutationPhase::Settled, &payload)?);
        assert!(store.complete("a")?);
        assert!(!store.complete("a")?);
        let retained = store
            .record("a")?
            .ok_or_else(|| invalid_input("settled row missing"))?;
        assert_eq!(original.sequence, retained.sequence);
        assert!(store.incomplete("skill")?.is_empty());
        assert!(
            store
                .claim("b", "rule", "one-rule", digest, &payload)?
                .is_claimed()
        );
        assert!(
            store
                .claim("c", "rule", "one-rule", digest, &payload)
                .is_err()
        );
        assert!(
            store
                .advance_phase("b", MutationPhase::Prepared, MutationPhase::Committed)
                .is_err()
        );
        assert!(store.advance_phase(
            "b",
            MutationPhase::Prepared,
            MutationPhase::EffectsApplied
        )?);
        assert!(store.advance_phase(
            "b",
            MutationPhase::EffectsApplied,
            MutationPhase::Committed
        )?);
        assert!(
            !store
                .claim("b", "rule", "one-rule", digest, &payload)?
                .is_claimed()
        );
        assert!(
            store
                .claim("c", "rule", "one-rule", digest, &payload)?
                .is_claimed()
        );
        Ok(())
    }

    #[test]
    fn memory_backend_preserves_operation_contract_without_sqlite() -> Result<()> {
        assert_contract(&InMemoryMutationOperations::new())
    }

    #[test]
    fn explicit_file_backend_reopens_current_rows() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("operations.json");
        assert_contract(&FileMutationOperations::open(&path)?)?;
        let reopened = FileMutationOperations::open(path)?;
        assert_eq!(
            reopened.record("a")?.map(|r| r.phase),
            Some(MutationPhase::Settled)
        );
        assert_eq!(reopened.incomplete("rule")?.len(), 1);
        Ok(())
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_backend_matches_injected_contract() -> Result<()> {
        let database = echo_state::sqlite::SqliteDatabase::open_in_memory_core(
            echo_state::sqlite::DatabaseKind::Workspace,
            "generation",
            Some("workspace"),
        )?;
        assert_contract(&super::super::sqlite_audit::SqliteMutationOperations::new(
            database,
            "workspace",
        )?)
    }

    #[test]
    fn skill_authority_accepts_host_store_with_preexisting_memory_audit() -> Result<()> {
        use super::super::{
            ChangeEntryBuilder, ChangeLog, ChangeType, Curator, CuratorConfig, EntityType,
            InMemoryCuratorStateStore, JsonlChangeLog, SkillMutationAuthority,
        };
        let root = tempfile::tempdir()?;
        let log = Arc::new(JsonlChangeLog::new(root.path().join("audit.jsonl"))?);
        log.record(
            ChangeEntryBuilder::new(EntityType::Memory, "existing-memory", ChangeType::Create)
                .reason("existing memory audit")
                .build(log.as_ref()),
        )?;
        let curator = Curator::with_store(
            CuratorConfig::default(),
            Arc::new(InMemoryCuratorStateStore::default()),
        );
        let authority = SkillMutationAuthority::open_with_operations(
            curator,
            log,
            Arc::new(InMemoryMutationOperations::new()),
        )?;
        assert!(!authority.audit_authority_id().is_empty());
        Ok(())
    }
}
