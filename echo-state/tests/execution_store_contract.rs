//! 对真实 SQLite 单写者验证准入、状态、输出与跨进程恢复。
#![cfg(feature = "sqlite")]

use echo_core::error::{ReactError, Result};
use echo_core::execution::{
    CommandCellPersistence, ExecutionAdmission, ExecutionKind, ExecutionSettlement,
    ExecutionStatus, ExecutionStore, OutputChunk, OutputCursor, TerminalStatus, process_epoch,
};
use echo_core::tools::cell::{
    CommandCellArtifactStatus, CommandCellPhase, CommandCellSnapshot, CommandCellTerminalCause,
};
use echo_state::sqlite::{
    DatabaseKind, SqliteDatabase, SqliteExecutionStore, ensure_execution_schema,
};
use std::sync::{Arc, Barrier};

fn error(value: impl std::fmt::Display) -> ReactError {
    ReactError::Other(value.to_string())
}

fn store() -> Result<(SqliteDatabase, SqliteExecutionStore)> {
    let db = SqliteDatabase::open_in_memory_core(DatabaseKind::Workspace, "gen", Some("w"))?;
    ensure_execution_schema(&db)?;
    Ok((db.clone(), SqliteExecutionStore::new(db)))
}

fn request(id: &str) -> ExecutionAdmission {
    ExecutionAdmission {
        execution_id: id.into(),
        scope_id: "w".into(),
        parent_execution_id: None,
        kind: ExecutionKind::Model,
        payload_ref: None,
    }
}

#[test]
fn concurrent_admission_has_one_winner_and_no_foreign_write() -> Result<()> {
    let (_, store) = store()?;
    let barrier = Arc::new(Barrier::new(4));
    let jobs: Vec<_> = (0..4)
        .map(|_| {
            let store = store.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store.admit(request("one"))
            })
        })
        .collect();
    let mut owners = Vec::new();
    for job in jobs {
        if let Ok(lease) = job.join().map_err(|_| error("admission task failed"))? {
            owners.push(lease);
        }
    }
    assert_eq!(owners.len(), 1);
    let lease = owners.pop().ok_or_else(|| error("missing owner"))?;
    let mut wrong = lease.clone();
    wrong.owner.lease_id = "other".into();
    assert!(store.request_cancel(&wrong).is_err());
    assert!(store.mark_started(&wrong).is_err());
    wrong = lease.clone();
    wrong.owner.producer_epoch = "old".into();
    assert!(store.mark_started(&wrong).is_err());
    let mut foreign = request("foreign");
    foreign.scope_id = "w2".into();
    assert!(store.admit(foreign).is_err());
    assert!(store.receipt("foreign")?.is_none());
    let started = store.mark_started(&lease)?;
    assert_eq!(started.revision, 2);
    assert_eq!(started, store.mark_started(&lease)?);
    assert_eq!(started.producer_epoch, process_epoch());
    Ok(())
}

#[test]
fn cancellation_does_not_release_before_drain_and_settlement_replays() -> Result<()> {
    let (db, store) = store()?;
    let lease = store.admit(request("run"))?;
    store.mark_started(&lease)?;
    let cancel = store.request_cancel(&lease)?;
    assert!(cancel.newly_requested);
    assert_eq!(cancel.receipt.status, ExecutionStatus::Running);
    assert!(!store.request_cancel(&lease)?.newly_requested);
    let cursor = OutputCursor {
        execution_id: "run".into(),
        stream_id: "out".into(),
        position: 0,
        byte_offset: 0,
    };
    let chunk = OutputChunk {
        cursor: &cursor,
        bytes: "好".as_bytes(),
        is_terminal: false,
    };
    let next = store.append_output(&lease, chunk.clone())?;
    assert_eq!((next.position, next.byte_offset), (1, 3));
    let delivered = store
        .read_output_chunk(&cursor)?
        .ok_or_else(|| error("missing raw output"))?;
    assert_eq!(delivered.bytes, "好".as_bytes());
    assert_eq!(delivered.next, next);
    assert!(!delivered.is_terminal);
    assert_eq!(store.read_output_chunk(&next)?, None);
    assert!(
        store
            .read_output_chunk(&OutputCursor {
                byte_offset: 2,
                ..next.clone()
            })
            .is_err()
    );
    assert!(store.append_output(&lease, chunk).is_err());
    let mut wrong = next.clone();
    wrong.stream_id = "err".into();
    assert!(store.read_output_chunk(&wrong).is_err());
    assert!(
        store
            .append_output(
                &lease,
                OutputChunk {
                    cursor: &wrong,
                    bytes: b"late",
                    is_terminal: true
                }
            )
            .is_err()
    );
    let end = store.append_output(
        &lease,
        OutputChunk {
            cursor: &next,
            bytes: b"x",
            is_terminal: true,
        },
    )?;
    let eof = store
        .read_output_chunk(&next)?
        .ok_or_else(|| error("lost terminal output"))?;
    assert!(eof.is_terminal);
    assert_eq!(eof.next, end);
    assert_eq!(eof.bytes, b"x");
    let late = OutputChunk {
        cursor: &end,
        bytes: b"extra",
        is_terminal: false,
    };
    assert!(store.append_output(&lease, late.clone()).is_err());
    let state = |db: &SqliteDatabase| {
        db.read_blocking(None, |c| {
            c.query_row(
                "SELECT state FROM echo_exec_lease WHERE execution_id='run'",
                [],
                |r| r.get::<_, String>(0),
            )
            .map_err(error)
        })
    };
    assert_eq!(state(&db)?, "active");
    let terminal = ExecutionSettlement {
        status: TerminalStatus::Cancelled,
        reason: "drained".into(),
    };
    let receipt = store.settle(&lease, terminal.clone())?;
    assert_eq!(state(&db)?, "released");
    assert_eq!(receipt, store.settle(&lease, terminal)?);
    assert!(store.append_output(&lease, late).is_err());
    assert!(
        store
            .settle(
                &lease,
                ExecutionSettlement {
                    status: TerminalStatus::Settled,
                    reason: "different".into()
                }
            )
            .is_err()
    );
    assert_eq!(Some(receipt), store.receipt("run")?);
    Ok(())
}

#[test]
fn rollback_preserves_original_lease_and_partial_schema_is_rejected() -> Result<()> {
    let (db, store) = store()?;
    db.transaction_blocking(None,|tx|tx.execute_batch(
        "CREATE TRIGGER refuse_lease BEFORE INSERT ON echo_exec_lease BEGIN SELECT RAISE(ABORT,'inject lease failure'); END;"
    ).map_err(error))?;
    assert!(store.admit(request("failed")).is_err());
    assert!(store.receipt("failed")?.is_none());
    db.transaction_blocking(None, |tx| {
        tx.execute_batch("DROP TRIGGER refuse_lease").map_err(error)
    })?;
    let lease = store.admit(request("failed"))?;
    let started = store.mark_started(&lease)?;
    db.transaction_blocking(None,|tx|tx.execute_batch(
        "CREATE TRIGGER refuse_release BEFORE UPDATE OF state ON echo_exec_lease BEGIN SELECT RAISE(ABORT,'inject settlement failure'); END;"
    ).map_err(error))?;
    assert!(
        store
            .settle(
                &lease,
                ExecutionSettlement {
                    status: TerminalStatus::Settled,
                    reason: "done".into()
                }
            )
            .is_err()
    );
    assert_eq!(Some(started), store.receipt("failed")?);
    db.transaction_blocking(None, |tx| {
        tx.execute_batch("DROP INDEX idx_exec_recovery")
            .map_err(error)
    })?;
    assert!(ensure_execution_schema(&db).is_err());
    Ok(())
}

#[test]
fn command_cell_wait_failure_is_unknown_and_late_exit_cannot_replace_it() -> Result<()> {
    let (_, store) = store()?;
    let lease = store.prepare_cell("cell", Some("parent"))?;
    store.start_cell(&lease)?;
    store.cancel_cell(&lease)?;
    let mut snapshot = CommandCellSnapshot {
        cell_id: "cell".into(),
        name: "command".into(),
        phase: CommandCellPhase::Failed,
        terminal_cause: Some(CommandCellTerminalCause::WaitFailed),
        terminal_message: None,
        exit_code: None,
        total_output_bytes: 17,
        output_truncated: false,
        artifact_status: CommandCellArtifactStatus::NotRequested,
        artifact_message: None,
        output_artifact: None,
    };
    store.finish_cell(&lease, &snapshot)?;
    store.finish_cell(&lease, &snapshot)?;
    snapshot.exit_code = Some(0);
    assert!(store.finish_cell(&lease, &snapshot).is_err());
    assert_eq!(
        store.receipt("cell")?.map(|r| r.status),
        Some(ExecutionStatus::Terminal(TerminalStatus::Unknown))
    );
    Ok(())
}

#[test]
fn restart_reconciles_retired_owner_only_and_never_reissues_unknown() -> Result<()> {
    const CHILD: &str = "ECHO_EXEC_CONTRACT_ROOT";
    if let Some(path) = std::env::var_os(CHILD) {
        let db = SqliteDatabase::open_workspace_core(std::path::PathBuf::from(path), "gen", "w")?;
        ensure_execution_schema(&db)?;
        let store = SqliteExecutionStore::new(db);
        let live = store.admit(request("started"))?;
        store.mark_started(&live)?;
        let _queued = store.admit(request("queued"))?;
        assert!(store.reconcile_after_restart("w")?.is_empty());
        return Ok(());
    }
    let dir = std::env::temp_dir().join(format!("exec-contract-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).map_err(error)?;
    let path = dir.join("test.sqlite");
    let child = std::process::Command::new(std::env::current_exe().map_err(error)?)
        .args([
            "--exact",
            "restart_reconciles_retired_owner_only_and_never_reissues_unknown",
            "--test-threads=1",
        ])
        .env(CHILD, &path)
        .output()
        .map_err(error)?;
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
    {
        let db = SqliteDatabase::open_workspace_core(&path, "gen", "w")?;
        ensure_execution_schema(&db)?;
        let store = SqliteExecutionStore::new(db.clone());
        let current = store.admit(request("current"))?;
        store.mark_started(&current)?;
        assert!(store.reconcile_after_restart("other").is_err());
        let recovered = store.reconcile_after_restart("w")?;
        assert_eq!(recovered.len(), 2);
        assert_eq!(
            store.receipt("started")?.map(|r| r.status),
            Some(ExecutionStatus::Terminal(TerminalStatus::Unknown))
        );
        assert_eq!(
            store.receipt("queued")?.map(|r| r.status),
            Some(ExecutionStatus::Terminal(TerminalStatus::Cancelled))
        );
        assert_eq!(
            store.receipt("current")?.map(|r| r.status),
            Some(ExecutionStatus::Running)
        );
        assert!(store.reconcile_after_restart("w")?.is_empty());
        assert!(store.admit(request("started")).is_err());
        let retained=db.read_blocking(None,|c|c.query_row(
            "SELECT count(*) FROM echo_exec_lease WHERE execution_id='started' AND state='retained_unknown' AND released_at IS NULL",[],|r|r.get::<_,i64>(0)).map_err(error))?;
        assert_eq!(retained, 1);
    }
    std::fs::remove_dir_all(dir).map_err(error)?;
    Ok(())
}

#[test]
fn write_observation_counts_real_row_commits_and_skips_rejected_or_read_only_work() -> Result<()> {
    let (db, store) = store()?;
    let before = db.committed_row_transactions();
    let lease = store.admit(request("counted"))?;
    assert_eq!(db.committed_row_transactions(), before + 1);
    assert!(store.admit(request("counted")).is_err());
    let rejected = db.transaction_blocking(None, |tx| {
        tx.execute("UPDATE echo_exec_execution SET revision=revision+1", [])
            .map_err(error)?;
        Err::<(), _>(error("injected rollback"))
    });
    assert!(rejected.is_err());
    db.transaction_blocking(None, |_| Ok(()))?;
    assert_eq!(db.clone().committed_row_transactions(), before + 1);
    let running = store.mark_started(&lease)?;
    assert_eq!(running.revision, 2);
    assert_eq!(store.mark_started(&lease)?, running);
    assert_eq!(db.committed_row_transactions(), before + 2);
    Ok(())
}
