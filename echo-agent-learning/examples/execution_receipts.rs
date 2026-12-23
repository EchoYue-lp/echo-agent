//! 不使用账号、模型和用户数据。用合成输出展示取消之后仍可排空的原执行者。
use echo_agent::{
    execution::{
        ExecutionAdmission, ExecutionKind, ExecutionSettlement, ExecutionStatus, ExecutionStore,
        OutputChunk, OutputCursor, TerminalStatus,
    },
    sqlite::{DatabaseKind, SqliteDatabase, SqliteExecutionStore, ensure_execution_schema},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = SqliteDatabase::open_in_memory_core(DatabaseKind::Workspace, "demo", Some("local"))?;
    ensure_execution_schema(&db)?;
    let store = SqliteExecutionStore::new(db.clone());
    let lease = store.admit(ExecutionAdmission {
        execution_id: "local-worker".into(),
        scope_id: store.scope_id().into(),
        parent_execution_id: None,
        kind: ExecutionKind::Subagent,
        payload_ref: None,
    })?;
    store.mark_started(&lease)?;
    let cancel = store.request_cancel(&lease)?;
    assert!(cancel.newly_requested);
    assert_eq!(cancel.receipt.status, ExecutionStatus::Running);
    let cursor = OutputCursor {
        execution_id: lease.execution_id.clone(),
        stream_id: "stdout".into(),
        position: 0,
        byte_offset: 0,
    };
    let bytes = b"final\x00\xff";
    let end = store.append_output(
        &lease,
        OutputChunk {
            cursor: &cursor,
            bytes,
            is_terminal: true,
        },
    )?;
    let page = store
        .read_output_chunk(&cursor)?
        .ok_or("missing original output")?;
    assert_eq!(page.bytes, bytes);
    assert_eq!(page.next, end);
    assert!(page.is_terminal);
    let completion = ExecutionSettlement {
        status: TerminalStatus::Cancelled,
        reason: "worker_drained".into(),
    };
    let receipt = store.settle(&lease, completion.clone())?;
    let writes = db.committed_row_transactions();
    assert_eq!(receipt, store.settle(&lease, completion)?);
    assert_eq!(writes, db.committed_row_transactions());
    println!(
        "已读取 {} 字节，取消后完成排空，原回执修订号为 {}",
        end.byte_offset, receipt.revision
    );
    Ok(())
}
