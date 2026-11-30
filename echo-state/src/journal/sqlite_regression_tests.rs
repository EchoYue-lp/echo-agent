//! 原 SQLite journal 审查反例：事实与派生结算、持久行完整性和 binding。

use super::*;
use crate::journal::{TestContext, TestResult};
use crate::sqlite::{DatabaseKind, get_content};

fn fixture() -> TestResult<(SqliteDatabase, SqliteEventJournal<u64>)> {
    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "journal-regression-generation",
        Some("journal-regression-workspace"),
    )
    .test_context("create isolated SQLite database")?;
    let journal = SqliteEventJournal::open(database.clone(), "stream", "namespace")
        .test_context("create stream")?;
    Ok((database, journal))
}

fn prepared(events: Vec<u64>) -> TestResult<PreparedJournalBatch<u64>> {
    PreparedJournalBatch::new(events).test_context("prepare batch")
}

fn execute(database: &SqliteDatabase, sql: &str) -> TestResult {
    database
        .transaction_blocking(None, |connection| {
            connection
                .execute_batch(sql)
                .map_err(|error| memory_io_error("inject SQL fault", error))?;
            Ok(())
        })
        .test_context("inject SQL fault")
}

#[test]
fn committed_batch_callback_error_cannot_be_not_committed() -> TestResult {
    let (_, journal) = fixture()?;
    let batch = prepared(vec![1])?;
    journal
        .append_batch(batch.clone())
        .test_context("seed facts")?;
    let result = journal.append_batch_with_projection(batch.clone(), &mut |_| {
        Err(ReactError::Other("invalid replay reducer input".into()))
    });
    assert!(
        !matches!(result, Err(JournalBatchAppendError::NotCommitted { .. })),
        "callback rejection cannot erase an already committed identity: {result:?}"
    );
    let receipt = result.test_context("settle existing committed facts")?;
    assert_eq!(
        receipt.receipt().commit_status(),
        JournalBatchCommitStatus::AlreadyCommitted
    );
    assert!(matches!(
        receipt.checkpoint(),
        CheckpointApplyStatus::Degraded { .. }
    ));
    assert!(matches!(
        journal.lookup_batch(&batch)?,
        JournalBatchLookup::AlreadyCommitted(_)
    ));
    Ok(())
}

#[test]
fn existing_batch_failed_commit_cannot_confirm_staged_checkpoint() -> TestResult {
    let (database, journal) = fixture()?;
    let batch = prepared(vec![1])?;
    journal
        .append_batch(batch.clone())
        .test_context("seed facts")?;
    // The derived INSERT succeeds; only the real outer COMMIT fails its
    // deferred foreign-key constraint. The original fact transaction remains.
    execute(
        &database,
        "CREATE TABLE echo_agent_test_commit_fault (
        id INTEGER PRIMARY KEY,
        content_id TEXT REFERENCES echo_agent_content_blob(content_id) DEFERRABLE INITIALLY DEFERRED
    );
    CREATE TRIGGER echo_agent_test_reject_commit AFTER INSERT ON echo_agent_read_projection
    BEGIN INSERT INTO echo_agent_test_commit_fault VALUES (1, 'missing-content'); END;",
    )?;
    let receipt = journal
        .append_batch_with_projection(batch.clone(), &mut |_| {
            Ok(Some(ProjectionCheckpoint::new(
                serde_json::json!({"total": 1}),
                1,
            )))
        })
        .test_context("settle old batch after actual failed COMMIT")?;
    let checkpoints = SqliteCheckpointStore::<serde_json::Value>::open(database, "stream");
    assert!(
        checkpoints.load()?.is_none(),
        "the actual outer rollback removed the staged checkpoint"
    );
    assert_eq!(
        journal.last_sequence(),
        1,
        "original facts remain committed"
    );
    assert!(
        matches!(receipt.checkpoint(), CheckpointApplyStatus::Degraded { .. }),
        "an original committed batch cannot prove this checkpoint committed: {receipt:?}"
    );
    assert_eq!(
        receipt.receipt().commit_status(),
        JournalBatchCommitStatus::AlreadyCommitted
    );
    Ok(())
}

#[test]
fn lookup_refuses_missing_committed_event_row() -> TestResult {
    let (database, journal) = fixture()?;
    let batch = prepared(vec![1, 2])?;
    journal
        .append_batch(batch.clone())
        .test_context("seed facts")?;
    execute(
        &database,
        "DELETE FROM echo_agent_journal_event
        WHERE stream_id = 'stream' AND sequence = x'0000000000000002'",
    )?;
    assert!(
        journal.lookup_batch(&batch).is_err(),
        "receipt payloads cannot substitute for missing fact rows"
    );
    Ok(())
}

#[test]
fn lookup_refuses_changed_event_payload_reference() -> TestResult {
    let (database, journal) = fixture()?;
    let batch = prepared(vec![1, 2])?;
    journal
        .append_batch(batch.clone())
        .test_context("seed facts")?;
    execute(
        &database,
        "UPDATE echo_agent_journal_event SET payload_content_id = (
        SELECT payload_content_id FROM echo_agent_journal_event
        WHERE stream_id = 'stream' AND sequence = x'0000000000000002')
        WHERE stream_id = 'stream' AND sequence = x'0000000000000001'",
    )?;
    assert!(
        journal.lookup_batch(&batch).is_err(),
        "the event row must agree with its original receipt reference"
    );
    Ok(())
}

#[test]
fn replay_refuses_incomplete_tail_before_authoritative_head() -> TestResult {
    let (database, journal) = fixture()?;
    journal
        .append_batch(prepared(vec![1, 2])?)
        .test_context("seed facts")?;
    execute(
        &database,
        "DELETE FROM echo_agent_journal_event
        WHERE stream_id = 'stream' AND sequence = x'0000000000000002'",
    )?;
    assert!(
        journal.replay_after(0, 10).is_err(),
        "EOF before frozen head cannot be a complete replay page"
    );
    assert!(
        journal.replay_after(1, 10).is_err(),
        "an empty page below the head is a gap"
    );
    Ok(())
}

#[test]
fn replay_refuses_payload_reference_disagreeing_with_receipt() -> TestResult {
    let (database, journal) = fixture()?;
    journal
        .append_batch(prepared(vec![1, 2])?)
        .test_context("seed facts")?;
    execute(
        &database,
        "UPDATE echo_agent_journal_event SET payload_content_id = (
        SELECT payload_content_id FROM echo_agent_journal_event
        WHERE stream_id = 'stream' AND sequence = x'0000000000000002')
        WHERE stream_id = 'stream' AND sequence = x'0000000000000001'",
    )?;
    assert!(
        journal.replay_after(0, 1).is_err(),
        "a decodable but substituted payload is not the original fact"
    );
    Ok(())
}

#[test]
fn corrupt_binding_never_becomes_an_optional_diagnostic() -> TestResult {
    let cases = [
        "codec",
        "json",
        "version",
        "stream",
        "namespace",
        "event_codec",
    ];
    let mut accepted = Vec::new();
    for case in cases {
        let (database, journal) = fixture()?;
        database.transaction_blocking(None, |connection| {
            let content_id: String = connection.query_row(
                "SELECT binding_content_id FROM echo_agent_journal_stream WHERE stream_id = 'stream'",
                [], |row| row.get(0),
            ).map_err(|error| memory_io_error("read binding reference", error))?;
            let (_, payload) = get_content(connection, &content_id)?.ok_or_else(|| ReactError::Other("binding absent".into()))?;
            let mut binding: serde_json::Value = serde_json::from_slice(&payload).map_err(|error| ReactError::Other(error.to_string()))?;
            let codec = if case == "codec" { "invalid-codec" } else { BINDING_CODEC };
            match case {
                "version" => binding["schema_version"] = serde_json::json!(999),
                "stream" => binding["stream_id"] = serde_json::json!("foreign-stream"),
                "namespace" => binding["namespace"] = serde_json::json!("foreign-namespace"),
                "event_codec" => binding["event_codec"] = serde_json::json!("invalid-event-codec"),
                _ => {}
            }
            let payload = if case == "json" { b"invalid JSON".to_vec() } else {
                serde_json::to_vec(&binding).map_err(|error| ReactError::Other(error.to_string()))?
            };
            let content_id = put_content(connection, codec, &payload)?;
            connection.execute("UPDATE echo_agent_journal_stream SET binding_content_id = ?1 WHERE stream_id = 'stream'", params![content_id])
                .map_err(|error| memory_io_error("replace binding reference", error))?;
            Ok(())
        })?;
        if SqliteEventJournal::<u64>::open(database, "stream", "namespace").is_ok() {
            accepted.push(format!("open:{case}"));
        }
        if journal.reopen().is_ok() {
            accepted.push(format!("reopen:{case}"));
        }
    }
    assert!(
        accepted.is_empty(),
        "corrupt bindings accepted: {accepted:?}"
    );
    Ok(())
}

#[test]
fn joint_checkpoint_cannot_advance_past_committed_stream_head() -> TestResult {
    let (database, journal) = fixture()?;
    let receipt = journal
        .append_batch_with_projection(prepared(vec![1])?, &mut |_| {
            Ok(Some(ProjectionCheckpoint::new(
                serde_json::json!({"total": 1}),
                2,
            )))
        })
        .test_context("settle fact with invalid checkpoint boundary")?;
    assert_eq!(journal.last_sequence(), 1, "the fact commit remains real");
    assert!(
        matches!(receipt.checkpoint(), CheckpointApplyStatus::Degraded { .. }),
        "joint checkpoint head+1 must not be reported Saved: {receipt:?}"
    );
    let checkpoints = SqliteCheckpointStore::<serde_json::Value>::open(database, "stream");
    assert!(
        checkpoints.load()?.is_none(),
        "invalid coverage cannot persist"
    );
    Ok(())
}

#[test]
fn review_followup_pruned_existing_batch_never_becomes_retry_safe() -> TestResult {
    let (database, journal) = fixture()?;
    let batch = prepared(vec![1])?;
    journal
        .append_batch(batch.clone())
        .test_context("seed committed facts")?;
    let mut staged = None;
    let failed: Result<()> = database.transaction_blocking(None, |connection| {
        staged = Some(
            journal
                .write_frame(connection, &batch, &mut |_| Ok(None))
                .map_err(|error| ReactError::Other(error.message()))?,
        );
        Err(ReactError::Other(
            "injected old projection transaction rejection".into(),
        ))
    });
    assert!(failed.is_err());
    let staged = staged.ok_or_else(|| crate::journal::test_failure("no staged old receipt"))?;
    assert_eq!(
        staged.receipt.commit_status(),
        JournalBatchCommitStatus::AlreadyCommitted
    );
    journal
        .prune_batches_before(2)
        .test_context("legitimate prune between failed owner and lookup")?;
    let result = journal.reconcile_after_owner_error(
        batch,
        staged,
        &ReactError::Other("owner rejected".into()),
    );
    assert!(
        matches!(result, Err(JournalBatchAppendError::OutcomeUnknown { .. })),
        "absence after legitimate prune cannot prove these committed facts never existed: {result:?}"
    );
    Ok(())
}

#[test]
fn review_followup_binding_payload_must_match_its_original_checksum() -> TestResult {
    let (database, _) = fixture()?;
    database.transaction_blocking(None, |connection| {
        let original: Vec<u8> = connection.query_row(
            "SELECT payload FROM echo_agent_content_blob WHERE content_id = (
                SELECT binding_content_id FROM echo_agent_journal_stream WHERE stream_id = 'stream')",
            [], |row| row.get(0),
        ).map_err(|error| memory_io_error("read original binding", error))?;
        let original = String::from_utf8(original).map_err(|error| ReactError::Other(error.to_string()))?;
        assert!(original.contains("\"event_type\":\"u64\""));
        let changed = original.replace("\"event_type\":\"u64\"", "\"event_type\":\"i64\"");
        assert_eq!(original.len(), changed.len());
        connection.execute("UPDATE echo_agent_content_blob SET payload = ?1 WHERE content_id = (
            SELECT binding_content_id FROM echo_agent_journal_stream WHERE stream_id = 'stream')",
            params![changed.as_bytes()],
        ).map_err(|error| memory_io_error("change type without changing original checksum", error))?;
        Ok(())
    })?;
    let result = SqliteEventJournal::<i64>::open(database, "stream", "namespace");
    assert!(
        result.is_err(),
        "a rewritten binding cannot authorize a different event type: {result:?}"
    );
    Ok(())
}

#[test]
fn review_followup_checkpoint_proof_must_validate_original_content() -> TestResult {
    let (database, journal) = fixture()?;
    let batch = prepared(vec![1])?;
    let mut staged = None;
    database.transaction_blocking(None, |connection| {
        staged = Some(
            journal
                .write_frame(connection, &batch, &mut |_| {
                    Ok(Some(ProjectionCheckpoint::new(
                        serde_json::json!({"n": 1}),
                        1,
                    )))
                })
                .map_err(|error| ReactError::Other(error.message()))?,
        );
        Ok(())
    })?;
    execute(&database, "UPDATE echo_agent_content_blob SET payload = CAST('{\"n\":2}' AS BLOB)
        WHERE content_id = (SELECT state_content_id FROM echo_agent_read_projection WHERE stream_id = 'stream')")?;
    let staged =
        staged.ok_or_else(|| crate::journal::test_failure("no committed checkpoint proof"))?;
    let result = journal
        .reconcile_after_owner_error(
            batch,
            staged,
            &ReactError::Other("post-commit observer failed".into()),
        )
        .test_context("reconcile facts separately from corrupted derived content")?;
    assert!(
        matches!(result.checkpoint(), CheckpointApplyStatus::Degraded { .. }),
        "matching row references do not prove corrupted checkpoint contents saved: {result:?}"
    );
    let checkpoints = SqliteCheckpointStore::<serde_json::Value>::open(database, "stream");
    assert!(
        checkpoints.load().is_err(),
        "load must also validate the original checksum"
    );
    Ok(())
}
