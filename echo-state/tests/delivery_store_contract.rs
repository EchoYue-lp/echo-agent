//! Business delivery contract acceptance for the SQLite backend.
//!
//! These are real database tests (workspace in-memory and reopened file
//! databases) for the five facts the delivery lane must prove: claim/settle then
//! restart-by-query, conditional claim, late-attempt rejection, unknown external
//! effects staying unconfirmed, and idempotent admission.

use chrono::Utc;
use echo_core::error::ReactError;
use echo_state::delivery::{
    DeliveryEnvelope, DeliveryOutcome, DeliveryPhase, DeliveryRoute, DeliverySettlement,
    DeliveryStore, DeliveryStoreError, DeliveryTransition, SqliteDeliveryStore,
    ensure_delivery_schema,
};
use echo_state::sqlite::{DatabaseKind, SqliteDatabase};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct TestRoute {
    conversation: String,
}

impl DeliveryRoute for TestRoute {
    fn validate(&self) -> echo_core::error::Result<()> {
        if self.conversation.trim().is_empty() {
            return Err(ReactError::Other("test route is empty".to_string()));
        }
        Ok(())
    }
}

fn route() -> TestRoute {
    TestRoute {
        conversation: "conversation".to_string(),
    }
}

fn envelope(message_id: &str, payload: &str) -> DeliveryEnvelope<TestRoute, String> {
    DeliveryEnvelope::new(message_id, route(), payload.to_string())
}

fn open_memory() -> std::result::Result<SqliteDatabase, String> {
    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "delivery-tests",
        Some("workspace-a"),
    )
    .map_err(|error| error.to_string())?;
    ensure_delivery_schema(&database).map_err(|error| error.to_string())?;
    Ok(database)
}

fn store(database: SqliteDatabase) -> SqliteDeliveryStore<TestRoute, String> {
    SqliteDeliveryStore::new(database, "workspace-a", route(), "workspace-a:conversation")
}

/// Temporary directory that removes itself, so a failing assertion cannot
/// leave a SQLite file behind.
struct TempRoot(PathBuf);

impl TempRoot {
    fn create() -> std::result::Result<Self, String> {
        let path = std::env::temp_dir().join(format!("echo-delivery-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).map_err(|error| error.to_string())?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_file(path: &Path) -> std::result::Result<SqliteDatabase, String> {
    let database =
        SqliteDatabase::open_workspace(path.join("state.sqlite"), "delivery-tests", "workspace-a")
            .map_err(|error| error.to_string())?;
    ensure_delivery_schema(&database).map_err(|error| error.to_string())?;
    Ok(database)
}

fn attempt_rows(database: &SqliteDatabase) -> std::result::Result<i64, String> {
    database
        .read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT COUNT(*) FROM echo_agent_delivery_attempt WHERE scope_id = 'workspace-a'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| ReactError::Other(error.to_string()))
        })
        .map_err(|error| error.to_string())
}

#[test]
fn claim_settle_then_restart_reads_current_state_without_replay() -> std::result::Result<(), String>
{
    let root = TempRoot::create()?;
    let first = store(open_file(root.path())?);
    let admission = first
        .enqueue(envelope("restart-message", "ask the target"), Utc::now())
        .map_err(|error| error.to_string())?;
    assert!(!admission.duplicate);
    assert_eq!(admission.record.phase, DeliveryPhase::Persisted);

    let claim = first
        .claim_next(Utc::now())
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "claim is missing".to_string())?;
    assert_eq!(claim.attempt, 1);
    assert_eq!(claim.message_id, "restart-message");
    let turn_id = "turn-restart".to_string();
    for transition in [
        DeliveryTransition::effect_started(turn_id.clone()),
        DeliveryTransition::mailbox_accepted(turn_id.clone()),
        DeliveryTransition::drained(turn_id.clone()),
        DeliveryTransition::settled(DeliverySettlement::terminal(
            Some(turn_id),
            DeliveryOutcome::Completed,
            Some(true),
            None,
            None,
        )),
    ] {
        first
            .transition(&claim, transition, Utc::now())
            .map_err(|error| error.to_string())?;
    }
    let settled = first
        .record("restart-message")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "settled record is missing".to_string())?;
    assert_eq!(settled.phase, DeliveryPhase::TurnSettled);
    assert!(settled.terminal);
    assert!(settled.drained);
    assert_eq!(settled.outcome, Some(DeliveryOutcome::Completed));
    let cursor_before = first.cursor().map_err(|error| error.to_string())?;
    drop(first);

    // Reopen the same file: recovery reads the current rows, it never
    // replays a history.
    let restarted = store(open_file(root.path())?);
    let records = restarted.records().map_err(|error| error.to_string())?;
    assert_eq!(records.len(), 1);
    assert_eq!(
        records.first().map(|record| record.message_id.as_str()),
        Some("restart-message")
    );
    assert_eq!(
        records.first().map(|record| record.phase),
        Some(DeliveryPhase::TurnSettled)
    );
    assert_eq!(
        records.first().map(|record| record.attempt),
        Some(1),
        "the settled attempt identity survives the restart"
    );
    assert!(
        restarted
            .pending()
            .map_err(|error| error.to_string())?
            .is_empty()
    );
    assert!(
        restarted
            .claim_next(Utc::now())
            .map_err(|error| error.to_string())?
            .is_none()
    );
    assert!(
        restarted
            .in_flight()
            .map_err(|error| error.to_string())?
            .is_none()
    );
    assert_eq!(
        restarted.cursor().map_err(|error| error.to_string())?,
        cursor_before,
        "restart must not invent delivery facts"
    );
    Ok(())
}

#[test]
fn concurrent_claims_never_share_an_attempt_identity() -> std::result::Result<(), String> {
    let database = open_memory()?;
    let first = Arc::new(store(database.clone()));
    let second = Arc::new(store(database.clone()));
    first
        .enqueue(envelope("cas-message", "only once"), Utc::now())
        .map_err(|error| error.to_string())?;
    let start = Arc::new(std::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for candidate in [Arc::clone(&first), Arc::clone(&second)] {
        let start = Arc::clone(&start);
        handles.push(std::thread::spawn(move || {
            start.wait();
            candidate.claim_next(Utc::now())
        }));
    }
    let mut granted = Vec::new();
    for handle in handles {
        let claim = handle
            .join()
            .map_err(|_| "claim thread panicked".to_string())?
            .map_err(|error| error.to_string())?;
        if let Some(claim) = claim {
            granted.push(claim);
        }
    }
    assert_eq!(
        granted.len(),
        2,
        "both writers serialize on the current row; neither loses its claim"
    );
    // The compare-and-set is per attempt: one claim owns attempt 1, the other
    // attempt 2, and `UNIQUE (scope_id, delivery_id, attempt)` proves the store
    // never handed the same attempt identity to two writers.
    let mut attempts = granted
        .iter()
        .map(|claim| claim.attempt)
        .collect::<Vec<_>>();
    attempts.sort_unstable();
    assert_eq!(attempts, vec![1, 2]);
    let distinct = granted
        .iter()
        .map(|claim| claim.attempt_id.clone())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(distinct.len(), 2, "attempt identities must stay distinct");
    assert_eq!(
        attempt_rows(&database)?,
        2,
        "each granted claim wrote exactly one attempt row"
    );
    let newer = granted
        .iter()
        .find(|claim| claim.attempt == 2)
        .ok_or_else(|| "newer claim is missing".to_string())?;
    let older = granted
        .iter()
        .find(|claim| claim.attempt == 1)
        .ok_or_else(|| "older claim is missing".to_string())?;
    let current = first
        .record("cas-message")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "record is missing".to_string())?;
    assert_eq!(
        current.attempt_id.as_deref(),
        Some(newer.attempt_id.as_str())
    );
    // The loser of the compare-and-set cannot settle over the newer attempt.
    let stale = first.transition(
        older,
        DeliveryTransition::settled(DeliverySettlement::terminal(
            None,
            DeliveryOutcome::Completed,
            Some(true),
            None,
            None,
        )),
        Utc::now(),
    );
    assert!(
        matches!(&stale, Err(DeliveryStoreError::StaleClaim { attempt_id, .. }) if attempt_id == &older.attempt_id),
        "the stale claim must be rejected, got {stale:?}"
    );
    Ok(())
}

#[test]
fn late_attempt_settlement_is_rejected_and_never_overwrites_the_new_attempt()
-> std::result::Result<(), String> {
    let database = open_memory()?;
    let store = store(database);
    store
        .enqueue(envelope("late-message", "retry then settle"), Utc::now())
        .map_err(|error| error.to_string())?;
    let first = store
        .claim_next(Utc::now())
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "first claim is missing".to_string())?;
    store
        .transition(
            &first,
            DeliveryTransition::effect_started("turn-late-1"),
            Utc::now(),
        )
        .map_err(|error| error.to_string())?;
    store
        .transition(
            &first,
            DeliveryTransition::deferred("mailbox busy", Utc::now()),
            Utc::now(),
        )
        .map_err(|error| error.to_string())?;
    let second = store
        .claim_next(Utc::now())
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "second claim is missing".to_string())?;
    assert_eq!(second.attempt, 2);

    let late = store.transition(
        &first,
        DeliveryTransition::settled(DeliverySettlement::terminal(
            Some("turn-late-1".to_string()),
            DeliveryOutcome::Completed,
            Some(true),
            None,
            None,
        )),
        Utc::now(),
    );
    assert!(
        matches!(&late, Err(DeliveryStoreError::StaleClaim { attempt_id, .. }) if attempt_id == &first.attempt_id),
        "late attempt must be rejected as stale, got {late:?}"
    );
    let current = store
        .record("late-message")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "record is missing".to_string())?;
    assert_eq!(current.phase, DeliveryPhase::Claimed);
    assert_eq!(current.attempt, 2);
    assert_eq!(
        current.attempt_id.as_deref(),
        Some(second.attempt_id.as_str())
    );
    assert!(!current.terminal);

    store
        .transition(
            &second,
            DeliveryTransition::settled(DeliverySettlement::terminal(
                None,
                DeliveryOutcome::Completed,
                Some(true),
                None,
                None,
            )),
            Utc::now(),
        )
        .map_err(|error| error.to_string())?;
    let settled = store
        .record("late-message")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "settled record is missing".to_string())?;
    assert_eq!(settled.phase, DeliveryPhase::TurnSettled);
    assert_eq!(settled.attempt, 2);
    Ok(())
}

#[test]
fn unknown_external_effect_stays_unconfirmed_and_is_not_resent_after_restart()
-> std::result::Result<(), String> {
    let root = TempRoot::create()?;
    let first = store(open_file(root.path())?);
    first
        .enqueue(envelope("unknown-effect", "send once"), Utc::now())
        .map_err(|error| error.to_string())?;
    let claim = first
        .claim_next(Utc::now())
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "claim is missing".to_string())?;
    first
        .transition(
            &claim,
            DeliveryTransition::effect_started("turn-unknown"),
            Utc::now(),
        )
        .map_err(|error| error.to_string())?;
    drop(first);

    let restarted = store(open_file(root.path())?);
    let in_flight = restarted
        .in_flight()
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "in-flight attempt must survive the restart".to_string())?;
    assert_eq!(in_flight.claim.attempt_id, claim.attempt_id);
    assert!(in_flight.effect_started);
    assert_eq!(in_flight.turn_id, "turn-unknown");
    assert!(
        restarted
            .claim_next(Utc::now())
            .map_err(|error| error.to_string())?
            .is_none(),
        "an unconfirmed external effect must not be re-claimed"
    );
    let unfinished = restarted
        .record("unknown-effect")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "record is missing".to_string())?;
    assert_eq!(unfinished.phase, DeliveryPhase::EffectStarted);
    assert!(!unfinished.terminal);

    // The owner keeps it unconfirmed instead of silently retrying it.
    restarted
        .transition(
            &in_flight.claim,
            DeliveryTransition::settled(DeliverySettlement::terminal(
                Some(in_flight.turn_id),
                DeliveryOutcome::OutcomeUnknown,
                Some(true),
                Some("external effect outcome is unknown".to_string()),
                None,
            )),
            Utc::now(),
        )
        .map_err(|error| error.to_string())?;
    let settled = restarted
        .record("unknown-effect")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "settled record is missing".to_string())?;
    assert_eq!(settled.phase, DeliveryPhase::TurnSettled);
    assert_eq!(settled.outcome, Some(DeliveryOutcome::OutcomeUnknown));
    assert!(
        restarted
            .claim_next(Utc::now())
            .map_err(|error| error.to_string())?
            .is_none()
    );
    Ok(())
}

#[test]
fn idempotent_admission_keeps_one_identity_and_its_original_content()
-> std::result::Result<(), String> {
    let database = open_memory()?;
    let store = store(database.clone());
    let first = store
        .enqueue(envelope("idempotent-message", "original"), Utc::now())
        .map_err(|error| error.to_string())?;
    assert!(!first.duplicate);
    let repeated = store
        .enqueue(envelope("idempotent-message", "original"), Utc::now())
        .map_err(|error| error.to_string())?;
    assert!(repeated.duplicate);
    assert_eq!(repeated.record.persisted_at, first.record.persisted_at);
    let conflicting = store
        .enqueue(envelope("idempotent-message", "different"), Utc::now())
        .map_err(|error| error.to_string())?;
    assert!(
        conflicting.duplicate,
        "the identity is retained; the caller decides the content conflict"
    );
    assert_eq!(conflicting.record.payload, "original".to_string());
    assert_eq!(store.records().map_err(|error| error.to_string())?.len(), 1);
    assert_eq!(attempt_rows(&database)?, 0);
    let cursor = store.cursor().map_err(|error| error.to_string())?;
    assert!(cursor > 0);
    assert_eq!(
        store.cursor().map_err(|error| error.to_string())?,
        cursor,
        "a duplicate admission is not a new delivery fact"
    );
    Ok(())
}
