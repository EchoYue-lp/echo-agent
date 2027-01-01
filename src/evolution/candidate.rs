//! Skill candidate detection — discovers reusable patterns in typed memory.
//!
//! Scans `TypedMemoryStore` for `WorkflowPattern` and `DebuggingLesson` entries
//! and proposes [`SkillCandidate`]s when enough observations accumulate. This is
//! the first step in the skill creation pipeline:
//!
//! ```text
//! observations → SkillCandidateDetector → SkillCandidate → SkillDraftGenerator → SKILL.md
//! ```
//!
//! # Detection logic
//!
//! - Group `WorkflowPattern` / `DebuggingLesson` memories by `(topic, memory_type)`.
//! - When a group has ≥ `min_observations` entries (default 3), propose a candidate.
//! - Existing candidates in `["agent", "skill_candidates"]` are checked to avoid
//!   duplicates; reinforced candidates get their sample count updated.
//! - Each new candidate is registered with the `Curator` lifecycle system.

use chrono::{DateTime, Utc};
use echo_core::error::ReactError;
use echo_core::memory::store::StoreCompareAndPutOutcome;
use echo_core::memory::types::{MemorySource, MemoryType, TypedMemoryValue};
use echo_state::memory::typed_store::{MemoryFilter, TypedMemoryEntry, TypedMemoryStore};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::{Mutex as RegistryMutex, OnceLock, Weak};

use super::audit::{ChangeEntryBuilder, ChangeFilter, ChangeLog, ChangeType, EntityType};
use super::curator::Curator;
use super::layer::EvolutionObserver;
use super::operation_store::{
    MutationOperationRecord, MutationOperationStore, MutationPhase, mutation_payload_digest,
};
#[cfg(test)]
use super::sqlite_audit::SqliteMutationOperations;
use crate::error::Result;

// ── Constants ──────────────────────────────────────────────────────────

/// Namespace for skill candidate proposals in the Store.
pub const CANDIDATE_NAMESPACE: &[&str] = &["agent", "skill_candidates"];
pub(super) const CANDIDATE_AUTHORITY_NAMESPACE: &[&str] = &["agent", "skill_candidate_authority"];
pub(super) const CANDIDATE_AUTHORITY_KEY: &str = "binding";
pub(super) const CANDIDATE_AUTHORITY_AUDIT_KEY: &str = "__skill_candidate_authority_binding__";

/// One immutable first-binding intent shared by the marker, audit and owner.
#[derive(Clone, Debug, PartialEq)]
pub struct CandidateAuthorityBinding {
    pub authority_id: String,
    pub marker_value: serde_json::Value,
    pub audit: super::audit::ChangeEntry,
}

/// Optional same-owner transaction for candidate authority initialization.
/// The handles name the Store, audit and operation owner participating in that
/// transaction. Independent backends can keep the ordinary explicit injection
/// path; this interface promises atomicity only within its own business owner.
pub trait CandidateBindingCommitter: Send + Sync {
    fn store(&self) -> Arc<dyn echo_core::memory::store::Store>;
    fn change_log(&self) -> Arc<dyn ChangeLog>;
    fn operations(&self) -> Arc<dyn MutationOperationStore>;
    fn bind_candidate_authority(&self, binding: &CandidateAuthorityBinding) -> Result<()>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CandidateOperation {
    id: String,
    authority_id: String,
    key: String,
    before: Option<serde_json::Value>,
    after: serde_json::Value,
    register_candidate: bool,
    audit: super::audit::ChangeEntry,
}

/// Mutation kind of every skill candidate operation row.
const CANDIDATE_OPERATION_KIND: &str = "candidate_operation";

/// Mutation kind of the single row that binds this history to one candidate
/// authority (Store marker + ChangeLog marker).
pub(super) const CANDIDATE_AUTHORITY_BINDING_KIND: &str = "candidate_authority_binding";

fn unavailable_error() -> ReactError {
    ReactError::Other(
        "skill candidate detection requires an injected SqliteMutationOperations owner over the \
         evolution business tables; the retired candidate-operations.jsonl journal no longer \
         exists"
            .to_string(),
    )
}

/// Store handle for a detector that was never wired to a SQLite owner.
fn unwired_operations() -> CandidateOperationStore {
    static SERIAL: std::sync::OnceLock<Arc<tokio::sync::Mutex<()>>> = std::sync::OnceLock::new();
    CandidateOperationStore {
        owner: None,
        serial: Arc::clone(SERIAL.get_or_init(|| Arc::new(tokio::sync::Mutex::new(())))),
    }
}

struct CandidateJournalHistory {
    /// Operations in stable insert order with their `(settled, generation)`.
    operations: Vec<(CandidateOperation, bool, u64)>,
}

/// Current-state candidate operations of one detector.
///
/// Everything the retired private journal provided (one durable row per
/// operation, Settled marking, binding to one authority, oldest-first replay
/// order) is derived from `echo_agent_mutation_operation` rows of
/// [`CANDIDATE_OPERATION_KIND`].
struct CandidateOperationStore {
    owner: Option<Arc<dyn MutationOperationStore>>,
    serial: Arc<tokio::sync::Mutex<()>>,
}

impl CandidateOperationStore {
    fn open(owner: Arc<dyn MutationOperationStore>) -> Result<Self> {
        let identity = owner.durable_destination_identity();
        static SERIALS: OnceLock<RegistryMutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
            OnceLock::new();
        let mut serials = SERIALS
            .get_or_init(|| RegistryMutex::new(HashMap::new()))
            .lock()
            .map_err(|error| {
                ReactError::Other(format!(
                    "candidate operation lock registry is poisoned: {error}"
                ))
            })?;
        let serial = match serials.get(&identity).and_then(Weak::upgrade) {
            Some(existing) => existing,
            None => {
                let created = Arc::new(tokio::sync::Mutex::new(()));
                serials.insert(identity, Arc::downgrade(&created));
                created
            }
        };
        Ok(Self {
            owner: Some(owner),
            serial,
        })
    }

    fn operations(&self) -> Result<&dyn MutationOperationStore> {
        self.owner.as_deref().ok_or_else(unavailable_error)
    }

    fn serial(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.serial)
    }

    fn decode(record: &MutationOperationRecord) -> Result<CandidateOperation> {
        let operation: CandidateOperation = serde_json::from_value(record.payload.clone())
            .map_err(|error| {
                ReactError::Other(format!(
                    "invalid stored candidate operation {} payload: {error}",
                    record.operation_id
                ))
            })?;
        validate_operation(&operation)?;
        if operation.id != record.operation_id
            || operation.key != record.target_key
            || record.request_digest != mutation_payload_digest(&record.payload)?
        {
            return Err(ReactError::Other(format!(
                "candidate operation {} payload disagrees with its row identity or target",
                record.operation_id
            )));
        }
        Ok(operation)
    }

    fn prepare(&self, operation: &CandidateOperation) -> Result<()> {
        validate_operation(operation)?;
        let payload = serde_json::to_value(operation)?;
        let digest = mutation_payload_digest(&payload)?;
        let inserted = self.operations()?.prepare(
            &operation.id,
            CANDIDATE_OPERATION_KIND,
            &operation.key,
            digest,
            &payload,
        )?;
        if !inserted {
            return Err(ReactError::Other(format!(
                "candidate operation {} was already prepared",
                operation.id
            )));
        }
        Ok(())
    }

    fn settle(&self, id: &str) -> Result<()> {
        if self.operations()?.complete(id)? {
            Ok(())
        } else {
            Err(ReactError::Other(format!(
                "candidate operation {id} was already settled"
            )))
        }
    }

    fn read_binding(&self) -> Result<Option<String>> {
        let records = self
            .operations()?
            .history(CANDIDATE_AUTHORITY_BINDING_KIND)?;
        match records.as_slice() {
            [] => Ok(None),
            [record] => {
                if record.phase != MutationPhase::Settled
                    || record.target_key != CANDIDATE_AUTHORITY_KEY
                    || record.request_digest != mutation_payload_digest(&record.payload)?
                {
                    return Err(ReactError::Other(
                        "candidate authority binding phase, target or digest is invalid".into(),
                    ));
                }
                let authority_id = record
                    .payload
                    .get("authority_id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        ReactError::Other("candidate authority binding row is invalid".into())
                    })?;
                if authority_id != record.operation_id {
                    return Err(ReactError::Other(
                        "candidate authority binding row disagrees with its identity".into(),
                    ));
                }
                Ok(Some(authority_id.to_string()))
            }
            _ => Err(ReactError::Other(
                "candidate operation history has duplicate authority bindings".into(),
            )),
        }
    }

    fn bind(&self, authority_id: &str) -> Result<()> {
        if authority_id.is_empty() {
            return Err(ReactError::Other(
                "candidate authority identity must not be empty".into(),
            ));
        }
        let existing = self.read_binding()?;
        match existing {
            Some(existing) if existing == authority_id => Ok(()),
            Some(existing) => Err(ReactError::Other(format!(
                "candidate operation history is bound to authority {existing}, not {authority_id}"
            ))),
            None if self.history()?.operations.is_empty() => {
                let payload = serde_json::json!({ "authority_id": authority_id });
                let digest = mutation_payload_digest(&payload)?;
                let owner = self.operations()?;
                owner.prepare(
                    authority_id,
                    CANDIDATE_AUTHORITY_BINDING_KIND,
                    CANDIDATE_AUTHORITY_KEY,
                    digest,
                    &payload,
                )?;
                owner.complete(authority_id)?;
                Ok(())
            }
            None => Err(ReactError::Other(
                "candidate operation history has operations without an authority binding".into(),
            )),
        }
    }

    fn history(&self) -> Result<CandidateJournalHistory> {
        self.read_binding()?;
        let mut operations = Vec::new();
        for record in self.operations()?.history(CANDIDATE_OPERATION_KIND)? {
            let operation = Self::decode(&record)?;
            let settled = match record.phase {
                MutationPhase::Prepared => false,
                MutationPhase::Settled => true,
                other => {
                    return Err(ReactError::Other(format!(
                        "candidate operation {} has an invalid phase {}",
                        record.operation_id,
                        other.as_str()
                    )));
                }
            };
            operations.push((operation, settled, record.sequence));
        }
        Ok(CandidateJournalHistory { operations })
    }
}

fn validate_operation(operation: &CandidateOperation) -> Result<()> {
    let shape_is_valid = matches!(
        (
            operation.register_candidate,
            operation.before.is_none(),
            operation.audit.change_type,
        ),
        (true, true, ChangeType::Create) | (false, false, ChangeType::Update)
    );
    if operation.id.is_empty()
        || operation.authority_id.is_empty()
        || operation.key.is_empty()
        || operation.id != operation.audit.change_id
        || operation.key != operation.audit.entity_key
        || operation.audit.entity_type != EntityType::Skill
        || !shape_is_valid
    {
        return Err(ReactError::Other(format!(
            "candidate operation {} has an invalid audit identity or mutation shape",
            operation.id
        )));
    }
    Ok(())
}

// ── SkillCandidate ─────────────────────────────────────────────────────

/// A proposed skill candidate, derived from repeated memory observations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillCandidate {
    /// Auto-generated skill name (sanitized topic).
    pub name: String,
    /// Human-readable description of the pattern.
    pub description: String,
    /// Keywords that should trigger this skill.
    pub trigger_patterns: Vec<String>,
    /// Tools commonly used in this pattern.
    pub tool_sequence: Vec<String>,
    /// Number of memory observations that led to this candidate.
    pub sample_count: usize,
    /// Confidence derived from observation quality (0.0–1.0).
    pub confidence: f32,
    /// The shared topic of the source memories.
    pub topic: String,
    /// The memory type of the source observations.
    pub source_type: MemoryType,
    /// When this candidate was created.
    #[serde(with = "crate::utils::time::local_rfc3339")]
    pub created_at: DateTime<Utc>,
}

impl SkillCandidate {
    /// Build one explicitly reviewed candidate that has no accumulated memory
    /// rows yet. The caller still routes persistence through the detector's
    /// audited candidate owner before a draft can be generated.
    pub fn from_reviewed(name: &str, description: String, topic: String, confidence: f32) -> Self {
        Self {
            name: sanitize_name(name),
            description,
            trigger_patterns: vec![topic.clone()],
            tool_sequence: Vec::new(),
            sample_count: 1,
            confidence: confidence.clamp(0.0, 1.0),
            topic,
            source_type: MemoryType::WorkflowPattern,
            created_at: Utc::now(),
        }
    }

    /// Build a candidate from a group of memory entries sharing the same topic.
    fn from_group(topic: &str, source_type: MemoryType, entries: &[TypedMemoryEntry]) -> Self {
        let name = sanitize_name(topic);
        let sample_count = entries.len();

        // Confidence: average of all entry confidences, with a bonus for more observations.
        let avg_confidence =
            entries.iter().map(|e| e.meta.confidence).sum::<f32>() / sample_count.max(1) as f32;
        let observation_bonus = (sample_count as f32 / 10.0).min(0.15);
        let confidence = (avg_confidence + observation_bonus).min(1.0);

        // Description: synthesize from the first entry's content.
        let description = format!(
            "Auto-detected {} pattern for '{}'. Based on {} observations.",
            match source_type {
                MemoryType::WorkflowPattern => "workflow",
                MemoryType::DebuggingLesson => "debugging",
                _ => "usage",
            },
            topic,
            sample_count
        );

        // Trigger patterns: topic words + content keywords.
        let mut trigger_patterns = vec![topic.to_string()];
        // Extract short keywords from content (first 3 unique words > 3 chars).
        let mut seen = std::collections::HashSet::new();
        for entry in entries {
            for word in entry.content.split_whitespace() {
                let w = word.to_lowercase();
                if w.len() > 3 && seen.insert(w.clone()) && trigger_patterns.len() < 5 {
                    trigger_patterns.push(w);
                }
            }
        }

        // Tool sequence: extract tool names from content patterns like "tool 'X'".
        let tool_sequence = extract_tool_names(entries);

        Self {
            name,
            description,
            trigger_patterns,
            tool_sequence,
            sample_count,
            confidence,
            topic: topic.to_string(),
            source_type,
            created_at: Utc::now(),
        }
    }
}

// ── CandidateReport ────────────────────────────────────────────────────

/// Result of a candidate detection pass.
#[derive(Debug, Clone, Default)]
pub struct CandidateReport {
    /// New candidates proposed in this pass.
    pub new_candidates: Vec<SkillCandidate>,
    /// Existing candidates that were reinforced (more observations).
    pub reinforced: Vec<String>,
    /// Total groups examined.
    pub groups_scanned: usize,
}

// ── SkillCandidateDetector ─────────────────────────────────────────────

/// Detects reusable skill candidates from accumulated memory observations.
///
/// Non-LLM, pure pattern matching — fast and free. The detected candidates
/// are stored in `["agent", "skill_candidates"]` and registered with the
/// [`Curator`] lifecycle system.
pub struct SkillCandidateDetector {
    /// Minimum observations to propose a candidate. Default: 3.
    pub min_observations: usize,
    /// Maximum candidates to propose per scan. Default: 5.
    pub max_candidates_per_scan: usize,
    curator: Curator,
    operations: CandidateOperationStore,
    binding_committer: Option<Arc<dyn CandidateBindingCommitter>>,
    observer: Option<Arc<dyn EvolutionObserver>>,
}

impl SkillCandidateDetector {
    /// Create a detector with explicit lifecycle persistence.
    ///
    /// Candidate operations are SQLite business rows; without
    /// [`Self::with_operations`] the detector reports an explicit error and
    /// creates no file (there is no `candidate-operations.jsonl` fallback).
    pub fn new(curator: Curator) -> Self {
        Self {
            min_observations: 3,
            max_candidates_per_scan: 5,
            curator,
            operations: unwired_operations(),
            binding_committer: None,
            observer: None,
        }
    }

    /// Create a detector with custom thresholds.
    pub fn with_thresholds(
        curator: Curator,
        min_observations: usize,
        max_candidates_per_scan: usize,
    ) -> Self {
        Self {
            min_observations,
            max_candidates_per_scan,
            curator,
            operations: unwired_operations(),
            binding_committer: None,
            observer: None,
        }
    }

    /// Inject the shared SQLite operation owner (same database and scope as the
    /// change audit).
    pub fn with_operations(mut self, operations: Arc<dyn MutationOperationStore>) -> Self {
        match CandidateOperationStore::open(operations) {
            Ok(store) => self.operations = store,
            Err(error) => {
                tracing::error!(%error, "candidate operation owner could not be bound");
                self.operations = unwired_operations();
            }
        }
        self
    }

    /// Select one business owner for atomic first binding and candidate reads.
    /// [`Self::detect_with_binding_committer`] uses these exact handles, so a
    /// transaction cannot commit markers in a different Store than it reads.
    pub fn with_binding_committer(mut self, committer: Arc<dyn CandidateBindingCommitter>) -> Self {
        self = self.with_operations(committer.operations());
        self.binding_committer = Some(committer);
        self
    }

    /// Detect using the handles owned by the injected first-binding authority.
    pub async fn detect_with_binding_committer(&self) -> Result<CandidateReport> {
        let committer = self.binding_committer.as_ref().ok_or_else(|| {
            ReactError::Other("candidate detection has no binding committer".into())
        })?;
        let typed_store = TypedMemoryStore::new(committer.store());
        let change_log = committer.change_log();
        self.detect(&typed_store, change_log.as_ref()).await
    }

    /// Use a consumer-supplied curator state file.
    pub fn with_curator(mut self, curator: Curator) -> Self {
        self.curator = curator;
        self
    }

    /// Publish newly persisted candidates to the evolution event observer.
    pub fn with_evolution_observer(mut self, observer: Arc<dyn EvolutionObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Register one explicitly reviewed Skill candidate through the same
    /// SQLite operation, Curator and ChangeLog owner used by detected rows.
    /// This is the dedicated path for Background Reviewer `kind=skill`
    /// proposals and does not lower the normal detector threshold.
    pub async fn register_explicit_candidate(
        &self,
        typed_store: &TypedMemoryStore,
        change_log: &dyn ChangeLog,
        candidate: SkillCandidate,
    ) -> Result<CandidateReport> {
        if let Some(committer) = &self.binding_committer {
            let audit = committer.change_log();
            let operations = committer.operations();
            if !Arc::ptr_eq(typed_store.inner(), &committer.store())
                || !std::ptr::addr_eq(change_log, audit.as_ref())
                || !self
                    .operations
                    .owner
                    .as_ref()
                    .is_some_and(|owner| Arc::ptr_eq(owner, &operations))
            {
                return Err(ReactError::Other(
                    "explicit Skill candidate inputs do not belong to the injected business owner"
                        .into(),
                ));
            }
        }
        let serial = self.operations.serial();
        let _serial_guard = serial.lock().await;
        let mut authority_id = self
            .validate_candidate_authorities(typed_store, change_log, &self.operations)
            .await?;
        self.reconcile_candidate_operations(typed_store, change_log, &self.operations)
            .await?;
        let mut report = CandidateReport::default();
        let key = candidate.name.clone();
        if let Some(existing) = typed_store.get_typed(CANDIDATE_NAMESPACE, &key).await? {
            let previous = parse_candidate(&existing)?;
            if previous.description == candidate.description
                && previous.topic == candidate.topic
                && previous.source_type == candidate.source_type
            {
                report.reinforced.push(key);
                return Ok(report);
            }
            let authority_id = self
                .ensure_candidate_authority(
                    typed_store,
                    change_log,
                    &self.operations,
                    &mut authority_id,
                )
                .await?;
            let updated = SkillCandidate {
                created_at: previous.created_at,
                sample_count: previous.sample_count.max(candidate.sample_count),
                confidence: previous.confidence.max(candidate.confidence),
                ..candidate
            };
            let content = serde_json::to_string(&updated)?;
            let after = TypedMemoryValue::new(&content, existing.meta.clone()).to_value()?;
            let id = uuid::Uuid::new_v4().to_string();
            let audit = ChangeEntryBuilder::new(EntityType::Skill, &key, ChangeType::Update)
                .before(serde_json::to_value(&previous)?)
                .after(serde_json::to_value(&updated)?)
                .reason(format!(
                    "explicit reviewed Skill candidate refreshed on topic '{}'",
                    updated.topic
                ))
                .trigger("skill_candidate_review".to_string())
                .build_with(id.clone(), Utc::now());
            self.commit_candidate_operation(
                typed_store,
                change_log,
                &self.operations,
                CandidateOperation {
                    id,
                    authority_id,
                    key: key.clone(),
                    before: Some(existing.raw.value.clone()),
                    after,
                    register_candidate: false,
                    audit,
                },
            )
            .await?;
            report.reinforced.push(key);
            return Ok(report);
        }

        let authority_id = self
            .ensure_candidate_authority(
                typed_store,
                change_log,
                &self.operations,
                &mut authority_id,
            )
            .await?;
        let content = serde_json::to_string(&candidate)?;
        let after = TypedMemoryValue::new(&content, default_candidate_meta()).to_value()?;
        let id = uuid::Uuid::new_v4().to_string();
        let audit = ChangeEntryBuilder::new(EntityType::Skill, &key, ChangeType::Create)
            .after(serde_json::to_value(&candidate)?)
            .reason(format!(
                "explicit reviewed Skill candidate proposed on topic '{}'",
                candidate.topic
            ))
            .trigger("skill_candidate_review".to_string())
            .build_with(id.clone(), Utc::now());
        self.commit_candidate_operation(
            typed_store,
            change_log,
            &self.operations,
            CandidateOperation {
                id,
                authority_id,
                key,
                before: None,
                after,
                register_candidate: true,
                audit,
            },
        )
        .await?;
        report.new_candidates.push(candidate);
        Ok(report)
    }

    /// Run a detection pass against the typed memory store.
    ///
    /// Scans for `WorkflowPattern` and `DebuggingLesson` entries, groups by
    /// `(topic, memory_type)`, and proposes candidates for groups exceeding
    /// the observation threshold.
    ///
    /// New candidates are persisted to the Store and registered with the
    /// `Curator`. Existing candidates are updated if their observation count
    /// has increased.
    pub async fn detect(
        &self,
        typed_store: &TypedMemoryStore,
        change_log: &dyn ChangeLog,
    ) -> Result<CandidateReport> {
        if let Some(committer) = &self.binding_committer {
            let audit = committer.change_log();
            let operations = committer.operations();
            if !Arc::ptr_eq(typed_store.inner(), &committer.store())
                || !std::ptr::addr_eq(change_log, audit.as_ref())
                || !self
                    .operations
                    .owner
                    .as_ref()
                    .is_some_and(|owner| Arc::ptr_eq(owner, &operations))
            {
                return Err(ReactError::Other(
                    "candidate binding inputs do not belong to the injected business owner".into(),
                ));
            }
        }
        let serial = self.operations.serial();
        let _serial_guard = serial.lock().await;
        let mut authority_id = self
            .validate_candidate_authorities(typed_store, change_log, &self.operations)
            .await?;
        self.reconcile_candidate_operations(typed_store, change_log, &self.operations)
            .await?;
        let mut report = CandidateReport::default();

        // 1. Query for WorkflowPattern entries.
        let wf_filter = MemoryFilter::new()
            .with_type(MemoryType::WorkflowPattern)
            .with_source(MemorySource::RepeatedWorkflow);
        let workflow_entries = typed_store
            .list_typed(crate::evolution::layer::WARM_NAMESPACE, &wf_filter)
            .await?;

        // 2. Query for DebuggingLesson entries (any source).
        let dl_filter = MemoryFilter::new().with_type(MemoryType::DebuggingLesson);
        let debugging_entries = typed_store
            .list_typed(crate::evolution::layer::WARM_NAMESPACE, &dl_filter)
            .await?;

        // 3. Group by (topic, memory_type).
        let mut groups: HashMap<(String, MemoryType), Vec<TypedMemoryEntry>> = HashMap::new();
        for entry in &workflow_entries {
            groups
                .entry((entry.meta.topic.clone(), MemoryType::WorkflowPattern))
                .or_default()
                .push(entry.clone());
        }
        for entry in &debugging_entries {
            groups
                .entry((entry.meta.topic.clone(), MemoryType::DebuggingLesson))
                .or_default()
                .push(entry.clone());
        }
        report.groups_scanned = groups.len();

        // 4. Load existing candidates to check for duplicates.
        let existing_filter = MemoryFilter::new();
        let existing_candidates = typed_store
            .list_typed(CANDIDATE_NAMESPACE, &existing_filter)
            .await?;
        let existing_names: std::collections::HashSet<String> =
            existing_candidates.iter().map(|e| e.key.clone()).collect();

        // 5. For each group above threshold, propose or reinforce.
        let mut ordered_groups: Vec<_> = groups.iter().collect();
        ordered_groups.sort_by(|((topic_a, type_a), _), ((topic_b, type_b), _)| {
            topic_a
                .cmp(topic_b)
                .then_with(|| format!("{type_a:?}").cmp(&format!("{type_b:?}")))
        });
        let mut proposed = 0usize;
        for ((topic, source_type), entries) in ordered_groups {
            if entries.len() < self.min_observations {
                continue;
            }
            if proposed >= self.max_candidates_per_scan {
                break;
            }

            let candidate = SkillCandidate::from_group(topic, *source_type, entries);
            let key = candidate.name.clone();

            if existing_names.contains(&key) {
                // Reinforce existing candidate — update sample count.
                if let Some(existing) = typed_store.get_typed(CANDIDATE_NAMESPACE, &key).await? {
                    let previous = parse_candidate(&existing)?;
                    let old_count = previous.sample_count;
                    if candidate.sample_count > old_count {
                        let operation_authority = self
                            .ensure_candidate_authority(
                                typed_store,
                                change_log,
                                &self.operations,
                                &mut authority_id,
                            )
                            .await?;
                        // Update with new sample count and confidence.
                        let updated = SkillCandidate {
                            created_at: previous.created_at,
                            ..candidate.clone()
                        };
                        let content = serde_json::to_string(&updated)?;
                        let before = Some(existing.raw.value.clone());
                        let after =
                            TypedMemoryValue::new(&content, existing.meta.clone()).to_value()?;
                        let id = uuid::Uuid::new_v4().to_string();
                        let audit = ChangeEntryBuilder::new(
                            EntityType::Skill,
                            &key,
                            ChangeType::Update,
                        )
                        .before(serde_json::to_value(&previous)?)
                        .after(serde_json::to_value(&updated)?)
                        .reason(format!(
                            "skill candidate reinforced from {old_count} to {} observations on topic '{}'",
                            updated.sample_count, updated.topic
                        ))
                        .trigger("skill_candidate_detector".to_string())
                        .build_with(id.clone(), Utc::now());
                        self.commit_candidate_operation(
                            typed_store,
                            change_log,
                            &self.operations,
                            CandidateOperation {
                                id,
                                authority_id: operation_authority,
                                key: key.clone(),
                                before,
                                after,
                                register_candidate: false,
                                audit,
                            },
                        )
                        .await?;
                        report.reinforced.push(key);
                    }
                }
            } else {
                let operation_authority = self
                    .ensure_candidate_authority(
                        typed_store,
                        change_log,
                        &self.operations,
                        &mut authority_id,
                    )
                    .await?;
                // New candidate — persist, register, and audit through one owner.
                let content = serde_json::to_string(&candidate)?;
                let after = TypedMemoryValue::new(&content, default_candidate_meta()).to_value()?;
                let id = uuid::Uuid::new_v4().to_string();
                let entry = ChangeEntryBuilder::new(EntityType::Skill, &key, ChangeType::Create)
                    .after(serde_json::to_value(&candidate)?)
                    .reason(format!(
                        "skill candidate proposed from {} observations on topic '{}'",
                        candidate.sample_count, candidate.topic
                    ))
                    .trigger("skill_candidate_detector".to_string())
                    .build_with(id.clone(), Utc::now());
                self.commit_candidate_operation(
                    typed_store,
                    change_log,
                    &self.operations,
                    CandidateOperation {
                        id,
                        authority_id: operation_authority,
                        key: key.clone(),
                        before: None,
                        after,
                        register_candidate: true,
                        audit: entry,
                    },
                )
                .await?;

                if let Some(observer) = &self.observer {
                    observer.on_skill_candidate_detected(&key).await;
                }
                report.new_candidates.push(candidate);
                proposed += 1;
            }
        }

        Ok(report)
    }

    async fn validate_candidate_authorities(
        &self,
        typed_store: &TypedMemoryStore,
        change_log: &dyn ChangeLog,
        store: &CandidateOperationStore,
    ) -> Result<Option<String>> {
        let history_authority = store.read_binding()?;
        let store_authority = self.store_authority_id(typed_store).await?;
        let audit_authority = Self::audit_authority_id(change_log)?;
        match history_authority {
            Some(history_authority) => {
                if store_authority.as_ref() != Some(&history_authority)
                    || audit_authority.as_ref() != Some(&history_authority)
                {
                    return Err(ReactError::Other(
                        "candidate operation history authority does not match Store and ChangeLog \
                         markers"
                            .into(),
                    ));
                }
                Ok(Some(history_authority))
            }
            None => match (store_authority, audit_authority) {
                (None, None) => Ok(None),
                (Some(store), Some(audit))
                    if store == audit && self.binding_committer.is_none() =>
                {
                    Ok(Some(store))
                }
                _ => Err(ReactError::Other(
                    "candidate authority markers are incomplete or disagree".into(),
                )),
            },
        }
    }

    async fn ensure_candidate_authority(
        &self,
        typed_store: &TypedMemoryStore,
        change_log: &dyn ChangeLog,
        store: &CandidateOperationStore,
        authority_id: &mut Option<String>,
    ) -> Result<String> {
        if let Some(existing) = authority_id.as_ref() {
            store.bind(existing)?;
            return Ok(existing.clone());
        }

        let created = uuid::Uuid::new_v4().to_string();
        let marker_meta = echo_core::memory::types::MemoryMeta::new(
            MemoryType::SkillCandidate,
            MemorySource::AutoExtracted,
            "skill_candidate_authority",
        );
        let marker = ChangeEntryBuilder::new(
            EntityType::Skill,
            CANDIDATE_AUTHORITY_AUDIT_KEY,
            ChangeType::Create,
        )
        .after(serde_json::json!({ "authority_id": created.clone() }))
        .reason("bind candidate operation history to Store and ChangeLog authorities")
        .trigger("skill_candidate_detector_authority".to_string())
        .build_with(format!("candidate_authority_{created}"), Utc::now());
        let marker_value = TypedMemoryValue::new(&created, marker_meta).to_value()?;
        if let Some(committer) = &self.binding_committer {
            committer.bind_candidate_authority(&CandidateAuthorityBinding {
                authority_id: created.clone(),
                marker_value,
                audit: marker,
            })?;
            if store.read_binding()?.as_ref() != Some(&created)
                || self.store_authority_id(typed_store).await?.as_ref() != Some(&created)
                || Self::audit_authority_id(change_log)?.as_ref() != Some(&created)
            {
                return Err(ReactError::Other(
                    "atomic candidate authority binding was not durably observable".into(),
                ));
            }
            *authority_id = Some(created.clone());
            return Ok(created);
        }
        // Independent stores retain their real external-effect boundary. A
        // partially written marker is never accepted as a completed binding.
        let outcome = typed_store
            .inner()
            .compare_and_put(
                CANDIDATE_AUTHORITY_NAMESPACE,
                CANDIDATE_AUTHORITY_KEY,
                None,
                marker_value,
            )
            .await?;
        if outcome != StoreCompareAndPutOutcome::Applied {
            return Err(ReactError::Other(
                "candidate Store authority marker changed during first binding".into(),
            ));
        }
        change_log.record_idempotent(marker)?;
        if self.store_authority_id(typed_store).await?.as_ref() != Some(&created)
            || Self::audit_authority_id(change_log)?.as_ref() != Some(&created)
        {
            return Err(ReactError::Other(
                "candidate authority markers were not durably observable after binding".into(),
            ));
        }
        store.bind(&created)?;
        *authority_id = Some(created.clone());
        Ok(created)
    }

    async fn store_authority_id(&self, typed_store: &TypedMemoryStore) -> Result<Option<String>> {
        let marker = typed_store
            .get_typed(CANDIDATE_AUTHORITY_NAMESPACE, CANDIDATE_AUTHORITY_KEY)
            .await?;
        marker
            .map(|entry| {
                if entry.content.is_empty() {
                    Err(ReactError::Other(
                        "candidate Store authority marker is empty".into(),
                    ))
                } else {
                    Ok(entry.content)
                }
            })
            .transpose()
    }

    fn audit_authority_id(change_log: &dyn ChangeLog) -> Result<Option<String>> {
        let markers = change_log
            .query(&ChangeFilter::new().with_key_prefix(CANDIDATE_AUTHORITY_AUDIT_KEY))?
            .into_iter()
            .filter(|entry| {
                entry.entity_type == EntityType::Skill
                    && entry.entity_key == CANDIDATE_AUTHORITY_AUDIT_KEY
            })
            .collect::<Vec<_>>();
        match markers.as_slice() {
            [] => Ok(None),
            [marker] if marker.change_type == ChangeType::Create => marker
                .after
                .as_ref()
                .and_then(|value| value.get("authority_id"))
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .ok_or_else(|| {
                    ReactError::Other("candidate ChangeLog authority marker is invalid".into())
                })
                .map(Some),
            _ => Err(ReactError::Other(
                "candidate ChangeLog has duplicate or invalid authority markers".into(),
            )),
        }
    }

    async fn commit_candidate_operation(
        &self,
        typed_store: &TypedMemoryStore,
        change_log: &dyn ChangeLog,
        store: &CandidateOperationStore,
        operation: CandidateOperation,
    ) -> Result<()> {
        let current = typed_store
            .inner()
            .get(CANDIDATE_NAMESPACE, &operation.key)
            .await?
            .map(|item| item.value);
        if current != operation.before {
            return Err(ReactError::Other(format!(
                "candidate operation {} is stale for {}",
                operation.id, operation.key
            )));
        }
        store.prepare(&operation)?;
        self.project_candidate_operation(typed_store, &operation, std::slice::from_ref(&operation))
            .await?;
        if operation.register_candidate {
            self.curator
                .register_candidate_with_authority(&operation.key, &operation.authority_id)?;
        }
        change_log.record_idempotent(operation.audit.clone())?;
        store.settle(&operation.id)
    }

    async fn reconcile_candidate_operations(
        &self,
        typed_store: &TypedMemoryStore,
        change_log: &dyn ChangeLog,
        store: &CandidateOperationStore,
    ) -> Result<()> {
        for record in store
            .operations()?
            .pending(Some(CANDIDATE_OPERATION_KIND))?
        {
            let operation = CandidateOperationStore::decode(&record)?;
            self.project_candidate_operation(
                typed_store,
                &operation,
                std::slice::from_ref(&operation),
            )
            .await?;
            if operation.register_candidate {
                self.curator
                    .register_candidate_with_authority(&operation.key, &operation.authority_id)?;
            }
            change_log.record_idempotent(operation.audit.clone())?;
            store.settle(&operation.id)?;
        }
        Ok(())
    }

    async fn project_candidate_operation(
        &self,
        typed_store: &TypedMemoryStore,
        operation: &CandidateOperation,
        history: &[CandidateOperation],
    ) -> Result<()> {
        let current = typed_store
            .inner()
            .get(CANDIDATE_NAMESPACE, &operation.key)
            .await?
            .map(|item| item.value);
        if current.as_ref() == Some(&operation.after) {
            return Ok(());
        }
        let known = history
            .iter()
            .any(|prior| current == prior.before || current.as_ref() == Some(&prior.after));
        if !known {
            return Err(ReactError::Other(format!(
                "candidate operation {} conflicts with externally changed payload {}",
                operation.id, operation.key
            )));
        }
        let projected = TypedMemoryValue::from_value(&operation.after).map_err(|error| {
            ReactError::Other(format!(
                "candidate operation {} has an invalid typed payload: {error}",
                operation.id
            ))
        })?;
        let outcome = typed_store
            .compare_and_put_typed(
                CANDIDATE_NAMESPACE,
                &operation.key,
                current,
                &projected.content,
                projected.meta,
            )
            .await?;
        if outcome == StoreCompareAndPutOutcome::Applied {
            Ok(())
        } else {
            Err(ReactError::Other(format!(
                "candidate operation {} lost its atomic Store comparison for {}",
                operation.id, operation.key
            )))
        }
    }
}

// ── Helpers ────────────────────────────────────────────────────────────

/// Sanitize a topic string into a valid skill name.
///
/// Lowercase, replace non-alphanumeric chars with `-`, collapse runs of `-`,
/// strip leading/trailing `-`, truncate to 64 chars.
fn sanitize_name(topic: &str) -> String {
    let mut name: String = topic
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    // Collapse runs of `-`.
    let mut prev_dash = false;
    name = name
        .chars()
        .filter(|&c| {
            if c == '-' {
                if prev_dash {
                    false
                } else {
                    prev_dash = true;
                    true
                }
            } else {
                prev_dash = false;
                true
            }
        })
        .collect();
    // Strip leading/trailing `-`.
    let name = name.trim_matches('-');
    // Fallback: if sanitization produced an empty string, use a stable hash-based name.
    if name.is_empty() {
        let hash = echo_core::utils::hash::fnv1a_64(topic.as_bytes());
        return format!("candidate-{:x}", hash);
    }
    // Truncate.
    name.chars().take(64).collect()
}

/// Extract tool names from memory content.
///
/// Looks for patterns like `tool 'name'` (with space-quote), `tool:name`,
/// `Tool:name`, or `tool "name"` in the content.
fn extract_tool_names(entries: &[TypedMemoryEntry]) -> Vec<String> {
    let mut tools: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in entries {
        let content = &entry.content;
        let lower = content.to_lowercase();
        // Scan for "tool" mentions and extract the following name.
        for (idx, _) in lower.match_indices("tool") {
            let after = lower.get(idx.saturating_add(4)..).unwrap_or_default();
            let name = extract_tool_name_after_keyword(after);
            if !name.is_empty() && seen.insert(name.to_string()) && tools.len() < 8 {
                tools.push(name.to_string());
            }
        }
    }
    tools
}

/// Given the text immediately after "tool", extract the tool name.
///
/// Handles: `:cargo`, `: 'cargo'`, ` 'cargo'`, ` "cargo"`, `: cargo`, etc.
fn extract_tool_name_after_keyword(after: &str) -> String {
    let s = after.trim_start();
    // Strip leading colon and optional whitespace: "tool: cargo" or "tool:cargo"
    let s = s.strip_prefix(':').unwrap_or(s).trim_start();
    // Strip surrounding quotes: "tool 'cargo'" or "tool \"cargo\""
    if let Some(rest) = s.strip_prefix('\'')
        && let Some(end) = rest.find('\'')
    {
        return rest.get(..end).unwrap_or_default().to_string();
    }
    if let Some(rest) = s.strip_prefix('"')
        && let Some(end) = rest.find('"')
    {
        return rest.get(..end).unwrap_or_default().to_string();
    }
    // Unquoted: take the first word (alphanumeric + dashes/underscores).
    s.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .next()
        .unwrap_or("")
        .to_string()
}

/// Extract the sample_count from an existing candidate entry.
///
/// The content is stored as a JSON-serialized string of the candidate object,
/// so we use `from_str` to deserialize it directly.
fn parse_candidate(entry: &TypedMemoryEntry) -> Result<SkillCandidate> {
    serde_json::from_str::<SkillCandidate>(&entry.content).map_err(|error| {
        ReactError::Other(format!(
            "candidate payload {} is invalid: {error}",
            entry.key
        ))
    })
}

/// Create a default MemoryMeta for a skill candidate.
fn default_candidate_meta() -> echo_core::memory::types::MemoryMeta {
    echo_core::memory::types::MemoryMeta::new(
        MemoryType::SkillCandidate,
        MemorySource::AutoExtracted,
        "skill_candidate",
    )
    .with_confidence(0.75)
    .with_stability(0.60)
}

// ── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evolution::audit::{ChangeFilter, JsonlChangeLog};
    use crate::evolution::curator::CuratorConfig;
    use echo_core::memory::store::{Store, StoreItem};
    use echo_core::memory::types::MemorySource;
    use echo_state::memory::store::InMemoryStore;
    use echo_state::sqlite::{DatabaseKind, SqliteDatabase};
    use futures::future::BoxFuture;
    use serde_json::Value;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct CandidateObserver {
        names: Arc<Mutex<Vec<String>>>,
    }

    impl EvolutionObserver for CandidateObserver {
        fn on_skill_candidate_detected<'a>(&'a self, skill_name: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.names
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(skill_name.to_string());
            })
        }
    }

    /// Lightweight in-memory ChangeLog for candidate unit tests.
    #[derive(Default)]
    struct NullChangeLog {
        entries: Mutex<Vec<super::super::audit::ChangeEntry>>,
    }
    impl ChangeLog for NullChangeLog {
        fn record(&self, entry: super::super::audit::ChangeEntry) -> Result<()> {
            self.record_idempotent(entry).map(|_| ())
        }
        fn record_idempotent(
            &self,
            entry: super::super::audit::ChangeEntry,
        ) -> Result<super::super::audit::ChangeRecordOutcome> {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(existing) = entries
                .iter()
                .find(|existing| existing.change_id == entry.change_id)
            {
                return if existing == &entry {
                    Ok(super::super::audit::ChangeRecordOutcome::AlreadyRecorded)
                } else {
                    Err(ReactError::Other(
                        "test ChangeLog identity collision".into(),
                    ))
                };
            }
            entries.push(entry);
            Ok(super::super::audit::ChangeRecordOutcome::Appended)
        }
        fn query(
            &self,
            filter: &super::super::audit::ChangeFilter,
        ) -> Result<Vec<super::super::audit::ChangeEntry>> {
            Ok(self
                .entries
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .rev()
                .filter(|entry| filter.matches(entry))
                .cloned()
                .collect())
        }
        fn latest_for(
            &self,
            entity_type: EntityType,
            entity_key: &str,
        ) -> Result<Option<super::super::audit::ChangeEntry>> {
            Ok(self
                .entries
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .rev()
                .find(|entry| entry.entity_type == entity_type && entry.entity_key == entity_key)
                .cloned())
        }
        fn len(&self) -> usize {
            self.entries
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .len()
        }
    }

    struct FailChangeTypeLog {
        inner: JsonlChangeLog,
        change_type: ChangeType,
        failed: AtomicBool,
    }

    impl FailChangeTypeLog {
        fn new(inner: JsonlChangeLog, change_type: ChangeType) -> Self {
            Self {
                inner,
                change_type,
                failed: AtomicBool::new(false),
            }
        }
    }

    impl ChangeLog for FailChangeTypeLog {
        fn record(&self, entry: super::super::audit::ChangeEntry) -> Result<()> {
            self.record_idempotent(entry).map(|_| ())
        }

        fn record_idempotent(
            &self,
            entry: super::super::audit::ChangeEntry,
        ) -> Result<super::super::audit::ChangeRecordOutcome> {
            if entry.change_type == self.change_type
                && entry.entity_key != CANDIDATE_AUTHORITY_AUDIT_KEY
                && !self.failed.swap(true, Ordering::AcqRel)
            {
                return Err(ReactError::Other(format!(
                    "injected {:?} candidate audit failure",
                    self.change_type
                )));
            }
            self.inner.record_idempotent(entry)
        }

        fn query(
            &self,
            filter: &super::super::audit::ChangeFilter,
        ) -> Result<Vec<super::super::audit::ChangeEntry>> {
            self.inner.query(filter)
        }

        fn latest_for(
            &self,
            entity_type: EntityType,
            entity_key: &str,
        ) -> Result<Option<super::super::audit::ChangeEntry>> {
            self.inner.latest_for(entity_type, entity_key)
        }

        fn len(&self) -> usize {
            self.inner.len()
        }
    }

    struct InterleavingStore {
        inner: Arc<InMemoryStore>,
        injected: Mutex<Option<Value>>,
    }

    impl InterleavingStore {
        fn new(inner: Arc<InMemoryStore>) -> Self {
            Self {
                inner,
                injected: Mutex::new(None),
            }
        }

        fn inject_before_next_compare(&self, value: Value) {
            *self
                .injected
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(value);
        }
    }

    impl Store for InterleavingStore {
        fn put<'a>(
            &'a self,
            namespace: &'a [&'a str],
            key: &'a str,
            value: Value,
        ) -> BoxFuture<'a, Result<()>> {
            self.inner.put(namespace, key, value)
        }

        fn compare_and_put<'a>(
            &'a self,
            namespace: &'a [&'a str],
            key: &'a str,
            expected: Option<Value>,
            value: Value,
        ) -> BoxFuture<'a, Result<StoreCompareAndPutOutcome>> {
            Box::pin(async move {
                let injected = self
                    .injected
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take();
                if let Some(external) = injected {
                    self.inner.put(namespace, key, external).await?;
                }
                self.inner
                    .compare_and_put(namespace, key, expected, value)
                    .await
            })
        }

        fn get<'a>(
            &'a self,
            namespace: &'a [&'a str],
            key: &'a str,
        ) -> BoxFuture<'a, Result<Option<StoreItem>>> {
            self.inner.get(namespace, key)
        }

        fn search<'a>(
            &'a self,
            namespace: &'a [&'a str],
            query: &'a str,
            limit: usize,
        ) -> BoxFuture<'a, Result<Vec<StoreItem>>> {
            self.inner.search(namespace, query, limit)
        }

        fn delete<'a>(
            &'a self,
            namespace: &'a [&'a str],
            key: &'a str,
        ) -> BoxFuture<'a, Result<bool>> {
            self.inner.delete(namespace, key)
        }

        fn list_namespaces<'a>(
            &'a self,
            prefix: Option<&'a [&'a str]>,
        ) -> BoxFuture<'a, Result<Vec<Vec<String>>>> {
            self.inner.list_namespaces(prefix)
        }

        fn list<'a>(&'a self, namespace: &'a [&'a str]) -> BoxFuture<'a, Result<Vec<StoreItem>>> {
            self.inner.list(namespace)
        }
    }

    struct UnsupportedCasStore {
        inner: Arc<InMemoryStore>,
    }

    impl Store for UnsupportedCasStore {
        fn put<'a>(
            &'a self,
            namespace: &'a [&'a str],
            key: &'a str,
            value: Value,
        ) -> BoxFuture<'a, Result<()>> {
            self.inner.put(namespace, key, value)
        }

        fn get<'a>(
            &'a self,
            namespace: &'a [&'a str],
            key: &'a str,
        ) -> BoxFuture<'a, Result<Option<StoreItem>>> {
            self.inner.get(namespace, key)
        }

        fn search<'a>(
            &'a self,
            namespace: &'a [&'a str],
            query: &'a str,
            limit: usize,
        ) -> BoxFuture<'a, Result<Vec<StoreItem>>> {
            self.inner.search(namespace, query, limit)
        }

        fn delete<'a>(
            &'a self,
            namespace: &'a [&'a str],
            key: &'a str,
        ) -> BoxFuture<'a, Result<bool>> {
            self.inner.delete(namespace, key)
        }

        fn list_namespaces<'a>(
            &'a self,
            prefix: Option<&'a [&'a str]>,
        ) -> BoxFuture<'a, Result<Vec<Vec<String>>>> {
            self.inner.list_namespaces(prefix)
        }

        fn list<'a>(&'a self, namespace: &'a [&'a str]) -> BoxFuture<'a, Result<Vec<StoreItem>>> {
            self.inner.list(namespace)
        }
    }

    fn make_entry(
        key: &str,
        content: &str,
        meta: echo_core::memory::types::MemoryMeta,
    ) -> TypedMemoryEntry {
        let raw = StoreItem::new(
            vec!["agent".to_string(), "typed_memories".to_string()],
            key.to_string(),
            serde_json::Value::Null,
        );
        TypedMemoryEntry {
            key: key.to_string(),
            content: content.to_string(),
            meta,
            raw,
        }
    }

    fn wf_meta(topic: &str) -> echo_core::memory::types::MemoryMeta {
        echo_core::memory::types::MemoryMeta::new(
            MemoryType::WorkflowPattern,
            MemorySource::RepeatedWorkflow,
            topic,
        )
        .with_confidence(0.75)
    }

    fn dl_meta(topic: &str) -> echo_core::memory::types::MemoryMeta {
        echo_core::memory::types::MemoryMeta::new(
            MemoryType::DebuggingLesson,
            MemorySource::ErrorResolution,
            topic,
        )
        .with_confidence(0.80)
    }

    /// One isolated SQLite operation owner per test (its own in-memory
    /// database), so a candidate history can never leak between tests.
    fn test_operations() -> Result<Arc<SqliteMutationOperations>> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "test-generation",
            Some("workspace-test"),
        )?;
        Ok(Arc::new(SqliteMutationOperations::new(
            database,
            "workspace-test",
        )?))
    }

    /// Wire a detector to a private SQLite owner.
    ///
    /// `SkillCandidateDetector::new` intentionally stays unwired (it is the
    /// "no injected owner" failure mode), so every detection test opts in here.
    trait TestDetector {
        fn test_wired(self) -> Result<SkillCandidateDetector>;
    }

    impl TestDetector for SkillCandidateDetector {
        fn test_wired(self) -> Result<SkillCandidateDetector> {
            Ok(self.with_operations(test_operations()?))
        }
    }

    /// The SQLite owner behind a wired detector, so a simulated restart can
    /// reopen the *same* candidate operation history.
    fn operations_of(detector: &SkillCandidateDetector) -> Result<Arc<dyn MutationOperationStore>> {
        detector
            .operations
            .owner
            .clone()
            .ok_or_else(|| ReactError::Other("detector was not wired to a SQLite owner".into()))
    }

    fn test_detector() -> Result<SkillCandidateDetector> {
        let path = std::env::temp_dir().join(format!(
            "echo-agent-candidate-{}.json",
            uuid::Uuid::new_v4()
        ));
        SkillCandidateDetector::new(Curator::new(CuratorConfig::default(), path)).test_wired()
    }

    async fn put_workflow_observations(
        typed: &TypedMemoryStore,
        start: usize,
        end: usize,
    ) -> Result<()> {
        for index in start..end {
            typed
                .put_typed(
                    crate::evolution::layer::WARM_NAMESPACE,
                    &format!("wf_{index}"),
                    &format!("Build pattern observation {index}"),
                    wf_meta("build"),
                )
                .await?;
        }
        Ok(())
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn first_authority_audit_failure_rolls_back_and_retries_cleanly() -> Result<()> {
        use super::super::curator::SqliteCuratorStateStore;
        use super::super::memory_commit::SqliteMemoryMutationCommitter;
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "test-generation",
            Some("candidate-binding-test"),
        )?;
        let committer = Arc::new(SqliteMemoryMutationCommitter::new(
            database.clone(),
            "candidate-test",
        )?);
        let typed = TypedMemoryStore::new(CandidateBindingCommitter::store(committer.as_ref()));
        let audit = CandidateBindingCommitter::change_log(committer.as_ref());
        let operations = CandidateBindingCommitter::operations(committer.as_ref());
        let curator = Curator::with_store(
            CuratorConfig::default(),
            Arc::new(SqliteCuratorStateStore::new(
                database.clone(),
                "candidate-test",
            )?),
        );
        let detector =
            SkillCandidateDetector::new(curator.clone()).with_binding_committer(committer);
        put_workflow_observations(&typed, 0, 3).await?;
        database.transaction_blocking(None, |transaction| {
            transaction.execute_batch("CREATE TRIGGER reject_candidate_authority_audit BEFORE INSERT ON echo_agent_change_entry WHEN NEW.target_key='__skill_candidate_authority_binding__' BEGIN SELECT RAISE(ABORT,'injected first authority audit failure'); END")
                .map_err(|error| ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        assert!(detector.detect_with_binding_committer().await.is_err());
        assert!(
            typed
                .get_typed(CANDIDATE_AUTHORITY_NAMESPACE, CANDIDATE_AUTHORITY_KEY)
                .await?
                .is_none()
        );
        assert_eq!(audit.len(), 0);
        assert!(
            operations
                .history(CANDIDATE_AUTHORITY_BINDING_KIND)?
                .is_empty()
        );
        assert!(operations.history(CANDIDATE_OPERATION_KIND)?.is_empty());
        assert!(curator.load_state()?.skills.is_empty());
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute_batch("DROP TRIGGER reject_candidate_authority_audit")
                .map_err(|error| ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        let report = detector.detect_with_binding_committer().await?;
        assert_eq!(report.new_candidates.len(), 1);
        assert_eq!(audit.len(), 2);
        assert_eq!(
            operations.history(CANDIDATE_AUTHORITY_BINDING_KIND)?.len(),
            1
        );
        assert_eq!(curator.status()?.candidate, 1);
        let retry = detector.detect_with_binding_committer().await?;
        assert!(retry.new_candidates.is_empty());
        assert!(retry.reinforced.is_empty());
        assert_eq!(audit.len(), 2);
        assert_eq!(
            operations.history(CANDIDATE_AUTHORITY_BINDING_KIND)?.len(),
            1
        );
        Ok(())
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn binding_committer_rejects_foreign_input_handles_before_writing() -> Result<()> {
        use super::super::curator::InMemoryCuratorStateStore;
        use super::super::memory_commit::SqliteMemoryMutationCommitter;
        let database = SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "test-generation",
            Some("candidate-binding-test"),
        )?;
        let committer = Arc::new(SqliteMemoryMutationCommitter::new(
            database,
            "candidate-test",
        )?);
        let operations = CandidateBindingCommitter::operations(committer.as_ref());
        let detector = SkillCandidateDetector::new(Curator::with_store(
            CuratorConfig::default(),
            Arc::new(InMemoryCuratorStateStore::default()),
        ))
        .with_binding_committer(committer);
        let foreign = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        let audit = NullChangeLog::default();
        put_workflow_observations(&foreign, 0, 3).await?;
        assert!(detector.detect(&foreign, &audit).await.is_err());
        assert!(
            foreign
                .get_typed(CANDIDATE_AUTHORITY_NAMESPACE, CANDIDATE_AUTHORITY_KEY)
                .await?
                .is_none()
        );
        assert!(
            operations
                .history(CANDIDATE_AUTHORITY_BINDING_KIND)?
                .is_empty()
        );
        assert_eq!(audit.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_candidate_from_repeated_workflow() -> Result<()> {
        let store = Arc::new(InMemoryStore::new());
        let typed = TypedMemoryStore::new(store);
        let log = NullChangeLog::default();

        // Insert 3 WorkflowPattern entries with same topic.
        for i in 0..3 {
            typed
                .put_typed(
                    crate::evolution::layer::WARM_NAMESPACE,
                    &format!("wf_{}", i),
                    &format!(
                        "Repeated workflow pattern: tool 'cargo' used {} times across sessions",
                        i + 1
                    ),
                    wf_meta("cargo-build"),
                )
                .await?;
        }

        let observed_names = Arc::new(Mutex::new(Vec::new()));
        let detector = test_detector()?.with_evolution_observer(Arc::new(CandidateObserver {
            names: observed_names.clone(),
        }));
        let report = detector.detect(&typed, &log).await?;

        assert_eq!(report.new_candidates.len(), 1);
        assert_eq!(report.new_candidates[0].topic, "cargo-build");
        assert!(report.new_candidates[0].sample_count >= 3);
        assert_eq!(
            report.new_candidates[0].source_type,
            MemoryType::WorkflowPattern
        );
        assert_eq!(
            *observed_names
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
            vec!["cargo-build".to_string()]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_no_candidate_below_threshold() -> Result<()> {
        let store = Arc::new(InMemoryStore::new());
        let typed = TypedMemoryStore::new(store);
        let log = NullChangeLog::default();

        // Insert only 2 entries — below threshold.
        for i in 0..2 {
            typed
                .put_typed(
                    crate::evolution::layer::WARM_NAMESPACE,
                    &format!("wf_{}", i),
                    "Some workflow",
                    wf_meta("build"),
                )
                .await?;
        }

        let detector = test_detector()?;
        let report = detector.detect(&typed, &log).await?;

        assert!(report.new_candidates.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn test_no_duplicate_candidates() -> Result<()> {
        let store = Arc::new(InMemoryStore::new());
        let typed = TypedMemoryStore::new(store);
        let log = NullChangeLog::default();

        // Insert 3 entries.
        for i in 0..3 {
            typed
                .put_typed(
                    crate::evolution::layer::WARM_NAMESPACE,
                    &format!("wf_{}", i),
                    "Build pattern",
                    wf_meta("build"),
                )
                .await?;
        }

        let detector = test_detector()?;
        // First detection: should create candidate.
        let report1 = detector.detect(&typed, &log).await?;
        assert_eq!(report1.new_candidates.len(), 1);

        // Second detection: should NOT create duplicate.
        let report2 = detector.detect(&typed, &log).await?;
        assert!(report2.new_candidates.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn reinforcement_records_one_audit_and_no_growth_records_nothing() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let curator_path = directory.path().join("curator.json");
        let typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        let log_path = directory.path().join("changes.jsonl");
        let log = JsonlChangeLog::new(log_path.clone())?;
        let detector = SkillCandidateDetector::new(Curator::new(
            CuratorConfig::default(),
            curator_path.clone(),
        ))
        .test_wired()?;

        for index in 0..3 {
            typed
                .put_typed(
                    crate::evolution::layer::WARM_NAMESPACE,
                    &format!("wf_{index}"),
                    "Build pattern",
                    wf_meta("build"),
                )
                .await?;
        }
        let created = detector.detect(&typed, &log).await?;
        assert_eq!(created.new_candidates.len(), 1);
        assert_eq!(log.len(), 2);

        typed
            .put_typed(
                crate::evolution::layer::WARM_NAMESPACE,
                "wf_3",
                "Build pattern with one more observation",
                wf_meta("build"),
            )
            .await?;
        let reinforced = detector.detect(&typed, &log).await?;
        assert_eq!(reinforced.reinforced, vec!["build".to_string()]);

        let changes = log.query(
            &ChangeFilter::new()
                .with_entity_type(EntityType::Skill)
                .with_key_prefix("build"),
        )?;
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].change_type, ChangeType::Update);
        assert_eq!(
            changes[0]
                .before
                .as_ref()
                .and_then(|value| value.get("sample_count"))
                .and_then(serde_json::Value::as_u64),
            Some(3)
        );
        assert_eq!(
            changes[0]
                .after
                .as_ref()
                .and_then(|value| value.get("sample_count"))
                .and_then(serde_json::Value::as_u64),
            Some(4)
        );

        let candidate_before = typed
            .inner()
            .get(CANDIDATE_NAMESPACE, "build")
            .await?
            .ok_or_else(|| ReactError::Other("candidate projection is missing".into()))?;
        let operations_before = detector.operations.history()?.operations.len();
        let audit_before = log.len();

        let no_growth = detector.detect(&typed, &log).await?;
        assert!(no_growth.reinforced.is_empty());
        assert_eq!(log.len(), 3);
        let candidate_after = typed
            .inner()
            .get(CANDIDATE_NAMESPACE, "build")
            .await?
            .ok_or_else(|| ReactError::Other("candidate projection is missing".into()))?;
        assert_eq!(candidate_after.value, candidate_before.value);
        assert_eq!(candidate_after.updated_at, candidate_before.updated_at);
        // No growth means no new operation row and no new audit entry.
        assert_eq!(
            detector.operations.history()?.operations.len(),
            operations_before
        );
        assert_eq!(log.len(), audit_before);
        Ok(())
    }

    #[tokio::test]
    async fn create_audit_failure_reconciles_once_without_publishing_observer() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let curator_path = directory.path().join("curator.json");
        let log_path = directory.path().join("changes.jsonl");
        let typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        put_workflow_observations(&typed, 0, 3).await?;

        let observed_names = Arc::new(Mutex::new(Vec::new()));
        let detector = SkillCandidateDetector::new(Curator::new(
            CuratorConfig::default(),
            curator_path.clone(),
        ))
        .test_wired()?
        .with_evolution_observer(Arc::new(CandidateObserver {
            names: Arc::clone(&observed_names),
        }));
        let failing =
            FailChangeTypeLog::new(JsonlChangeLog::new(log_path.clone())?, ChangeType::Create);
        assert!(detector.detect(&typed, &failing).await.is_err());
        assert!(
            observed_names
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        assert_eq!(failing.len(), 1);
        let operations = operations_of(&detector)?;
        drop(failing);
        drop(detector);

        let recovered_log = JsonlChangeLog::new(log_path)?;
        let recovered_curator = Curator::new(CuratorConfig::default(), curator_path);
        let recovered = SkillCandidateDetector::new(recovered_curator.clone())
            .with_operations(operations.clone())
            .detect(&typed, &recovered_log)
            .await?;
        assert!(recovered.new_candidates.is_empty());
        assert!(recovered.reinforced.is_empty());
        assert_eq!(recovered_log.len(), 2);
        assert!(recovered_curator.skill("build")?.is_some());

        let repeated = SkillCandidateDetector::new(recovered_curator)
            .with_operations(operations)
            .detect(&typed, &recovered_log)
            .await?;
        assert!(repeated.new_candidates.is_empty());
        assert!(repeated.reinforced.is_empty());
        assert_eq!(recovered_log.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn reinforcement_audit_failure_reconciles_once_after_restart() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let curator_path = directory.path().join("curator.json");
        let log_path = directory.path().join("changes.jsonl");
        let typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        put_workflow_observations(&typed, 0, 3).await?;

        let created_log = JsonlChangeLog::new(log_path.clone())?;
        SkillCandidateDetector::new(Curator::new(CuratorConfig::default(), curator_path.clone()))
            .test_wired()?
            .detect(&typed, &created_log)
            .await?;
        assert_eq!(created_log.len(), 2);
        drop(created_log);

        put_workflow_observations(&typed, 3, 4).await?;
        let failing =
            FailChangeTypeLog::new(JsonlChangeLog::new(log_path.clone())?, ChangeType::Update);
        let detector = SkillCandidateDetector::new(Curator::new(
            CuratorConfig::default(),
            curator_path.clone(),
        ))
        .test_wired()?;
        assert!(detector.detect(&typed, &failing).await.is_err());
        assert_eq!(failing.len(), 2);
        let projected = typed
            .get_typed(CANDIDATE_NAMESPACE, "build")
            .await?
            .ok_or_else(|| ReactError::Other("candidate projection is missing".into()))?;
        assert_eq!(parse_candidate(&projected)?.sample_count, 4);
        let operations = operations_of(&detector)?;
        drop(failing);
        drop(detector);

        let recovered_log = JsonlChangeLog::new(log_path)?;
        let recovered =
            SkillCandidateDetector::new(Curator::new(CuratorConfig::default(), curator_path))
                .with_operations(operations);
        let report = recovered.detect(&typed, &recovered_log).await?;
        assert!(report.reinforced.is_empty());
        assert_eq!(recovered_log.len(), 3);
        recovered.detect(&typed, &recovered_log).await?;
        assert_eq!(recovered_log.len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn pending_reinforcement_refuses_unknown_external_candidate_payload() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let curator_path = directory.path().join("curator.json");
        let log_path = directory.path().join("changes.jsonl");
        let typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        put_workflow_observations(&typed, 0, 3).await?;

        let created_log = JsonlChangeLog::new(log_path.clone())?;
        let created_detector = SkillCandidateDetector::new(Curator::new(
            CuratorConfig::default(),
            curator_path.clone(),
        ))
        .test_wired()?;
        created_detector.detect(&typed, &created_log).await?;
        let operations = operations_of(&created_detector)?;
        drop(created_log);
        drop(created_detector);

        put_workflow_observations(&typed, 3, 4).await?;
        let failing =
            FailChangeTypeLog::new(JsonlChangeLog::new(log_path.clone())?, ChangeType::Update);
        let detector = SkillCandidateDetector::new(Curator::new(
            CuratorConfig::default(),
            curator_path.clone(),
        ))
        .with_operations(operations.clone());
        assert!(detector.detect(&typed, &failing).await.is_err());
        drop(failing);
        drop(detector);

        let current = typed
            .get_typed(CANDIDATE_NAMESPACE, "build")
            .await?
            .ok_or_else(|| ReactError::Other("candidate projection is missing".into()))?;
        let mut external = parse_candidate(&current)?;
        external.sample_count = 99;
        let external_content = serde_json::to_string(&external)?;
        typed
            .put_typed(
                CANDIDATE_NAMESPACE,
                "build",
                &external_content,
                current.meta,
            )
            .await?;

        let recovered_log = JsonlChangeLog::new(log_path)?;
        let recovered =
            SkillCandidateDetector::new(Curator::new(CuratorConfig::default(), curator_path))
                .with_operations(operations);
        assert!(recovered.detect(&typed, &recovered_log).await.is_err());
        assert_eq!(recovered_log.len(), 2);
        let preserved = typed
            .get_typed(CANDIDATE_NAMESPACE, "build")
            .await?
            .ok_or_else(|| ReactError::Other("external candidate is missing".into()))?;
        assert_eq!(parse_candidate(&preserved)?.sample_count, 99);
        Ok(())
    }

    /// Requirement (d): a detector that was never wired to the SQLite owner
    /// fails explicitly and creates no file (no JSONL journal, no curator state).
    /// Requirement (b): every candidate interaction stays its own durable row
    /// with a strictly increasing generation, oldest first.
    #[tokio::test]
    async fn candidate_operation_history_keeps_each_interaction_and_monotonic_generation()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let curator = Curator::new(
            CuratorConfig::default(),
            directory.path().join("curator.json"),
        );
        let typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        let log = JsonlChangeLog::new(directory.path().join("changes.jsonl"))?;
        let detector = SkillCandidateDetector::new(curator.clone()).test_wired()?;

        // create (3 observations) → reinforce (4) → reinforce (5).
        put_workflow_observations(&typed, 0, 3).await?;
        detector.detect(&typed, &log).await?;
        put_workflow_observations(&typed, 3, 4).await?;
        let reinforced = detector.detect(&typed, &log).await?;
        assert_eq!(reinforced.reinforced, vec!["build".to_string()]);
        put_workflow_observations(&typed, 4, 5).await?;
        detector.detect(&typed, &log).await?;

        let history = detector.operations.history()?;
        let authority = detector
            .operations
            .read_binding()?
            .ok_or_else(|| ReactError::Other("candidate authority binding is missing".into()))?;
        assert!(
            history
                .operations
                .iter()
                .all(|(operation, _, _)| operation.authority_id == authority)
        );
        assert_eq!(history.operations.len(), 3);
        let mut previous = 0_u64;
        for (operation, settled, generation) in &history.operations {
            assert_eq!(operation.key, "build");
            assert_eq!(operation.id, operation.audit.change_id);
            assert!(*settled, "each projected candidate interaction is settled");
            assert!(
                *generation > previous,
                "candidate generation must be strictly increasing"
            );
            previous = *generation;
        }
        // Every interaction has its own audit entry: nothing is collapsed.
        assert_eq!(
            log.query(
                &ChangeFilter::new()
                    .with_entity_type(EntityType::Skill)
                    .with_key_prefix("build"),
            )?
            .len(),
            3
        );
        assert_eq!(
            curator.skill("build")?.map(|meta| meta.lifecycle),
            Some(super::super::curator::SkillLifecycle::Candidate)
        );
        Ok(())
    }

    #[tokio::test]
    async fn unwired_detector_fails_explicitly_and_creates_no_files() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        put_workflow_observations(&typed, 0, 3).await?;
        let log = NullChangeLog::default();
        let detector = SkillCandidateDetector::new(Curator::new(
            CuratorConfig::default(),
            directory.path().join("curator.json"),
        ));
        let error = detector
            .detect(&typed, &log)
            .await
            .err()
            .ok_or_else(|| ReactError::Other("unwired detector ran a detection pass".into()))?;
        assert!(
            error.to_string().contains("requires an injected"),
            "explicit injection error expected, got: {error}"
        );
        assert_eq!(
            std::fs::read_dir(directory.path())?.count(),
            0,
            "an unwired detector must not create a journal, database or curator state"
        );
        Ok(())
    }

    #[tokio::test]
    async fn journal_binding_rejects_another_store_or_change_log() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let curator_path = directory.path().join("curator.json");
        let log_a = JsonlChangeLog::new(directory.path().join("changes-a.jsonl"))?;
        let log_b = JsonlChangeLog::new(directory.path().join("changes-b.jsonl"))?;
        let typed_a = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        let typed_b = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        put_workflow_observations(&typed_a, 0, 3).await?;
        put_workflow_observations(&typed_b, 0, 3).await?;
        let detector =
            SkillCandidateDetector::new(Curator::new(CuratorConfig::default(), curator_path))
                .test_wired()?;

        detector.detect(&typed_a, &log_a).await?;
        assert!(detector.detect(&typed_b, &log_b).await.is_err());
        assert!(detector.detect(&typed_a, &log_b).await.is_err());
        assert!(
            typed_b
                .get_typed(CANDIDATE_NAMESPACE, "build")
                .await?
                .is_none()
        );
        assert_eq!(log_b.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn same_stem_curators_run_sequentially_without_private_path_aliasing() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let json_path = directory.path().join("state.json");
        let toml_path = directory.path().join("state.toml");
        let json_curator = Curator::new(CuratorConfig::default(), json_path.clone());
        let toml_curator = Curator::new(CuratorConfig::default(), toml_path.clone());
        let json_typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        let toml_typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        let json_log = JsonlChangeLog::new(directory.path().join("json-changes.jsonl"))?;
        let toml_log = JsonlChangeLog::new(directory.path().join("toml-changes.jsonl"))?;
        put_workflow_observations(&json_typed, 0, 3).await?;
        put_workflow_observations(&toml_typed, 0, 3).await?;

        let json_detector = SkillCandidateDetector::new(json_curator.clone()).test_wired()?;
        let toml_detector = SkillCandidateDetector::new(toml_curator.clone()).test_wired()?;
        json_detector.detect(&json_typed, &json_log).await?;
        toml_detector.detect(&toml_typed, &toml_log).await?;

        assert_ne!(
            json_curator.candidate_authority("build")?,
            toml_curator.candidate_authority("build")?
        );
        // Each detector owns a separate SQLite operation history: the retired
        // per-stem JSONL sidecar cannot alias two curators.
        let json_history = json_detector.operations.history()?;
        let toml_history = toml_detector.operations.history()?;
        assert_eq!(json_history.operations.len(), 1);
        assert_eq!(toml_history.operations.len(), 1);
        let json_authority = json_detector.operations.read_binding()?;
        let toml_authority = toml_detector.operations.read_binding()?;
        assert!(json_authority.is_some());
        assert!(toml_authority.is_some());
        assert_ne!(json_authority, toml_authority);
        let mut json_lock = json_path.as_os_str().to_os_string();
        json_lock.push(".lock");
        let mut toml_lock = toml_path.as_os_str().to_os_string();
        toml_lock.push(".lock");
        assert_ne!(json_lock, toml_lock);
        assert!(PathBuf::from(json_lock).exists());
        assert!(PathBuf::from(toml_lock).exists());
        Ok(())
    }

    #[tokio::test]
    async fn same_stem_curators_run_concurrently_without_private_path_aliasing() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let json_path = directory.path().join("parallel-state.json");
        let toml_path = directory.path().join("parallel-state.toml");
        let json_curator = Curator::new(CuratorConfig::default(), json_path);
        let toml_curator = Curator::new(CuratorConfig::default(), toml_path);
        let json_typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        let toml_typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        let json_log = JsonlChangeLog::new(directory.path().join("parallel-json.jsonl"))?;
        let toml_log = JsonlChangeLog::new(directory.path().join("parallel-toml.jsonl"))?;
        put_workflow_observations(&json_typed, 0, 3).await?;
        put_workflow_observations(&toml_typed, 0, 3).await?;
        let json_detector = SkillCandidateDetector::new(json_curator.clone()).test_wired()?;
        let toml_detector = SkillCandidateDetector::new(toml_curator.clone()).test_wired()?;

        let (json_result, toml_result) = tokio::join!(
            json_detector.detect(&json_typed, &json_log),
            toml_detector.detect(&toml_typed, &toml_log),
        );
        json_result?;
        toml_result?;
        assert!(json_curator.skill("build")?.is_some());
        assert!(toml_curator.skill("build")?.is_some());
        assert_ne!(
            json_curator.candidate_authority("build")?,
            toml_curator.candidate_authority("build")?
        );
        // Two concurrent detectors keep two independent operation histories.
        assert_eq!(json_detector.operations.history()?.operations.len(), 1);
        assert_eq!(toml_detector.operations.history()?.operations.len(), 1);
        assert_ne!(
            json_detector.operations.read_binding()?,
            toml_detector.operations.read_binding()?
        );
        Ok(())
    }

    #[tokio::test]
    async fn store_without_atomic_compare_and_put_is_rejected_before_candidate_mutation()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let inner = Arc::new(InMemoryStore::new());
        let typed = TypedMemoryStore::new(Arc::new(UnsupportedCasStore { inner }));
        let log = JsonlChangeLog::new(directory.path().join("changes.jsonl"))?;
        put_workflow_observations(&typed, 0, 3).await?;
        let detector = SkillCandidateDetector::new(Curator::new(
            CuratorConfig::default(),
            directory.path().join("curator.json"),
        ))
        .test_wired()?;

        assert!(detector.detect(&typed, &log).await.is_err());
        assert!(
            typed
                .get_typed(CANDIDATE_NAMESPACE, "build")
                .await?
                .is_none()
        );
        assert_eq!(log.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn external_write_between_read_and_compare_put_fails_closed() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let inner = Arc::new(InMemoryStore::new());
        let interleaving = Arc::new(InterleavingStore::new(inner));
        let typed = TypedMemoryStore::new(interleaving.clone());
        let log = JsonlChangeLog::new(directory.path().join("changes.jsonl"))?;
        let detector = SkillCandidateDetector::new(Curator::new(
            CuratorConfig::default(),
            directory.path().join("curator.json"),
        ))
        .test_wired()?;
        put_workflow_observations(&typed, 0, 3).await?;
        detector.detect(&typed, &log).await?;

        let current = typed
            .get_typed(CANDIDATE_NAMESPACE, "build")
            .await?
            .ok_or_else(|| ReactError::Other("candidate projection is missing".into()))?;
        let mut external = parse_candidate(&current)?;
        external.sample_count = 99;
        let external_content = serde_json::to_string(&external)?;
        let external_value = TypedMemoryValue::new(&external_content, current.meta).to_value()?;
        interleaving.inject_before_next_compare(external_value);
        put_workflow_observations(&typed, 3, 4).await?;

        assert!(detector.detect(&typed, &log).await.is_err());
        let preserved = typed
            .get_typed(CANDIDATE_NAMESPACE, "build")
            .await?
            .ok_or_else(|| ReactError::Other("external candidate is missing".into()))?;
        assert_eq!(parse_candidate(&preserved)?.sample_count, 99);
        assert_eq!(
            log.query(
                &ChangeFilter::new()
                    .with_entity_type(EntityType::Skill)
                    .with_key_prefix("build"),
            )?
            .len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn reconciliation_restores_missing_curator_lineage() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let curator_path = directory.path().join("curator.json");
        let log_path = directory.path().join("changes.jsonl");
        let curator = Curator::new(CuratorConfig::default(), curator_path);
        let typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        put_workflow_observations(&typed, 0, 3).await?;
        let detector = SkillCandidateDetector::new(curator.clone()).test_wired()?;
        // Fail after the Store/Curator effect, before audit and settlement.
        // Only this unfinished intent may restore its interrupted lineage.
        let failing =
            FailChangeTypeLog::new(JsonlChangeLog::new(log_path.clone())?, ChangeType::Create);
        assert!(detector.detect(&typed, &failing).await.is_err());
        let operations = operations_of(&detector)?;
        assert_eq!(operations.pending(Some(CANDIDATE_OPERATION_KIND))?.len(), 1);
        let authority = curator
            .candidate_authority("build")?
            .ok_or_else(|| ReactError::Other("candidate lineage is missing".into()))?;
        let mut state = curator.load_state()?;
        state.skills.remove("build");
        curator.save_state(&state)?;
        drop(failing);
        drop(detector);
        let log = JsonlChangeLog::new(log_path)?;
        SkillCandidateDetector::new(curator.clone())
            .with_operations(operations.clone())
            .detect(&typed, &log)
            .await?;
        let restored = curator.skill("build")?.ok_or_else(|| {
            ReactError::Other("pending candidate lifecycle was not restored".into())
        })?;
        assert_eq!(
            restored.lifecycle,
            super::super::curator::SkillLifecycle::Candidate
        );
        assert_eq!(
            curator.candidate_authority("build")?.as_deref(),
            Some(authority.as_str())
        );
        assert!(
            operations
                .pending(Some(CANDIDATE_OPERATION_KIND))?
                .is_empty()
        );
        assert_eq!(log.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn settled_candidate_history_does_not_recreate_removed_current_lifecycle() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let curator = Curator::new(
            CuratorConfig::default(),
            directory.path().join("curator.json"),
        );
        let typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        let log = JsonlChangeLog::new(directory.path().join("changes.jsonl"))?;
        put_workflow_observations(&typed, 0, 3).await?;
        let detector = SkillCandidateDetector::new(curator.clone()).test_wired()?;
        detector.detect(&typed, &log).await?;
        let operations = operations_of(&detector)?;
        assert!(
            operations
                .pending(Some(CANDIDATE_OPERATION_KIND))?
                .is_empty()
        );
        let before = log.len();
        let mut state = curator.load_state()?;
        state.skills.remove("build");
        curator.save_state(&state)?;
        drop(detector);
        let restarted = SkillCandidateDetector::new(curator.clone()).with_operations(operations);
        let report = restarted.detect(&typed, &log).await?;
        assert!(report.new_candidates.is_empty());
        assert!(report.reinforced.is_empty());
        assert!(curator.skill("build")?.is_none());
        assert_eq!(log.len(), before);
        Ok(())
    }

    #[tokio::test]
    async fn matching_lineage_accepts_legitimate_draft_and_active_transitions() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let curator = Curator::new(
            CuratorConfig::default(),
            directory.path().join("curator.json"),
        );
        let typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        let log = JsonlChangeLog::new(directory.path().join("changes.jsonl"))?;
        put_workflow_observations(&typed, 0, 3).await?;
        let detector = SkillCandidateDetector::new(curator.clone()).test_wired()?;
        detector.detect(&typed, &log).await?;
        assert!(curator.promote_to_draft("build")?);

        detector.detect(&typed, &log).await?;
        let meta = curator
            .skill("build")?
            .ok_or_else(|| ReactError::Other("draft lifecycle is missing".into()))?;
        assert_eq!(meta.lifecycle, super::super::curator::SkillLifecycle::Draft);
        assert!(curator.candidate_authority("build")?.is_some());
        assert!(curator.promote_to_active("build")?);
        detector.detect(&typed, &log).await?;
        let active = curator
            .skill("build")?
            .ok_or_else(|| ReactError::Other("active lifecycle is missing".into()))?;
        assert_eq!(
            active.lifecycle,
            super::super::curator::SkillLifecycle::Active
        );
        Ok(())
    }

    #[tokio::test]
    async fn unbound_same_name_curator_skill_conflicts_with_candidate_registration() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let curator = Curator::new(
            CuratorConfig::default(),
            directory.path().join("curator.json"),
        );
        curator.register_candidate("build")?;
        let typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        let log = JsonlChangeLog::new(directory.path().join("changes.jsonl"))?;
        put_workflow_observations(&typed, 0, 3).await?;

        assert!(
            SkillCandidateDetector::new(curator.clone())
                .test_wired()?
                .detect(&typed, &log)
                .await
                .is_err()
        );
        assert!(curator.skill("build")?.is_some());
        assert!(curator.candidate_authority("build")?.is_none());
        assert_eq!(log.len(), 1);
        Ok(())
    }

    #[test]
    fn test_name_sanitization() {
        assert_eq!(sanitize_name("Cargo Build"), "cargo-build");
        assert_eq!(sanitize_name("test/deploy:ci"), "test-deploy-ci");
        assert_eq!(sanitize_name("  leading  spaces  "), "leading-spaces");
        assert_eq!(sanitize_name("---dashes---"), "dashes");
        assert_eq!(sanitize_name("a/b/c/d/e"), "a-b-c-d-e");
    }

    #[tokio::test]
    async fn test_candidate_with_debugging_lesson() -> Result<()> {
        let store = Arc::new(InMemoryStore::new());
        let typed = TypedMemoryStore::new(store);
        let log = NullChangeLog::default();

        // Insert 3 DebuggingLesson entries.
        for i in 0..3 {
            typed
                .put_typed(
                    crate::evolution::layer::WARM_NAMESPACE,
                    &format!("dl_{}", i),
                    &format!(
                        "Lesson: always run cargo check before cargo build (attempt {})",
                        i + 1
                    ),
                    dl_meta("cargo-check"),
                )
                .await?;
        }

        let detector = test_detector()?;
        let report = detector.detect(&typed, &log).await?;

        assert_eq!(report.new_candidates.len(), 1);
        assert_eq!(
            report.new_candidates[0].source_type,
            MemoryType::DebuggingLesson
        );
        assert_eq!(report.new_candidates[0].topic, "cargo-check");
        Ok(())
    }

    #[test]
    fn test_extract_tool_names() {
        let entries = vec![
            make_entry("a", "Used tool:cargo to build project", wf_meta("t")),
            make_entry("b", "Used tool:rustfmt for formatting", wf_meta("t")),
        ];
        let tools = extract_tool_names(&entries);
        assert!(tools.contains(&"cargo".to_string()));
    }

    #[tokio::test]
    async fn explicit_reviewed_candidate_uses_the_audited_owner() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let typed = TypedMemoryStore::new(Arc::new(InMemoryStore::new()));
        let log = JsonlChangeLog::new(directory.path().join("changes.jsonl"))?;
        let detector = SkillCandidateDetector::new(Curator::new(
            CuratorConfig::default(),
            directory.path().join("curator.json"),
        ))
        .test_wired()?;
        let candidate = SkillCandidate::from_reviewed(
            "reviewed-skill",
            "A reviewed Skill candidate".to_string(),
            "reviewed-skill".to_string(),
            0.9,
        );
        let report = detector
            .register_explicit_candidate(&typed, &log, candidate.clone())
            .await?;
        assert_eq!(report.new_candidates.len(), 1);
        assert_eq!(report.new_candidates[0].name, candidate.name);
        let stored = typed
            .get_typed(CANDIDATE_NAMESPACE, &candidate.name)
            .await?
            .ok_or_else(|| ReactError::Other("explicit Skill candidate missing".into()))?;
        let stored_candidate = parse_candidate(&stored)?;
        assert_eq!(stored_candidate.name, candidate.name);
        assert_eq!(stored_candidate.description, candidate.description);
        assert_eq!(stored_candidate.topic, candidate.topic);
        assert_eq!(
            detector.curator.skill(&candidate.name)?.unwrap().lifecycle,
            super::super::curator::SkillLifecycle::Candidate
        );
        assert_eq!(log.len(), 2);
        Ok(())
    }
}
