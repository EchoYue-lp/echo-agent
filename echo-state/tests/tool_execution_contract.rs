//! 使用真实执行库和原事务的工具合同。
#![cfg(feature = "sqlite")]

use echo_core::agent::{ToolInvocation, ToolInvocationRewrite};
use echo_core::error::{ReactError, Result};
use echo_core::execution::{ExecutionStatus, ExecutionStore, TerminalStatus};
use echo_core::tools::tool_execution::{
    CHUNK_PAGE_ROWS, STREAM_BATCH_BYTES, STREAM_BATCH_CHUNKS,
    ToolExecutionDetailChannel as Channel, ToolExecutionDetailChunk as Chunk, ToolExecutionRuntime,
    ToolExecutionStatus, ToolOutputCursor, ToolPageError,
};
use echo_core::tools::{ToolFailure, ToolFailureCategory, ToolResult, ToolSideEffect};
use echo_state::sqlite::{
    DatabaseKind, SqliteDatabase, SqliteExecutionStore, ensure_execution_schema,
    tool_execution as calls,
};
use serde_json::json;

fn error(e: impl std::fmt::Display) -> ReactError {
    ReactError::Other(e.to_string())
}

fn database() -> Result<SqliteDatabase> {
    let db = SqliteDatabase::open_in_memory_core(DatabaseKind::Workspace, "gen", Some("w"))?;
    ensure_execution_schema(&db)?;
    Ok(db)
}

fn invocation() -> ToolInvocation {
    ToolInvocation {
        requested_name: "run".into(),
        requested_args: json!({"input":"初始🙂"}),
        name: "execute".into(),
        args: json!({"input":"approved","n":u64::MAX}),
        rewrites: vec![ToolInvocationRewrite::Approval],
    }
}

#[test]
fn tool_batch_bounds_are_strict_and_rollback_preserves_the_uncommitted_batch() -> Result<()> {
    let db = database()?;
    db.transaction_blocking(None, |tx| {
        calls::admit_in(tx, "w", "one", None, "call", &invocation())?;
        calls::start_in(tx, "one")
    })?;
    let mut runtime = ToolExecutionRuntime::default();
    let mut writes = 0;
    let mut offset = 0;
    for index in 0..STREAM_BATCH_CHUNKS {
        let result = runtime.append("one", Channel::Stdout, "中", |batch, bytes| {
            assert_eq!(batch.len(), STREAM_BATCH_CHUNKS);
            assert_eq!(bytes, STREAM_BATCH_CHUNKS * 3);
            writes += 1;
            db.transaction_blocking(None, |tx| {
                calls::append_stream_in(tx, "one", 0, batch)?;
                Err(error("projection refused after append"))
            })
        });
        assert_eq!(result.is_err(), index + 1 == STREAM_BATCH_CHUNKS);
    }
    assert_eq!(writes, 1);
    assert_eq!(
        runtime.pending_bytes("one"),
        (STREAM_BATCH_CHUNKS * 3) as u64
    );
    db.read_blocking(None, |db| {
        assert_eq!(calls::stream_extent(db, "one")?, (0, false));
        Ok(())
    })?;
    let mut save = |batch: &[Chunk], bytes: usize| {
        assert!(bytes <= STREAM_BATCH_BYTES && batch.len() <= STREAM_BATCH_CHUNKS);
        offset =
            db.transaction_blocking(None, |tx| calls::append_stream_in(tx, "one", offset, batch))?;
        Ok::<(), ReactError>(())
    };
    let tail = "中文🙂".repeat(15_000);
    runtime.append("one", Channel::Stderr, &tail, &mut save)?;
    runtime.flush("one", save)?;
    assert_eq!(offset, (STREAM_BATCH_CHUNKS * 3 + tail.len()) as u64);
    assert_eq!(runtime.pending_bytes("one"), 0);
    db.transaction_blocking(None, |tx| {
        calls::finish_in(tx, "one", &ToolResult::success("terminal"))?;
        Ok(())
    })?;
    assert!(
        db.transaction_blocking(None, |tx| calls::append_stream_in(
            tx,
            "one",
            offset,
            &[Chunk {
                channel: Channel::Log,
                text: "late".into()
            }]
        ))
        .is_err()
    );
    db.read_blocking(None, |db| {
        let original = calls::load_field(db, "one", "stream", offset)?;
        assert_eq!(
            original,
            format!("{}{}", "中".repeat(STREAM_BATCH_CHUNKS), tail)
        );
        Ok(())
    })
}

#[test]
fn tool_pages_reject_wrong_source_offsets_gaps_and_tail_rewrites() -> Result<()> {
    let db = database()?;
    let result = ToolResult::success("a🙂中后");
    let (bytes, descriptor) = db.transaction_blocking(None, |tx| {
        let bytes = calls::admit_in(tx, "w", "one", None, "call", &invocation())?;
        let (descriptor, _) = calls::finish_in(tx, "one", &result)?;
        Ok((bytes, descriptor))
    })?;
    db.read_blocking(None, |db| {
        let json = calls::load_field(db, "one", "invocation", bytes)?;
        assert_eq!(calls::decode_invocation(&json, bytes)?, invocation());
        assert_eq!(
            calls::load_result(db, "one", &descriptor)?.output,
            result.output
        );
        let first = calls::read_page(
            db,
            "one",
            "output",
            None,
            4,
            true,
            Some(descriptor.output_bytes),
        )
        .map_err(error)?;
        assert_eq!(first.chunks.first().map(|c| c.text.as_str()), Some("a"));
        assert!(!first.complete);
        let cursor = first
            .next_cursor
            .as_deref()
            .ok_or_else(|| error("missing next cursor"))?;
        for (id, field) in [("one", "error"), ("two", "output")] {
            assert!(matches!(
                calls::read_page(db, id, field, Some(cursor), 4, true, None),
                Err(ToolPageError::InvalidCursor(_))
            ));
        }
        for (position, offset, consumed) in [(0, 2, 2), (0, 1, 5), (9, 0, descriptor.output_bytes)]
        {
            let cursor = ToolOutputCursor {
                position,
                offset,
                consumed,
            }
            .encode("one", "output");
            assert!(matches!(
                calls::read_page(
                    db,
                    "one",
                    "output",
                    Some(&cursor),
                    4,
                    true,
                    Some(descriptor.output_bytes)
                ),
                Err(ToolPageError::InvalidCursor(_))
            ));
        }
        Ok(())
    })?;
    db.transaction_blocking(None, |tx| {
        tx.execute(
            "UPDATE echo_exec_output_chunk SET byte_offset=1 WHERE stream_id='output'",
            [],
        )
        .map_err(error)?;
        assert!(calls::load_result(tx, "one", &descriptor).is_err());
        Ok(())
    })
}

#[test]
fn owner_loss_and_possible_effects_cannot_be_replayed() -> Result<()> {
    let db = database()?;
    let store = SqliteExecutionStore::new(db.clone());
    for id in ["lost", "partial"] {
        db.transaction_blocking(None, |tx| {
            calls::admit_in(tx, "w", id, None, "call", &invocation())?;
            calls::start_in(tx, id)?;
            if id == "lost" {
                assert_eq!(calls::recover_in(tx, id)?, ToolExecutionStatus::Unknown);
            } else {
                let result = ToolResult::error("offline").with_failure(
                    ToolFailure::new(ToolFailureCategory::Transient)
                        .with_side_effect(ToolSideEffect::Possible),
                );
                let (descriptor, _) = calls::finish_in(tx, id, &result)?;
                assert!(!calls::load_result(tx, id, &descriptor)?.success);
            }
            Ok(())
        })?;
        assert_eq!(
            store.receipt(id)?.map(|r| r.status),
            Some(ExecutionStatus::Terminal(TerminalStatus::Unknown))
        );
        assert!(
            db.transaction_blocking(None, |tx| calls::start_in(tx, id))
                .is_err()
        );
        assert!(
            db.transaction_blocking(None, |tx| calls::finish_in(
                tx,
                id,
                &ToolResult::success("late")
            ))
            .is_err()
        );
        db.read_blocking(None, |db| {
            let state:(String,String)=db.query_row("SELECT effect_state,state FROM echo_exec_tool_call JOIN echo_exec_lease USING(execution_id) WHERE execution_id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?))).map_err(error)?;
            assert_eq!(state,("unknown".into(),"retained_unknown".into()));
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn stream_page_limits_rows_without_claiming_an_early_terminal() -> Result<()> {
    let db = database()?;
    db.transaction_blocking(None, |tx| {
        calls::admit_in(tx, "w", "rows", None, "call", &invocation())?;
        let chunks = vec![
            Chunk {
                channel: Channel::Log,
                text: "x".into()
            };
            CHUNK_PAGE_ROWS + 1
        ];
        let mut offset = 0;
        for batch in chunks.chunks(STREAM_BATCH_CHUNKS) {
            offset = calls::append_stream_in(tx, "rows", offset, batch)?;
        }
        calls::finish_in(tx, "rows", &ToolResult::success(""))?;
        let page = calls::read_page(tx, "rows", "stream", None, usize::MAX, true, Some(offset))
            .map_err(error)?;
        assert_eq!(page.chunks.len(), CHUNK_PAGE_ROWS);
        assert!(!page.complete);
        let next = calls::read_page(
            tx,
            "rows",
            "stream",
            page.next_cursor.as_deref(),
            usize::MAX,
            true,
            Some(offset),
        )
        .map_err(error)?;
        assert_eq!(next.chunks.len(), 1);
        assert!(next.complete && next.next_cursor.is_none());
        Ok(())
    })
}
