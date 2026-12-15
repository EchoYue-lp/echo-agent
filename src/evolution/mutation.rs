//! Durable, forward-recoverable boundary between layered memory and its audit.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use echo_core::error::ReactError;
use echo_core::utils::fs::FileDurability;
use echo_state::journal::file::FileEventJournal;
use echo_state::journal::{EventJournal, JournalDurabilityStatus, PreparedJournalBatch};
use serde::{Deserialize, Serialize};

use super::audit::ChangeEntry;
use super::layer::HotEntryMeta;
use super::operation_store::{MutationOperationStore, MutationPhase, mutation_payload_digest};

type Result<T> = std::result::Result<T, ReactError>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct HotValue {
    pub meta: HotEntryMeta,
    pub content: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct MemoryOperation {
    pub id: String,
    pub key: String,
    pub warm_before: Option<serde_json::Value>,
    pub warm_after: Option<serde_json::Value>,
    pub hot_before: Option<HotValue>,
    pub hot_after: Option<HotValue>,
    pub audit: ChangeEntry,
    #[serde(default)]
    pub witness_before: Option<super::memory_commit::MemoryKeyWitness>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct MemoryOperationBatch {
    pub id: String,
    pub operations: Vec<MemoryOperation>,
    /// Forward/rollback lineage is private journal metadata. `None` is the
    /// legacy forward form so old journal records remain decodable.
    #[serde(default)]
    pub origin: Option<MemoryOperationOrigin>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct MemoryOperationOrigin {
    pub request_id: String,
    pub target_batch_id: String,
    pub target_generation: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum MemoryOperationEvent {
    Prepared(MemoryOperationBatch),
    Settled { id: String },
}

#[derive(Clone, Debug)]
pub(super) struct MemoryOperationHistory {
    pub batch: MemoryOperationBatch,
    pub settled: bool,
    pub generation: u64,
}

enum MemoryOperationBackend {
    File(Arc<FileEventJournal<MemoryOperationEvent>>),
    Injected(Arc<dyn MutationOperationStore>),
}

pub(super) struct MemoryOperationJournal {
    backend: MemoryOperationBackend,
    serial: Arc<tokio::sync::Mutex<()>>,
}

impl MemoryOperationJournal {
    pub fn open(root: &Path) -> Result<Self> {
        let path = root.join("evolution").join("memory-operations.jsonl");
        let journal = Arc::new(FileEventJournal::open(path, FileDurability::SyncData)?);
        static SERIALS: OnceLock<Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>> =
            OnceLock::new();
        let mut serials = SERIALS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .map_err(|error| {
                ReactError::Other(format!(
                    "memory operation lock registry is poisoned: {error}"
                ))
            })?;
        let serial = match serials.get(journal.path()).and_then(Weak::upgrade) {
            Some(existing) => existing,
            None => {
                let created = Arc::new(tokio::sync::Mutex::new(()));
                serials.insert(journal.path().to_path_buf(), Arc::downgrade(&created));
                created
            }
        };
        Ok(Self {
            backend: MemoryOperationBackend::File(journal),
            serial,
        })
    }

    /// Use a host-owned business store without opening a journal file.
    pub fn with_operations(operations: Arc<dyn MutationOperationStore>) -> Result<Self> {
        static SERIALS: OnceLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
            OnceLock::new();
        let identity = operations.durable_destination_identity();
        let mut serials = SERIALS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .map_err(|error| {
                ReactError::Other(format!("memory operation registry is poisoned: {error}"))
            })?;
        let serial = serials
            .get(&identity)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let serial = Arc::new(tokio::sync::Mutex::new(()));
                serials.insert(identity, Arc::downgrade(&serial));
                serial
            });
        Ok(Self {
            backend: MemoryOperationBackend::Injected(operations),
            serial,
        })
    }

    pub fn owner_identity(&self) -> Option<String> {
        match &self.backend {
            MemoryOperationBackend::Injected(operations) => {
                Some(operations.durable_destination_identity())
            }
            MemoryOperationBackend::File(_) => None,
        }
    }

    pub fn serial(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.serial)
    }

    fn append_confirmed(&self, event: MemoryOperationEvent) -> Result<()> {
        let batch = PreparedJournalBatch::new(vec![event])
            .map_err(|error| ReactError::Other(error.to_string()))?;
        let MemoryOperationBackend::File(journal) = &self.backend else {
            return Err(ReactError::Other(
                "file append is unavailable for injected memory operations".into(),
            ));
        };
        let receipt = journal
            .append_batch(batch)
            .map_err(|error| ReactError::Other(error.to_string()))?;
        match receipt.durability() {
            JournalDurabilityStatus::Confirmed => Ok(()),
            JournalDurabilityStatus::Degraded { .. } => journal.sync_data(),
            JournalDurabilityStatus::Unconfirmed => Err(ReactError::Other(
                "memory operation journal append has unconfirmed durability".into(),
            )),
        }
    }

    #[cfg(test)]
    pub fn prepare(&self, operation: MemoryOperation) -> Result<()> {
        self.prepare_batch(MemoryOperationBatch {
            id: operation.id.clone(),
            operations: vec![operation],
            origin: None,
        })
    }

    pub fn prepare_batch(&self, batch: MemoryOperationBatch) -> Result<()> {
        if batch.id.is_empty() || batch.operations.is_empty() {
            return Err(ReactError::Other(
                "memory operation batch must not be empty".into(),
            ));
        }
        let mut keys = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        for operation in &batch.operations {
            if operation.id.is_empty()
                || operation.id != operation.audit.change_id
                || !keys.insert(operation.key.as_str())
                || !ids.insert(operation.id.as_str())
            {
                return Err(ReactError::Other(
                    "memory operation batch has duplicate keys or invalid audit identity".into(),
                ));
            }
        }
        match &self.backend {
            MemoryOperationBackend::File(_) => {
                self.append_confirmed(MemoryOperationEvent::Prepared(batch))
            }
            MemoryOperationBackend::Injected(operations) => {
                let payload = serde_json::to_value(&batch)?;
                operations.prepare(
                    &batch.id,
                    "memory_operation",
                    "layered-memory",
                    mutation_payload_digest(&payload)?,
                    &payload,
                )?;
                Ok(())
            }
        }
    }

    pub fn settle(&self, id: &str) -> Result<()> {
        match &self.backend {
            MemoryOperationBackend::File(_) => {
                self.append_confirmed(MemoryOperationEvent::Settled { id: id.to_owned() })
            }
            MemoryOperationBackend::Injected(operations) => {
                operations.complete(id)?;
                Ok(())
            }
        }
    }

    /// Recovery examines only unfinished operations; settled history is for
    /// explicit rollback inspection and never repairs the current Store.
    pub fn pending_batches(&self) -> Result<Vec<MemoryOperationBatch>> {
        match &self.backend {
            MemoryOperationBackend::Injected(operations) => operations
                .incomplete("memory_operation")?
                .into_iter()
                .map(|record| Self::decode_record(record).map(|item| item.batch))
                .collect(),
            MemoryOperationBackend::File(_) => Ok(self
                .history()?
                .into_iter()
                .filter_map(|(batch, settled)| (!settled).then_some(batch))
                .collect()),
        }
    }

    pub(super) fn decode_record(
        record: super::operation_store::MutationOperationRecord,
    ) -> Result<MemoryOperationHistory> {
        if !matches!(
            record.phase,
            MutationPhase::Prepared | MutationPhase::Settled
        ) {
            return Err(ReactError::Other(format!(
                "memory operation {} has invalid phase",
                record.operation_id
            )));
        }
        if record.request_digest != mutation_payload_digest(&record.payload)? {
            return Err(ReactError::Other(
                "memory operation request digest mismatch".into(),
            ));
        }
        let batch: MemoryOperationBatch = serde_json::from_value(record.payload)?;
        if batch.id != record.operation_id || record.mutation_kind != "memory_operation" {
            return Err(ReactError::Other(
                "memory operation payload identity mismatch".into(),
            ));
        }
        Ok(MemoryOperationHistory {
            batch,
            settled: record.phase == MutationPhase::Settled,
            generation: record.sequence,
        })
    }

    pub fn history(&self) -> Result<Vec<(MemoryOperationBatch, bool)>> {
        Ok(self
            .history_with_generations()?
            .into_iter()
            .map(|item| (item.batch, item.settled))
            .collect())
    }

    pub fn history_with_generations(&self) -> Result<Vec<MemoryOperationHistory>> {
        let journal = match &self.backend {
            MemoryOperationBackend::Injected(operations) => {
                return operations
                    .history("memory_operation")?
                    .into_iter()
                    .map(Self::decode_record)
                    .collect();
            }
            MemoryOperationBackend::File(journal) => journal,
        };
        journal.sync_data()?;
        let mut identities = HashMap::<String, usize>::new();
        let mut known_ids = HashSet::<String>::new();
        let mut history = Vec::<MemoryOperationHistory>::new();
        let mut sequence = 0_u64;
        loop {
            let records = journal.replay_after(sequence, 512)?;
            if records.is_empty() {
                break;
            }
            for record in &records {
                match record.event.as_ref() {
                    MemoryOperationEvent::Prepared(batch) => {
                        let index = history.len();
                        if !known_ids.insert(batch.id.clone()) {
                            return Err(ReactError::Other(format!(
                                "memory operation {} has duplicate prepare facts",
                                batch.id
                            )));
                        }
                        identities.insert(batch.id.clone(), index);
                        history.push(MemoryOperationHistory {
                            batch: batch.clone(),
                            settled: false,
                            generation: record.sequence,
                        });
                    }
                    MemoryOperationEvent::Settled { id } => {
                        let Some(index) = identities.remove(id) else {
                            return Err(ReactError::Other(format!(
                                "memory operation {id} has no pending prepare fact"
                            )));
                        };
                        let Some(item) = history.get_mut(index) else {
                            return Err(ReactError::Other(format!(
                                "memory operation {id} history index is invalid"
                            )));
                        };
                        item.settled = true;
                    }
                }
                sequence = record.sequence;
            }
        }
        Ok(history)
    }
}

#[cfg(test)]
mod tests {
    use super::MemoryOperationBatch;

    #[test]
    fn legacy_batch_without_lineage_decodes_as_forward_history() -> Result<(), serde_json::Error> {
        let legacy = serde_json::json!({
            "id": "legacy-batch",
            "operations": []
        });
        let decoded = serde_json::from_value::<MemoryOperationBatch>(legacy)?;
        assert!(decoded.origin.is_none());
        Ok(())
    }
}
