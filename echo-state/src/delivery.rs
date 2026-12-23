//! Product-neutral durable delivery ledger primitives.
//!
//! The ledger models an ordered delivery lifecycle without knowing what an
//! application route, Agent, workspace, or payload means. Consumers provide
//! their route and payload types, while the framework owns lifecycle identity,
//! attempt ordering, terminal state, and a bounded replayable projection.

use crate::journal::{
    ApplyBatchReceipt, ApplyReceipt, CheckpointStore, CheckpointedApplyError, CheckpointedReducer,
    EventJournal, EventReducer, JournalBatchAppendResult, JournalBatchLookup, JournalRecord,
    PreparedJournalBatch, RecoveryReceipt,
};
use chrono::{DateTime, Utc};
use echo_core::error::{ReactError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;

/// Version of the framework delivery event contract.
pub const DELIVERY_LEDGER_SCHEMA_VERSION: u16 = 1;

/// Route values accepted by a typed delivery ledger.
///
/// The framework only needs a stable, serializable route with a small amount
/// of validation. Product code can implement this contract for its own
/// address type without converting that address into a framework-owned string.
pub trait DeliveryRoute:
    Clone + PartialEq + Serialize + for<'de> Deserialize<'de> + Send + Sync + fmt::Debug + 'static
{
    /// Reject an unusable route before it enters the durable ledger.
    fn validate(&self) -> Result<()>;
}

impl DeliveryRoute for String {
    fn validate(&self) -> Result<()> {
        if self.trim().is_empty() {
            return Err(ReactError::Other("delivery route is empty".to_string()));
        }
        Ok(())
    }
}

/// Payload values retained by a typed delivery ledger.
pub trait DeliveryPayload:
    Clone + PartialEq + Serialize + for<'de> Deserialize<'de> + Send + Sync + fmt::Debug + 'static
{
}

impl<T> DeliveryPayload for T where
    T: Clone
        + PartialEq
        + Serialize
        + for<'de> Deserialize<'de>
        + Send
        + Sync
        + fmt::Debug
        + 'static
{
}

/// Terminal outcome of one delivery attempt or message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    Completed,
    Failed,
    Cancelled,
    Dropped,
    OutcomeUnknown,
}

impl DeliveryOutcome {
    /// Stable snake-case spelling for logs and wire clients.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Dropped => "dropped",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
}

/// Durable phase of one delivery record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPhase {
    Persisted,
    Claimed,
    EffectStarted,
    MailboxAccepted,
    Drained,
    Deferred,
    TurnSettled,
}

impl DeliveryPhase {
    /// Stable snake-case spelling for logs and wire clients.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Persisted => "persisted",
            Self::Claimed => "claimed",
            Self::EffectStarted => "effect_started",
            Self::MailboxAccepted => "mailbox_accepted",
            Self::Drained => "drained",
            Self::Deferred => "deferred",
            Self::TurnSettled => "turn_settled",
        }
    }
}

/// Product-neutral typed message envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryEnvelope<Route = String, Payload = Value> {
    /// Stable idempotency identity chosen by the application.
    pub message_id: String,
    /// Caller-owned route identity.
    pub route: Route,
    /// Caller-owned payload retained without a JSON round trip.
    pub payload: Payload,
    /// Stable metadata used for correlation and caller policy.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    pub correlation_id: Option<String>,
    pub causation_id: Option<String>,
}

impl<Route, Payload> DeliveryEnvelope<Route, Payload>
where
    Route: DeliveryRoute,
{
    /// Construct a typed envelope without duplicating route or payload values.
    pub fn new(message_id: impl Into<String>, route: Route, payload: Payload) -> Self {
        Self {
            message_id: message_id.into(),
            route,
            payload,
            metadata: BTreeMap::new(),
            correlation_id: None,
            causation_id: None,
        }
    }

    /// Validate the identity and route without applying product policy.
    pub fn validate(&self) -> Result<()> {
        if self.message_id.trim().is_empty() {
            return Err(ReactError::Other(
                "delivery message_id is empty".to_string(),
            ));
        }
        self.route.validate()
    }
}

/// Durable lifecycle facts for one envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case", tag = "kind")]
pub enum DeliveryEvent<Route = String, Payload = Value> {
    Persisted {
        envelope: DeliveryEnvelope<Route, Payload>,
        persisted_at: DateTime<Utc>,
    },
    Claimed {
        message_id: String,
        attempt_id: String,
        attempt: u32,
        claimed_at: DateTime<Utc>,
    },
    EffectStarted {
        message_id: String,
        attempt_id: String,
        turn_id: String,
        started_at: DateTime<Utc>,
        /// Optional exact-claim payload revision, committed before the effect.
        /// Absent preserves existing serialized events; unknown-field denying
        /// older readers reject a new protected revision instead of ignoring it.
        #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
        replacement_payload: Option<Payload>,
    },
    MailboxAccepted {
        message_id: String,
        attempt_id: String,
        turn_id: String,
        accepted_at: DateTime<Utc>,
    },
    Drained {
        message_id: String,
        attempt_id: String,
        turn_id: String,
        drained_at: DateTime<Utc>,
    },
    Deferred {
        message_id: String,
        attempt_id: String,
        reason: String,
        deferred_at: DateTime<Utc>,
        next_attempt_at: DateTime<Utc>,
    },
    TurnSettled {
        message_id: String,
        attempt_id: String,
        turn_id: Option<String>,
        outcome: DeliveryOutcome,
        drained: Option<bool>,
        reason: Option<String>,
        retryable: bool,
        next_attempt_at: Option<DateTime<Utc>>,
        reply_message_id: Option<String>,
        settled_at: DateTime<Utc>,
    },
}

/// Logical bounds for terminal records retained in the hot projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryLedgerConfig {
    pub terminal_retention: usize,
    pub terminal_retention_bytes: usize,
}

impl Default for DeliveryLedgerConfig {
    fn default() -> Self {
        Self {
            terminal_retention: 256,
            terminal_retention_bytes: 256 * 1024,
        }
    }
}

/// One projected delivery record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryRecord<Route = String, Payload = Value> {
    pub message_id: String,
    pub route: Route,
    pub payload: Payload,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    pub correlation_id: Option<String>,
    pub causation_id: Option<String>,
    pub persisted_at: DateTime<Utc>,
    pub phase: DeliveryPhase,
    pub outcome: Option<DeliveryOutcome>,
    pub drained: bool,
    pub reason: Option<String>,
    pub attempt_id: Option<String>,
    pub attempt: u32,
    pub claimed_at: Option<DateTime<Utc>>,
    pub effect_started_at: Option<DateTime<Utc>>,
    pub mailbox_accepted_at: Option<DateTime<Utc>>,
    pub drained_at: Option<DateTime<Utc>>,
    pub turn_settled_at: Option<DateTime<Utc>>,
    pub turn_id: Option<String>,
    pub reply_message_id: Option<String>,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub terminal: bool,
    pub retained_bytes: usize,
}

impl<Route, Payload> DeliveryRecord<Route, Payload>
where
    Route: DeliveryRoute,
    Payload: DeliveryPayload,
{
    fn new(
        envelope: DeliveryEnvelope<Route, Payload>,
        persisted_at: DateTime<Utc>,
    ) -> std::result::Result<Self, String> {
        let retained_bytes = serde_json::to_vec(&envelope)
            .map_err(|error| format!("delivery envelope serialization failed: {error}"))?
            .len();
        Ok(Self {
            message_id: envelope.message_id,
            route: envelope.route,
            payload: envelope.payload,
            metadata: envelope.metadata,
            correlation_id: envelope.correlation_id,
            causation_id: envelope.causation_id,
            persisted_at,
            phase: DeliveryPhase::Persisted,
            outcome: None,
            drained: false,
            reason: None,
            attempt_id: None,
            attempt: 0,
            claimed_at: None,
            effect_started_at: None,
            mailbox_accepted_at: None,
            drained_at: None,
            turn_settled_at: None,
            turn_id: None,
            reply_message_id: None,
            next_attempt_at: None,
            terminal: false,
            retained_bytes,
        })
    }

    fn matches_attempt(&self, message_id: &str, attempt_id: &str) -> bool {
        self.message_id == message_id && self.attempt_id.as_deref() == Some(attempt_id)
    }

    /// Reconstruct the event envelope when a caller needs the event shape.
    pub fn envelope(&self) -> DeliveryEnvelope<Route, Payload> {
        DeliveryEnvelope {
            message_id: self.message_id.clone(),
            route: self.route.clone(),
            payload: self.payload.clone(),
            metadata: self.metadata.clone(),
            correlation_id: self.correlation_id.clone(),
            causation_id: self.causation_id.clone(),
        }
    }
}

/// One exact delivery attempt selected from the FIFO frontier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryClaim<Route = String, Payload = Value> {
    /// The caller-owned payload selected from the FIFO frontier.
    pub payload: Payload,
    pub message_id: String,
    pub route: Route,
    pub attempt_id: String,
    pub attempt: u32,
    pub claimed_at: DateTime<Utc>,
}

/// A claim and its validated lifecycle event before physical commit.
///
/// Hosts with custom durability can append `event` through
/// [`DeliveryLedger::apply_prepared_with`] and then return `claim` to their
/// caller. The framework has already selected the FIFO item and assigned its
/// exact attempt identity.
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryClaimDraft<Route = String, Payload = Value> {
    pub claim: DeliveryClaim<Route, Payload>,
    pub event: DeliveryEvent<Route, Payload>,
}

/// Durable state needed to reconcile an attempt whose effect has started.
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryInFlight<Route = String, Payload = Value> {
    pub claim: DeliveryClaim<Route, Payload>,
    pub phase: DeliveryPhase,
    pub effect_started: bool,
    pub turn_id: String,
}

/// Terminal facts for one delivery attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeliverySettlement {
    pub turn_id: Option<String>,
    pub outcome: DeliveryOutcome,
    pub drained: Option<bool>,
    pub reason: Option<String>,
    pub retryable: bool,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub reply_message_id: Option<String>,
}

impl DeliverySettlement {
    /// Construct a terminal settlement that does not requeue the delivery.
    pub fn terminal(
        turn_id: Option<String>,
        outcome: DeliveryOutcome,
        drained: Option<bool>,
        reason: Option<String>,
        reply_message_id: Option<String>,
    ) -> Self {
        Self {
            turn_id,
            outcome,
            drained,
            reason,
            retryable: false,
            next_attempt_at: None,
            reply_message_id,
        }
    }

    /// Construct a retryable settlement with the next eligible attempt time.
    pub fn retry(
        turn_id: Option<String>,
        outcome: DeliveryOutcome,
        drained: Option<bool>,
        reason: Option<String>,
        next_attempt_at: DateTime<Utc>,
    ) -> Self {
        Self {
            turn_id,
            outcome,
            drained,
            reason,
            retryable: true,
            next_attempt_at: Some(next_attempt_at),
            reply_message_id: None,
        }
    }
}

/// One lifecycle transition for an exact delivery claim.
///
/// Applications can pass this value through their own physical journal
/// authority without defining a second enum that mirrors the framework
/// lifecycle. The transition describes only framework facts; route policy,
/// wake-up behavior, and surface receipts remain application concerns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum DeliveryTransition {
    EffectStarted {
        turn_id: String,
    },
    MailboxAccepted {
        turn_id: String,
    },
    Drained {
        turn_id: String,
    },
    Deferred {
        reason: String,
        next_attempt_at: DateTime<Utc>,
    },
    Settled {
        settlement: DeliverySettlement,
    },
}

impl DeliveryTransition {
    pub fn effect_started(turn_id: impl Into<String>) -> Self {
        Self::EffectStarted {
            turn_id: turn_id.into(),
        }
    }

    pub fn mailbox_accepted(turn_id: impl Into<String>) -> Self {
        Self::MailboxAccepted {
            turn_id: turn_id.into(),
        }
    }

    pub fn drained(turn_id: impl Into<String>) -> Self {
        Self::Drained {
            turn_id: turn_id.into(),
        }
    }

    pub fn deferred(reason: impl Into<String>, next_attempt_at: DateTime<Utc>) -> Self {
        Self::Deferred {
            reason: reason.into(),
            next_attempt_at,
        }
    }

    pub fn settled(settlement: DeliverySettlement) -> Self {
        Self::Settled { settlement }
    }
}

/// Rebuildable FIFO and lifecycle projection for a delivery ledger.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryLedgerProjection<Route = String, Payload = Value> {
    order: VecDeque<String>,
    frontier: VecDeque<String>,
    entries: HashMap<String, DeliveryRecord<Route, Payload>>,
    terminal_retained_bytes: usize,
    invalid: Option<String>,
}

fn claim_is_eligible<Route, Payload>(candidate: &DeliveryRecord<Route, Payload>) -> bool {
    candidate.effect_started_at.is_none()
        && !matches!(
            candidate.phase,
            DeliveryPhase::EffectStarted | DeliveryPhase::MailboxAccepted | DeliveryPhase::Drained
        )
        && candidate
            .next_attempt_at
            .is_none_or(|deadline| deadline <= Utc::now())
}

impl<Route, Payload> Default for DeliveryLedgerProjection<Route, Payload> {
    fn default() -> Self {
        Self {
            order: VecDeque::new(),
            frontier: VecDeque::new(),
            entries: HashMap::new(),
            terminal_retained_bytes: 0,
            invalid: None,
        }
    }
}

impl<Route, Payload> EventReducer for DeliveryLedgerProjection<Route, Payload>
where
    Route: DeliveryRoute,
    Payload: DeliveryPayload,
{
    type Event = DeliveryEvent<Route, Payload>;

    fn apply(&mut self, event: &Self::Event) {
        if self.invalid.is_none()
            && let Err(error) = self.apply_checked(event)
        {
            self.invalid = Some(error);
        }
    }

    fn apply_record(&mut self, record: &JournalRecord<Self::Event>) {
        self.apply(&record.event);
    }
}

impl<Route, Payload> DeliveryLedgerProjection<Route, Payload>
where
    Route: DeliveryRoute,
    Payload: DeliveryPayload,
{
    /// Rehydrate a projection from retained records.
    pub fn from_records(
        records: impl IntoIterator<Item = DeliveryRecord<Route, Payload>>,
        config: DeliveryLedgerConfig,
    ) -> Result<Self> {
        let mut projection = Self::default();
        for record in records {
            record.route.validate()?;
            let message_id = record.message_id.clone();
            if projection.entries.contains_key(&message_id) {
                return Err(ReactError::Other(format!(
                    "duplicate delivery checkpoint record {message_id}"
                )));
            }
            projection.order.push_back(message_id.clone());
            if !record.terminal {
                projection.frontier.push_back(message_id.clone());
            } else {
                projection.terminal_retained_bytes = projection
                    .terminal_retained_bytes
                    .saturating_add(record.retained_bytes);
            }
            projection.entries.insert(message_id, record);
        }
        projection.validate(config)?;
        Ok(projection)
    }

    fn enforce_retention(&mut self, config: DeliveryLedgerConfig) {
        loop {
            let terminal_count = self.entries.values().filter(|entry| entry.terminal).count();
            if terminal_count <= config.terminal_retention
                && self.terminal_retained_bytes <= config.terminal_retention_bytes
            {
                return;
            }
            let Some(message_id) = self
                .order
                .iter()
                .find(|id| self.entries.get(*id).is_some_and(|entry| entry.terminal))
                .cloned()
            else {
                return;
            };
            self.order.retain(|id| id != &message_id);
            if let Some(entry) = self.entries.remove(&message_id) {
                self.terminal_retained_bytes = self
                    .terminal_retained_bytes
                    .saturating_sub(entry.retained_bytes);
            }
        }
    }

    fn entry_mut(
        &mut self,
        message_id: &str,
    ) -> std::result::Result<&mut DeliveryRecord<Route, Payload>, String> {
        self.entries
            .get_mut(message_id)
            .ok_or_else(|| format!("delivery message {message_id} is unknown"))
    }

    fn check_attempt(
        entry: &DeliveryRecord<Route, Payload>,
        message_id: &str,
        attempt_id: &str,
    ) -> std::result::Result<(), String> {
        if !entry.matches_attempt(message_id, attempt_id) {
            return Err(format!("stale delivery claim for message {message_id}"));
        }
        Ok(())
    }

    fn apply_checked(
        &mut self,
        event: &DeliveryEvent<Route, Payload>,
    ) -> std::result::Result<(), String> {
        match event {
            DeliveryEvent::Persisted {
                envelope,
                persisted_at,
            } => {
                envelope.validate().map_err(|error| error.to_string())?;
                if self.entries.contains_key(&envelope.message_id) {
                    return Err(format!(
                        "duplicate delivery message {}",
                        envelope.message_id
                    ));
                }
                let record = DeliveryRecord::new(envelope.clone(), *persisted_at)?;
                let message_id = envelope.message_id.clone();
                self.order.push_back(message_id.clone());
                self.frontier.push_back(message_id.clone());
                self.entries.insert(message_id, record);
            }
            DeliveryEvent::Claimed {
                message_id,
                attempt_id,
                attempt,
                claimed_at,
            } => {
                if attempt_id.trim().is_empty() || *attempt == 0 {
                    return Err(format!("invalid claim identity for message {message_id}"));
                }
                let Some(position) = self.frontier.iter().position(|id| id == message_id) else {
                    return Err(format!(
                        "message {message_id} is missing from the delivery frontier"
                    ));
                };
                let predecessors_started = self.frontier.iter().take(position).all(|id| {
                    self.entries.get(id).is_some_and(|entry| {
                        entry.effect_started_at.is_some()
                            && matches!(
                                entry.phase,
                                DeliveryPhase::EffectStarted
                                    | DeliveryPhase::MailboxAccepted
                                    | DeliveryPhase::Drained
                            )
                    })
                });
                if !predecessors_started {
                    return Err(format!(
                        "message {message_id} cannot pass an unstarted FIFO predecessor"
                    ));
                }
                let entry = self.entry_mut(message_id)?;
                if entry.terminal
                    || !matches!(
                        entry.phase,
                        DeliveryPhase::Persisted | DeliveryPhase::Deferred
                    ) && !(entry.phase == DeliveryPhase::Claimed
                        && entry.effect_started_at.is_none())
                {
                    return Err(format!(
                        "message {message_id} cannot be claimed from {:?}",
                        entry.phase
                    ));
                }
                if *attempt <= entry.attempt {
                    return Err(format!(
                        "delivery attempt {} is not newer than {}",
                        attempt, entry.attempt
                    ));
                }
                entry.phase = DeliveryPhase::Claimed;
                entry.outcome = None;
                entry.drained = false;
                entry.reason = None;
                entry.attempt_id = Some(attempt_id.clone());
                entry.attempt = *attempt;
                entry.claimed_at = Some(*claimed_at);
                entry.effect_started_at = None;
                entry.mailbox_accepted_at = None;
                entry.drained_at = None;
                entry.turn_settled_at = None;
                entry.turn_id = None;
                entry.reply_message_id = None;
                entry.next_attempt_at = None;
            }
            DeliveryEvent::EffectStarted {
                replacement_payload,
                message_id,
                attempt_id,
                turn_id,
                started_at,
            } => {
                if turn_id.trim().is_empty() {
                    return Err(format!(
                        "effect for message {message_id} has no turn identity"
                    ));
                }
                let entry = self.entry_mut(message_id)?;
                Self::check_attempt(entry, message_id, attempt_id)?;
                if entry.phase != DeliveryPhase::Claimed || entry.effect_started_at.is_some() {
                    return Err(format!(
                        "message {message_id} cannot start an effect from {:?}",
                        entry.phase
                    ));
                }
                if let Some(payload) = replacement_payload {
                    // Reuse the canonical envelope size calculation. Validation
                    // of owner/phase precedes any payload or cost mutation.
                    let revised = DeliveryRecord::new(
                        DeliveryEnvelope {
                            message_id: entry.message_id.clone(),
                            route: entry.route.clone(),
                            payload: payload.clone(),
                            metadata: entry.metadata.clone(),
                            correlation_id: entry.correlation_id.clone(),
                            causation_id: entry.causation_id.clone(),
                        },
                        entry.persisted_at,
                    )?;
                    entry.payload = revised.payload;
                    entry.retained_bytes = revised.retained_bytes;
                }
                entry.phase = DeliveryPhase::EffectStarted;
                entry.effect_started_at = Some(*started_at);
                entry.turn_id = Some(turn_id.clone());
            }
            DeliveryEvent::MailboxAccepted {
                message_id,
                attempt_id,
                turn_id,
                accepted_at,
            } => {
                let entry = self.entry_mut(message_id)?;
                Self::check_attempt(entry, message_id, attempt_id)?;
                if entry.phase != DeliveryPhase::EffectStarted
                    || entry.turn_id.as_deref() != Some(turn_id)
                {
                    return Err(format!(
                        "message {message_id} mailbox acceptance is out of order"
                    ));
                }
                entry.phase = DeliveryPhase::MailboxAccepted;
                entry.mailbox_accepted_at = Some(*accepted_at);
            }
            DeliveryEvent::Drained {
                message_id,
                attempt_id,
                turn_id,
                drained_at,
            } => {
                let entry = self.entry_mut(message_id)?;
                Self::check_attempt(entry, message_id, attempt_id)?;
                if entry.phase != DeliveryPhase::MailboxAccepted
                    || entry.turn_id.as_deref() != Some(turn_id)
                {
                    return Err(format!("message {message_id} drain is out of order"));
                }
                entry.phase = DeliveryPhase::Drained;
                entry.drained = true;
                entry.drained_at = Some(*drained_at);
            }
            DeliveryEvent::Deferred {
                message_id,
                attempt_id,
                reason,
                deferred_at: _deferred_at,
                next_attempt_at,
            } => {
                let entry = self.entry_mut(message_id)?;
                Self::check_attempt(entry, message_id, attempt_id)?;
                if !matches!(
                    entry.phase,
                    DeliveryPhase::Claimed | DeliveryPhase::EffectStarted
                ) || entry.mailbox_accepted_at.is_some()
                    || entry.drained
                {
                    return Err(format!(
                        "message {message_id} cannot defer from {:?}",
                        entry.phase
                    ));
                }
                entry.phase = DeliveryPhase::Deferred;
                entry.reason = Some(reason.clone());
                entry.next_attempt_at = Some(*next_attempt_at);
                entry.effect_started_at = None;
                entry.mailbox_accepted_at = None;
                entry.drained_at = None;
                entry.turn_id = None;
            }
            DeliveryEvent::TurnSettled {
                message_id,
                attempt_id,
                turn_id,
                outcome,
                drained,
                reason,
                retryable,
                next_attempt_at,
                reply_message_id,
                settled_at,
            } => {
                let retained_bytes = {
                    let entry = self.entry_mut(message_id)?;
                    Self::check_attempt(entry, message_id, attempt_id)?;
                    if entry.terminal
                        || !matches!(
                            entry.phase,
                            DeliveryPhase::Claimed
                                | DeliveryPhase::EffectStarted
                                | DeliveryPhase::MailboxAccepted
                                | DeliveryPhase::Drained
                        )
                    {
                        return Err(format!(
                            "message {message_id} cannot settle from {:?}",
                            entry.phase
                        ));
                    }
                    if let Some(turn_id) = turn_id
                        && entry.turn_id.as_deref() != Some(turn_id)
                    {
                        return Err(format!(
                            "message {message_id} settlement turn identity is stale"
                        ));
                    }
                    entry.outcome = Some(*outcome);
                    entry.drained = drained.unwrap_or(entry.drained);
                    entry.reason = reason.clone();
                    entry.turn_settled_at = Some(*settled_at);
                    entry.reply_message_id = reply_message_id.clone();
                    entry.next_attempt_at = *next_attempt_at;
                    if *retryable {
                        if next_attempt_at.is_none() {
                            return Err(format!(
                                "retryable message {message_id} has no next attempt time"
                            ));
                        }
                        entry.phase = DeliveryPhase::Deferred;
                        entry.effect_started_at = None;
                        entry.mailbox_accepted_at = None;
                        entry.drained_at = None;
                        entry.turn_id = None;
                        return Ok(());
                    }
                    entry.phase = DeliveryPhase::TurnSettled;
                    entry.terminal = true;
                    entry.retained_bytes
                };
                if !self.frontier.iter().any(|id| id == message_id) {
                    return Err(format!(
                        "message {message_id} is missing from delivery frontier"
                    ));
                }
                self.frontier.retain(|id| id != message_id);
                self.terminal_retained_bytes =
                    self.terminal_retained_bytes.saturating_add(retained_bytes);
            }
        }
        Ok(())
    }

    /// Validate projection invariants and logical retention bounds.
    pub fn validate(&self, config: DeliveryLedgerConfig) -> Result<()> {
        if let Some(error) = &self.invalid {
            return Err(ReactError::Other(error.clone()));
        }
        if self.entries.len() != self.order.len() {
            return Err(ReactError::Other(
                "delivery order and entry counts differ".to_string(),
            ));
        }
        let mut ordered = HashSet::new();
        for message_id in &self.order {
            if !ordered.insert(message_id) {
                return Err(ReactError::Other(format!(
                    "delivery order duplicates {message_id}"
                )));
            }
            let entry = self.entries.get(message_id).ok_or_else(|| {
                ReactError::Other(format!("delivery order references unknown {message_id}"))
            })?;
            if entry.message_id != *message_id {
                return Err(ReactError::Other(format!(
                    "delivery order identity disagrees for {message_id}"
                )));
            }
            entry.route.validate()?;
            validate_record_state(entry)?;
        }
        if ordered.len() != self.entries.len() {
            return Err(ReactError::Other(
                "delivery entries contain an id absent from order".to_string(),
            ));
        }

        let mut seen = HashSet::new();
        for message_id in &self.frontier {
            if !seen.insert(message_id) {
                return Err(ReactError::Other(format!(
                    "delivery frontier duplicates {message_id}"
                )));
            }
            let entry = self.entries.get(message_id).ok_or_else(|| {
                ReactError::Other(format!("delivery frontier references unknown {message_id}"))
            })?;
            if entry.terminal {
                return Err(ReactError::Other(format!(
                    "terminal delivery {message_id} remains in frontier"
                )));
            }
        }
        let expected_frontier = self
            .order
            .iter()
            .filter(|message_id| {
                self.entries
                    .get(*message_id)
                    .is_some_and(|entry| !entry.terminal)
            })
            .collect::<Vec<_>>();
        if expected_frontier != self.frontier.iter().collect::<Vec<_>>() {
            return Err(ReactError::Other(
                "delivery frontier order does not match non-terminal order".to_string(),
            ));
        }
        let expected_bytes = self
            .entries
            .values()
            .filter(|entry| entry.terminal)
            .map(|entry| entry.retained_bytes)
            .fold(0_usize, usize::saturating_add);
        if expected_bytes != self.terminal_retained_bytes {
            return Err(ReactError::Other(
                "delivery terminal byte accounting diverged".to_string(),
            ));
        }
        let terminal_count = self.entries.values().filter(|entry| entry.terminal).count();
        if terminal_count > config.terminal_retention
            || self.terminal_retained_bytes > config.terminal_retention_bytes
        {
            return Err(ReactError::Other(
                "delivery terminal retention exceeds configured bounds".to_string(),
            ));
        }
        Ok(())
    }

    /// Return the current FIFO frontier in order.
    pub fn frontier(&self) -> impl Iterator<Item = &DeliveryRecord<Route, Payload>> {
        self.frontier.iter().filter_map(|id| self.entries.get(id))
    }

    /// Return an exact record if its identity is retained.
    pub fn record(&self, message_id: &str) -> Option<&DeliveryRecord<Route, Payload>> {
        self.entries.get(message_id)
    }

    /// Return all retained records in FIFO order.
    pub fn records(&self) -> impl Iterator<Item = &DeliveryRecord<Route, Payload>> {
        self.order.iter().filter_map(|id| self.entries.get(id))
    }
}

fn validate_record_state<Route, Payload>(entry: &DeliveryRecord<Route, Payload>) -> Result<()>
where
    Route: DeliveryRoute,
    Payload: DeliveryPayload,
{
    let invalid = |detail: &str| {
        ReactError::Other(format!(
            "delivery record {} is invalid: {detail}",
            entry.message_id
        ))
    };
    let has_claim = entry.attempt_id.is_some() && entry.claimed_at.is_some();
    if entry.attempt_id.is_some() != entry.claimed_at.is_some() {
        return Err(invalid("attempt identity and claimed_at must be paired"));
    }
    if entry.attempt_id.as_deref().is_some_and(str::is_empty) {
        return Err(invalid("attempt identity is empty"));
    }
    if entry.phase != DeliveryPhase::Persisted && !has_claim {
        return Err(invalid("non-persisted phase has no claim identity"));
    }
    if entry.phase == DeliveryPhase::Persisted && entry.attempt != 0 {
        return Err(invalid("persisted phase has a non-zero attempt"));
    }
    if entry.phase != DeliveryPhase::Persisted && entry.attempt == 0 {
        return Err(invalid("active phase has a zero attempt"));
    }

    match entry.phase {
        DeliveryPhase::Persisted => {
            if entry.terminal
                || entry.outcome.is_some()
                || entry.drained
                || entry.reason.is_some()
                || entry.next_attempt_at.is_some()
                || entry.effect_started_at.is_some()
                || entry.mailbox_accepted_at.is_some()
                || entry.drained_at.is_some()
                || entry.turn_settled_at.is_some()
                || entry.turn_id.is_some()
                || entry.reply_message_id.is_some()
            {
                return Err(invalid("persisted phase contains lifecycle state"));
            }
        }
        DeliveryPhase::Claimed => {
            if entry.terminal
                || entry.outcome.is_some()
                || entry.drained
                || entry.reason.is_some()
                || entry.next_attempt_at.is_some()
                || entry.effect_started_at.is_some()
                || entry.mailbox_accepted_at.is_some()
                || entry.drained_at.is_some()
                || entry.turn_settled_at.is_some()
                || entry.turn_id.is_some()
                || entry.reply_message_id.is_some()
            {
                return Err(invalid("claimed phase contains a later lifecycle state"));
            }
        }
        DeliveryPhase::EffectStarted => {
            if entry.terminal
                || entry.outcome.is_some()
                || entry.drained
                || entry.reason.is_some()
                || entry.next_attempt_at.is_some()
                || entry.effect_started_at.is_none()
                || entry.mailbox_accepted_at.is_some()
                || entry.drained_at.is_some()
                || entry.turn_settled_at.is_some()
                || entry.turn_id.as_deref().is_none_or(str::is_empty)
                || entry.reply_message_id.is_some()
            {
                return Err(invalid(
                    "effect-started phase has inconsistent lifecycle state",
                ));
            }
        }
        DeliveryPhase::MailboxAccepted => {
            if entry.terminal
                || entry.outcome.is_some()
                || entry.drained
                || entry.reason.is_some()
                || entry.next_attempt_at.is_some()
                || entry.effect_started_at.is_none()
                || entry.mailbox_accepted_at.is_none()
                || entry.drained_at.is_some()
                || entry.turn_settled_at.is_some()
                || entry.turn_id.as_deref().is_none_or(str::is_empty)
                || entry.reply_message_id.is_some()
            {
                return Err(invalid(
                    "mailbox-accepted phase has inconsistent lifecycle state",
                ));
            }
        }
        DeliveryPhase::Drained => {
            if entry.terminal
                || entry.outcome.is_some()
                || !entry.drained
                || entry.reason.is_some()
                || entry.next_attempt_at.is_some()
                || entry.effect_started_at.is_none()
                || entry.mailbox_accepted_at.is_none()
                || entry.drained_at.is_none()
                || entry.turn_settled_at.is_some()
                || entry.turn_id.as_deref().is_none_or(str::is_empty)
                || entry.reply_message_id.is_some()
            {
                return Err(invalid("drained phase has inconsistent lifecycle state"));
            }
        }
        DeliveryPhase::Deferred => {
            if entry.terminal
                || entry.next_attempt_at.is_none()
                || entry.effect_started_at.is_some()
                || entry.mailbox_accepted_at.is_some()
                || entry.drained_at.is_some()
                || entry.turn_id.is_some()
            {
                return Err(invalid("deferred phase has inconsistent retry state"));
            }
        }
        DeliveryPhase::TurnSettled => {
            if !entry.terminal
                || entry.outcome.is_none()
                || entry.turn_settled_at.is_none()
                || entry.next_attempt_at.is_some()
            {
                return Err(invalid("settled phase has inconsistent terminal state"));
            }
        }
    }
    if entry.phase == DeliveryPhase::TurnSettled && entry.terminal != (entry.outcome.is_some()) {
        return Err(invalid("terminal flag and outcome disagree"));
    }
    Ok(())
}

/// Generic journal-backed delivery ledger.
///
/// # Example
///
/// A framework consumer keeps its domain route and payload types throughout
/// the lifecycle. The payload only needs `PartialEq`, so ordinary values such
/// as floating-point fields remain usable.
///
/// ```
/// use echo_state::delivery::{
///     DeliveryEnvelope, DeliveryLedger, DeliveryLedgerConfig, DeliveryLedgerProjection,
///     DeliveryOutcome, DeliveryRoute, DeliverySettlement, DeliveryEvent,
/// };
/// use echo_state::journal::{CheckpointStore, MemoryCheckpointStore, MemoryEventJournal};
/// use echo_core::error::{ReactError, Result};
/// use serde::{Deserialize, Serialize};
/// use std::sync::Arc;
///
/// #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
/// struct Route(String);
///
/// impl DeliveryRoute for Route {
///     fn validate(&self) -> Result<()> {
///         if self.0.trim().is_empty() {
///             return Err(ReactError::Other("route is empty".to_string()));
///         }
///         Ok(())
///     }
/// }
///
/// #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
/// struct Payload {
///     text: String,
///     score: f64,
/// }
///
/// # fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
/// type Event = DeliveryEvent<Route, Payload>;
/// type Journal = MemoryEventJournal<Event>;
/// type Projection = DeliveryLedgerProjection<Route, Payload>;
/// type Ledger = DeliveryLedger<Journal, Route, Payload>;
///
/// let journal = Arc::new(Journal::new());
/// let checkpoints: Arc<dyn CheckpointStore<Projection>> =
///     Arc::new(MemoryCheckpointStore::new());
/// let ledger = Ledger::new(
///     journal,
///     checkpoints,
///     DeliveryLedgerConfig::default(),
///     16,
/// );
/// ledger.enqueue(DeliveryEnvelope::new(
///     "message-1",
///     Route("conversation-1".to_string()),
///     Payload { text: "hello".to_string(), score: 0.95 },
/// ))?;
/// let claim = ledger
///     .claim_next()?
///     .ok_or_else(|| ReactError::Other("delivery frontier is empty".to_string()))?;
/// ledger.begin_effect(&claim, "turn-1")?;
/// ledger.accept_mailbox(&claim, "turn-1")?;
/// ledger.mark_drained(&claim, "turn-1")?;
/// ledger.settle(
///     &claim,
///     DeliverySettlement::terminal(
///         Some("turn-1".to_string()),
///         DeliveryOutcome::Completed,
///         Some(true),
///         None,
///         None,
///     ),
/// )?;
/// assert!(ledger.with_projection(|projection| projection.frontier().next().is_none()));
/// # Ok(())
/// # }
/// ```
pub struct DeliveryLedger<J, Route = String, Payload = Value> {
    reducer: CheckpointedReducer<J, DeliveryLedgerProjection<Route, Payload>>,
    journal: Arc<J>,
    config: DeliveryLedgerConfig,
    operation: std::sync::Mutex<()>,
}

/// Errors returned by a delivery ledger before or after journal commit.
#[derive(Debug)]
pub enum DeliveryLedgerError<Route = String, Payload = Value> {
    /// The event violates the current projection and was not persisted.
    InvalidEvent {
        event: Box<DeliveryEvent<Route, Payload>>,
        error: String,
    },
    /// The prepared batch violates the current projection and was not persisted.
    InvalidBatch {
        batch: Box<PreparedJournalBatch<DeliveryEvent<Route, Payload>>>,
        error: String,
    },
    /// The underlying journal/checkpoint authority rejected the append.
    Apply(Box<CheckpointedApplyError<DeliveryEvent<Route, Payload>>>),
    /// A committed receipt did not satisfy projection invariants.
    CommittedInvariant { batch_id: String, error: String },
}

impl<Route, Payload> fmt::Display for DeliveryLedgerError<Route, Payload>
where
    Route: DeliveryRoute,
    Payload: DeliveryPayload,
{
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEvent { error, .. } => {
                write!(formatter, "invalid delivery event: {error}")
            }
            Self::InvalidBatch { batch, error } => {
                write!(
                    formatter,
                    "invalid delivery batch {}: {error}",
                    batch.batch_id()
                )
            }
            Self::Apply(error) => error.fmt(formatter),
            Self::CommittedInvariant { batch_id, error } => {
                write!(
                    formatter,
                    "committed delivery batch {batch_id} violated invariant: {error}"
                )
            }
        }
    }
}

impl<Route, Payload> std::error::Error for DeliveryLedgerError<Route, Payload>
where
    Route: DeliveryRoute,
    Payload: DeliveryPayload,
{
}

impl<Route, Payload> From<CheckpointedApplyError<DeliveryEvent<Route, Payload>>>
    for DeliveryLedgerError<Route, Payload>
{
    fn from(error: CheckpointedApplyError<DeliveryEvent<Route, Payload>>) -> Self {
        Self::Apply(Box::new(error))
    }
}

impl<J, Route, Payload> fmt::Debug for DeliveryLedger<J, Route, Payload> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeliveryLedger")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl<J, Route, Payload> DeliveryLedger<J, Route, Payload>
where
    Route: DeliveryRoute,
    Payload: DeliveryPayload,
    J: EventJournal<DeliveryEvent<Route, Payload>>,
{
    /// Create a ledger over an existing framework journal and checkpoint store.
    pub fn new(
        journal: Arc<J>,
        checkpoints: Arc<dyn CheckpointStore<DeliveryLedgerProjection<Route, Payload>>>,
        config: DeliveryLedgerConfig,
        checkpoint_every: u64,
    ) -> Self {
        Self {
            reducer: CheckpointedReducer::new(Arc::clone(&journal), checkpoints, checkpoint_every),
            journal,
            config,
            operation: std::sync::Mutex::new(()),
        }
    }

    /// Recover the projection from its checkpoint and journal tail.
    pub fn recover(&self) -> Result<RecoveryReceipt> {
        let _operation = self
            .operation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let receipt = self.reducer.recover()?;
        self.reducer
            .with_state_mut(|projection| projection.enforce_retention(self.config));
        self.validate()?;
        Ok(receipt)
    }

    /// Enqueue one typed envelope at the current time.
    pub fn enqueue(
        &self,
        envelope: DeliveryEnvelope<Route, Payload>,
    ) -> std::result::Result<ApplyReceipt, DeliveryLedgerError<Route, Payload>> {
        self.apply(self.prepare_enqueue(envelope)?)
    }

    /// Build and preflight an enqueue event without physically committing it.
    pub fn prepare_enqueue(
        &self,
        envelope: DeliveryEnvelope<Route, Payload>,
    ) -> std::result::Result<DeliveryEvent<Route, Payload>, DeliveryLedgerError<Route, Payload>>
    {
        self.prepare_event(DeliveryEvent::Persisted {
            envelope,
            persisted_at: Utc::now(),
        })
    }

    /// Claim the next eligible FIFO delivery and assign its attempt identity.
    pub fn claim_next(
        &self,
    ) -> std::result::Result<
        Option<DeliveryClaim<Route, Payload>>,
        DeliveryLedgerError<Route, Payload>,
    > {
        let Some(draft) = self.prepare_claim_next()? else {
            return Ok(None);
        };
        self.apply(draft.event)?;
        Ok(Some(draft.claim))
    }

    /// Claim the earliest eligible delivery after any predecessors whose
    /// effects have already started.
    ///
    /// This preserves FIFO effect admission while allowing independent effects
    /// to settle concurrently. Consumers that require exactly one in-flight
    /// delivery should continue using [`Self::claim_next`].
    pub fn claim_next_available(
        &self,
    ) -> std::result::Result<
        Option<DeliveryClaim<Route, Payload>>,
        DeliveryLedgerError<Route, Payload>,
    > {
        let Some(draft) = self.prepare_claim_next_available()? else {
            return Ok(None);
        };
        self.apply(draft.event)?;
        Ok(Some(draft.claim))
    }

    /// Prepare the earliest concurrently admissible FIFO claim.
    pub fn prepare_claim_next_available(
        &self,
    ) -> std::result::Result<
        Option<DeliveryClaimDraft<Route, Payload>>,
        DeliveryLedgerError<Route, Payload>,
    > {
        let candidate = self.with_projection(|projection| {
            projection
                .frontier()
                // Only the first unstarted record can be admitted. A deferred
                // predecessor still owns the FIFO frontier until it is due.
                .find(|candidate| candidate.effect_started_at.is_none())
                .filter(|candidate| claim_is_eligible(candidate))
                .cloned()
        });
        let Some(candidate) = candidate else {
            return Ok(None);
        };
        self.prepare_claim(candidate)
    }

    /// Select and preflight the next eligible FIFO claim without committing it.
    pub fn prepare_claim_next(
        &self,
    ) -> std::result::Result<
        Option<DeliveryClaimDraft<Route, Payload>>,
        DeliveryLedgerError<Route, Payload>,
    > {
        let candidate = self.with_projection(|projection| projection.frontier().next().cloned());
        let Some(candidate) = candidate else {
            return Ok(None);
        };
        if !claim_is_eligible(&candidate) {
            return Ok(None);
        }
        self.prepare_claim(candidate)
    }

    fn prepare_claim(
        &self,
        candidate: DeliveryRecord<Route, Payload>,
    ) -> std::result::Result<
        Option<DeliveryClaimDraft<Route, Payload>>,
        DeliveryLedgerError<Route, Payload>,
    > {
        let attempt = candidate.attempt.saturating_add(1);
        let attempt_id = uuid::Uuid::new_v4().to_string();
        let claimed_at = Utc::now();
        let event = self.prepare_event(DeliveryEvent::Claimed {
            message_id: candidate.message_id.clone(),
            attempt_id: attempt_id.clone(),
            attempt,
            claimed_at,
        })?;
        Ok(Some(DeliveryClaimDraft {
            claim: DeliveryClaim {
                payload: candidate.payload,
                message_id: candidate.message_id,
                route: candidate.route,
                attempt_id,
                attempt,
                claimed_at,
            },
            event,
        }))
    }

    /// Record that the claimed effect has started for a concrete turn.
    pub fn begin_effect(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        turn_id: impl Into<String>,
    ) -> std::result::Result<ApplyReceipt, DeliveryLedgerError<Route, Payload>> {
        self.apply(self.prepare_begin_effect(claim, turn_id)?)
    }

    /// Build and preflight an effect-start event for one exact claim.
    pub fn prepare_begin_effect(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        turn_id: impl Into<String>,
    ) -> std::result::Result<DeliveryEvent<Route, Payload>, DeliveryLedgerError<Route, Payload>>
    {
        self.prepare_transition(claim, DeliveryTransition::effect_started(turn_id))
    }

    /// Record that the effect's input was accepted by the mailbox.
    pub fn accept_mailbox(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        turn_id: impl Into<String>,
    ) -> std::result::Result<ApplyReceipt, DeliveryLedgerError<Route, Payload>> {
        self.apply(self.prepare_accept_mailbox(claim, turn_id)?)
    }

    /// Build and preflight a mailbox-accepted event for one exact claim.
    pub fn prepare_accept_mailbox(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        turn_id: impl Into<String>,
    ) -> std::result::Result<DeliveryEvent<Route, Payload>, DeliveryLedgerError<Route, Payload>>
    {
        self.prepare_transition(claim, DeliveryTransition::mailbox_accepted(turn_id))
    }

    /// Record that the effect's input was consumed by the context.
    pub fn mark_drained(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        turn_id: impl Into<String>,
    ) -> std::result::Result<ApplyReceipt, DeliveryLedgerError<Route, Payload>> {
        self.apply(self.prepare_mark_drained(claim, turn_id)?)
    }

    /// Build and preflight a drained event for one exact claim.
    pub fn prepare_mark_drained(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        turn_id: impl Into<String>,
    ) -> std::result::Result<DeliveryEvent<Route, Payload>, DeliveryLedgerError<Route, Payload>>
    {
        self.prepare_transition(claim, DeliveryTransition::drained(turn_id))
    }

    /// Defer an unaccepted effect until the supplied retry time.
    pub fn defer(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        reason: impl Into<String>,
        next_attempt_at: DateTime<Utc>,
    ) -> std::result::Result<ApplyReceipt, DeliveryLedgerError<Route, Payload>> {
        self.apply(self.prepare_defer(claim, reason, next_attempt_at)?)
    }

    /// Build and preflight a deferred event for one exact claim.
    pub fn prepare_defer(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        reason: impl Into<String>,
        next_attempt_at: DateTime<Utc>,
    ) -> std::result::Result<DeliveryEvent<Route, Payload>, DeliveryLedgerError<Route, Payload>>
    {
        self.prepare_transition(claim, DeliveryTransition::deferred(reason, next_attempt_at))
    }

    /// Settle one claimed delivery, optionally requeueing it for retry.
    pub fn settle(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        settlement: DeliverySettlement,
    ) -> std::result::Result<ApplyReceipt, DeliveryLedgerError<Route, Payload>> {
        self.apply(self.prepare_settle(claim, settlement)?)
    }

    /// Build and preflight terminal facts for one exact claim.
    pub fn prepare_settle(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        settlement: DeliverySettlement,
    ) -> std::result::Result<DeliveryEvent<Route, Payload>, DeliveryLedgerError<Route, Payload>>
    {
        self.prepare_transition(claim, DeliveryTransition::settled(settlement))
    }

    /// Apply one lifecycle transition through the journal authority.
    pub fn transition(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        transition: DeliveryTransition,
    ) -> std::result::Result<ApplyReceipt, DeliveryLedgerError<Route, Payload>> {
        self.apply(self.prepare_transition(claim, transition)?)
    }

    /// Build and preflight any lifecycle transition for one exact claim.
    pub fn prepare_transition(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        transition: DeliveryTransition,
    ) -> std::result::Result<DeliveryEvent<Route, Payload>, DeliveryLedgerError<Route, Payload>>
    {
        let event = match transition {
            DeliveryTransition::EffectStarted { turn_id } => DeliveryEvent::EffectStarted {
                replacement_payload: None,
                message_id: claim.message_id.clone(),
                attempt_id: claim.attempt_id.clone(),
                turn_id,
                started_at: Utc::now(),
            },
            DeliveryTransition::MailboxAccepted { turn_id } => DeliveryEvent::MailboxAccepted {
                message_id: claim.message_id.clone(),
                attempt_id: claim.attempt_id.clone(),
                turn_id,
                accepted_at: Utc::now(),
            },
            DeliveryTransition::Drained { turn_id } => DeliveryEvent::Drained {
                message_id: claim.message_id.clone(),
                attempt_id: claim.attempt_id.clone(),
                turn_id,
                drained_at: Utc::now(),
            },
            DeliveryTransition::Deferred {
                reason,
                next_attempt_at,
            } => DeliveryEvent::Deferred {
                message_id: claim.message_id.clone(),
                attempt_id: claim.attempt_id.clone(),
                reason,
                deferred_at: Utc::now(),
                next_attempt_at,
            },
            DeliveryTransition::Settled { settlement } => DeliveryEvent::TurnSettled {
                message_id: claim.message_id.clone(),
                attempt_id: claim.attempt_id.clone(),
                turn_id: settlement.turn_id,
                outcome: settlement.outcome,
                drained: settlement.drained,
                reason: settlement.reason,
                retryable: settlement.retryable,
                next_attempt_at: settlement.next_attempt_at,
                reply_message_id: settlement.reply_message_id,
                settled_at: Utc::now(),
            },
        };
        self.prepare_event(event)
    }

    fn prepare_event(
        &self,
        event: DeliveryEvent<Route, Payload>,
    ) -> std::result::Result<DeliveryEvent<Route, Payload>, DeliveryLedgerError<Route, Payload>>
    {
        let mut candidate = self.with_projection(Clone::clone);
        candidate.apply(&event);
        candidate.enforce_retention(self.config);
        candidate
            .validate(self.config)
            .map_err(|error| DeliveryLedgerError::InvalidEvent {
                event: Box::new(event.clone()),
                error: error.to_string(),
            })?;
        Ok(event)
    }

    /// Apply one lifecycle event through the journal authority.
    pub fn apply(
        &self,
        event: DeliveryEvent<Route, Payload>,
    ) -> std::result::Result<ApplyReceipt, DeliveryLedgerError<Route, Payload>> {
        let batch = PreparedJournalBatch::new(vec![event]).map_err(|error| {
            DeliveryLedgerError::Apply(Box::new(CheckpointedApplyError::Prepare(error)))
        })?;
        let receipt = self.apply_prepared(batch)?;
        let sequence = receipt.first_sequence;
        if receipt.record_count != 1 || receipt.last_sequence != sequence {
            return Err(DeliveryLedgerError::CommittedInvariant {
                batch_id: receipt.batch_id,
                error: "single delivery event produced a non-single receipt".to_string(),
            });
        }
        Ok(ApplyReceipt {
            batch_id: receipt.batch_id,
            sequence,
            journal: receipt.journal,
            commit: receipt.commit,
            checkpoint: receipt.checkpoint,
        })
    }

    /// Apply a prevalidated batch while retaining its stable identity for
    /// retry and reconciliation by the caller.
    pub fn apply_prepared(
        &self,
        batch: PreparedJournalBatch<DeliveryEvent<Route, Payload>>,
    ) -> std::result::Result<ApplyBatchReceipt, DeliveryLedgerError<Route, Payload>> {
        self.apply_prepared_with(batch, |batch| self.journal.append_batch(batch))
    }

    /// Apply a prepared batch using a caller-owned physical commit authority.
    ///
    /// The callback may provide custom retry, reopen, or durability handling,
    /// but it must return the framework journal receipt for the exact prepared
    /// identity. Projection preflight, folding, checkpointing, retention, and
    /// post-commit validation remain owned by this ledger.
    pub fn apply_prepared_with<F>(
        &self,
        batch: PreparedJournalBatch<DeliveryEvent<Route, Payload>>,
        append: F,
    ) -> std::result::Result<ApplyBatchReceipt, DeliveryLedgerError<Route, Payload>>
    where
        F: FnOnce(
            PreparedJournalBatch<DeliveryEvent<Route, Payload>>,
        ) -> JournalBatchAppendResult<DeliveryEvent<Route, Payload>>,
    {
        let _operation = self
            .operation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let preflight = self.reducer.with_state(|projection| {
            let mut candidate = projection.clone();
            for event in batch.events() {
                candidate.apply(event.as_ref());
            }
            candidate.enforce_retention(self.config);
            candidate.validate(self.config)
        });
        if let Err(error) = preflight {
            return Err(DeliveryLedgerError::InvalidBatch {
                batch: Box::new(batch),
                error: error.to_string(),
            });
        }
        let expected = batch.clone();
        let appended = append(batch).map_err(|error| {
            DeliveryLedgerError::Apply(Box::new(CheckpointedApplyError::Journal(error)))
        })?;
        if !expected.matches_receipt(&appended).map_err(|error| {
            DeliveryLedgerError::CommittedInvariant {
                batch_id: expected.batch_id().to_string(),
                error: error.to_string(),
            }
        })? {
            return Err(DeliveryLedgerError::CommittedInvariant {
                batch_id: expected.batch_id().to_string(),
                error: "physical journal receipt does not match the prepared delivery batch"
                    .to_string(),
            });
        }
        let receipt = self.reducer.apply_committed(&expected, appended)?;
        self.reducer
            .with_state_mut(|projection| projection.enforce_retention(self.config));
        if let Err(error) = self.validate() {
            return Err(DeliveryLedgerError::CommittedInvariant {
                batch_id: receipt.batch_id.clone(),
                error: error.to_string(),
            });
        }
        Ok(receipt)
    }

    /// Reconcile a prepared identity without writing or invoking durability.
    pub fn lookup_batch(
        &self,
        batch: &PreparedJournalBatch<DeliveryEvent<Route, Payload>>,
    ) -> Result<JournalBatchLookup<DeliveryEvent<Route, Payload>>> {
        self.journal.lookup_batch(batch)
    }

    /// Persist the current projected state so a caller can safely prune old
    /// physical journal segments after logical retention has been applied.
    pub fn checkpoint(&self) -> Result<()> {
        self.reducer.checkpoint()
    }

    /// Read the current projection without exposing reducer internals.
    pub fn with_projection<T>(
        &self,
        operation: impl FnOnce(&DeliveryLedgerProjection<Route, Payload>) -> T,
    ) -> T {
        self.reducer.with_state(operation)
    }

    /// Validate the current projection against configured retention bounds.
    pub fn validate(&self) -> Result<()> {
        self.reducer
            .with_state(|projection| projection.validate(self.config))
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Business delivery contract: current state plus conditional attempt lifecycle
// ───────────────────────────────────────────────────────────────────────────
//
// This is the product-neutral business contract the application injects. It is
// deliberately *not* the journal/replay projection: it exposes the current
// delivery row, the current attempt identity and a conditional attempt claim, so
// file, in-memory, SQL or remote implementations can satisfy it without knowing
// about paths, journals, retained floors or SQL transactions.
//
// `DeliveryLedger` (above) stays the journal-backed adapter for consumers that
// deliberately choose a replayable segmented-file history. Application hosts
// with a current-state authority (for example the Echo workspace database)
// inject a `DeliveryStore` instead and never construct a file ledger.

/// Result of admitting one envelope into a [`DeliveryStore`].
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryAdmission<Route = String, Payload = Value> {
    /// Current durable record for the envelope identity.
    pub record: DeliveryRecord<Route, Payload>,
    /// True when the identity was already admitted; the caller decides whether
    /// the retained content still matches its own idempotency rules.
    pub duplicate: bool,
}

/// Business-level failure of a [`DeliveryStore`].
///
/// The variants describe delivery facts only. Backend details (SQL errors,
/// transport failures, file errors) are preserved as text so the contract never
/// leaks a concrete database or file-system type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryStoreError {
    /// The supplied claim no longer owns the next fact of that delivery.
    ///
    /// A claim is stale when its attempt was superseded, when the exact attempt
    /// was already settled, or when the supplied turn identity is not the turn
    /// that attempt recorded. In all three cases the late fact must be dropped
    /// instead of rewritten into the current state.
    StaleClaim {
        message_id: String,
        attempt_id: String,
    },
    /// The identity exists with different content; the caller must not overwrite it.
    IdentityConflict { message_id: String, detail: String },
    /// The identity is not retained by this store.
    UnknownDelivery { message_id: String },
    /// The requested transition is not legal from the current state.
    Invalid(String),
    /// The implementation could not reach or commit its authority.
    Backend(String),
}

impl DeliveryStoreError {
    /// Build an invalid-transition error with a human-readable reason.
    pub fn invalid(reason: impl Into<String>) -> Self {
        Self::Invalid(reason.into())
    }

    /// Build a backend error while preserving the original message.
    pub fn backend(error: impl fmt::Display) -> Self {
        Self::Backend(error.to_string())
    }
}

impl fmt::Display for DeliveryStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleClaim {
                message_id,
                attempt_id,
            } => write!(
                formatter,
                "delivery claim {attempt_id} is stale for message {message_id}"
            ),
            Self::IdentityConflict { message_id, detail } => write!(
                formatter,
                "delivery identity {message_id} conflicts with retained content: {detail}"
            ),
            Self::UnknownDelivery { message_id } => {
                write!(formatter, "delivery message {message_id} is unknown")
            }
            Self::Invalid(reason) => write!(formatter, "invalid delivery state change: {reason}"),
            Self::Backend(error) => write!(formatter, "delivery store backend failed: {error}"),
        }
    }
}

impl std::error::Error for DeliveryStoreError {}

/// Business contract for one durable delivery target.
///
/// A store is scoped to exactly one route (application target). All reads and
/// claims therefore describe that target only, and the host can inject one
/// store per inbox without teaching the framework about application addressing.
///
/// Contract guarantees every implementation must preserve:
///
/// - `enqueue` admits one identity once; a retained identity is reported as a
///   duplicate instead of being overwritten;
/// - `claim_next` assigns a fresh attempt identity with a conditional update, so
///   two concurrent claims cannot both succeed;
/// - `transition` only applies to the exact current attempt/claim, so a late
///   result cannot overwrite a later attempt;
/// - recovery reads current rows; nothing is replayed, and a started effect
///   whose external result is unknown stays unconfirmed and unretried.
pub trait DeliveryStore<Route = String, Payload = Value>: Send + Sync
where
    Route: DeliveryRoute,
    Payload: DeliveryPayload,
{
    /// Route this store is the authority for.
    fn route(&self) -> &Route;

    /// Admit one envelope identity at the given time.
    fn enqueue(
        &self,
        envelope: DeliveryEnvelope<Route, Payload>,
        at: DateTime<Utc>,
    ) -> std::result::Result<DeliveryAdmission<Route, Payload>, DeliveryStoreError>;

    /// Current record for one identity, if it is still retained.
    fn record(
        &self,
        message_id: &str,
    ) -> std::result::Result<Option<DeliveryRecord<Route, Payload>>, DeliveryStoreError>;

    /// Retained records for this target in admission (FIFO) order, oldest first.
    ///
    /// Retaining admission order keeps the delivery frontier stable across
    /// transitions: a later fact about an older delivery never reorders it
    /// behind one that was admitted afterwards.
    fn records(
        &self,
    ) -> std::result::Result<Vec<DeliveryRecord<Route, Payload>>, DeliveryStoreError>;

    /// Records that still own a pending (non-terminal) delivery, in claim order.
    ///
    /// A record stays here while its delivery is unsettled, including an
    /// attempt whose effect already started: that is the fact a recovering host
    /// must reconcile before claiming anything newer.
    fn pending(
        &self,
    ) -> std::result::Result<Vec<DeliveryRecord<Route, Payload>>, DeliveryStoreError>;

    /// Claim the next eligible delivery, or `None` while the head is in flight,
    /// terminal or not yet due.
    fn claim_next(
        &self,
        at: DateTime<Utc>,
    ) -> std::result::Result<Option<DeliveryClaim<Route, Payload>>, DeliveryStoreError>;

    /// Apply one lifecycle transition to an exact claim.
    fn transition(
        &self,
        claim: &DeliveryClaim<Route, Payload>,
        transition: DeliveryTransition,
        at: DateTime<Utc>,
    ) -> std::result::Result<DeliveryRecord<Route, Payload>, DeliveryStoreError>;

    /// Exact non-terminal attempt whose effect already started, if any.
    fn in_flight(
        &self,
    ) -> std::result::Result<Option<DeliveryInFlight<Route, Payload>>, DeliveryStoreError>;

    /// Earliest retry deadline owned by the shipment at the head of the queue.
    fn next_attempt_at(&self) -> std::result::Result<Option<DateTime<Utc>>, DeliveryStoreError>;

    /// Monotonic per-target commit cursor used by bounded waits.
    fn cursor(&self) -> std::result::Result<u64, DeliveryStoreError>;

    /// Remove every retained record of this target (target retirement).
    fn purge(&self) -> std::result::Result<(), DeliveryStoreError>;
}

#[cfg(feature = "sqlite")]
/// Decode the stable phase spelling used by stores and receipts.
fn delivery_phase_from_str(value: &str) -> std::result::Result<DeliveryPhase, String> {
    match value {
        "persisted" => Ok(DeliveryPhase::Persisted),
        "claimed" => Ok(DeliveryPhase::Claimed),
        "effect_started" => Ok(DeliveryPhase::EffectStarted),
        "mailbox_accepted" => Ok(DeliveryPhase::MailboxAccepted),
        "drained" => Ok(DeliveryPhase::Drained),
        "deferred" => Ok(DeliveryPhase::Deferred),
        "turn_settled" => Ok(DeliveryPhase::TurnSettled),
        other => Err(format!("unknown delivery phase '{other}'")),
    }
}

#[cfg(feature = "sqlite")]
/// Phase order used to pick the head of a target queue.
///
/// `claimed` sorts first because an attempt whose effect never started may be
/// re-claimed with a newer attempt (the original ledger behaved the same way);
/// started or drained attempts sort before new work so one target never starts a
/// second external effect while an earlier one is unconfirmed.
fn delivery_phase_rank(phase: &str) -> u8 {
    match phase {
        "claimed" => 0,
        "deferred" => 1,
        "drained" => 2,
        "effect_started" => 3,
        "mailbox_accepted" => 4,
        "persisted" => 5,
        "turn_settled" => 6,
        _ => 7,
    }
}

#[cfg(feature = "sqlite")]
/// Attempt-scoped lifecycle facts that stay next to the attempt identity.
#[derive(Debug, Clone, PartialEq)]
struct DeliveryAttemptState {
    turn_id: Option<String>,
    effect_started_at: Option<DateTime<Utc>>,
    mailbox_accepted_at: Option<DateTime<Utc>>,
    drained_at: Option<DateTime<Utc>>,
    deferred_at: Option<DateTime<Utc>>,
    settled_at: Option<DateTime<Utc>>,
    next_attempt_at: Option<DateTime<Utc>>,
    outcome: Option<DeliveryOutcome>,
    drained: bool,
    retryable: bool,
    reason: Option<String>,
    reply_message_id: Option<String>,
    /// Furthest phase this attempt reached; also the stored attempt status.
    status: DeliveryPhase,
}

#[cfg(feature = "sqlite")]
/// Apply one lifecycle transition to a current record.
///
/// The rules mirror [`DeliveryLedgerProjection`]'s checked reducer so a
/// current-state authority keeps the original lifecycle ordering, turn binding
/// and terminal facts. The caller has already verified that `claim` identifies
/// the record's current attempt, which is the only attempt this may mutate.
fn apply_store_transition<Route, Payload>(
    record: &DeliveryRecord<Route, Payload>,
    transition: &DeliveryTransition,
    attempt: &mut DeliveryAttemptState,
    at: DateTime<Utc>,
) -> std::result::Result<(), String>
where
    Route: DeliveryRoute,
    Payload: DeliveryPayload,
{
    let message_id = record.message_id.as_str();
    attempt.status = match transition {
        DeliveryTransition::EffectStarted { turn_id } => {
            if turn_id.trim().is_empty() {
                return Err(format!(
                    "effect for message {message_id} has no turn identity"
                ));
            }
            if record.phase != DeliveryPhase::Claimed || attempt.effect_started_at.is_some() {
                return Err(format!(
                    "message {message_id} cannot start an effect from {}",
                    record.phase.as_str()
                ));
            }
            attempt.turn_id = Some(turn_id.clone());
            attempt.effect_started_at = Some(at);
            DeliveryPhase::EffectStarted
        }
        DeliveryTransition::MailboxAccepted { turn_id } => {
            if record.phase != DeliveryPhase::EffectStarted
                || attempt.turn_id.as_deref() != Some(turn_id.as_str())
            {
                return Err(format!(
                    "message {message_id} mailbox acceptance is out of order"
                ));
            }
            attempt.mailbox_accepted_at = Some(at);
            DeliveryPhase::MailboxAccepted
        }
        DeliveryTransition::Drained { turn_id } => {
            if record.phase != DeliveryPhase::MailboxAccepted
                || attempt.turn_id.as_deref() != Some(turn_id.as_str())
            {
                return Err(format!("message {message_id} drain is out of order"));
            }
            attempt.drained_at = Some(at);
            attempt.drained = true;
            DeliveryPhase::Drained
        }
        DeliveryTransition::Deferred {
            reason,
            next_attempt_at,
        } => {
            if !matches!(
                record.phase,
                DeliveryPhase::Claimed | DeliveryPhase::EffectStarted
            ) || attempt.mailbox_accepted_at.is_some()
                || attempt.drained
            {
                return Err(format!(
                    "message {message_id} cannot defer from {}",
                    record.phase.as_str()
                ));
            }
            attempt.reason = Some(reason.clone());
            attempt.deferred_at = Some(at);
            attempt.effect_started_at = None;
            attempt.mailbox_accepted_at = None;
            attempt.drained_at = None;
            attempt.turn_id = None;
            attempt.next_attempt_at = Some(*next_attempt_at);
            attempt.retryable = true;
            DeliveryPhase::Deferred
        }
        DeliveryTransition::Settled { settlement } => {
            if record.terminal
                || !matches!(
                    record.phase,
                    DeliveryPhase::Claimed
                        | DeliveryPhase::EffectStarted
                        | DeliveryPhase::MailboxAccepted
                        | DeliveryPhase::Drained
                )
            {
                return Err(format!(
                    "message {message_id} cannot settle from {}",
                    record.phase.as_str()
                ));
            }
            if let Some(turn_id) = settlement.turn_id.as_deref()
                && attempt.turn_id.as_deref() != Some(turn_id)
            {
                return Err(format!(
                    "message {message_id} settlement turn identity is stale"
                ));
            }
            if settlement.retryable && settlement.next_attempt_at.is_none() {
                return Err(format!(
                    "retryable delivery {message_id} has no next attempt time"
                ));
            }
            attempt.outcome = Some(settlement.outcome);
            attempt.drained = settlement.drained.unwrap_or(attempt.drained);
            attempt.reason = settlement.reason.clone();
            attempt.reply_message_id = settlement.reply_message_id.clone();
            attempt.settled_at = Some(at);
            attempt.next_attempt_at = settlement.next_attempt_at;
            attempt.retryable = settlement.retryable;
            if settlement.retryable {
                attempt.effect_started_at = None;
                attempt.mailbox_accepted_at = None;
                attempt.drained_at = None;
                attempt.turn_id = None;
                DeliveryPhase::Deferred
            } else {
                DeliveryPhase::TurnSettled
            }
        }
    };
    Ok(())
}

#[cfg(feature = "sqlite")]
pub use sqlite_delivery::{
    DELIVERY_DDL, SqliteDeliveryStore, SqliteDeliveryTables, delivery_target_keys,
    ensure_delivery_schema, purge_delivery_target,
};

/// SQLite current-state backend for [`DeliveryStore`].
///
/// One store owns one route of one business scope: the application injects its
/// database owner, its business scope id and the route key, and every statement
/// stays inside `(scope_id, target_key)`. The contract therefore never exposes
/// SQL, transactions or paths to the delivery lifecycle, and a host can swap in
/// another implementation without touching the application driver.
#[cfg(feature = "sqlite")]
mod sqlite_delivery {
    use super::*;
    use crate::sqlite::{CODEC_JSON, SqliteDatabase, encode_sequence, get_content, put_json};
    use chrono::SecondsFormat;
    use rusqlite::{Connection, OptionalExtension, Transaction, params};

    /// Target DDL, copied column for column from the authoritative table design
    /// (`chapters/01-数据库表设计.md` → `### 投递与定时触发`).
    pub const DELIVERY_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_agent_delivery (
    scope_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    target_key TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    current_attempt_id TEXT,
    next_attempt_at TEXT,
    envelope_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, delivery_id)
);
CREATE INDEX IF NOT EXISTS idx_delivery_pending ON echo_agent_delivery(scope_id, status, next_attempt_at, delivery_id);
CREATE INDEX IF NOT EXISTS idx_delivery_target ON echo_agent_delivery(scope_id, target_key, status, delivery_id);

CREATE TABLE IF NOT EXISTS echo_agent_delivery_attempt (
    scope_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    attempt INTEGER NOT NULL CHECK (attempt > 0),
    status TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (scope_id, delivery_id, attempt_id),
    UNIQUE (scope_id, delivery_id, attempt),
    FOREIGN KEY (scope_id, delivery_id) REFERENCES echo_agent_delivery(scope_id, delivery_id) ON DELETE CASCADE
);
"#;

    use crate::sqlite::SqliteTableName;

    /// 一组投递义务和尝试表。独立消费者沿用默认布局。
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct SqliteDeliveryTables {
        pub obligation: SqliteTableName,
        pub attempt: SqliteTableName,
    }

    impl SqliteDeliveryTables {
        pub const DEFAULT: Self = Self::new("echo_agent_delivery", "echo_agent_delivery_attempt");

        pub const fn new(obligation: &'static str, attempt: &'static str) -> Self {
            Self {
                obligation: SqliteTableName::new(obligation),
                attempt: SqliteTableName::new(attempt),
            }
        }

        pub fn ddl(self) -> String {
            SqliteTableName::bind(
                DELIVERY_DDL,
                &[
                    ("echo_agent_delivery", self.obligation),
                    ("echo_agent_delivery_attempt", self.attempt),
                ],
            )
        }

        pub fn ensure(self, database: &SqliteDatabase) -> Result<()> {
            database.transaction_blocking(None, |connection| {
                connection.execute_batch(&self.ddl()).map_err(|error| {
                    ReactError::Other(format!("create delivery SQLite tables: {error}"))
                })
            })
        }
    }

    const DELIVERY_COLUMNS: &str = "delivery_id, status, revision, current_attempt_id, \
                                     next_attempt_at, envelope_content_id, updated_at";

    /// Immutable admission fact referenced by `envelope_content_id`.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StoredEnvelope<Route, Payload> {
        envelope: DeliveryEnvelope<Route, Payload>,
        persisted_at: DateTime<Utc>,
        /// Serialized envelope size, retained for the terminal retention bound.
        retained_bytes: u64,
    }

    /// Non-relational attempt detail referenced by `payload_content_id`.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StoredAttempt {
        attempt: u32,
        claimed_at: DateTime<Utc>,
        status: DeliveryPhase,
        #[serde(default)]
        turn_id: Option<String>,
        #[serde(default)]
        effect_started_at: Option<DateTime<Utc>>,
        #[serde(default)]
        mailbox_accepted_at: Option<DateTime<Utc>>,
        #[serde(default)]
        drained_at: Option<DateTime<Utc>>,
        #[serde(default)]
        deferred_at: Option<DateTime<Utc>>,
        #[serde(default)]
        settled_at: Option<DateTime<Utc>>,
        #[serde(default)]
        next_attempt_at: Option<DateTime<Utc>>,
        #[serde(default)]
        outcome: Option<DeliveryOutcome>,
        #[serde(default)]
        drained: bool,
        #[serde(default)]
        retryable: bool,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        reply_message_id: Option<String>,
    }

    impl StoredAttempt {
        fn state(&self) -> DeliveryAttemptState {
            DeliveryAttemptState {
                turn_id: self.turn_id.clone(),
                effect_started_at: self.effect_started_at,
                mailbox_accepted_at: self.mailbox_accepted_at,
                drained_at: self.drained_at,
                deferred_at: self.deferred_at,
                settled_at: self.settled_at,
                next_attempt_at: self.next_attempt_at,
                outcome: self.outcome,
                drained: self.drained,
                retryable: self.retryable,
                reason: self.reason.clone(),
                reply_message_id: self.reply_message_id.clone(),
                status: self.status,
            }
        }

        fn with_state(&self, state: DeliveryAttemptState) -> Self {
            Self {
                attempt: self.attempt,
                claimed_at: self.claimed_at,
                status: state.status,
                turn_id: state.turn_id,
                effect_started_at: state.effect_started_at,
                mailbox_accepted_at: state.mailbox_accepted_at,
                drained_at: state.drained_at,
                deferred_at: state.deferred_at,
                settled_at: state.settled_at,
                next_attempt_at: state.next_attempt_at,
                outcome: state.outcome,
                drained: state.drained,
                retryable: state.retryable,
                reason: state.reason,
                reply_message_id: state.reply_message_id,
            }
        }
    }

    struct DeliveryRow {
        delivery_id: String,
        status: String,
        revision: [u8; 8],
        current_attempt_id: Option<String>,
        next_attempt_at: Option<String>,
        envelope_content_id: String,
    }

    /// SQLite-backed [`DeliveryStore`] for one `(scope_id, target_key)` inbox.
    pub struct SqliteDeliveryStore<Route = String, Payload = Value> {
        tables: SqliteDeliveryTables,
        database: SqliteDatabase,
        scope_id: String,
        target_key: String,
        route: Route,
        retention: DeliveryLedgerConfig,
        _payload: std::marker::PhantomData<fn() -> Payload>,
    }

    impl<Route, Payload> SqliteDeliveryStore<Route, Payload>
    where
        Route: DeliveryRoute,
        Payload: DeliveryPayload,
    {
        /// Bind one injected database/scope to one delivery target.
        ///
        /// The caller supplies the business scope (`crate::state::
        /// business_schema::business_scope_id` in the application) and the stable
        /// route key used by the `target_key` index.
        pub fn new(
            database: SqliteDatabase,
            scope_id: impl Into<String>,
            route: Route,
            target_key: impl Into<String>,
        ) -> Self {
            Self {
                tables: SqliteDeliveryTables::DEFAULT,
                database,
                scope_id: scope_id.into(),
                target_key: target_key.into(),
                route,
                retention: DeliveryLedgerConfig::default(),
                _payload: std::marker::PhantomData,
            }
        }

        /// 与宿主创建该库时使用的投递表绑定。所有事务操作共用同一组表。
        pub fn with_tables(mut self, tables: SqliteDeliveryTables) -> Self {
            self.tables = tables;
            self
        }

        /// Override the retained terminal window.
        pub fn with_retention(mut self, retention: DeliveryLedgerConfig) -> Self {
            self.retention = retention;
            self
        }

        /// Business scope this store writes into.
        pub fn scope_id(&self) -> &str {
            &self.scope_id
        }

        /// Route key this store writes into.
        pub fn target_key(&self) -> &str {
            &self.target_key
        }

        fn validate_transaction_owner(
            &self,
            transaction: &Transaction<'_>,
        ) -> std::result::Result<(), DeliveryStoreError> {
            if !self.database.owns_transaction(transaction) {
                return Err(DeliveryStoreError::Invalid(
                    "delivery transaction belongs to another physical owner".into(),
                ));
            }
            Ok(())
        }

        /// Apply the existing delivery rules inside the caller's transaction.
        /// The caller must pass a transaction from this store's shared database owner.
        pub fn enqueue_in_transaction(
            &self,
            connection: &Transaction<'_>,
            envelope: DeliveryEnvelope<Route, Payload>,
            at: DateTime<Utc>,
        ) -> std::result::Result<DeliveryAdmission<Route, Payload>, DeliveryStoreError> {
            self.validate_transaction_owner(connection)?;
            envelope
                .validate()
                .map_err(|error| DeliveryStoreError::Invalid(error.to_string()))?;
            if envelope.route != self.route {
                return Err(DeliveryStoreError::IdentityConflict {
                    message_id: envelope.message_id,
                    detail: "envelope targets another route".to_string(),
                });
            }
            let message_id = envelope.message_id.clone();
            if let Some(row) = self.load_row(connection, &message_id)? {
                let record = self.build_record(connection, &row)?;
                return Ok(DeliveryAdmission {
                    record,
                    duplicate: true,
                });
            }
            let retained_bytes = u64::try_from(
                serde_json::to_vec(&envelope)
                    .map_err(|error| {
                        DeliveryStoreError::Invalid(format!(
                            "delivery envelope serialization failed: {error}"
                        ))
                    })?
                    .len(),
            )
            .unwrap_or(u64::MAX);
            let stored = StoredEnvelope {
                envelope,
                persisted_at: at,
                retained_bytes,
            };
            let content_id = put_json(connection, CODEC_JSON, &stored)
                .map_err(|error| store_error("store delivery envelope", error))?;
            let (stamp, revision) = next_cursor(
                self.tables,
                connection,
                &self.scope_id,
                &self.target_key,
                at,
            )?;
            connection
                .execute(
                    &format!(
                        "INSERT INTO {}
                        (scope_id, delivery_id, target_key, status, revision,
                         current_attempt_id, next_attempt_at, envelope_content_id, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, ?7)",
                        self.tables.obligation
                    ),
                    params![
                        self.scope_id,
                        message_id,
                        self.target_key,
                        DeliveryPhase::Persisted.as_str(),
                        revision.as_slice(),
                        content_id,
                        stamp
                    ],
                )
                .map_err(|error| store_error("insert delivery", error))?;
            self.enforce_retention(connection)?;
            let row = self.load_row(connection, &message_id)?.ok_or_else(|| {
                DeliveryStoreError::Backend(format!(
                    "delivery {message_id} disappeared after admission"
                ))
            })?;
            let record = self.build_record(connection, &row)?;
            Ok(DeliveryAdmission {
                record,
                duplicate: false,
            })
        }

        /// Apply the existing delivery rules inside the caller's transaction.
        /// The caller must pass a transaction from this store's shared database owner.
        pub fn record_in_transaction(
            &self,
            transaction: &Transaction<'_>,
            message_id: &str,
        ) -> std::result::Result<Option<DeliveryRecord<Route, Payload>>, DeliveryStoreError>
        {
            self.validate_transaction_owner(transaction)?;
            self.load_row(transaction, message_id)?
                .map(|row| self.build_record(transaction, &row))
                .transpose()
        }

        pub fn claim_next_in_transaction(
            &self,
            connection: &Transaction<'_>,
            at: DateTime<Utc>,
        ) -> std::result::Result<Option<DeliveryClaim<Route, Payload>>, DeliveryStoreError>
        {
            self.validate_transaction_owner(connection)?;
            let Some(head) = self.head_row(connection)? else {
                return Ok(None);
            };
            let head_record = self.build_record(connection, &head)?;
            if !matches!(
                head_record.phase,
                DeliveryPhase::Persisted | DeliveryPhase::Deferred | DeliveryPhase::Claimed
            ) {
                return Ok(None);
            }
            if let Some(deadline) = head_record.next_attempt_at
                && deadline > at
            {
                return Ok(None);
            }
            let attempt = self.attempt_count(connection, &head.delivery_id)?;
            let attempt_id = uuid::Uuid::new_v4().to_string();
            let drafted = StoredAttempt {
                attempt,
                claimed_at: at,
                status: DeliveryPhase::Claimed,
                turn_id: None,
                effect_started_at: None,
                mailbox_accepted_at: None,
                drained_at: None,
                deferred_at: None,
                settled_at: None,
                next_attempt_at: None,
                outcome: None,
                drained: false,
                retryable: false,
                reason: None,
                reply_message_id: None,
            };
            let claimed = self.cas_update(
                connection,
                &head,
                DeliveryPhase::Claimed,
                Some(&attempt_id),
                None,
                at,
            )?;
            if !claimed {
                // Another writer owns the row now. No attempt row was
                // written, so the conditional update is the entire claim.
                return Ok(None);
            }
            self.write_attempt(connection, &head.delivery_id, &attempt_id, &drafted)?;
            Ok(Some(DeliveryClaim {
                payload: head_record.payload,
                message_id: head_record.message_id,
                route: head_record.route,
                attempt_id,
                attempt,
                claimed_at: at,
            }))
        }

        /// Apply the existing delivery rules inside the caller's transaction.
        /// The caller must pass a transaction from this store's shared database owner.
        pub fn transition_in_transaction(
            &self,
            connection: &Transaction<'_>,
            claim: &DeliveryClaim<Route, Payload>,
            transition: DeliveryTransition,
            at: DateTime<Utc>,
        ) -> std::result::Result<DeliveryRecord<Route, Payload>, DeliveryStoreError> {
            self.validate_transaction_owner(connection)?;
            let row = self
                .load_row(connection, &claim.message_id)?
                .ok_or_else(|| DeliveryStoreError::UnknownDelivery {
                    message_id: claim.message_id.clone(),
                })?;
            if row.current_attempt_id.as_deref() != Some(claim.attempt_id.as_str()) {
                return Err(self.stale_claim(claim));
            }
            let attempt = self
                .load_attempt(connection, &row.delivery_id, &claim.attempt_id)?
                .ok_or_else(|| self.stale_claim(claim))?;
            if attempt.attempt != claim.attempt {
                return Err(self.stale_claim(claim));
            }
            // Ownership is decided before the lifecycle rules run: a claim
            // whose attempt was already settled, or that carries another
            // turn identity than the one this attempt recorded, is a late
            // fact and must stay stale instead of mutating the current row.
            if attempt.status == DeliveryPhase::TurnSettled {
                return Err(self.stale_claim(claim));
            }
            if let (Some(recorded), Some(supplied)) =
                (attempt.turn_id.as_deref(), transition_turn_id(&transition))
                && recorded != supplied
            {
                return Err(self.stale_claim(claim));
            }
            let mut record = self.build_record(connection, &row)?;
            let mut state = attempt.state();
            apply_store_transition(&record, &transition, &mut state, at)
                .map_err(DeliveryStoreError::Invalid)?;
            let next_attempt_at = state.next_attempt_at;
            let updated = self.cas_update(
                connection,
                &row,
                state.status,
                row.current_attempt_id.as_deref(),
                next_attempt_at,
                at,
            )?;
            if !updated {
                return Err(self.stale_claim(claim));
            }
            let revised = attempt.with_state(state);
            self.update_attempt(connection, &row.delivery_id, &claim.attempt_id, &revised)?;
            self.enforce_retention(connection)?;
            record.phase = revised.status;
            record.terminal = revised.status == DeliveryPhase::TurnSettled;
            record.next_attempt_at = next_attempt_at;
            record.turn_id = revised.turn_id;
            record.effect_started_at = revised.effect_started_at;
            record.mailbox_accepted_at = revised.mailbox_accepted_at;
            record.drained_at = revised.drained_at;
            record.turn_settled_at = revised.settled_at;
            record.outcome = revised.outcome;
            record.drained = revised.drained;
            record.reason = revised.reason;
            record.reply_message_id = revised.reply_message_id;
            Ok(record)
        }

        fn with_transaction<T>(
            &self,
            operation: impl FnOnce(&Transaction<'_>) -> std::result::Result<T, DeliveryStoreError>,
        ) -> std::result::Result<T, DeliveryStoreError> {
            let mut failure = None;
            let result = self.database.transaction_blocking(None, |connection| {
                match operation(connection) {
                    Ok(value) => Ok(value),
                    Err(error) => {
                        failure = Some(error);
                        Err(ReactError::Other(
                            "delivery store transaction aborted".to_string(),
                        ))
                    }
                }
            });
            match result {
                Ok(value) => Ok(value),
                Err(error) => match failure {
                    Some(failure) => Err(failure),
                    None => Err(DeliveryStoreError::backend(error)),
                },
            }
        }

        fn with_read<T>(
            &self,
            operation: impl FnOnce(&Connection) -> std::result::Result<T, DeliveryStoreError>,
        ) -> std::result::Result<T, DeliveryStoreError> {
            self.database
                .read_blocking(None, |connection| {
                    operation(connection).map_err(|error| ReactError::Other(error.to_string()))
                })
                .map_err(|error| match error {
                    ReactError::Other(message) => DeliveryStoreError::Backend(message),
                    other => DeliveryStoreError::backend(other),
                })
        }

        fn decode_row(
            row: &rusqlite::Row<'_>,
        ) -> std::result::Result<DeliveryRow, DeliveryStoreError> {
            let revision: Vec<u8> = row
                .get(2)
                .map_err(|error| store_error("read delivery revision", error))?;
            let revision: [u8; 8] = revision.as_slice().try_into().map_err(|_| {
                DeliveryStoreError::Backend(
                    "delivery revision is not an eight byte sequence".to_string(),
                )
            })?;
            Ok(DeliveryRow {
                delivery_id: row
                    .get(0)
                    .map_err(|error| store_error("read delivery id", error))?,
                status: row
                    .get(1)
                    .map_err(|error| store_error("read delivery status", error))?,
                revision,
                current_attempt_id: row
                    .get(3)
                    .map_err(|error| store_error("read delivery attempt", error))?,
                next_attempt_at: row
                    .get(4)
                    .map_err(|error| store_error("read delivery deadline", error))?,
                envelope_content_id: row
                    .get(5)
                    .map_err(|error| store_error("read delivery content", error))?,
            })
        }

        fn load_rows(
            &self,
            connection: &Connection,
            filter: &str,
        ) -> std::result::Result<Vec<DeliveryRow>, DeliveryStoreError> {
            // `rowid` is this table's admission order, so every caller that does
            // not re-sort gets the FIFO order the delivery frontier promises.
            // `updated_at` cannot express it: a transition rewrites it, which
            // would move an older delivery behind a newer one.
            let sql = format!(
                "SELECT {DELIVERY_COLUMNS} FROM {}
                 WHERE scope_id = ?1 AND target_key = ?2 {filter}
                 ORDER BY rowid ASC",
                self.tables.obligation
            );
            let mut statement = connection
                .prepare(&sql)
                .map_err(|error| store_error("prepare delivery read", error))?;
            let mut rows = statement
                .query(params![self.scope_id, self.target_key])
                .map_err(|error| store_error("query delivery rows", error))?;
            let mut collected = Vec::new();
            loop {
                let row = rows
                    .next()
                    .map_err(|error| store_error("read delivery row", error))?;
                let Some(row) = row else { break };
                collected.push(Self::decode_row(row)?);
            }
            Ok(collected)
        }

        fn load_row(
            &self,
            connection: &Connection,
            delivery_id: &str,
        ) -> std::result::Result<Option<DeliveryRow>, DeliveryStoreError> {
            let mut statement = connection
                .prepare(&format!(
                    "SELECT {DELIVERY_COLUMNS} FROM {}
                     WHERE scope_id = ?1 AND delivery_id = ?2",
                    self.tables.obligation
                ))
                .map_err(|error| store_error("prepare delivery identity read", error))?;
            let mut queried = statement
                .query(params![self.scope_id, delivery_id])
                .map_err(|error| store_error("query delivery identity", error))?;
            let row = queried
                .next()
                .map_err(|error| store_error("read delivery identity", error))?;
            match row {
                Some(row) => Ok(Some(Self::decode_row(row)?)),
                None => Ok(None),
            }
        }

        fn load_envelope(
            &self,
            connection: &Connection,
            content_id: &str,
        ) -> std::result::Result<StoredEnvelope<Route, Payload>, DeliveryStoreError> {
            let (codec, payload) = get_content(connection, content_id)
                .map_err(|error| store_error("read delivery envelope", error))?
                .ok_or_else(|| {
                    DeliveryStoreError::Backend(format!(
                        "delivery envelope content {content_id} is missing"
                    ))
                })?;
            if codec != CODEC_JSON {
                return Err(DeliveryStoreError::Backend(format!(
                    "delivery envelope content {content_id} uses unexpected codec {codec}"
                )));
            }
            serde_json::from_slice(&payload).map_err(|error| {
                DeliveryStoreError::Backend(format!(
                    "delivery envelope content {content_id} is invalid: {error}"
                ))
            })
        }

        fn load_attempt(
            &self,
            connection: &Connection,
            delivery_id: &str,
            attempt_id: &str,
        ) -> std::result::Result<Option<StoredAttempt>, DeliveryStoreError> {
            let content_id: Option<String> = connection
                .query_row(
                    &format!(
                        "SELECT payload_content_id FROM {}
                     WHERE scope_id = ?1 AND delivery_id = ?2 AND attempt_id = ?3",
                        self.tables.attempt
                    ),
                    params![self.scope_id, delivery_id, attempt_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| store_error("read delivery attempt", error))?;
            let Some(content_id) = content_id else {
                return Ok(None);
            };
            let (codec, payload) = get_content(connection, &content_id)
                .map_err(|error| store_error("read delivery attempt detail", error))?
                .ok_or_else(|| {
                    DeliveryStoreError::Backend(format!(
                        "delivery attempt content {content_id} is missing"
                    ))
                })?;
            if codec != CODEC_JSON {
                return Err(DeliveryStoreError::Backend(format!(
                    "delivery attempt content {content_id} uses unexpected codec {codec}"
                )));
            }
            serde_json::from_slice(&payload).map(Some).map_err(|error| {
                DeliveryStoreError::Backend(format!(
                    "delivery attempt content {content_id} is invalid: {error}"
                ))
            })
        }

        fn build_record(
            &self,
            connection: &Connection,
            row: &DeliveryRow,
        ) -> std::result::Result<DeliveryRecord<Route, Payload>, DeliveryStoreError> {
            let stored = self.load_envelope(connection, &row.envelope_content_id)?;
            stored
                .envelope
                .validate()
                .map_err(|error| DeliveryStoreError::Invalid(error.to_string()))?;
            if stored.envelope.route != self.route {
                return Err(DeliveryStoreError::IdentityConflict {
                    message_id: stored.envelope.message_id.clone(),
                    detail: "retained envelope targets another route".to_string(),
                });
            }
            let mut record = DeliveryRecord::new(stored.envelope, stored.persisted_at)
                .map_err(DeliveryStoreError::Invalid)?;
            record.phase =
                delivery_phase_from_str(&row.status).map_err(DeliveryStoreError::Invalid)?;
            record.terminal = record.phase == DeliveryPhase::TurnSettled;
            record.next_attempt_at = match row.next_attempt_at.as_deref() {
                Some(text) => Some(parse_instant(text)?),
                None => None,
            };
            if let Some(attempt_id) = row.current_attempt_id.as_deref() {
                let attempt = self
                    .load_attempt(connection, &row.delivery_id, attempt_id)?
                    .ok_or_else(|| {
                        DeliveryStoreError::Backend(format!(
                            "delivery {} references missing attempt {attempt_id}",
                            row.delivery_id
                        ))
                    })?;
                record.attempt_id = Some(attempt_id.to_string());
                record.attempt = attempt.attempt;
                record.claimed_at = Some(attempt.claimed_at);
                record.turn_id = attempt.turn_id;
                record.effect_started_at = attempt.effect_started_at;
                record.mailbox_accepted_at = attempt.mailbox_accepted_at;
                record.drained_at = attempt.drained_at;
                record.turn_settled_at = attempt.settled_at;
                record.outcome = attempt.outcome;
                record.drained = attempt.drained;
                record.reason = attempt.reason;
                record.reply_message_id = attempt.reply_message_id;
            }
            Ok(record)
        }

        fn head_row(
            &self,
            connection: &Connection,
        ) -> std::result::Result<Option<DeliveryRow>, DeliveryStoreError> {
            let mut rows = self.load_rows(connection, "")?;
            // Phases that owe a fact come first, then the earlier retry
            // deadline. The sort is stable, so equal ranks keep the FIFO
            // admission order instead of inventing an id-based one.
            rows.sort_by(|left, right| {
                delivery_phase_rank(&left.status)
                    .cmp(&delivery_phase_rank(&right.status))
                    .then_with(|| compare_deadline(&left.next_attempt_at, &right.next_attempt_at))
            });
            Ok(rows.into_iter().next())
        }

        fn enforce_retention(
            &self,
            connection: &Connection,
        ) -> std::result::Result<(), DeliveryStoreError> {
            let rows = self.load_rows(connection, "")?;
            let mut terminal = Vec::new();
            for row in &rows {
                if row.status != DeliveryPhase::TurnSettled.as_str() {
                    continue;
                }
                let stored = self.load_envelope(connection, &row.envelope_content_id)?;
                terminal.push((row.delivery_id.clone(), stored.retained_bytes));
            }
            let mut count = terminal.len();
            let mut bytes = terminal
                .iter()
                .fold(0_u64, |total, (_, size)| total.saturating_add(*size));
            let byte_bound =
                u64::try_from(self.retention.terminal_retention_bytes).unwrap_or(u64::MAX);
            let mut evicted = 0_usize;
            while count > self.retention.terminal_retention || bytes > byte_bound {
                let Some((delivery_id, size)) = terminal.get(evicted) else {
                    break;
                };
                connection
                    .execute(
                        &format!(
                            "DELETE FROM {} WHERE scope_id = ?1 AND delivery_id = ?2",
                            self.tables.obligation
                        ),
                        params![self.scope_id, delivery_id],
                    )
                    .map_err(|error| store_error("evict retained delivery", error))?;
                count = count.saturating_sub(1);
                bytes = bytes.saturating_sub(*size);
                evicted = evicted.saturating_add(1);
            }
            Ok(())
        }

        fn attempt_count(
            &self,
            connection: &Connection,
            delivery_id: &str,
        ) -> std::result::Result<u32, DeliveryStoreError> {
            let maximum: Option<i64> = connection
                .query_row(
                    &format!(
                        "SELECT MAX(attempt) FROM {}
                     WHERE scope_id = ?1 AND delivery_id = ?2",
                        self.tables.attempt
                    ),
                    params![self.scope_id, delivery_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| store_error("read delivery attempt count", error))?
                .flatten();
            let maximum = maximum.unwrap_or(0);
            u32::try_from(maximum.saturating_add(1))
                .map_err(|error| DeliveryStoreError::Backend(format!("attempt overflow: {error}")))
        }

        fn write_attempt(
            &self,
            connection: &Connection,
            delivery_id: &str,
            attempt_id: &str,
            attempt: &StoredAttempt,
        ) -> std::result::Result<(), DeliveryStoreError> {
            let content_id = put_json(connection, CODEC_JSON, attempt)
                .map_err(|error| store_error("store delivery attempt detail", error))?;
            connection
                .execute(
                    &format!(
                        "INSERT INTO {}
                        (scope_id, delivery_id, attempt_id, attempt, status, payload_content_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        self.tables.attempt
                    ),
                    params![
                        self.scope_id,
                        delivery_id,
                        attempt_id,
                        i64::from(attempt.attempt),
                        attempt.status.as_str(),
                        content_id
                    ],
                )
                .map_err(|error| store_error("insert delivery attempt", error))?;
            Ok(())
        }

        fn update_attempt(
            &self,
            connection: &Connection,
            delivery_id: &str,
            attempt_id: &str,
            attempt: &StoredAttempt,
        ) -> std::result::Result<(), DeliveryStoreError> {
            let content_id = put_json(connection, CODEC_JSON, attempt)
                .map_err(|error| store_error("store delivery attempt detail", error))?;
            let updated = connection
                .execute(
                    &format!(
                        "UPDATE {}
                     SET status = ?1, payload_content_id = ?2
                     WHERE scope_id = ?3 AND delivery_id = ?4 AND attempt_id = ?5",
                        self.tables.attempt
                    ),
                    params![
                        attempt.status.as_str(),
                        content_id,
                        self.scope_id,
                        delivery_id,
                        attempt_id
                    ],
                )
                .map_err(|error| store_error("update delivery attempt", error))?;
            if updated != 1 {
                return Err(DeliveryStoreError::Backend(format!(
                    "delivery attempt {attempt_id} of {delivery_id} disappeared"
                )));
            }
            Ok(())
        }

        /// Conditional update: the whole lifecycle turns on this one statement.
        ///
        /// The `revision` and `current_attempt_id` predicates are the compare
        /// half of the compare-and-set: a writer that no longer owns the row
        /// updates zero rows and must not report success.
        fn cas_update(
            &self,
            connection: &Connection,
            row: &DeliveryRow,
            status: DeliveryPhase,
            current_attempt_id: Option<&str>,
            next_attempt_at: Option<DateTime<Utc>>,
            at: DateTime<Utc>,
        ) -> std::result::Result<bool, DeliveryStoreError> {
            let (stamp, revision) = next_cursor(
                self.tables,
                connection,
                &self.scope_id,
                &self.target_key,
                at,
            )?;
            let deadline = match next_attempt_at {
                Some(deadline) => Some(format_instant(deadline)?),
                None => None,
            };
            let updated = connection
                .execute(
                    &format!(
                        "UPDATE {}
                     SET status = ?1, revision = ?2, current_attempt_id = ?3,
                         next_attempt_at = ?4, updated_at = ?5
                     WHERE scope_id = ?6 AND delivery_id = ?7
                       AND revision = ?8
                       AND current_attempt_id IS ?9",
                        self.tables.obligation
                    ),
                    params![
                        status.as_str(),
                        revision.as_slice(),
                        current_attempt_id,
                        deadline,
                        stamp,
                        self.scope_id,
                        row.delivery_id,
                        row.revision.as_slice(),
                        row.current_attempt_id
                    ],
                )
                .map_err(|error| store_error("claim delivery attempt", error))?;
            Ok(updated == 1)
        }

        fn stale_claim(&self, claim: &DeliveryClaim<Route, Payload>) -> DeliveryStoreError {
            DeliveryStoreError::StaleClaim {
                message_id: claim.message_id.clone(),
                attempt_id: claim.attempt_id.clone(),
            }
        }
    }

    impl<Route, Payload> DeliveryStore<Route, Payload> for SqliteDeliveryStore<Route, Payload>
    where
        Route: DeliveryRoute,
        Payload: DeliveryPayload,
    {
        fn route(&self) -> &Route {
            &self.route
        }

        fn enqueue(
            &self,
            envelope: DeliveryEnvelope<Route, Payload>,
            at: DateTime<Utc>,
        ) -> std::result::Result<DeliveryAdmission<Route, Payload>, DeliveryStoreError> {
            self.with_transaction(|transaction| {
                self.enqueue_in_transaction(transaction, envelope, at)
            })
        }

        fn record(
            &self,
            message_id: &str,
        ) -> std::result::Result<Option<DeliveryRecord<Route, Payload>>, DeliveryStoreError>
        {
            self.with_read(|connection| match self.load_row(connection, message_id)? {
                Some(row) => Ok(Some(self.build_record(connection, &row)?)),
                None => Ok(None),
            })
        }

        fn records(
            &self,
        ) -> std::result::Result<Vec<DeliveryRecord<Route, Payload>>, DeliveryStoreError> {
            self.with_read(|connection| {
                let rows = self.load_rows(connection, "")?;
                let mut records = Vec::with_capacity(rows.len());
                for row in &rows {
                    records.push(self.build_record(connection, row)?);
                }
                Ok(records)
            })
        }

        fn pending(
            &self,
        ) -> std::result::Result<Vec<DeliveryRecord<Route, Payload>>, DeliveryStoreError> {
            self.with_read(|connection| {
                // Every non-terminal record still owns a pending delivery. An
                // attempt that already started an effect is exactly the fact a
                // cold process must reconcile before it claims more work, so it
                // must stay visible here instead of looking like new work.
                let rows = self.load_rows(connection, "AND status <> 'turn_settled'")?;
                let mut records = Vec::with_capacity(rows.len());
                for row in &rows {
                    records.push(self.build_record(connection, row)?);
                }
                // Claim order: the phase that must be handled first, then the
                // retry deadline, then the store's FIFO admission order (the
                // sort is stable and `load_rows` returns admission order).
                records.sort_by(|left, right| {
                    delivery_phase_rank(left.phase.as_str())
                        .cmp(&delivery_phase_rank(right.phase.as_str()))
                        .then_with(|| compare_instant(left.next_attempt_at, right.next_attempt_at))
                });
                Ok(records)
            })
        }

        fn claim_next(
            &self,
            at: DateTime<Utc>,
        ) -> std::result::Result<Option<DeliveryClaim<Route, Payload>>, DeliveryStoreError>
        {
            self.with_transaction(|transaction| self.claim_next_in_transaction(transaction, at))
        }

        fn transition(
            &self,
            claim: &DeliveryClaim<Route, Payload>,
            transition: DeliveryTransition,
            at: DateTime<Utc>,
        ) -> std::result::Result<DeliveryRecord<Route, Payload>, DeliveryStoreError> {
            self.with_transaction(|transaction| {
                self.transition_in_transaction(transaction, claim, transition, at)
            })
        }

        fn in_flight(
            &self,
        ) -> std::result::Result<Option<DeliveryInFlight<Route, Payload>>, DeliveryStoreError>
        {
            self.with_read(|connection| {
                let rows = self.load_rows(connection, "")?;
                for row in &rows {
                    if !matches!(
                        row.status.as_str(),
                        "effect_started" | "mailbox_accepted" | "drained"
                    ) {
                        continue;
                    }
                    let record = self.build_record(connection, row)?;
                    let attempt_id = record.attempt_id.clone().ok_or_else(|| {
                        DeliveryStoreError::Backend(format!(
                            "in-flight delivery {} has no attempt identity",
                            record.message_id
                        ))
                    })?;
                    let claimed_at = record.claimed_at.ok_or_else(|| {
                        DeliveryStoreError::Backend(format!(
                            "in-flight delivery {} has no claim time",
                            record.message_id
                        ))
                    })?;
                    let turn_id = record.turn_id.clone().ok_or_else(|| {
                        DeliveryStoreError::Backend(
                            "in-flight delivery has no turn identity".to_string(),
                        )
                    })?;
                    return Ok(Some(DeliveryInFlight {
                        claim: DeliveryClaim {
                            payload: record.payload,
                            message_id: record.message_id,
                            route: record.route,
                            attempt_id,
                            attempt: record.attempt,
                            claimed_at,
                        },
                        phase: record.phase,
                        effect_started: record.effect_started_at.is_some(),
                        turn_id,
                    }));
                }
                Ok(None)
            })
        }

        fn next_attempt_at(
            &self,
        ) -> std::result::Result<Option<DateTime<Utc>>, DeliveryStoreError> {
            self.with_read(|connection| match self.head_row(connection)? {
                Some(row) => match row.next_attempt_at.as_deref() {
                    Some(text) => Ok(Some(parse_instant(text)?)),
                    None => Ok(None),
                },
                None => Ok(None),
            })
        }

        fn cursor(&self) -> std::result::Result<u64, DeliveryStoreError> {
            self.with_read(|connection| {
                let latest: Option<String> = connection
                    .query_row(
                        &format!(
                            "SELECT MAX(updated_at) FROM {}
                         WHERE scope_id = ?1 AND target_key = ?2",
                            self.tables.obligation
                        ),
                        params![self.scope_id, self.target_key],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()
                    .map_err(|error| store_error("read delivery cursor", error))?
                    .flatten();
                match latest {
                    Some(text) => parse_stamp(&text),
                    None => Ok(0),
                }
            })
        }

        fn purge(&self) -> std::result::Result<(), DeliveryStoreError> {
            self.with_transaction(|connection| {
                connection
                    .execute(
                        &format!(
                            "DELETE FROM {} WHERE scope_id = ?1 AND target_key = ?2",
                            self.tables.obligation
                        ),
                        params![self.scope_id, self.target_key],
                    )
                    .map_err(|error| store_error("purge delivery target", error))?;
                Ok(())
            })
        }
    }

    fn store_error(context: &str, error: impl fmt::Display) -> DeliveryStoreError {
        DeliveryStoreError::Backend(format!("{context}: {error}"))
    }

    /// Turn identity a transition claims to act for, if it carries one.
    ///
    /// The turn is part of the exact attempt identity: once `effect_started`
    /// recorded a turn, every later mailbox/drain/settlement fact must name the
    /// same turn or it belongs to another attempt's effect.
    fn transition_turn_id(transition: &DeliveryTransition) -> Option<&str> {
        match transition {
            DeliveryTransition::EffectStarted { turn_id }
            | DeliveryTransition::MailboxAccepted { turn_id }
            | DeliveryTransition::Drained { turn_id } => Some(turn_id.as_str()),
            DeliveryTransition::Settled { settlement } => settlement.turn_id.as_deref(),
            DeliveryTransition::Deferred { .. } => None,
        }
    }

    fn compare_deadline(left: &Option<String>, right: &Option<String>) -> std::cmp::Ordering {
        match (left, right) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (Some(left), Some(right)) => left.cmp(right),
        }
    }

    fn compare_instant(
        left: Option<DateTime<Utc>>,
        right: Option<DateTime<Utc>>,
    ) -> std::cmp::Ordering {
        match (left, right) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (Some(left), Some(right)) => left.cmp(&right),
        }
    }

    fn stamp_nanos(instant: DateTime<Utc>) -> std::result::Result<u64, DeliveryStoreError> {
        let nanos = instant.timestamp_nanos_opt().ok_or_else(|| {
            DeliveryStoreError::Backend("delivery timestamp is out of range".to_string())
        })?;
        u64::try_from(nanos)
            .map_err(|error| DeliveryStoreError::Backend(format!("invalid delivery time: {error}")))
    }

    fn cursor_stamp(nanos: u64) -> std::result::Result<String, DeliveryStoreError> {
        let seconds = i64::try_from(nanos / 1_000_000_000).map_err(|error| {
            DeliveryStoreError::Backend(format!("delivery cursor overflow: {error}"))
        })?;
        let subsecond = u32::try_from(nanos % 1_000_000_000).map_err(|error| {
            DeliveryStoreError::Backend(format!("delivery cursor overflow: {error}"))
        })?;
        let instant = DateTime::<Utc>::from_timestamp(seconds, subsecond).ok_or_else(|| {
            DeliveryStoreError::Backend("delivery cursor instant is out of range".to_string())
        })?;
        Ok(instant.to_rfc3339_opts(SecondsFormat::Nanos, true))
    }

    fn format_instant(instant: DateTime<Utc>) -> std::result::Result<String, DeliveryStoreError> {
        Ok(instant.to_rfc3339_opts(SecondsFormat::Nanos, true))
    }

    fn parse_stamp(value: &str) -> std::result::Result<u64, DeliveryStoreError> {
        stamp_nanos(parse_instant(value)?)
    }

    fn parse_instant(value: &str) -> std::result::Result<DateTime<Utc>, DeliveryStoreError> {
        let instant = chrono::DateTime::parse_from_rfc3339(value).map_err(|error| {
            DeliveryStoreError::Backend(format!("delivery timestamp '{value}' is invalid: {error}"))
        })?;
        Ok(instant.with_timezone(&Utc))
    }

    /// Next per-target cursor value: strictly greater than every committed fact.
    ///
    /// `updated_at` doubles as the bounded-wait cursor. Keeping it strictly
    /// increasing inside the target (instead of trusting the wall clock) makes
    /// `cursor()` a real commit sequence even when the host clock steps back.
    fn next_cursor(
        tables: SqliteDeliveryTables,
        connection: &Connection,
        scope_id: &str,
        target_key: &str,
        at: DateTime<Utc>,
    ) -> std::result::Result<(String, [u8; 8]), DeliveryStoreError> {
        let previous: Option<String> = connection
            .query_row(
                &format!(
                    "SELECT MAX(updated_at) FROM {}
                 WHERE scope_id = ?1 AND target_key = ?2",
                    tables.obligation
                ),
                params![scope_id, target_key],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(|error| store_error("read delivery cursor", error))?
            .flatten();
        let previous = match previous {
            Some(text) => parse_stamp(&text)?,
            None => 0,
        };
        let next = previous.saturating_add(1).max(stamp_nanos(at)?);
        Ok((cursor_stamp(next)?, encode_sequence(next)))
    }

    /// Create the delivery tables idempotently in the open database owner.
    ///
    /// The application registers this from its business-schema entry point; the
    /// statement batch only creates the current format.
    pub fn ensure_delivery_schema(database: &SqliteDatabase) -> Result<()> {
        SqliteDeliveryTables::DEFAULT.ensure(database)
    }

    /// Remove every retained record of one target key.
    ///
    /// The workspace-retirement path needs this for inboxes that this process
    /// never opened, so the purge is expressed by the stored key instead of a
    /// route value the caller no longer has.
    pub fn purge_delivery_target(
        database: &SqliteDatabase,
        scope_id: &str,
        target_key: &str,
    ) -> Result<()> {
        database
            .transaction_blocking(None, |connection| {
                connection
                    .execute(
                        "DELETE FROM echo_agent_delivery WHERE scope_id = ?1 AND target_key = ?2",
                        params![scope_id, target_key],
                    )
                    .map_err(|error| {
                        ReactError::Other(format!("purge delivery target: {error}"))
                    })?;
                Ok(())
            })
            .map_err(|error| ReactError::Other(format!("purge delivery target: {error}")))
    }

    /// Distinct target keys that still own delivery rows in this scope.
    ///
    /// Target retirement needs this to purge inboxes that were never opened in
    /// the current process; it is the only scope-wide read the contract exposes.
    pub fn delivery_target_keys(database: &SqliteDatabase, scope_id: &str) -> Result<Vec<String>> {
        database.read_blocking(None, |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT DISTINCT target_key FROM echo_agent_delivery WHERE scope_id = ?1
                     ORDER BY target_key",
                )
                .map_err(|error| ReactError::Other(format!("read delivery targets: {error}")))?;
            let mut rows = statement
                .query(params![scope_id])
                .map_err(|error| ReactError::Other(format!("read delivery targets: {error}")))?;
            let mut keys = Vec::new();
            loop {
                let row = rows
                    .next()
                    .map_err(|error| ReactError::Other(format!("read delivery target: {error}")))?;
                let Some(row) = row else { break };
                keys.push(row.get::<_, String>(0).map_err(|error| {
                    ReactError::Other(format!("read delivery target: {error}"))
                })?);
            }
            Ok(keys)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{MemoryCheckpointStore, MemoryEventJournal};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct TestRoute(String);

    impl DeliveryRoute for TestRoute {
        fn validate(&self) -> Result<()> {
            if self.0.trim().is_empty() {
                return Err(ReactError::Other("test route is empty".to_string()));
            }
            Ok(())
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct TestPayload {
        text: String,
    }

    fn envelope(id: &str) -> DeliveryEnvelope {
        DeliveryEnvelope {
            message_id: id.to_string(),
            route: "opaque-route".to_string(),
            payload: serde_json::json!({"text": id}),
            metadata: BTreeMap::new(),
            correlation_id: Some("correlation".to_string()),
            causation_id: Some("causation".to_string()),
        }
    }

    fn ledger() -> DeliveryLedger<MemoryEventJournal<DeliveryEvent>> {
        DeliveryLedger::new(
            Arc::new(MemoryEventJournal::new()),
            Arc::new(MemoryCheckpointStore::new()),
            DeliveryLedgerConfig::default(),
            2,
        )
    }

    #[test]
    fn typed_ledger_preserves_route_and_payload_without_json_mapping() -> Result<()> {
        type TypedEvent = DeliveryEvent<TestRoute, TestPayload>;
        type TypedJournal = MemoryEventJournal<TypedEvent>;
        type TypedLedger = DeliveryLedger<TypedJournal, TestRoute, TestPayload>;

        let journal = Arc::new(MemoryEventJournal::<TypedEvent>::new());
        let checkpoints = Arc::new(MemoryCheckpointStore::new());
        let ledger = TypedLedger::new(
            Arc::clone(&journal),
            checkpoints
                as Arc<dyn CheckpointStore<DeliveryLedgerProjection<TestRoute, TestPayload>>>,
            DeliveryLedgerConfig::default(),
            0,
        );
        let envelope = DeliveryEnvelope::new(
            "typed-message",
            TestRoute("conversation".to_string()),
            TestPayload {
                text: "hello".to_string(),
            },
        );
        ledger
            .apply(TypedEvent::Persisted {
                envelope,
                persisted_at: Utc::now(),
            })
            .map_err(|error| ReactError::Other(error.to_string()))?;

        ledger.with_projection(|projection| {
            let record = projection.record("typed-message");
            assert_eq!(
                record.map(|record| &record.route),
                Some(&TestRoute("conversation".to_string()))
            );
            assert_eq!(
                record.map(|record| &record.payload),
                Some(&TestPayload {
                    text: "hello".to_string()
                })
            );
        });
        Ok(())
    }

    #[test]
    fn effect_payload_revision_requires_exact_claim_and_recovers_original_envelope_cost()
    -> Result<()> {
        let journal = Arc::new(MemoryEventJournal::new());
        let checkpoints = Arc::new(MemoryCheckpointStore::new());
        let ledger = DeliveryLedger::new(
            journal.clone(),
            checkpoints.clone() as Arc<dyn CheckpointStore<DeliveryLedgerProjection>>,
            DeliveryLedgerConfig::default(),
            1,
        );
        let original = envelope("payload-revision");
        ledger
            .enqueue(original.clone())
            .map_err(|error| ReactError::Other(error.to_string()))?;
        let claim = ledger
            .claim_next()
            .map_err(|error| ReactError::Other(error.to_string()))?
            .ok_or_else(|| ReactError::Other("exact revision claim missing".to_string()))?;
        let protected = serde_json::json!({"physical_settlement_v1":{"text":"original effect 原身份","padding":"x".repeat(200)}});
        let before =
            ledger.with_projection(|projection| projection.record(&claim.message_id).cloned());
        let sequence = journal.next_sequence();
        assert!(
            ledger
                .apply(DeliveryEvent::EffectStarted {
                    message_id: claim.message_id.clone(),
                    attempt_id: "wrong-generation".to_string(),
                    turn_id: "original-turn".to_string(),
                    started_at: Utc::now(),
                    replacement_payload: Some(protected.clone()),
                })
                .is_err()
        );
        assert_eq!(journal.next_sequence(), sequence);
        assert_eq!(
            ledger.with_projection(|projection| projection.record(&claim.message_id).cloned()),
            before
        );
        ledger
            .apply(DeliveryEvent::EffectStarted {
                message_id: claim.message_id.clone(),
                attempt_id: claim.attempt_id.clone(),
                turn_id: "original-turn".to_string(),
                started_at: Utc::now(),
                replacement_payload: Some(protected.clone()),
            })
            .map_err(|error| ReactError::Other(error.to_string()))?;
        let record = ledger
            .with_projection(|projection| projection.record(&claim.message_id).cloned())
            .ok_or_else(|| ReactError::Other("revised record missing".to_string()))?;
        let mut expected = original;
        expected.payload = protected.clone();
        let size = serde_json::to_vec(&expected)
            .map_err(|error| ReactError::Other(error.to_string()))?
            .len();
        assert_eq!(record.payload, protected);
        assert_eq!(record.retained_bytes, size);
        assert_eq!(record.route, expected.route);
        assert_eq!(record.metadata, expected.metadata);
        assert_eq!(record.correlation_id, expected.correlation_id);
        assert_eq!(record.causation_id, expected.causation_id);
        assert_eq!(
            record.attempt_id.as_deref(),
            Some(claim.attempt_id.as_str())
        );
        let sequence = journal.next_sequence();
        assert!(
            ledger
                .apply(DeliveryEvent::EffectStarted {
                    message_id: claim.message_id.clone(),
                    attempt_id: claim.attempt_id.clone(),
                    turn_id: "original-turn".to_string(),
                    started_at: Utc::now(),
                    replacement_payload: Some(serde_json::json!({"illegal":"second start"})),
                })
                .is_err()
        );
        assert_eq!(journal.next_sequence(), sequence);
        for store in [checkpoints, Arc::new(MemoryCheckpointStore::new())] {
            let recovered = DeliveryLedger::new(
                journal.clone(),
                store as Arc<dyn CheckpointStore<DeliveryLedgerProjection>>,
                DeliveryLedgerConfig::default(),
                1,
            );
            recovered.recover()?;
            assert_eq!(
                recovered
                    .with_projection(|projection| projection.record(&claim.message_id).cloned()),
                Some(record.clone())
            );
        }
        ledger
            .settle(
                &claim,
                DeliverySettlement::terminal(
                    Some("original-turn".to_string()),
                    DeliveryOutcome::Completed,
                    None,
                    None,
                    None,
                ),
            )
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert_eq!(
            ledger.with_projection(|projection| projection.terminal_retained_bytes),
            size
        );
        Ok(())
    }

    #[test]
    fn revised_effect_payload_uses_existing_terminal_byte_retention() -> Result<()> {
        let original = envelope("retained-revision");
        let old_size = serde_json::to_vec(&original)
            .map_err(|error| ReactError::Other(error.to_string()))?
            .len();
        let ledger = DeliveryLedger::new(
            Arc::new(MemoryEventJournal::new()),
            Arc::new(MemoryCheckpointStore::new()),
            DeliveryLedgerConfig {
                terminal_retention: 256,
                terminal_retention_bytes: old_size.saturating_add(1),
            },
            1,
        );
        ledger
            .enqueue(original)
            .map_err(|error| ReactError::Other(error.to_string()))?;
        let claim = ledger
            .claim_next()
            .map_err(|error| ReactError::Other(error.to_string()))?
            .ok_or_else(|| ReactError::Other("retention claim missing".to_string()))?;
        ledger
            .apply(DeliveryEvent::EffectStarted {
                message_id: claim.message_id.clone(),
                attempt_id: claim.attempt_id.clone(),
                turn_id: "retention-turn".to_string(),
                started_at: Utc::now(),
                replacement_payload: Some(serde_json::json!({"larger":"x".repeat(1000)})),
            })
            .map_err(|error| ReactError::Other(error.to_string()))?;
        ledger
            .settle(
                &claim,
                DeliverySettlement::terminal(
                    Some("retention-turn".to_string()),
                    DeliveryOutcome::Completed,
                    None,
                    None,
                    None,
                ),
            )
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert!(
            ledger.with_projection(|projection| projection.record(&claim.message_id).is_none())
        );
        assert_eq!(
            ledger.with_projection(|projection| projection.terminal_retained_bytes),
            0
        );
        Ok(())
    }

    #[test]
    fn absent_effect_payload_field_keeps_legacy_bytes_and_revision_rejects_old_decoder()
    -> Result<()> {
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "snake_case", tag = "kind")]
        enum LegacyEffectEvent {
            EffectStarted {
                message_id: String,
                attempt_id: String,
                turn_id: String,
                started_at: DateTime<Utc>,
            },
        }
        let text = r#"{"kind":"effect_started","message_id":"legacy","attempt_id":"attempt","turn_id":"turn","started_at":"2026-10-16T00:00:00Z"}"#;
        let event: DeliveryEvent =
            serde_json::from_str(text).map_err(|error| ReactError::Other(error.to_string()))?;
        assert_eq!(
            serde_json::to_string(&event).map_err(|error| ReactError::Other(error.to_string()))?,
            text
        );
        let legacy: LegacyEffectEvent =
            serde_json::from_str(text).map_err(|error| ReactError::Other(error.to_string()))?;
        let LegacyEffectEvent::EffectStarted {
            message_id,
            attempt_id,
            turn_id,
            started_at,
        } = legacy;
        assert_eq!(
            (message_id.as_str(), attempt_id.as_str(), turn_id.as_str()),
            ("legacy", "attempt", "turn")
        );
        let revised: DeliveryEvent = DeliveryEvent::EffectStarted {
            message_id,
            attempt_id,
            turn_id,
            started_at,
            replacement_payload: Some(serde_json::json!({"protected":true})),
        };
        let new_text = serde_json::to_string(&revised)
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert!(serde_json::from_str::<LegacyEffectEvent>(&new_text).is_err());
        assert_eq!(
            serde_json::from_str::<DeliveryEvent>(&new_text)
                .map_err(|error| ReactError::Other(error.to_string()))?,
            revised
        );
        Ok(())
    }

    #[test]
    fn lifecycle_keeps_fifo_and_rejects_stale_claim() -> Result<()> {
        let ledger = ledger();
        let now = Utc::now();
        ledger
            .apply(DeliveryEvent::Persisted {
                envelope: envelope("first"),
                persisted_at: now,
            })
            .map_err(|error| ReactError::Other(error.to_string()))?;
        ledger
            .apply(DeliveryEvent::Persisted {
                envelope: envelope("second"),
                persisted_at: now,
            })
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert!(
            ledger
                .apply(DeliveryEvent::Claimed {
                    message_id: "second".to_string(),
                    attempt_id: "attempt-2".to_string(),
                    attempt: 1,
                    claimed_at: now,
                })
                .is_err()
        );
        ledger
            .apply(DeliveryEvent::Claimed {
                message_id: "first".to_string(),
                attempt_id: "attempt-1".to_string(),
                attempt: 1,
                claimed_at: now,
            })
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert!(
            ledger
                .apply(DeliveryEvent::EffectStarted {
                    replacement_payload: None,
                    message_id: "first".to_string(),
                    attempt_id: "stale".to_string(),
                    turn_id: "turn-1".to_string(),
                    started_at: now,
                })
                .is_err()
        );
        let first = ledger.with_projection(|projection| {
            projection
                .frontier()
                .next()
                .map(|entry| entry.message_id.clone())
        });
        assert_eq!(first.as_deref(), Some("first"));
        Ok(())
    }

    #[test]
    fn completed_delivery_leaves_frontier_and_reopens_after_retry() -> Result<()> {
        let ledger = ledger();
        let now = Utc::now();
        ledger
            .apply(DeliveryEvent::Persisted {
                envelope: envelope("message"),
                persisted_at: now,
            })
            .map_err(|error| ReactError::Other(error.to_string()))?;
        ledger
            .apply(DeliveryEvent::Claimed {
                message_id: "message".to_string(),
                attempt_id: "attempt-1".to_string(),
                attempt: 1,
                claimed_at: now,
            })
            .map_err(|error| ReactError::Other(error.to_string()))?;
        ledger
            .apply(DeliveryEvent::TurnSettled {
                message_id: "message".to_string(),
                attempt_id: "attempt-1".to_string(),
                turn_id: None,
                outcome: DeliveryOutcome::Failed,
                drained: Some(false),
                reason: Some("retry".to_string()),
                retryable: true,
                next_attempt_at: Some(now),
                reply_message_id: None,
                settled_at: now,
            })
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert_eq!(
            ledger.with_projection(|projection| projection.frontier().count()),
            1
        );
        ledger
            .apply(DeliveryEvent::Claimed {
                message_id: "message".to_string(),
                attempt_id: "attempt-2".to_string(),
                attempt: 2,
                claimed_at: now,
            })
            .map_err(|error| ReactError::Other(error.to_string()))?;
        ledger
            .apply(DeliveryEvent::TurnSettled {
                message_id: "message".to_string(),
                attempt_id: "attempt-2".to_string(),
                turn_id: None,
                outcome: DeliveryOutcome::Completed,
                drained: Some(true),
                reason: None,
                retryable: false,
                next_attempt_at: None,
                reply_message_id: Some("reply".to_string()),
                settled_at: now,
            })
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert_eq!(
            ledger.with_projection(|projection| projection.frontier().count()),
            0
        );
        Ok(())
    }

    #[test]
    fn typed_rejection_can_defer_effect_admission_before_mailbox_acceptance() -> Result<()> {
        let ledger = ledger();
        let now = Utc::now();
        let apply = |event| {
            ledger
                .apply(event)
                .map(|_| ())
                .map_err(|error| ReactError::Other(error.to_string()))
        };
        apply(DeliveryEvent::Persisted {
            envelope: envelope("rejected-effect"),
            persisted_at: now,
        })?;
        apply(DeliveryEvent::Claimed {
            message_id: "rejected-effect".to_string(),
            attempt_id: "attempt-1".to_string(),
            attempt: 1,
            claimed_at: now,
        })?;
        apply(DeliveryEvent::EffectStarted {
            replacement_payload: None,
            message_id: "rejected-effect".to_string(),
            attempt_id: "attempt-1".to_string(),
            turn_id: "candidate-turn".to_string(),
            started_at: now,
        })?;
        apply(DeliveryEvent::Deferred {
            message_id: "rejected-effect".to_string(),
            attempt_id: "attempt-1".to_string(),
            reason: "typed steer rejection".to_string(),
            deferred_at: now,
            next_attempt_at: now,
        })?;
        let record =
            ledger.with_projection(|projection| projection.record("rejected-effect").cloned());
        let record =
            record.ok_or_else(|| ReactError::Other("deferred record missing".to_string()))?;
        assert_eq!(record.phase, DeliveryPhase::Deferred);
        assert!(record.effect_started_at.is_none());
        assert!(record.turn_id.is_none());
        apply(DeliveryEvent::Claimed {
            message_id: "rejected-effect".to_string(),
            attempt_id: "attempt-2".to_string(),
            attempt: 2,
            claimed_at: now,
        })?;
        let record = ledger
            .with_projection(|projection| projection.record("rejected-effect").cloned())
            .ok_or_else(|| ReactError::Other("reclaimed record missing".to_string()))?;
        assert_eq!(record.phase, DeliveryPhase::Claimed);
        assert_eq!(record.attempt_id.as_deref(), Some("attempt-2"));
        assert_eq!(record.attempt, 2);
        Ok(())
    }

    #[test]
    fn typed_rejection_cannot_defer_after_mailbox_acceptance() -> Result<()> {
        let ledger = ledger();
        let now = Utc::now();
        let apply = |event| {
            ledger
                .apply(event)
                .map(|_| ())
                .map_err(|error| ReactError::Other(error.to_string()))
        };
        apply(DeliveryEvent::Persisted {
            envelope: envelope("accepted-effect"),
            persisted_at: now,
        })?;
        apply(DeliveryEvent::Claimed {
            message_id: "accepted-effect".to_string(),
            attempt_id: "attempt-1".to_string(),
            attempt: 1,
            claimed_at: now,
        })?;
        apply(DeliveryEvent::EffectStarted {
            replacement_payload: None,
            message_id: "accepted-effect".to_string(),
            attempt_id: "attempt-1".to_string(),
            turn_id: "accepted-turn".to_string(),
            started_at: now,
        })?;
        apply(DeliveryEvent::MailboxAccepted {
            message_id: "accepted-effect".to_string(),
            attempt_id: "attempt-1".to_string(),
            turn_id: "accepted-turn".to_string(),
            accepted_at: now,
        })?;
        let deferred = ledger.apply(DeliveryEvent::Deferred {
            message_id: "accepted-effect".to_string(),
            attempt_id: "attempt-1".to_string(),
            reason: "late typed steer rejection".to_string(),
            deferred_at: now,
            next_attempt_at: now,
        });
        assert!(deferred.is_err());
        let record = ledger
            .with_projection(|projection| projection.record("accepted-effect").cloned())
            .ok_or_else(|| ReactError::Other("accepted record missing".to_string()))?;
        assert_eq!(record.phase, DeliveryPhase::MailboxAccepted);
        assert!(record.mailbox_accepted_at.is_some());
        assert_eq!(record.turn_id.as_deref(), Some("accepted-turn"));
        Ok(())
    }

    #[test]
    fn effect_mailbox_drain_and_settlement_keep_one_attempt_identity() -> Result<()> {
        let ledger = ledger();
        let now = Utc::now();
        let apply = |event| {
            ledger
                .apply(event)
                .map(|_| ())
                .map_err(|error| ReactError::Other(error.to_string()))
        };
        apply(DeliveryEvent::Persisted {
            envelope: envelope("lifecycle"),
            persisted_at: now,
        })?;
        apply(DeliveryEvent::Claimed {
            message_id: "lifecycle".to_string(),
            attempt_id: "attempt-1".to_string(),
            attempt: 1,
            claimed_at: now,
        })?;
        apply(DeliveryEvent::EffectStarted {
            replacement_payload: None,
            message_id: "lifecycle".to_string(),
            attempt_id: "attempt-1".to_string(),
            turn_id: "turn-1".to_string(),
            started_at: now,
        })?;
        apply(DeliveryEvent::MailboxAccepted {
            message_id: "lifecycle".to_string(),
            attempt_id: "attempt-1".to_string(),
            turn_id: "turn-1".to_string(),
            accepted_at: now,
        })?;
        apply(DeliveryEvent::Drained {
            message_id: "lifecycle".to_string(),
            attempt_id: "attempt-1".to_string(),
            turn_id: "turn-1".to_string(),
            drained_at: now,
        })?;
        apply(DeliveryEvent::TurnSettled {
            message_id: "lifecycle".to_string(),
            attempt_id: "attempt-1".to_string(),
            turn_id: Some("turn-1".to_string()),
            outcome: DeliveryOutcome::Completed,
            drained: Some(true),
            reason: None,
            retryable: false,
            next_attempt_at: None,
            reply_message_id: Some("reply-1".to_string()),
            settled_at: now,
        })?;
        let record = ledger.with_projection(|projection| projection.record("lifecycle").cloned());
        let record =
            record.ok_or_else(|| ReactError::Other("settled record disappeared".to_string()))?;
        assert_eq!(record.phase, DeliveryPhase::TurnSettled);
        assert!(record.terminal);
        assert_eq!(record.attempt_id.as_deref(), Some("attempt-1"));
        assert_eq!(record.turn_id.as_deref(), Some("turn-1"));
        assert_eq!(record.reply_message_id.as_deref(), Some("reply-1"));
        Ok(())
    }

    #[test]
    fn recovery_replays_delivery_projection_from_journal() -> Result<()> {
        let journal = Arc::new(MemoryEventJournal::new());
        let checkpoints = Arc::new(MemoryCheckpointStore::new());
        let ledger = DeliveryLedger::new(
            Arc::clone(&journal),
            Arc::clone(&checkpoints) as Arc<dyn CheckpointStore<DeliveryLedgerProjection>>,
            DeliveryLedgerConfig::default(),
            1,
        );
        let now = Utc::now();
        ledger
            .apply(DeliveryEvent::Persisted {
                envelope: envelope("recover"),
                persisted_at: now,
            })
            .map_err(|error| ReactError::Other(error.to_string()))?;
        let recovered =
            DeliveryLedger::new(journal, checkpoints, DeliveryLedgerConfig::default(), 1);
        let receipt = recovered.recover()?;
        assert_eq!(receipt.last_applied_sequence, 1);
        assert!(recovered.with_projection(|projection| projection.record("recover").is_some()));
        Ok(())
    }

    #[test]
    fn terminal_retention_is_bounded_by_count_and_bytes() -> Result<()> {
        let config = DeliveryLedgerConfig {
            terminal_retention: 1,
            terminal_retention_bytes: 1024,
        };
        let ledger = DeliveryLedger::new(
            Arc::new(MemoryEventJournal::new()),
            Arc::new(MemoryCheckpointStore::new()),
            config,
            0,
        );
        let now = Utc::now();
        for id in ["first", "second"] {
            ledger
                .apply(DeliveryEvent::Persisted {
                    envelope: envelope(id),
                    persisted_at: now,
                })
                .map_err(|error| ReactError::Other(error.to_string()))?;
            ledger
                .apply(DeliveryEvent::Claimed {
                    message_id: id.to_string(),
                    attempt_id: format!("{id}-attempt"),
                    attempt: 1,
                    claimed_at: now,
                })
                .map_err(|error| ReactError::Other(error.to_string()))?;
            ledger
                .apply(DeliveryEvent::TurnSettled {
                    message_id: id.to_string(),
                    attempt_id: format!("{id}-attempt"),
                    turn_id: None,
                    outcome: DeliveryOutcome::Completed,
                    drained: Some(false),
                    reason: None,
                    retryable: false,
                    next_attempt_at: None,
                    reply_message_id: None,
                    settled_at: now,
                })
                .map_err(|error| ReactError::Other(error.to_string()))?;
        }
        let records = ledger.with_projection(|projection| {
            projection
                .records()
                .map(|record| record.message_id.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(records, vec!["second"]);
        Ok(())
    }

    #[test]
    fn prepared_batch_keeps_one_identity_for_reconciliation() -> Result<()> {
        let journal = Arc::new(MemoryEventJournal::new());
        let checkpoints = Arc::new(MemoryCheckpointStore::new());
        let ledger = DeliveryLedger::new(
            Arc::clone(&journal),
            checkpoints,
            DeliveryLedgerConfig::default(),
            2,
        );
        let now = Utc::now();
        let prepared = PreparedJournalBatch::new(vec![DeliveryEvent::Persisted {
            envelope: envelope("prepared"),
            persisted_at: now,
        }])
        .map_err(|error| ReactError::Other(error.to_string()))?;
        let batch_id = prepared.batch_id().to_string();
        let receipt = ledger
            .apply_prepared(prepared)
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert_eq!(receipt.batch_id, batch_id);
        assert_eq!(receipt.record_count, 1);
        assert!(ledger.validate().is_ok());
        Ok(())
    }

    #[test]
    fn concurrent_claim_skips_only_predecessors_whose_effect_started() -> Result<()> {
        let ledger = ledger();
        for id in ["first", "second"] {
            ledger
                .enqueue(envelope(id))
                .map_err(|error| ReactError::Other(error.to_string()))?;
        }
        let first = ledger
            .claim_next()
            .map_err(|error| ReactError::Other(error.to_string()))?
            .ok_or_else(|| ReactError::Other("first claim missing".to_string()))?;
        let pre_effect = ledger
            .prepare_claim_next_available()
            .map_err(|error| ReactError::Other(error.to_string()))?
            .ok_or_else(|| ReactError::Other("pre-effect claim missing".to_string()))?;
        assert_eq!(pre_effect.claim.message_id, "first");
        ledger
            .begin_effect(&first, "first-turn")
            .map_err(|error| ReactError::Other(error.to_string()))?;

        let second = ledger
            .claim_next_available()
            .map_err(|error| ReactError::Other(error.to_string()))?
            .ok_or_else(|| ReactError::Other("second concurrent claim missing".to_string()))?;
        assert_eq!(second.message_id, "second");
        assert!(ledger.validate().is_ok());
        Ok(())
    }

    #[test]
    fn concurrent_claim_does_not_bypass_a_deferred_predecessor() -> Result<()> {
        let ledger = ledger();
        for id in ["first", "second"] {
            ledger
                .enqueue(envelope(id))
                .map_err(|error| ReactError::Other(error.to_string()))?;
        }
        let first = ledger
            .claim_next()
            .map_err(|error| ReactError::Other(error.to_string()))?
            .ok_or_else(|| ReactError::Other("first claim missing".to_string()))?;
        ledger
            .defer(
                &first,
                "retry later",
                Utc::now() + chrono::Duration::hours(1),
            )
            .map_err(|error| ReactError::Other(error.to_string()))?;

        assert!(
            ledger
                .claim_next_available()
                .map_err(|error| ReactError::Other(error.to_string()))?
                .is_none()
        );
        assert!(ledger.validate().is_ok());
        Ok(())
    }
}
