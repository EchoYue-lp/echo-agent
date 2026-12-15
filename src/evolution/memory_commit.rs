//! Shared-owner commit boundary for a batch that touches only warm memory.
//! Hot MEMORY.md and skill source changes keep their external-effect receipts.

use super::audit::{ChangeEntry, ChangeLog};
use super::operation_store::MutationOperationStore;
use echo_core::error::Result;
use echo_core::memory::store::Store;
use serde_json::Value;
use std::sync::Arc;

/// Current semantic lifetime of an affected memory key. Raw fact writes and
/// deletion/recreation change this witness; real recall telemetry does not.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryKeyWitness {
    pub semantic_revision: u64,
    pub present: bool,
    pub tip_operation_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MemoryKeySnapshot {
    pub value: Option<Value>,
    pub witness: MemoryKeyWitness,
}

/// Exact current-value intent and audit identity for one warm memory key.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WarmMemoryMutation {
    pub key: String,
    pub before: Option<Value>,
    pub after: Option<Value>,
    pub audit: ChangeEntry,
}

/// Opaque, validated memory intent with no durable side effects. A host may
/// commit it with its own business row in one backend transaction. Dropping
/// this value leaves neither a pending operation nor a partially written KV.
pub struct PreparedMemoryMutation {
    pub(super) batch: super::mutation::MemoryOperationBatch,
    pub(super) selected_store: Arc<dyn Store>,
    #[cfg(feature = "sqlite")]
    pub(super) operation_owner: String,
    pub(super) key_witnesses: Vec<(String, MemoryKeyWitness)>,
    pub(super) read_checks: Vec<(String, Option<Value>)>,
    #[cfg(feature = "sqlite")]
    pub(super) hot_path: std::path::PathBuf,
    pub(super) hot_source_fingerprint: Option<[u8; 32]>,
    pub(super) write_notification: Option<(String, String)>,
}

impl std::fmt::Debug for PreparedMemoryMutation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreparedMemoryMutation")
            .field("batch_id", &self.batch.id)
            .field("affected_keys", &self.affected_keys())
            .finish_non_exhaustive()
    }
}

impl PreparedMemoryMutation {
    pub fn batch_id(&self) -> &str {
        &self.batch.id
    }
    pub fn affected_keys(&self) -> Vec<&str> {
        self.read_checks
            .iter()
            .map(|(key, _)| key.as_str())
            .collect()
    }
    /// Whether this intent modifies memory. A no-op still carries exact read
    /// assertions that the caller must validate in its final transaction.
    pub fn has_memory_effect(&self) -> bool {
        !self.batch.operations.is_empty()
    }
}

/// The existing rollback decisions, with a non-durable inverse for `Ready`.
#[derive(Debug)]
pub enum MemoryRollbackPreparation {
    Ready {
        mutation: Box<PreparedMemoryMutation>,
        receipt: super::layer::MemoryRollbackReceipt,
    },
    AlreadyApplied(super::layer::MemoryRollbackReceipt),
    Conflict(super::layer::MemoryRollbackConflict),
    HistoryUnavailable(super::layer::MemoryRollbackHistoryUnavailable),
}

/// A host's atomic warm-memory authority. The three accessors expose the same
/// business owner used by `commit_warm_batch`, so injection cannot accidentally
/// read one Store while committing another. This contract contains no SQL,
/// paths, event replay or requirement for a cross-backend global transaction.
pub trait MemoryMutationCommitter: Send + Sync {
    fn memory_store(&self) -> Arc<dyn Store>;
    fn change_log(&self) -> Arc<dyn ChangeLog>;
    fn operations(&self) -> Arc<dyn MutationOperationStore>;
    fn key_snapshot(&self, _key: &str) -> Result<MemoryKeySnapshot> {
        Err(echo_core::error::MemoryError::Unsupported(
            "current memory witnesses are not provided by this committer".into(),
        )
        .into())
    }
    fn has_pending(&self) -> Result<bool> {
        Ok(!self.operations().incomplete("memory_operation")?.is_empty())
    }
    fn batch_for_change(
        &self,
        _change_id: &str,
    ) -> Result<Option<super::operation_store::MutationOperationRecord>> {
        Err(echo_core::error::MemoryError::Unsupported(
            "point memory change lookup is not provided by this committer".into(),
        )
        .into())
    }
    fn check_mixed_step(
        &self,
        _batch_id: &str,
        _mutation: &WarmMemoryMutation,
        _before: &MemoryKeyWitness,
    ) -> Result<()> {
        Err(echo_core::error::MemoryError::Unsupported(
            "external memory effects require an owned KV step".into(),
        )
        .into())
    }
    fn apply_mixed_step(
        &self,
        _batch_id: &str,
        _mutation: &WarmMemoryMutation,
        _before: &MemoryKeyWitness,
    ) -> Result<()> {
        Err(echo_core::error::MemoryError::Unsupported(
            "external memory effects require an owned KV step".into(),
        )
        .into())
    }
    fn complete_mixed_batch(&self, _batch_id: &str) -> Result<()> {
        Err(echo_core::error::MemoryError::Unsupported(
            "external memory effect settlement is not provided by this committer".into(),
        )
        .into())
    }
    /// Commit a new pure-warm intent atomically with its first durable
    /// admission. Backends without this capability reject it explicitly;
    /// callers must not fall back to a separately persisted pending intent.
    fn commit_prepared(&self, _prepared: &PreparedMemoryMutation) -> Result<()> {
        Err(echo_core::error::MemoryError::Unsupported(
            "atomic admission of a new warm memory batch is not provided by this committer".into(),
        )
        .into())
    }
    fn commit_warm_batch(&self, operation_id: &str, mutations: &[WarmMemoryMutation])
    -> Result<()>;
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::super::layer::{MemoryLayerManager, WARM_NAMESPACE};
    use super::super::mutation::MemoryOperationBatch;
    use super::super::operation_store::MutationPhase;
    use super::super::sqlite_audit::{SqliteChangeLog, SqliteMutationOperations};
    use super::*;
    use echo_core::error::ReactError;
    use echo_state::memory::SqliteMemoryKv;
    use echo_state::sqlite::SqliteDatabase;

    use super::super::candidate::{
        CANDIDATE_AUTHORITY_AUDIT_KEY, CANDIDATE_AUTHORITY_BINDING_KIND, CANDIDATE_AUTHORITY_KEY,
        CANDIDATE_AUTHORITY_NAMESPACE, CandidateAuthorityBinding, CandidateBindingCommitter,
    };

    #[derive(serde::Serialize, serde::Deserialize)]
    struct MemoryKvStepReceipt {
        batch_id: String,
        mutation: WarmMemoryMutation,
        before_witness: MemoryKeyWitness,
        after_witness: MemoryKeyWitness,
    }

    /// KV, audit and operation settlement using one SQLite owner and scope.
    pub struct SqliteMemoryMutationCommitter {
        database: SqliteDatabase,
        memory: Arc<SqliteMemoryKv>,
        selected_store: Arc<dyn Store>,
        audit: Arc<SqliteChangeLog>,
        operations: Arc<SqliteMutationOperations>,
    }

    impl SqliteMemoryMutationCommitter {
        pub fn new(database: SqliteDatabase, scope: impl Into<String>) -> Result<Self> {
            let scope = scope.into();
            let memory = Arc::new(SqliteMemoryKv::new(database.clone(), scope.clone())?);
            let selected_store: Arc<dyn Store> = memory.clone();
            Self::from_participants(database, scope, memory, selected_store)
        }

        /// Attach to the exact Store selected by the host. Unrecognized
        /// backends retain their ordinary contract (`None`); a recognized SQL
        /// participant with a foreign physical owner or scope is an error.
        pub fn with_memory(
            database: SqliteDatabase,
            scope: impl Into<String>,
            selected_store: Arc<dyn Store>,
        ) -> Result<Option<Self>> {
            let scope = scope.into();
            let Some(memory) = selected_store
                .as_any()
                .and_then(|store| store.downcast_ref::<SqliteMemoryKv>())
            else {
                return Ok(None);
            };
            if !database.same_owner(memory.database()) || scope != memory.scope_id() {
                return Err(ReactError::Other(
                    "selected memory Store belongs to a different physical database owner or scope"
                        .into(),
                ));
            }
            let participant = Arc::new(SqliteMemoryKv::new(database.clone(), scope.clone())?);
            Self::from_participants(database, scope, participant, selected_store).map(Some)
        }

        fn from_participants(
            database: SqliteDatabase,
            scope: String,
            memory: Arc<SqliteMemoryKv>,
            selected_store: Arc<dyn Store>,
        ) -> Result<Self> {
            let audit = Arc::new(SqliteChangeLog::new(database.clone(), scope.clone())?);
            let operations = Arc::new(SqliteMutationOperations::new(database.clone(), scope)?);
            if !database.same_owner(memory.database())
                || !database.same_owner(audit.database())
                || !database.same_owner(operations.database())
                || memory.scope_id() != audit.scope_id()
                || audit.scope_id() != operations.scope_id()
            {
                return Err(ReactError::Other(
                    "atomic memory participants do not share one owner and scope".into(),
                ));
            }
            Ok(Self {
                database,
                memory,
                selected_store,
                audit,
                operations,
            })
        }

        fn witness(value: echo_state::memory::SqliteMemoryKeyWitness) -> MemoryKeyWitness {
            MemoryKeyWitness {
                semantic_revision: value.semantic_revision,
                present: value.present,
                tip_operation_id: value.tip_operation_id,
            }
        }
        fn state_witness(value: &MemoryKeyWitness) -> echo_state::memory::SqliteMemoryKeyWitness {
            echo_state::memory::SqliteMemoryKeyWitness {
                semantic_revision: value.semantic_revision,
                present: value.present,
                tip_operation_id: value.tip_operation_id.clone(),
            }
        }
        fn has_pending_in_transaction(
            &self,
            transaction: &crate::sqlite::rusqlite::Transaction<'_>,
        ) -> Result<bool> {
            use crate::sqlite::rusqlite::params;
            transaction.query_row("SELECT EXISTS(SELECT 1 FROM echo_agent_mutation_operation WHERE scope_id=?1 AND mutation_kind='memory_operation' AND phase IN ('prepared','effects_applied'))",
                params![self.operations.scope_id()], |row| row.get(0)).map_err(|error| ReactError::Other(error.to_string()))
        }
        fn set_tip(
            &self,
            transaction: &crate::sqlite::rusqlite::Transaction<'_>,
            key: &str,
            batch_id: &str,
        ) -> Result<()> {
            let current =
                self.memory
                    .key_witness_in_transaction(transaction, WARM_NAMESPACE, key)?;
            if !self.memory.set_key_tip_in_transaction(
                transaction,
                WARM_NAMESPACE,
                key,
                &current,
                batch_id,
            )? {
                return Err(ReactError::Other(format!(
                    "current memory tip changed for {key}"
                )));
            }
            Ok(())
        }

        fn step_id(batch_id: &str, mutation: &WarmMemoryMutation) -> Result<String> {
            use sha2::{Digest, Sha256};
            Ok(format!(
                "memory-kv-step:{:x}",
                Sha256::digest(serde_json::to_vec(&(batch_id, &mutation.audit.change_id))?)
            ))
        }
        fn owned_step(
            &self,
            transaction: &crate::sqlite::rusqlite::Transaction<'_>,
            batch_id: &str,
            mutation: &WarmMemoryMutation,
            before: &MemoryKeyWitness,
        ) -> Result<Option<MemoryKvStepReceipt>> {
            let step_id = Self::step_id(batch_id, mutation)?;
            let original = self
                .operations
                .record_in_transaction(transaction, batch_id)?
                .ok_or_else(|| {
                    ReactError::Other("owned memory KV step has no original batch".into())
                })?;
            let original = super::super::mutation::MemoryOperationJournal::decode_record(original)?;
            let intended = original
                .batch
                .operations
                .iter()
                .find(|operation| operation.audit.change_id == mutation.audit.change_id)
                .ok_or_else(|| {
                    ReactError::Other(
                        "owned memory KV step is not part of the original batch".into(),
                    )
                })?;
            if intended.key != mutation.key
                || intended.warm_before != mutation.before
                || intended.warm_after != mutation.after
                || intended.audit != mutation.audit
                || intended.witness_before.as_ref() != Some(before)
            {
                return Err(ReactError::Other(
                    "owned memory KV step disagrees with the original intent".into(),
                ));
            }

            let current = self.memory.key_snapshot_in_transaction(
                transaction,
                WARM_NAMESPACE,
                &mutation.key,
            )?;
            let Some(row) = self
                .operations
                .record_in_transaction(transaction, &step_id)?
            else {
                if Self::witness(current.witness) != *before
                    || !MemoryLayerManager::warm_matches(
                        current.value.as_ref(),
                        mutation.before.as_ref(),
                    )
                {
                    return Err(ReactError::Other(format!(
                        "external memory operation lost its original key witness for {}",
                        mutation.key
                    )));
                }
                return Ok(None);
            };
            if row.mutation_kind != "memory_kv_step"
                || row.target_key != mutation.key
                || row.phase != MutationPhase::Settled
                || row.request_digest
                    != super::super::operation_store::mutation_payload_digest(&row.payload)?
            {
                return Err(ReactError::Other(
                    "invalid owned memory KV step receipt".into(),
                ));
            }
            let receipt: MemoryKvStepReceipt = serde_json::from_value(row.payload)?;
            if receipt.batch_id != batch_id
                || receipt.mutation != *mutation
                || receipt.before_witness != *before
                || receipt.after_witness != Self::witness(current.witness)
                || !MemoryLayerManager::warm_matches(
                    current.value.as_ref(),
                    mutation.after.as_ref(),
                )
            {
                return Err(ReactError::Other(format!(
                    "memory KV step no longer owns current key {}",
                    mutation.key
                )));
            }
            Ok(Some(receipt))
        }

        /// Commit a manager-validated pure-warm intent in the host's original
        /// transaction. No operation row exists before this call; the host's
        /// current row and receipt can commit or roll back with the memory.
        pub fn commit_prepared_in_transaction(
            &self,
            transaction: &crate::sqlite::rusqlite::Transaction<'_>,
            prepared: &PreparedMemoryMutation,
        ) -> Result<()> {
            if !self.database.owns_transaction(transaction)
                || !Arc::ptr_eq(&self.selected_store, &prepared.selected_store)
                || prepared.operation_owner != self.operations.durable_destination_identity()
            {
                return Err(ReactError::Other(
                    "prepared memory transaction has a foreign owner or selected Store".into(),
                ));
            }
            if prepared.read_checks.is_empty()
                || prepared.batch.operations.iter().any(|operation| {
                    operation.hot_before.is_some() || operation.hot_after.is_some()
                })
            {
                return Err(ReactError::Other("prepared SQL memory commits require read assertions and pure-warm effects; hot source effects use the ordinary recovery owner".into()));
            }
            // Source files remain external resources: this is an observed
            // fingerprint fence, not a SQL transaction over manual file edits.
            // Hot mutations themselves are rejected above and stay with their
            // ordinary file-effect owner.
            if MemoryLayerManager::source_fingerprint(&prepared.hot_path)?
                != prepared.hot_source_fingerprint
            {
                return Err(ReactError::Other(
                    "memory source changed after preparation; refresh the proposal".into(),
                ));
            }
            let payload = serde_json::to_value(&prepared.batch)?;
            let digest = super::super::operation_store::mutation_payload_digest(&payload)?;
            if let Some(existing) = self
                .operations
                .record_in_transaction(transaction, &prepared.batch.id)?
            {
                if existing.mutation_kind != "memory_operation"
                    || existing.target_key != "layered-memory"
                    || existing.request_digest != digest
                    || existing.payload != payload
                {
                    return Err(ReactError::Other(
                        "prepared memory operation ID identifies different intent".into(),
                    ));
                }
                if existing.phase == MutationPhase::Settled {
                    return Ok(());
                }
                return Err(ReactError::Other("prepared business memory operation unexpectedly has a durable unfinished intent".into()));
            }
            if self.has_pending_in_transaction(transaction)? {
                return Err(ReactError::Other(
                    "unfinished memory operations must settle before the prepared business commit"
                        .into(),
                ));
            }
            for (key, expected) in &prepared.key_witnesses {
                let current =
                    self.memory
                        .key_witness_in_transaction(transaction, WARM_NAMESPACE, key)?;
                if Self::witness(current) != *expected {
                    return Err(ReactError::Other(format!(
                        "prepared memory generation changed for {key}; refresh the proposal"
                    )));
                }
            }
            // Recheck the original current values inside this same transaction,
            // before registering any intent. Only recall telemetry may vary.
            for (key, before) in &prepared.read_checks {
                let current = self
                    .memory
                    .read_in_transaction(transaction, WARM_NAMESPACE, key)?
                    .map(|item| item.value);
                if !MemoryLayerManager::warm_matches(current.as_ref(), before.as_ref()) {
                    return Err(ReactError::Other(format!(
                        "prepared memory current value changed for {key}"
                    )));
                }
            }
            if !prepared.has_memory_effect() {
                return Ok(());
            }
            self.operations.prepare_in_transaction(
                transaction,
                &prepared.batch.id,
                "memory_operation",
                "layered-memory",
                digest,
                &payload,
            )?;
            let mutations = prepared
                .batch
                .operations
                .iter()
                .map(|operation| WarmMemoryMutation {
                    key: operation.key.clone(),
                    before: operation.warm_before.clone(),
                    after: operation.warm_after.clone(),
                    audit: operation.audit.clone(),
                })
                .collect::<Vec<_>>();
            self.commit_warm_batch_in_transaction(transaction, &prepared.batch.id, &mutations)
        }

        fn commit_warm_batch_in_transaction(
            &self,
            transaction: &crate::sqlite::rusqlite::Transaction<'_>,
            operation_id: &str,
            mutations: &[WarmMemoryMutation],
        ) -> Result<()> {
            if !self.database.owns_transaction(transaction) {
                return Err(ReactError::Other(
                    "memory batch transaction belongs to another owner".into(),
                ));
            }
            let row = self
                .operations
                .record_in_transaction(transaction, operation_id)?
                .ok_or_else(|| {
                    ReactError::Other("atomic memory operation is not prepared".into())
                })?;
            if row.request_digest
                != super::super::operation_store::mutation_payload_digest(&row.payload)?
            {
                return Err(ReactError::Other(
                    "atomic memory request digest mismatch".into(),
                ));
            }
            let batch: MemoryOperationBatch = serde_json::from_value(row.payload)?;
            let expected = batch
                .operations
                .iter()
                .map(|operation| WarmMemoryMutation {
                    key: operation.key.clone(),
                    before: operation.warm_before.clone(),
                    after: operation.warm_after.clone(),
                    audit: operation.audit.clone(),
                })
                .collect::<Vec<_>>();
            if row.mutation_kind != "memory_operation"
                || batch.id != operation_id
                || expected != mutations
                || mutations.is_empty()
                || batch.operations.iter().any(|operation| {
                    operation.hot_before.is_some() || operation.hot_after.is_some()
                })
            {
                return Err(ReactError::Other(
                    "atomic memory intent identity mismatch".into(),
                ));
            }
            if row.phase == MutationPhase::Settled {
                return Ok(());
            }
            if row.phase != MutationPhase::Prepared {
                return Err(ReactError::Other(
                    "atomic memory operation has invalid phase".into(),
                ));
            }
            for (mutation, operation) in mutations.iter().zip(&batch.operations) {
                let snapshot = self.memory.key_snapshot_in_transaction(
                    transaction,
                    WARM_NAMESPACE,
                    &mutation.key,
                )?;
                let expected_witness = operation.witness_before.as_ref().ok_or_else(|| {
                    ReactError::Other("SQL memory operation has no original key witness".into())
                })?;
                if Self::witness(snapshot.witness) != *expected_witness {
                    return Err(ReactError::Other(format!(
                        "memory key witness changed for {}",
                        mutation.key
                    )));
                }
                let current = snapshot.value;
                if !MemoryLayerManager::warm_matches(current.as_ref(), mutation.before.as_ref())
                    && !MemoryLayerManager::warm_matches(current.as_ref(), mutation.after.as_ref())
                {
                    return Err(ReactError::Other(format!(
                        "atomic memory intent conflicts with current key {}",
                        mutation.key
                    )));
                }
                if !MemoryLayerManager::warm_matches(current.as_ref(), mutation.after.as_ref()) {
                    match &mutation.after {
                        Some(after) => self.memory.put_in_transaction(
                            transaction,
                            WARM_NAMESPACE,
                            &mutation.key,
                            MemoryLayerManager::preserve_recall_telemetry(current.as_ref(), after),
                        )?,
                        None => {
                            self.memory.delete_in_transaction(
                                transaction,
                                WARM_NAMESPACE,
                                &mutation.key,
                            )?;
                        }
                    }
                }
                self.audit
                    .record_in_transaction(transaction, &mutation.audit)?;
                self.audit.link_operation_in_transaction(
                    transaction,
                    &mutation.audit.change_id,
                    operation_id,
                )?;
                self.set_tip(transaction, &mutation.key, operation_id)?;
            }
            if !self
                .operations
                .complete_in_transaction(transaction, operation_id)?
            {
                return Err(ReactError::Other(
                    "atomic memory settlement lost its prepared phase".into(),
                ));
            }
            Ok(())
        }
    }

    impl CandidateBindingCommitter for SqliteMemoryMutationCommitter {
        fn store(&self) -> Arc<dyn Store> {
            self.selected_store.clone()
        }
        fn change_log(&self) -> Arc<dyn ChangeLog> {
            self.audit.clone()
        }
        fn operations(&self) -> Arc<dyn MutationOperationStore> {
            self.operations.clone()
        }

        fn bind_candidate_authority(&self, binding: &CandidateAuthorityBinding) -> Result<()> {
            use super::super::audit::{ChangeType, EntityType};
            use crate::sqlite::rusqlite::params;
            use echo_core::memory::types::TypedMemoryValue;
            let marker =
                TypedMemoryValue::from_value(&binding.marker_value).map_err(ReactError::from)?;
            let payload = serde_json::json!({"authority_id": binding.authority_id});
            if binding.authority_id.is_empty()
                || marker.content != binding.authority_id
                || binding.audit.entity_type != EntityType::Skill
                || binding.audit.entity_key != CANDIDATE_AUTHORITY_AUDIT_KEY
                || binding.audit.change_type != ChangeType::Create
                || binding.audit.change_id
                    != format!("candidate_authority_{}", binding.authority_id)
                || binding.audit.after.as_ref() != Some(&payload)
            {
                return Err(ReactError::Other(
                    "invalid candidate authority binding intent".into(),
                ));
            }
            let digest = super::super::operation_store::mutation_payload_digest(&payload)?;
            self.database.transaction_blocking(None, |transaction| {
                let current = self.memory.read_in_transaction(transaction, CANDIDATE_AUTHORITY_NAMESPACE, CANDIDATE_AUTHORITY_KEY)?;
                let bindings: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM echo_agent_mutation_operation WHERE scope_id=?1 AND mutation_kind=?2",
                    params![self.operations.scope_id(), CANDIDATE_AUTHORITY_BINDING_KIND], |row| row.get(0)
                ).map_err(|error| ReactError::Other(error.to_string()))?;
                let audits: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM echo_agent_change_entry WHERE scope_id=?1 AND target_key=?2",
                    params![self.audit.scope_id(), CANDIDATE_AUTHORITY_AUDIT_KEY], |row| row.get(0)
                ).map_err(|error| ReactError::Other(error.to_string()))?;
                if bindings == 1 && audits == 1 && current.as_ref().is_some_and(|item| item.value == binding.marker_value) {
                    let retained = self.operations.record_in_transaction(transaction, &binding.authority_id)?
                        .ok_or_else(|| ReactError::Other("candidate authority binding names a different retained owner".into()))?;
                    if retained.mutation_kind != CANDIDATE_AUTHORITY_BINDING_KIND
                        || retained.target_key != CANDIDATE_AUTHORITY_KEY || retained.payload != payload
                        || retained.request_digest != digest || retained.phase != MutationPhase::Settled {
                        return Err(ReactError::Other("retained candidate authority binding disagrees with its intent".into()));
                    }
                    self.audit.record_in_transaction(transaction, &binding.audit)?;
                    return Ok(());
                }
                if current.is_some() || bindings != 0 || audits != 0 {
                    return Err(ReactError::Other("candidate authority participants are incomplete or belong to another owner".into()));
                }
                let has_operations: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM echo_agent_mutation_operation WHERE scope_id=?1 AND mutation_kind='candidate_operation')",
                    params![self.operations.scope_id()], |row| row.get(0)
                ).map_err(|error| ReactError::Other(error.to_string()))?;
                if has_operations { return Err(ReactError::Other("candidate operations have no authority binding".into())); }
                self.memory.put_in_transaction(transaction, CANDIDATE_AUTHORITY_NAMESPACE, CANDIDATE_AUTHORITY_KEY, binding.marker_value.clone())?;
                self.audit.record_in_transaction(transaction, &binding.audit)?;
                self.operations.prepare_in_transaction(transaction, &binding.authority_id,
                    CANDIDATE_AUTHORITY_BINDING_KIND, CANDIDATE_AUTHORITY_KEY, digest, &payload)?;
                if !self.operations.complete_in_transaction(transaction, &binding.authority_id)? {
                    return Err(ReactError::Other("candidate authority binding failed to settle".into()));
                }
                Ok(())
            })
        }
    }

    impl MemoryMutationCommitter for SqliteMemoryMutationCommitter {
        fn memory_store(&self) -> Arc<dyn Store> {
            self.selected_store.clone()
        }
        fn change_log(&self) -> Arc<dyn ChangeLog> {
            self.audit.clone()
        }
        fn operations(&self) -> Arc<dyn MutationOperationStore> {
            self.operations.clone()
        }

        fn key_snapshot(&self, key: &str) -> Result<MemoryKeySnapshot> {
            let snapshot = self.memory.key_snapshot(WARM_NAMESPACE, key)?;
            Ok(MemoryKeySnapshot {
                value: snapshot.value,
                witness: Self::witness(snapshot.witness),
            })
        }
        fn has_pending(&self) -> Result<bool> {
            self.database.read_blocking(None, |connection| {
                use crate::sqlite::rusqlite::params;
                connection.query_row("SELECT EXISTS(SELECT 1 FROM echo_agent_mutation_operation WHERE scope_id=?1 AND mutation_kind='memory_operation' AND phase IN ('prepared','effects_applied'))",
                    params![self.operations.scope_id()], |row| row.get(0)).map_err(|error| ReactError::Other(error.to_string()))
            })
        }
        fn batch_for_change(
            &self,
            change_id: &str,
        ) -> Result<Option<super::super::operation_store::MutationOperationRecord>> {
            use crate::sqlite::rusqlite::{OptionalExtension, params};
            self.database.read_blocking(None, |connection| {
                let batch_id: Option<Option<String>> = connection.query_row("SELECT operation_id FROM echo_agent_change_entry WHERE scope_id=?1 AND change_id=?2",
                    params![self.audit.scope_id(), change_id], |row| row.get(0)).optional().map_err(|error| ReactError::Other(error.to_string()))?;
                match batch_id.flatten() {
                    Some(id) => self.operations.record_on_connection(connection, &id),
                    None => Ok(None),
                }
            })
        }
        fn check_mixed_step(
            &self,
            batch_id: &str,
            mutation: &WarmMemoryMutation,
            before: &MemoryKeyWitness,
        ) -> Result<()> {
            self.database.transaction_blocking(None, |transaction| {
                self.owned_step(transaction, batch_id, mutation, before)?;
                Ok(())
            })
        }
        fn apply_mixed_step(
            &self,
            batch_id: &str,
            mutation: &WarmMemoryMutation,
            before: &MemoryKeyWitness,
        ) -> Result<()> {
            self.database.transaction_blocking(None, |transaction| {
                if self
                    .owned_step(transaction, batch_id, mutation, before)?
                    .is_some()
                {
                    return Ok(());
                }
                let current = self.memory.key_snapshot_in_transaction(
                    transaction,
                    WARM_NAMESPACE,
                    &mutation.key,
                )?;
                match &mutation.after {
                    Some(after) => self.memory.put_in_transaction(
                        transaction,
                        WARM_NAMESPACE,
                        &mutation.key,
                        MemoryLayerManager::preserve_recall_telemetry(
                            current.value.as_ref(),
                            after,
                        ),
                    )?,
                    None if current.value.is_some() => {
                        self.memory.delete_in_transaction(
                            transaction,
                            WARM_NAMESPACE,
                            &mutation.key,
                        )?;
                    }
                    None => {
                        self.memory
                            .advance_key_witness_in_transaction(
                                transaction,
                                WARM_NAMESPACE,
                                &mutation.key,
                                &Self::state_witness(before),
                            )?
                            .ok_or_else(|| {
                                ReactError::Other(
                                    "hot-only memory witness changed before its owned step".into(),
                                )
                            })?;
                    }
                }
                // This exact after-witness is recorded atomically with our KV
                // step. Recovery never infers ownership from a later head read.
                let after = Self::witness(self.memory.key_witness_in_transaction(
                    transaction,
                    WARM_NAMESPACE,
                    &mutation.key,
                )?);
                let receipt = MemoryKvStepReceipt {
                    batch_id: batch_id.to_owned(),
                    mutation: mutation.clone(),
                    before_witness: before.clone(),
                    after_witness: after,
                };
                let payload = serde_json::to_value(receipt)?;
                let id = Self::step_id(batch_id, mutation)?;
                self.operations.prepare_in_transaction(
                    transaction,
                    &id,
                    "memory_kv_step",
                    &mutation.key,
                    super::super::operation_store::mutation_payload_digest(&payload)?,
                    &payload,
                )?;
                if !self.operations.complete_in_transaction(transaction, &id)? {
                    return Err(ReactError::Other("memory KV step did not settle".into()));
                }
                Ok(())
            })
        }
        fn complete_mixed_batch(&self, batch_id: &str) -> Result<()> {
            self.database.transaction_blocking(None, |transaction| {
                let row = self
                    .operations
                    .record_in_transaction(transaction, batch_id)?
                    .ok_or_else(|| ReactError::Other("external memory batch is missing".into()))?;
                let history = super::super::mutation::MemoryOperationJournal::decode_record(row)?;
                if history.settled {
                    return Ok(());
                }
                for operation in &history.batch.operations {
                    let mutation = WarmMemoryMutation {
                        key: operation.key.clone(),
                        before: operation.warm_before.clone(),
                        after: operation.warm_after.clone(),
                        audit: operation.audit.clone(),
                    };
                    let before = operation.witness_before.as_ref().ok_or_else(|| {
                        ReactError::Other("external memory batch lacks original witness".into())
                    })?;
                    self.owned_step(transaction, batch_id, &mutation, before)?
                        .ok_or_else(|| {
                            ReactError::Other(
                                "external memory batch has an uncommitted KV step".into(),
                            )
                        })?;
                    self.audit
                        .record_in_transaction(transaction, &operation.audit)?;
                    self.audit.link_operation_in_transaction(
                        transaction,
                        &operation.audit.change_id,
                        batch_id,
                    )?;
                    self.set_tip(transaction, &operation.key, batch_id)?;
                }
                if !self
                    .operations
                    .complete_in_transaction(transaction, batch_id)?
                {
                    return Err(ReactError::Other(
                        "external memory batch did not settle".into(),
                    ));
                }
                Ok(())
            })
        }
        fn commit_prepared(&self, prepared: &PreparedMemoryMutation) -> Result<()> {
            self.database.transaction_blocking(None, |transaction| {
                self.commit_prepared_in_transaction(transaction, prepared)
            })
        }
        fn commit_warm_batch(
            &self,
            operation_id: &str,
            mutations: &[WarmMemoryMutation],
        ) -> Result<()> {
            self.database.transaction_blocking(None, |transaction| {
                self.commit_warm_batch_in_transaction(transaction, operation_id, mutations)
            })
        }
    }
}

#[cfg(feature = "sqlite")]
pub use sqlite::SqliteMemoryMutationCommitter;

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::super::layer::{MemoryLayerManager, WARM_NAMESPACE};
    use super::*;
    use echo_core::error::ReactError;
    use echo_core::memory::types::{MemoryMeta, MemorySource, MemoryType};
    use echo_state::sqlite::{DatabaseKind, SqliteDatabase};

    fn prepared_fixture() -> Result<(
        tempfile::TempDir,
        SqliteDatabase,
        Arc<SqliteMemoryMutationCommitter>,
        MemoryLayerManager,
    )> {
        let directory = tempfile::tempdir()?;
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "test-generation",
            Some("prepared-memory-test"),
        )?;
        let committer = Arc::new(SqliteMemoryMutationCommitter::new(
            database.clone(),
            "prepared-scope",
        )?);
        let manager = MemoryLayerManager::try_new_with_warm_committer(
            directory.path().join("source-not-created"),
            committer.clone(),
        )?;
        Ok((directory, database, committer, manager))
    }

    fn draft_meta() -> MemoryMeta {
        MemoryMeta::new(
            MemoryType::ProjectFact,
            MemorySource::ExplicitSave,
            "prepared",
        )
    }

    struct SameValueWriteBeforeCommit {
        inner: Arc<SqliteMemoryMutationCommitter>,
        database: SqliteDatabase,
        key: String,
        inject_once: std::sync::atomic::AtomicBool,
    }

    impl SameValueWriteBeforeCommit {
        fn inject_legal_store_write(&self) -> Result<()> {
            use echo_state::memory::SqliteMemoryKv;
            use std::sync::atomic::Ordering;
            if !self.inject_once.swap(false, Ordering::AcqRel) {
                return Ok(());
            }
            let selected = self.inner.memory_store();
            let memory = selected
                .as_any()
                .and_then(|store| store.downcast_ref::<SqliteMemoryKv>())
                .ok_or_else(|| {
                    ReactError::Other("selected store is not the original SQL participant".into())
                })?;
            self.database.transaction_blocking(None, |transaction| {
                let current = memory
                    .key_snapshot_in_transaction(transaction, WARM_NAMESPACE, &self.key)?
                    .value
                    .ok_or_else(|| {
                        ReactError::Other("conflict fixture's original fact is missing".into())
                    })?;
                // This is an ordinary, permitted Store write. Even the same
                // value advances the semantic head; no private head edits or
                // pending-row cleanup are part of the fixture.
                memory.put_in_transaction(transaction, WARM_NAMESPACE, &self.key, current)
            })
        }
    }

    impl MemoryMutationCommitter for SameValueWriteBeforeCommit {
        fn memory_store(&self) -> Arc<dyn Store> {
            self.inner.memory_store()
        }
        fn change_log(&self) -> Arc<dyn ChangeLog> {
            self.inner.change_log()
        }
        fn operations(&self) -> Arc<dyn MutationOperationStore> {
            self.inner.operations()
        }
        fn key_snapshot(&self, key: &str) -> Result<MemoryKeySnapshot> {
            self.inner.key_snapshot(key)
        }
        fn has_pending(&self) -> Result<bool> {
            self.inner.has_pending()
        }
        fn commit_prepared(&self, prepared: &PreparedMemoryMutation) -> Result<()> {
            self.inject_legal_store_write()?;
            self.inner.commit_prepared(prepared)
        }
        fn commit_warm_batch(
            &self,
            operation_id: &str,
            mutations: &[WarmMemoryMutation],
        ) -> Result<()> {
            self.inject_legal_store_write()?;
            self.inner.commit_warm_batch(operation_id, mutations)
        }
    }

    #[tokio::test]
    async fn ordinary_sql_conflict_before_commit_leaves_no_pending_poison_and_allows_a_fresh_write()
    -> Result<()> {
        use std::sync::atomic::AtomicBool;
        let (directory, database, committer, original_manager) = prepared_fixture()?;
        original_manager
            .write_memory("memory", "retained current fact", draft_meta())
            .await?;
        let store = original_manager.memory_store();
        let before = store
            .get(WARM_NAMESPACE, "memory")
            .await?
            .ok_or_else(|| ReactError::Other("original fact is missing".into()))?
            .value;
        let audit_before = committer.change_log().len();
        let wrapped = Arc::new(SameValueWriteBeforeCommit {
            inner: committer.clone(),
            database,
            key: "memory".into(),
            inject_once: AtomicBool::new(true),
        });
        let manager = MemoryLayerManager::try_new_with_warm_committer(
            directory.path().join("source-not-created"),
            wrapped,
        )?;
        let failed = manager
            .write_memory("memory", "stale replacement", draft_meta())
            .await;
        assert!(
            failed.is_err(),
            "the genuine raw Store write must invalidate the older commit witness"
        );
        assert_eq!(
            store
                .get(WARM_NAMESPACE, "memory")
                .await?
                .map(|item| item.value),
            Some(before)
        );
        assert_eq!(committer.change_log().len(), audit_before);
        assert!(
            committer
                .operations()
                .incomplete("memory_operation")?
                .is_empty(),
            "a rejected pure SQL write has no effect and must not permanently poison the pending queue"
        );
        manager
            .write_memory("memory", "fresh replacement", draft_meta())
            .await?;
        assert!(
            committer
                .operations()
                .incomplete("memory_operation")?
                .is_empty()
        );
        assert_eq!(committer.change_log().len(), audit_before + 1);
        let current = echo_state::memory::typed_store::TypedMemoryStore::new(store)
            .get_typed(WARM_NAMESPACE, "memory")
            .await?
            .ok_or_else(|| ReactError::Other("fresh current fact is missing".into()))?;
        assert_eq!(current.content, "fresh replacement");
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_merge_conflict_does_not_leave_a_pending_batch() -> Result<()> {
        use super::super::review::{ConflictDetector, MemoryConflictProposal};
        use echo_state::memory::typed_store::{MemoryFilter, TypedMemoryStore};
        use std::sync::atomic::AtomicBool;
        let (directory, database, committer, original_manager) = prepared_fixture()?;
        let typed = TypedMemoryStore::new(original_manager.memory_store());
        typed
            .put_typed(
                WARM_NAMESPACE,
                "primary",
                "Build uses cargo",
                draft_meta().with_confidence(0.95),
            )
            .await?;
        typed
            .put_typed(
                WARM_NAMESPACE,
                "secondary",
                "Build uses make",
                draft_meta().with_confidence(0.55),
            )
            .await?;
        let group = ConflictDetector::new()
            .detect(
                &typed
                    .list_typed(WARM_NAMESPACE, &MemoryFilter::new())
                    .await?,
            )
            .into_iter()
            .next()
            .ok_or_else(|| ReactError::Other("expected merge group".into()))?;
        let proposal = MemoryConflictProposal::from_group(&group)
            .ok_or_else(|| ReactError::Other("expected merge proposal".into()))?;
        let before = typed
            .inner()
            .get(WARM_NAMESPACE, "secondary")
            .await?
            .ok_or_else(|| ReactError::Other("missing secondary fact".into()))?
            .value;
        let wrapped = Arc::new(SameValueWriteBeforeCommit {
            inner: committer.clone(),
            database,
            key: "primary".into(),
            inject_once: AtomicBool::new(true),
        });
        let manager = MemoryLayerManager::try_new_with_warm_committer(
            directory.path().join("source-not-created"),
            wrapped,
        )?;
        assert!(manager.apply_merge_proposal(&proposal).await.is_err());
        assert!(
            committer
                .operations()
                .incomplete("memory_operation")?
                .is_empty()
        );
        assert_eq!(committer.change_log().len(), 0);
        assert_eq!(
            typed
                .inner()
                .get(WARM_NAMESPACE, "secondary")
                .await?
                .map(|item| item.value),
            Some(before)
        );
        let retried = manager.apply_merge_proposal(&proposal).await?;
        assert!(retried.batch_id.is_some());
        assert!(
            committer
                .operations()
                .incomplete("memory_operation")?
                .is_empty()
        );
        assert_eq!(committer.change_log().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_rollback_conflict_does_not_poison_later_memory_writes() -> Result<()> {
        use super::super::layer::MemoryRollbackTarget;
        use std::sync::atomic::AtomicBool;
        let (directory, database, committer, original_manager) = prepared_fixture()?;
        let write = original_manager
            .prepare_write_memory(
                "original-for-rollback",
                "memory",
                "Current fact",
                draft_meta(),
            )
            .await?;
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &write)
        })?;
        let before = original_manager
            .memory_store()
            .get(WARM_NAMESPACE, "memory")
            .await?
            .ok_or_else(|| ReactError::Other("missing current fact".into()))?
            .value;
        let wrapped = Arc::new(SameValueWriteBeforeCommit {
            inner: committer.clone(),
            database,
            key: "memory".into(),
            inject_once: AtomicBool::new(true),
        });
        let manager = MemoryLayerManager::try_new_with_warm_committer(
            directory.path().join("source-not-created"),
            wrapped,
        )?;
        assert!(
            manager
                .rollback_memory(
                    "ordinary-rollback-request",
                    MemoryRollbackTarget::batch_id("original-for-rollback")
                )
                .await
                .is_err()
        );
        assert!(
            committer
                .operations()
                .incomplete("memory_operation")?
                .is_empty()
        );
        assert_eq!(
            manager
                .memory_store()
                .get(WARM_NAMESPACE, "memory")
                .await?
                .map(|item| item.value),
            Some(before)
        );
        assert_eq!(committer.change_log().len(), 1);
        manager
            .write_memory("memory", "Fresh fact after rollback conflict", draft_meta())
            .await?;
        assert!(
            committer
                .operations()
                .incomplete("memory_operation")?
                .is_empty()
        );
        assert_eq!(committer.change_log().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_rollback_audit_failure_is_atomic_and_the_same_request_can_retry() -> Result<()>
    {
        use super::super::layer::{MemoryRollbackOutcome, MemoryRollbackTarget};
        let (_directory, database, committer, manager) = prepared_fixture()?;
        let write = manager
            .prepare_write_memory(
                "original-for-rollback",
                "memory",
                "Current fact",
                draft_meta(),
            )
            .await?;
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &write)
        })?;
        let before = committer.key_snapshot("memory")?;
        database.transaction_blocking(None, |transaction| {
            transaction.execute_batch("CREATE TRIGGER fail_inverse_audit BEFORE INSERT ON echo_agent_change_entry BEGIN SELECT RAISE(ABORT,'injected inverse audit failure'); END")
                .map_err(|error| ReactError::Other(error.to_string()))?; Ok(())
        })?;
        let target = MemoryRollbackTarget::batch_id("original-for-rollback");
        assert!(
            manager
                .rollback_memory("retry-same-inverse", target.clone())
                .await
                .is_err()
        );
        assert_eq!(committer.key_snapshot("memory")?, before);
        assert!(
            committer
                .operations()
                .incomplete("memory_operation")?
                .is_empty()
        );
        assert_eq!(committer.change_log().len(), 1);
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute_batch("DROP TRIGGER fail_inverse_audit")
                .map_err(|error| ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        assert!(matches!(
            manager
                .rollback_memory("retry-same-inverse", target.clone())
                .await?,
            MemoryRollbackOutcome::Applied(_)
        ));
        assert!(
            manager
                .memory_store()
                .get(WARM_NAMESPACE, "memory")
                .await?
                .is_none()
        );
        assert!(matches!(
            manager
                .rollback_memory("retry-same-inverse", target)
                .await?,
            MemoryRollbackOutcome::AlreadyApplied(_)
        ));
        assert!(
            committer
                .operations()
                .incomplete("memory_operation")?
                .is_empty()
        );
        assert_eq!(committer.change_log().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn raw_store_aba_invalidates_a_prepared_write_without_overwriting_the_new_fact()
    -> Result<()> {
        let (_directory, database, committer, manager) = prepared_fixture()?;
        let store = manager.memory_store();
        manager
            .write_memory("memory", "original fact", draft_meta())
            .await?;
        let original = store
            .get(WARM_NAMESPACE, "memory")
            .await?
            .ok_or_else(|| ReactError::Other("original fact is missing".into()))?
            .value;
        let prepared = manager
            .prepare_write_memory(
                "prepared-before-raw-aba",
                "memory",
                "obsolete prepared replacement",
                draft_meta(),
            )
            .await?;
        let before_audit = committer.change_log().len();
        store
            .put(
                WARM_NAMESPACE,
                "memory",
                serde_json::json!({"external": "a newer intervening fact"}),
            )
            .await?;
        store
            .put(WARM_NAMESPACE, "memory", original.clone())
            .await?;
        let result = database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &prepared)
        });
        assert!(
            result.is_err(),
            "a raw Store A-B-A is a newer authority, even when the current JSON value is equal"
        );
        assert_eq!(
            store
                .get(WARM_NAMESPACE, "memory")
                .await?
                .map(|item| item.value),
            Some(original)
        );
        assert!(
            committer
                .operations()
                .record("prepared-before-raw-aba")?
                .is_none()
        );
        assert_eq!(committer.change_log().len(), before_audit);
        Ok(())
    }

    #[tokio::test]
    async fn raw_put_delete_invalidates_an_older_absent_key_preparation() -> Result<()> {
        let (_directory, database, committer, manager) = prepared_fixture()?;
        let store = manager.memory_store();
        let prepared = manager
            .prepare_write_memory(
                "prepared-before-create-delete",
                "memory",
                "obsolete creation",
                draft_meta(),
            )
            .await?;
        store
            .put(
                WARM_NAMESPACE,
                "memory",
                serde_json::json!({"external": "created after preparation"}),
            )
            .await?;
        assert!(store.delete(WARM_NAMESPACE, "memory").await?);
        let result = database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &prepared)
        });
        assert!(
            result.is_err(),
            "put followed by delete must not revive an older absent-key witness"
        );
        assert!(store.get(WARM_NAMESPACE, "memory").await?.is_none());
        assert!(
            committer
                .operations()
                .record("prepared-before-create-delete")?
                .is_none()
        );
        assert_eq!(committer.change_log().len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn raw_store_aba_invalidates_the_original_undo_target() -> Result<()> {
        use super::super::layer::MemoryRollbackTarget;
        let (_directory, database, committer, manager) = prepared_fixture()?;
        let store = manager.memory_store();
        let write = manager
            .prepare_write_memory(
                "original-business-fact",
                "memory",
                "original fact",
                draft_meta(),
            )
            .await?;
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &write)
        })?;
        let original = store
            .get(WARM_NAMESPACE, "memory")
            .await?
            .ok_or_else(|| ReactError::Other("original fact is missing".into()))?
            .value;
        let MemoryRollbackPreparation::Ready { mutation, .. } = manager
            .prepare_rollback_memory(
                "undo-before-raw-aba",
                MemoryRollbackTarget::batch_id("original-business-fact"),
            )
            .await?
        else {
            return Err(ReactError::Other(
                "expected a ready original inverse".into(),
            ));
        };
        let before_audit = committer.change_log().len();
        store
            .put(
                WARM_NAMESPACE,
                "memory",
                serde_json::json!({"external": "new fact"}),
            )
            .await?;
        store
            .put(WARM_NAMESPACE, "memory", original.clone())
            .await?;
        let result = database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &mutation)
        });
        assert!(
            result.is_err(),
            "Undo must not delete the newer raw Store fact after same-value ABA"
        );
        assert_eq!(
            store
                .get(WARM_NAMESPACE, "memory")
                .await?
                .map(|item| item.value),
            Some(original)
        );
        assert!(
            committer
                .operations()
                .record("undo-before-raw-aba")?
                .is_none()
        );
        assert_eq!(committer.change_log().len(), before_audit);
        Ok(())
    }

    #[tokio::test]
    async fn save_and_merge_ignore_one_hundred_thousand_unrelated_settled_payloads() -> Result<()> {
        use super::super::audit::{ChangeEntryBuilder, ChangeType, EntityType};
        use super::super::mutation::{MemoryOperation, MemoryOperationBatch};
        use super::super::operation_store::mutation_payload_digest;
        use super::super::review::{ConflictDetector, MemoryConflictProposal};
        use crate::sqlite::rusqlite::params;
        use echo_state::memory::typed_store::{MemoryFilter, TypedMemoryStore};
        let (_directory, database, committer, manager) = prepared_fixture()?;
        let typed = TypedMemoryStore::new(manager.memory_store());
        typed
            .put_typed(
                WARM_NAMESPACE,
                "primary",
                "Build uses cargo",
                draft_meta().with_confidence(0.95),
            )
            .await?;
        typed
            .put_typed(
                WARM_NAMESPACE,
                "secondary",
                "Build uses make",
                draft_meta().with_confidence(0.55),
            )
            .await?;
        let group = ConflictDetector::new()
            .detect(
                &typed
                    .list_typed(WARM_NAMESPACE, &MemoryFilter::new())
                    .await?,
            )
            .into_iter()
            .next()
            .ok_or_else(|| ReactError::Other("missing merge group".into()))?;
        let proposal = MemoryConflictProposal::from_group(&group)
            .ok_or_else(|| ReactError::Other("missing merge proposal".into()))?;
        let prepared_before_history = manager
            .prepare_write_memory(
                "save-before-unrelated-history",
                "separate-save",
                "Current fact",
                draft_meta(),
            )
            .await?;
        // Fixture setup is deliberately outside the observed operations. Each
        // ordinary record has its own valid batch identity; one retired record
        // has a bad owner payload. None owns a key used by this test.
        database.transaction_blocking(None, |transaction| {
            let timestamp = chrono::Utc::now();
            let mut statement = transaction.prepare_cached("INSERT INTO echo_agent_mutation_operation
                (scope_id,operation_id,mutation_kind,target_key,phase,request_digest,payload_content_id,updated_at)
                VALUES ('prepared-scope',?1,'memory_operation','layered-memory','settled',?2,?3,?4)")
                .map_err(|error| ReactError::Other(error.to_string()))?;
            for index in 0..100_000_u64 {
                let id = format!("unrelated-retained-{index}");
                let key = format!("unrelated-key-{index}");
                let payload = if index == 99_999 {
                    serde_json::json!({"deliberately_bad_retired_payload": true})
                } else {
                    serde_json::to_value(MemoryOperationBatch { id: id.clone(), origin: None, operations: vec![MemoryOperation {
                        id: id.clone(), key: key.clone(), warm_before: None, warm_after: Some(serde_json::json!({"retired": index})), hot_before: None, hot_after: None,
                        audit: ChangeEntryBuilder::new(EntityType::Memory, &key, ChangeType::Create).trigger("write_memory").build_with(id.clone(), timestamp),
                        witness_before: None,
                    }] })?
                };
                let content_id = echo_state::sqlite::put_json(transaction, echo_state::sqlite::CODEC_JSON, &payload)?;
                statement.execute(params![id, mutation_payload_digest(&payload)?.as_slice(), content_id, timestamp.to_rfc3339()])
                    .map_err(|error| ReactError::Other(error.to_string()))?;
            }
            Ok(())
        })?;
        let after_history_save = manager
            .prepare_write_memory(
                "save-after-unrelated-history",
                "after-save",
                "Current second fact",
                draft_meta(),
            )
            .await;
        let after_history_merge = manager
            .prepare_merge_proposal("merge-after-unrelated-history", &proposal)
            .await;
        let before_history_commit = database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &prepared_before_history)
        });
        assert!(
            after_history_save.is_ok(),
            "ordinary Save preparation must not decode retired unrelated memory payloads: {after_history_save:?}"
        );
        assert!(
            after_history_merge.is_ok(),
            "ordinary Merge preparation must not decode retired unrelated memory payloads"
        );
        assert!(
            before_history_commit.is_ok(),
            "a current-key commit must not parse the scope's settled history: {before_history_commit:?}"
        );
        let prepared_save = after_history_save?;
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &prepared_save)
        })?;
        let (prepared_merge, receipt) = after_history_merge?;
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &prepared_merge)
        })?;
        assert_eq!(
            receipt.batch_id.as_deref(),
            Some("merge-after-unrelated-history")
        );
        assert!(
            typed
                .get_typed(WARM_NAMESPACE, "after-save")
                .await?
                .is_some()
        );
        database.read_blocking(None, |connection| {
            let retained: i64 = connection.query_row("SELECT count(*) FROM echo_agent_mutation_operation WHERE scope_id='prepared-scope' AND operation_id LIKE 'unrelated-retained-%'", [], |row| row.get(0))
                .map_err(|error| ReactError::Other(error.to_string()))?;
            assert_eq!(retained, 100_000);
            Ok(())
        })?;
        Ok(())
    }

    async fn prepare_failed_hot_promotion() -> Result<(
        tempfile::TempDir,
        SqliteDatabase,
        Arc<SqliteMemoryMutationCommitter>,
        MemoryLayerManager,
        String,
    )> {
        use echo_core::memory::types::{
            MemoryApproval, MemoryEvidence, MemoryEvidenceRole, MemoryProvenance, MemoryStatus,
            MemoryTrust,
        };
        use echo_state::memory::typed_store::TypedMemoryStore;
        let (directory, database, committer, manager) = prepared_fixture()?;
        let mut meta = draft_meta()
            .with_confidence(0.99)
            .with_stability(0.99)
            .with_provenance(MemoryProvenance::draft(
                MemoryTrust::User,
                vec![MemoryEvidence::new(
                    MemoryEvidenceRole::User,
                    "Build uses cargo",
                )],
            ));
        meta.status = MemoryStatus::Active;
        meta.provenance.approval = Some(MemoryApproval::new("approved-hot", "user", 1));
        TypedMemoryStore::new(manager.memory_store())
            .put_typed(WARM_NAMESPACE, "promoted", "Build uses cargo", meta)
            .await?;
        database.transaction_blocking(None, |transaction| {
            transaction.execute_batch("CREATE TRIGGER fail_hot_settlement BEFORE INSERT ON echo_agent_change_entry BEGIN SELECT RAISE(ABORT,'injected external effect audit failure'); END")
                .map_err(|error| ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        assert!(manager.consider_promotion("promoted").await.is_err());
        let pending = committer.operations().incomplete("memory_operation")?;
        let batch_id = pending
            .first()
            .ok_or_else(|| ReactError::Other("hot effect has no pending owner".into()))?
            .operation_id
            .clone();
        assert_eq!(pending.len(), 1);
        assert!(
            manager
                .memory_store()
                .get(WARM_NAMESPACE, "promoted")
                .await?
                .is_none()
        );
        let source = directory.path().join("source-not-created/MEMORY.md");
        assert!(std::fs::read_to_string(&source)?.contains("Build uses cargo"));
        Ok((directory, database, committer, manager, batch_id))
    }

    #[tokio::test]
    async fn mixed_file_recovery_uses_the_atomically_recorded_own_kv_step() -> Result<()> {
        let (_directory, database, committer, manager, batch_id) =
            prepare_failed_hot_promotion().await?;
        assert_eq!(committer.operations().history("memory_kv_step")?.len(), 1);
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute_batch("DROP TRIGGER fail_hot_settlement")
                .map_err(|error| ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        manager.reconcile_pending().await?;
        manager.reconcile_pending().await?;
        assert!(
            committer
                .operations()
                .incomplete("memory_operation")?
                .is_empty()
        );
        assert_eq!(
            committer
                .key_snapshot("promoted")?
                .witness
                .tip_operation_id
                .as_deref(),
            Some(batch_id.as_str())
        );
        assert!(manager.read_hot_content()?.contains("Build uses cargo"));
        assert_eq!(committer.operations().history("memory_kv_step")?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn mixed_file_recovery_rejects_raw_aba_after_its_owned_kv_step() -> Result<()> {
        let (directory, database, committer, manager, _batch_id) =
            prepare_failed_hot_promotion().await?;
        let source = directory.path().join("source-not-created/MEMORY.md");
        let file_before = std::fs::read(&source)?;
        manager
            .memory_store()
            .put(
                WARM_NAMESPACE,
                "promoted",
                serde_json::json!({"external": "new fact"}),
            )
            .await?;
        assert!(
            manager
                .memory_store()
                .delete(WARM_NAMESPACE, "promoted")
                .await?
        );
        let current = committer.key_snapshot("promoted")?;
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute_batch("DROP TRIGGER fail_hot_settlement")
                .map_err(|error| ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        assert!(manager.reconcile_pending().await.is_err());
        assert_eq!(committer.key_snapshot("promoted")?, current);
        assert_eq!(std::fs::read(source)?, file_before);
        assert_eq!(committer.change_log().len(), 0);
        assert_eq!(
            committer.operations().incomplete("memory_operation")?.len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn prepared_noop_rechecks_the_approved_current_fact_without_demoting_it() -> Result<()> {
        use echo_core::memory::types::{
            MemoryApproval, MemoryEvidence, MemoryEvidenceRole, MemoryProvenance, MemoryStatus,
            MemoryTrust,
        };
        use echo_state::memory::typed_store::TypedMemoryStore;
        let (_directory, database, committer, manager) = prepared_fixture()?;
        let typed = TypedMemoryStore::new(manager.memory_store());
        let mut approved = draft_meta().with_provenance(MemoryProvenance::draft(
            MemoryTrust::User,
            vec![MemoryEvidence::new(
                MemoryEvidenceRole::User,
                "Build uses cargo",
            )],
        ));
        approved.status = MemoryStatus::Active;
        approved.provenance.approval = Some(MemoryApproval::new("approval", "user", 1));
        typed
            .put_typed(WARM_NAMESPACE, "memory", "Build uses cargo", approved)
            .await?;
        let prepared = manager
            .prepare_write_memory(
                "noop-business-action",
                "memory",
                "Build uses cargo",
                draft_meta(),
            )
            .await?;
        assert!(!prepared.has_memory_effect());
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &prepared)
        })?;
        assert_eq!(
            typed
                .get_typed(WARM_NAMESPACE, "memory")
                .await?
                .map(|entry| entry.meta.status),
            Some(MemoryStatus::Active)
        );
        assert!(
            committer
                .operations()
                .record("noop-business-action")?
                .is_none()
        );
        assert_eq!(committer.change_log().len(), 0);
        manager
            .memory_store()
            .put(
                WARM_NAMESPACE,
                "memory",
                serde_json::json!({"external": "new current fact"}),
            )
            .await?;
        assert!(
            database
                .transaction_blocking(None, |transaction| committer
                    .commit_prepared_in_transaction(transaction, &prepared))
                .is_err()
        );
        assert!(
            committer
                .operations()
                .record("noop-business-action")?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn real_recall_cas_keeps_an_approved_noop_witness_valid() -> Result<()> {
        use echo_core::memory::types::{
            MemoryApproval, MemoryEvidence, MemoryEvidenceRole, MemoryProvenance, MemoryStatus,
            MemoryTrust,
        };
        use echo_state::memory::typed_store::TypedMemoryStore;
        let (_directory, database, committer, manager) = prepared_fixture()?;
        let store = manager.memory_store();
        let mut meta = draft_meta().with_provenance(MemoryProvenance::draft(
            MemoryTrust::User,
            vec![MemoryEvidence::new(
                MemoryEvidenceRole::User,
                "Build uses cargo",
            )],
        ));
        meta.status = MemoryStatus::Active;
        meta.provenance.approval = Some(MemoryApproval::new("recall-approval", "user", 1));
        TypedMemoryStore::new(store.clone())
            .put_typed(WARM_NAMESPACE, "memory", "Build uses cargo", meta)
            .await?;
        let prepared = manager
            .prepare_write_memory(
                "noop-before-recall",
                "memory",
                "Build uses cargo",
                draft_meta(),
            )
            .await?;
        assert!(!prepared.has_memory_effect());
        let before = store
            .get(WARM_NAMESPACE, "memory")
            .await?
            .ok_or_else(|| ReactError::Other("approved fact is missing".into()))?
            .value;
        let mut recalled = before.clone();
        let meta = recalled
            .get_mut("meta")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or_else(|| ReactError::Other("approved fact has no metadata".into()))?;
        let count = meta
            .get("recall_count")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        meta.insert(
            "recall_count".into(),
            serde_json::json!(count.saturating_add(1)),
        );
        meta.insert(
            "last_recalled_at".into(),
            serde_json::json!(echo_core::utils::time::now_secs()),
        );
        assert_eq!(
            store
                .compare_and_put(WARM_NAMESPACE, "memory", Some(before), recalled.clone())
                .await?,
            echo_core::memory::store::StoreCompareAndPutOutcome::Applied
        );
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &prepared)
        })?;
        assert_eq!(
            store
                .get(WARM_NAMESPACE, "memory")
                .await?
                .map(|item| item.value),
            Some(recalled)
        );
        assert_eq!(committer.change_log().len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn prepared_source_observation_rejects_changes_and_never_writes_the_source() -> Result<()>
    {
        let (directory, database, committer, manager) = prepared_fixture()?;
        let prepared = manager
            .prepare_write_memory("business-write", "memory", "new fact", draft_meta())
            .await?;
        let source = directory.path().join("source-not-created/MEMORY.md");
        std::fs::create_dir_all(
            source
                .parent()
                .ok_or_else(|| ReactError::Other("source has no parent".into()))?,
        )?;
        std::fs::write(&source, "User edited this source after preparation")?;
        assert!(
            database
                .transaction_blocking(None, |transaction| committer
                    .commit_prepared_in_transaction(transaction, &prepared))
                .is_err()
        );
        assert!(
            manager
                .memory_store()
                .get(WARM_NAMESPACE, "memory")
                .await?
                .is_none()
        );
        assert_eq!(
            std::fs::read_to_string(source)?,
            "User edited this source after preparation"
        );
        Ok(())
    }

    #[tokio::test]
    async fn prepared_intent_is_inert_and_outer_transaction_rolls_back_every_participant()
    -> Result<()> {
        let (directory, database, committer, manager) = prepared_fixture()?;
        let store = manager.memory_store();
        let operations = committer.operations();
        let audit = committer.change_log();
        let prepared = manager
            .prepare_write_memory(
                "business-write",
                "memory",
                "One business transaction",
                draft_meta(),
            )
            .await?;
        assert!(store.get(WARM_NAMESPACE, "memory").await?.is_none());
        assert!(operations.history("memory_operation")?.is_empty());
        assert_eq!(audit.len(), 0);
        assert!(!directory.path().join("source-not-created").exists());
        let failure: Result<()> = database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &prepared)?;
            Err(ReactError::Other(
                "injected host candidate finalization failure".into(),
            ))
        });
        assert!(failure.is_err());
        assert!(store.get(WARM_NAMESPACE, "memory").await?.is_none());
        assert!(operations.history("memory_operation")?.is_empty());
        assert_eq!(audit.len(), 0);
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &prepared)
        })?;
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &prepared)
        })?;
        assert!(store.get(WARM_NAMESPACE, "memory").await?.is_some());
        assert_eq!(operations.history("memory_operation")?.len(), 1);
        assert_eq!(audit.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn prepared_current_value_and_reused_identity_are_checked_in_the_commit_transaction()
    -> Result<()> {
        let (_directory, database, committer, manager) = prepared_fixture()?;
        let store = manager.memory_store();
        let prepared = manager
            .prepare_write_memory("business-write", "memory", "original intent", draft_meta())
            .await?;
        store
            .put(
                WARM_NAMESPACE,
                "memory",
                serde_json::json!({"external": "current authority"}),
            )
            .await?;
        assert!(
            database
                .transaction_blocking(None, |transaction| committer
                    .commit_prepared_in_transaction(transaction, &prepared))
                .is_err()
        );
        assert!(committer.operations().record("business-write")?.is_none());
        store.delete(WARM_NAMESPACE, "memory").await?;
        assert!(
            database
                .transaction_blocking(None, |transaction| committer
                    .commit_prepared_in_transaction(transaction, &prepared))
                .is_err()
        );
        let fresh = manager
            .prepare_write_memory("business-write", "memory", "original intent", draft_meta())
            .await?;
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &fresh)
        })?;
        let conflict = manager
            .prepare_write_memory("business-write", "memory", "different intent", draft_meta())
            .await?;
        assert!(
            database
                .transaction_blocking(None, |transaction| committer
                    .commit_prepared_in_transaction(transaction, &conflict))
                .is_err()
        );
        assert_eq!(committer.change_log().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn prepared_rollback_preserves_tip_checks_through_same_value_aba() -> Result<()> {
        use super::super::layer::MemoryRollbackTarget;
        let (_directory, database, committer, manager) = prepared_fixture()?;
        let meta = draft_meta();
        let prepared = manager
            .prepare_write_memory("business-write", "memory", "first value", meta.clone())
            .await?;
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &prepared)
        })?;
        let rollback = manager
            .prepare_rollback_memory(
                "business-undo",
                MemoryRollbackTarget::batch_id("business-write"),
            )
            .await?;
        let MemoryRollbackPreparation::Ready { mutation, receipt } = rollback else {
            return Err(ReactError::Other("expected prepared rollback".into()));
        };
        assert_eq!(receipt.inverse_batch_id, "business-undo");
        manager
            .write_memory("memory", "second value", meta.clone())
            .await?;
        manager.write_memory("memory", "first value", meta).await?;
        let error = database
            .transaction_blocking(None, |transaction| {
                committer.commit_prepared_in_transaction(transaction, &mutation)
            })
            .err()
            .ok_or_else(|| ReactError::Other("ABA rollback unexpectedly committed".into()))?;
        assert!(error.to_string().contains("generation changed"));
        assert!(committer.operations().record("business-undo")?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn prepared_merge_and_undo_keep_the_stable_batch_identity() -> Result<()> {
        use super::super::layer::MemoryRollbackTarget;
        use super::super::review::{ConflictDetector, MemoryConflictProposal};
        use echo_state::memory::typed_store::{MemoryFilter, TypedMemoryStore};
        let (_directory, database, committer, manager) = prepared_fixture()?;
        let typed = TypedMemoryStore::new(manager.memory_store());
        typed
            .put_typed(
                WARM_NAMESPACE,
                "primary",
                "Build uses cargo",
                draft_meta().with_confidence(0.95),
            )
            .await?;
        typed
            .put_typed(
                WARM_NAMESPACE,
                "secondary",
                "Build uses make",
                draft_meta().with_confidence(0.55),
            )
            .await?;
        let group = ConflictDetector::new()
            .detect(
                &typed
                    .list_typed(WARM_NAMESPACE, &MemoryFilter::new())
                    .await?,
            )
            .into_iter()
            .next()
            .ok_or_else(|| ReactError::Other("missing merge group".into()))?;
        let proposal = MemoryConflictProposal::from_group(&group)
            .ok_or_else(|| ReactError::Other("missing merge proposal".into()))?;
        let (prepared, result) = manager
            .prepare_merge_proposal("business-merge", &proposal)
            .await?;
        assert_eq!(result.batch_id.as_deref(), Some("business-merge"));
        assert!(committer.operations().record("business-merge")?.is_none());
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &prepared)
        })?;
        let MemoryRollbackPreparation::Ready { mutation, .. } = manager
            .prepare_rollback_memory(
                "business-undo",
                MemoryRollbackTarget::batch_id("business-merge"),
            )
            .await?
        else {
            return Err(ReactError::Other("missing prepared inverse".into()));
        };
        database.transaction_blocking(None, |transaction| {
            committer.commit_prepared_in_transaction(transaction, &mutation)
        })?;
        assert_eq!(
            typed
                .get_typed(WARM_NAMESPACE, "secondary")
                .await?
                .map(|entry| entry.content),
            Some("Build uses make".into())
        );
        assert!(matches!(
            manager
                .prepare_rollback_memory(
                    "business-undo",
                    MemoryRollbackTarget::batch_id("business-merge")
                )
                .await?,
            MemoryRollbackPreparation::AlreadyApplied(_)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn injected_committer_preserves_the_selected_store_owner() -> Result<()> {
        use super::super::runtime_integration::MemoryRuntimeIntegrationBuilder;
        use echo_state::memory::SqliteMemoryKv;
        let directory = tempfile::tempdir()?;
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "test-generation",
            Some("selected-memory-owner"),
        )?;
        let selected: Arc<dyn Store> =
            Arc::new(SqliteMemoryKv::new(database.clone(), "selected-scope")?);
        let committer = Arc::new(
            SqliteMemoryMutationCommitter::with_memory(
                database,
                "selected-scope",
                selected.clone(),
            )?
            .ok_or_else(|| ReactError::Other("SQL participant was not recognized".into()))?,
        );
        assert!(Arc::ptr_eq(
            &selected,
            &MemoryMutationCommitter::memory_store(committer.as_ref())
        ));
        assert!(Arc::ptr_eq(
            &selected,
            &super::super::candidate::CandidateBindingCommitter::store(committer.as_ref())
        ));
        let manager =
            MemoryRuntimeIntegrationBuilder::new(directory.path().to_path_buf(), selected.clone())
                .warm_mutation_committer(committer)
                .build_layer_manager_reconciled()
                .await?;
        assert!(Arc::ptr_eq(&selected, manager.store()));
        manager
            .write_memory(
                "original-owner",
                "The selected store remains the authority",
                MemoryMeta::new(
                    MemoryType::ProjectFact,
                    MemorySource::AutoExtracted,
                    "runtime",
                ),
            )
            .await?;
        assert!(
            selected
                .get(WARM_NAMESPACE, "original-owner")
                .await?
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn recognized_memory_participant_rejects_foreign_owner_or_scope() -> Result<()> {
        use echo_state::memory::SqliteMemoryKv;
        let owner = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "test-generation",
            Some("same-workspace"),
        )?;
        let foreign = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "test-generation",
            Some("same-workspace"),
        )?;
        let selected: Arc<dyn Store> =
            Arc::new(SqliteMemoryKv::new(owner.clone(), "selected-scope")?);
        assert!(
            SqliteMemoryMutationCommitter::with_memory(foreign, "selected-scope", selected.clone())
                .is_err()
        );
        assert!(
            SqliteMemoryMutationCommitter::with_memory(owner.clone(), "foreign-scope", selected)
                .is_err()
        );
        let custom: Arc<dyn Store> = Arc::new(echo_state::memory::store::InMemoryStore::new());
        assert!(custom.as_any().is_none());
        assert!(
            SqliteMemoryMutationCommitter::with_memory(owner, "selected-scope", custom)
                .is_ok_and(|value| value.is_none())
        );
        Ok(())
    }

    #[test]
    fn builder_rejects_a_committer_that_replaces_its_selected_store() -> Result<()> {
        use super::super::runtime_integration::MemoryRuntimeIntegrationBuilder;
        let directory = tempfile::tempdir()?;
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "test-generation",
            Some("selected-memory-owner"),
        )?;
        let committer = Arc::new(SqliteMemoryMutationCommitter::new(
            database,
            "selected-scope",
        )?);
        let selected: Arc<dyn Store> = Arc::new(echo_state::memory::store::InMemoryStore::new());
        assert!(
            MemoryRuntimeIntegrationBuilder::new(directory.path().to_path_buf(), selected)
                .warm_mutation_committer(committer)
                .build_layer_manager()
                .is_err()
        );
        assert!(
            !directory
                .path()
                .join("evolution/memory-operations.jsonl")
                .exists()
        );
        Ok(())
    }

    #[test]
    fn memory_transaction_participants_reject_a_foreign_owner() -> Result<()> {
        use echo_state::memory::SqliteMemoryKv;
        let owner = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "test-generation",
            Some("same-workspace"),
        )?;
        let foreign = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "test-generation",
            Some("same-workspace"),
        )?;
        let memory = SqliteMemoryKv::new(owner.clone(), "same-scope")?;
        SqliteMemoryKv::ensure_schema(&foreign)?;
        foreign.transaction_blocking(None, |transaction| {
            assert!(
                memory
                    .read_in_transaction(transaction, WARM_NAMESPACE, "foreign")
                    .is_err()
            );
            assert!(
                memory
                    .put_in_transaction(
                        transaction,
                        WARM_NAMESPACE,
                        "foreign",
                        serde_json::json!("wrong owner")
                    )
                    .is_err()
            );
            assert!(
                memory
                    .delete_in_transaction(transaction, WARM_NAMESPACE, "foreign")
                    .is_err()
            );
            Ok(())
        })?;
        owner.transaction_blocking(None, |transaction| {
            memory.put_in_transaction(
                transaction,
                WARM_NAMESPACE,
                "own",
                serde_json::json!("correct owner"),
            )?;
            assert!(
                memory
                    .read_in_transaction(transaction, WARM_NAMESPACE, "own")?
                    .is_some()
            );
            assert!(memory.delete_in_transaction(transaction, WARM_NAMESPACE, "own")?);
            Ok(())
        })?;
        Ok(())
    }

    #[tokio::test]
    async fn warm_commit_rolls_back_value_index_audit_and_settlement_together() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "test-generation",
            Some("atomic-memory-test"),
        )?;
        let committer = Arc::new(SqliteMemoryMutationCommitter::new(
            database.clone(),
            "memory-test",
        )?);
        let memory = committer.memory_store();
        let audit = committer.change_log();
        let operations = committer.operations();
        let manager = MemoryLayerManager::try_new_with_warm_committer(
            directory.path().to_path_buf(),
            committer,
        )?;
        database.transaction_blocking(None, |transaction| {
            transaction.execute_batch("CREATE TRIGGER reject_warm_audit BEFORE INSERT ON echo_agent_change_entry BEGIN SELECT RAISE(ABORT, 'injected warm audit failure'); END")
                .map_err(|error| ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        assert!(
            manager
                .write_memory(
                    "atomic",
                    "All participants commit together",
                    MemoryMeta::new(
                        MemoryType::ProjectFact,
                        MemorySource::AutoExtracted,
                        "runtime"
                    )
                )
                .await
                .is_err()
        );
        assert!(memory.get(WARM_NAMESPACE, "atomic").await?.is_none());
        assert_eq!(audit.len(), 0);
        assert!(operations.incomplete("memory_operation")?.is_empty());
        assert!(operations.history("memory_operation")?.is_empty());
        database.read_blocking(None, |connection| {
            let count: i64 = connection
                .query_row("SELECT COUNT(*) FROM echo_agent_memory_kv_fts", [], |row| {
                    row.get(0)
                })
                .map_err(|error| ReactError::Other(error.to_string()))?;
            assert_eq!(count, 0);
            Ok(())
        })?;
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute_batch("DROP TRIGGER reject_warm_audit")
                .map_err(|error| ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        manager.reconcile_pending().await?;
        assert!(memory.get(WARM_NAMESPACE, "atomic").await?.is_none());
        assert_eq!(audit.len(), 0);
        manager
            .write_memory(
                "atomic",
                "All participants commit together",
                MemoryMeta::new(
                    MemoryType::ProjectFact,
                    MemorySource::AutoExtracted,
                    "runtime",
                ),
            )
            .await?;
        assert!(memory.get(WARM_NAMESPACE, "atomic").await?.is_some());
        assert_eq!(audit.len(), 1);
        assert!(operations.incomplete("memory_operation")?.is_empty());
        assert!(
            !directory
                .path()
                .join("evolution/memory-operations.jsonl")
                .exists()
        );
        Ok(())
    }
}
