//! 一个 SQLite 单写者下的通用执行事实与租约。
//!
//! 带 `_in` 的入口参加调用者已有的短事务。所有执行状态和租约的变更
//! 要么一起提交，要么一起回滚。没有后台写者或独立的重放日志。

use super::{SqliteDatabase, decode_sequence, encode_sequence, put_content};
use echo_core::error::{ReactError, Result};
use echo_core::execution::{
    CancelReceipt, CommandCellCompletion, CommandCellPersistence, CommandCellRecovery,
    ExecutionAdmission, ExecutionKind, ExecutionLease, ExecutionOwner, ExecutionReceipt,
    ExecutionRecovery, ExecutionSettlement, ExecutionStatus, ExecutionStore, OutputChunk,
    OutputCursor, TerminalStatus, process_epoch,
};
use echo_core::tools::cell::{CommandCellPhase, CommandCellTerminalCause};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use uuid::Uuid;

pub const EXECUTION_DDL: &str = include_str!("execution.sql");

fn error(message: impl std::fmt::Display) -> ReactError {
    ReactError::Other(format!("execution store: {message}"))
}

fn required(text: &str) -> Result<()> {
    if text.trim().is_empty() || text.contains('\0') {
        return Err(error("empty or invalid identity"));
    }
    Ok(())
}

fn changed(rows: usize) -> Result<()> {
    if rows != 1 {
        return Err(error("execution state or owner no longer matches"));
    }
    Ok(())
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// 给独立的框架数据库启用执行存储。应用格式在创建事务中一次性注册 DDL。
pub fn ensure_execution_schema(database: &SqliteDatabase) -> Result<()> {
    database.transaction_blocking(None, |tx| {
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name GLOB 'echo_exec_*')",
            [], |row| row.get(0),
        ).map_err(error)?;
        if !exists {
            tx.execute_batch(EXECUTION_DDL).map_err(error)?;
        }
        validate_execution_schema(tx)
    })
}

fn schema_objects(db: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = db
        .prepare(
            "SELECT name,sql FROM sqlite_schema WHERE tbl_name GLOB 'echo_exec_*'
         AND type IN ('table','index') AND sql IS NOT NULL ORDER BY name",
        )
        .map_err(error)?;
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(error)?
        .collect::<rusqlite::Result<_>>()
        .map_err(error)
}

/// 只读检查。部分缺表或索引不触发自动重建。
pub fn validate_execution_schema(db: &Connection) -> Result<()> {
    type Expected = std::result::Result<Vec<(String, String)>, String>;
    static EXPECTED: std::sync::OnceLock<Expected> = std::sync::OnceLock::new();
    let expected = EXPECTED
        .get_or_init(|| {
            let build = || {
                let connection = Connection::open_in_memory().map_err(error)?;
                connection.execute_batch(EXECUTION_DDL).map_err(error)?;
                schema_objects(&connection)
            };
            build().map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(error)?;
    if &schema_objects(db)? != expected {
        return Err(error("incomplete or incompatible execution schema"));
    }
    Ok(())
}

#[derive(Clone)]
pub struct SqliteExecutionStore {
    database: SqliteDatabase,
}

impl SqliteExecutionStore {
    pub fn new(database: SqliteDatabase) -> Self {
        Self { database }
    }

    pub fn scope_id(&self) -> &str {
        self.database.workspace_id().unwrap_or("user")
    }

    /// 按原始游标读取一个有界块。None 仅表示当前没有更多输出。
    /// 工具的结构化输出必须通过其字段描述符读取，不能当作原始字节流。
    pub fn read_output_chunk(
        &self,
        cursor: &OutputCursor,
    ) -> Result<Option<echo_core::execution::OutputPage>> {
        required(&cursor.stream_id)?;
        self.database.read_blocking(None, |connection| {
            let snapshot = connection.unchecked_transaction().map_err(error)?;
            let state = existing(&snapshot, &cursor.execution_id)?;
            self.require_scope(&state.lease.scope_id)?;
            if state.lease.kind == ExecutionKind::Tool {
                return Err(error("tool output requires its original descriptor"));
            }
            let row = snapshot
                .query_row(
                    "SELECT position,byte_offset,content_ref,byte_length,is_terminal
                 FROM echo_exec_output_chunk WHERE execution_id=?1 AND stream_id=?2 AND position>=?3
                 ORDER BY position LIMIT 1",
                    params![
                        cursor.execution_id,
                        cursor.stream_id,
                        encode_sequence(cursor.position).as_slice()
                    ],
                    |r| {
                        Ok((
                            r.get::<_, Vec<u8>>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, bool>(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(error)?;
            let expected_offset = if let Some(previous) = cursor.position.checked_sub(1) {
                let (offset, length, last): (i64, i64, bool) = snapshot
                    .query_row(
                        "SELECT byte_offset,byte_length,is_terminal FROM echo_exec_output_chunk
                     WHERE execution_id=?1 AND stream_id=?2 AND position=?3",
                        params![
                            cursor.execution_id,
                            cursor.stream_id,
                            encode_sequence(previous).as_slice()
                        ],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(error)?;
                if last && row.is_some() {
                    return Err(error("output after terminal marker"));
                }
                u64::try_from(
                    offset
                        .checked_add(length)
                        .ok_or_else(|| error("output offset exhausted"))?,
                )
                .map_err(error)?
            } else {
                0
            };
            if expected_offset != cursor.byte_offset {
                return Err(error("stale output byte offset"));
            }
            let Some((position, offset, content, length, is_terminal)) = row else {
                return Ok(None);
            };
            if decode_sequence(&position)? != cursor.position
                || u64::try_from(offset).map_err(error)? != expected_offset
            {
                return Err(error("output sequence gap or offset mismatch"));
            }
            let (codec, bytes) = super::get_content(&snapshot, &content)?
                .ok_or_else(|| error("missing output bytes"))?;
            if codec != CODEC_EXECUTION_BYTES
                || bytes.len() != usize::try_from(length).map_err(error)?
                || (bytes.is_empty() && !is_terminal)
            {
                return Err(error("output chunk disagrees with its content"));
            }
            let next = OutputCursor {
                position: cursor
                    .position
                    .checked_add(1)
                    .ok_or_else(|| error("output position overflow"))?,
                byte_offset: expected_offset
                    .checked_add(u64::try_from(length).map_err(error)?)
                    .ok_or_else(|| error("output offset overflow"))?,
                ..cursor.clone()
            };
            Ok(Some(echo_core::execution::OutputPage {
                bytes,
                next,
                is_terminal,
            }))
        })
    }

    fn require_scope(&self, scope_id: &str) -> Result<()> {
        if self.scope_id() != scope_id {
            return Err(error("scope does not match the original database"));
        }
        Ok(())
    }
}

struct State {
    lease: ExecutionLease,
    receipt: ExecutionReceipt,
}

fn read_state(db: &Connection, id: &str) -> Result<Option<State>> {
    let row = db
        .query_row(
            "SELECT e.scope_id, e.producer_epoch, e.kind, e.status, e.terminal_reason, e.revision,
                l.lease_id, l.owner_epoch, l.state, l.cancel_requested, l.owner_kind
         FROM echo_exec_execution e LEFT JOIN echo_exec_lease l USING(execution_id)
         WHERE e.execution_id=?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, bool>(9)?,
                    r.get::<_, String>(10)?,
                ))
            },
        )
        .optional()
        .map_err(error)?;
    let Some((
        scope_id,
        epoch,
        kind,
        status,
        reason,
        revision,
        lease_id,
        owner_epoch,
        state,
        cancel_requested,
        owner_kind,
    )) = row
    else {
        return Ok(None);
    };
    let kind = match kind.as_str() {
        "model" => ExecutionKind::Model,
        "tool" => ExecutionKind::Tool,
        "command_cell" => ExecutionKind::CommandCell,
        "subagent" => ExecutionKind::Subagent,
        _ => return Err(error("invalid execution kind")),
    };
    let (status, expected_state) = match status.as_str() {
        "admitted" => (ExecutionStatus::Admitted, "active"),
        "running" => (ExecutionStatus::Running, "active"),
        "settled" => (
            ExecutionStatus::Terminal(TerminalStatus::Settled),
            "released",
        ),
        "cancelled" => (
            ExecutionStatus::Terminal(TerminalStatus::Cancelled),
            "released",
        ),
        "unknown" => (
            ExecutionStatus::Terminal(TerminalStatus::Unknown),
            "retained_unknown",
        ),
        _ => return Err(error("invalid execution status")),
    };
    if epoch != owner_epoch || state != expected_state || owner_kind != kind.owner_kind() {
        return Err(error("lease disagrees with execution"));
    }
    Ok(Some(State {
        lease: ExecutionLease {
            execution_id: id.to_owned(),
            scope_id: scope_id.clone(),
            kind,
            owner: ExecutionOwner {
                lease_id,
                producer_epoch: owner_epoch,
            },
        },
        receipt: ExecutionReceipt {
            execution_id: id.to_owned(),
            scope_id,
            producer_epoch: epoch,
            status,
            terminal_reason: reason,
            revision: u64::try_from(revision).map_err(error)?,
            cancel_requested,
        },
    }))
}

fn existing(db: &Connection, id: &str) -> Result<State> {
    read_state(db, id)?.ok_or_else(|| error("execution not found"))
}

fn owned(db: &Connection, lease: &ExecutionLease) -> Result<ExecutionReceipt> {
    let state = existing(db, &lease.execution_id)?;
    if lease != &state.lease || lease.owner.producer_epoch != process_epoch() {
        return Err(error("stale or foreign execution owner"));
    }
    Ok(state.receipt)
}

fn current(db: &Connection, id: &str, kind: ExecutionKind) -> Result<ExecutionLease> {
    let state = existing(db, id)?;
    if state.lease.kind != kind || state.lease.owner.producer_epoch != process_epoch() {
        return Err(error("wrong execution kind or producer"));
    }
    Ok(state.lease)
}

/// 将接纳与宿主的原始操作回执放在同一事务。重复身份绝不会签发新租约。
pub fn admit_in(tx: &Transaction<'_>, request: ExecutionAdmission) -> Result<ExecutionLease> {
    required(&request.execution_id)?;
    required(&request.scope_id)?;
    if let Some(parent) = &request.parent_execution_id {
        required(parent)?;
        let foreign: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM echo_exec_execution WHERE execution_id=?1 AND scope_id<>?2)",
            params![parent,request.scope_id], |r| r.get(0)
        ).map_err(error)?;
        if foreign {
            return Err(error("parent belongs to another execution scope"));
        }
    }
    let owner = ExecutionOwner {
        lease_id: Uuid::new_v4().to_string(),
        producer_epoch: process_epoch().to_owned(),
    };
    tx.execute(
        "INSERT INTO echo_exec_execution(execution_id,scope_id,parent_execution_id,producer_epoch,kind,status,revision,payload_ref)
         VALUES(?1,?2,?3,?4,?5,'admitted',1,?6)",
        params![request.execution_id,request.scope_id,request.parent_execution_id,owner.producer_epoch,
                request.kind.as_str(),request.payload_ref],
    ).map_err(error)?;
    tx.execute(
        "INSERT INTO echo_exec_lease(lease_id,execution_id,owner_kind,owner_epoch,state,created_at)
         VALUES(?1,?2,?3,?4,'active',?5)",
        params![
            owner.lease_id,
            request.execution_id,
            request.kind.owner_kind(),
            owner.producer_epoch,
            now()
        ],
    )
    .map_err(error)?;
    Ok(ExecutionLease {
        execution_id: request.execution_id,
        scope_id: request.scope_id,
        kind: request.kind,
        owner,
    })
}

fn start_in(tx: &Transaction<'_>, lease: &ExecutionLease) -> Result<ExecutionReceipt> {
    let receipt = owned(tx, lease)?;
    if receipt.cancel_requested {
        return Err(error("execution was cancelled before start"));
    }
    match receipt.status {
        ExecutionStatus::Running => return Ok(receipt),
        ExecutionStatus::Terminal(_) => return Err(error("cannot restart a settled execution")),
        ExecutionStatus::Admitted => {}
    }
    changed(
        tx.execute(
            "UPDATE echo_exec_execution SET status='running', started_at=?2, revision=revision+1
         WHERE execution_id=?1 AND status='admitted'",
            params![lease.execution_id, now()],
        )
        .map_err(error)?,
    )?;
    Ok(existing(tx, &lease.execution_id)?.receipt)
}

pub fn start_current_in(tx: &Transaction<'_>, id: &str, kind: ExecutionKind) -> Result<()> {
    let lease = current(tx, id, kind)?;
    start_in(tx, &lease)?;
    Ok(())
}

/// 适用于在一次事务中同时提交准入和开始的执行者。
pub fn begin_in(
    tx: &Transaction<'_>,
    scope_id: &str,
    execution_id: &str,
    parent: Option<&str>,
    kind: ExecutionKind,
) -> Result<ExecutionLease> {
    let lease = admit_in(
        tx,
        ExecutionAdmission {
            execution_id: execution_id.to_owned(),
            scope_id: scope_id.to_owned(),
            parent_execution_id: parent.map(str::to_owned),
            kind,
            payload_ref: None,
        },
    )?;
    start_in(tx, &lease)?;
    Ok(lease)
}

fn cancel_in(tx: &Transaction<'_>, lease: &ExecutionLease) -> Result<CancelReceipt> {
    let receipt = owned(tx, lease)?;
    if receipt.cancel_requested || matches!(receipt.status, ExecutionStatus::Terminal(_)) {
        return Ok(CancelReceipt {
            receipt,
            newly_requested: false,
        });
    }
    changed(
        tx.execute(
            "UPDATE echo_exec_lease SET cancel_requested=1 WHERE lease_id=?1 AND state='active'",
            [&lease.owner.lease_id],
        )
        .map_err(error)?,
    )?;
    changed(
        tx.execute(
            "UPDATE echo_exec_execution SET revision=revision+1 WHERE execution_id=?1",
            [&lease.execution_id],
        )
        .map_err(error)?,
    )?;
    Ok(CancelReceipt {
        receipt: existing(tx, &lease.execution_id)?.receipt,
        newly_requested: true,
    })
}

fn close_in(
    tx: &Transaction<'_>,
    state: &State,
    status: TerminalStatus,
    reason: &str,
) -> Result<ExecutionReceipt> {
    required(reason)?;
    let old = &state.receipt;
    if let ExecutionStatus::Terminal(previous) = old.status {
        if previous == status && old.terminal_reason.as_deref() == Some(reason) {
            return Ok(old.clone());
        }
        return Err(error("conflicting terminal receipt"));
    }
    let ended = now();
    changed(tx.execute(
        "UPDATE echo_exec_execution SET status=?2,terminal_reason=?3,ended_at=?4,revision=revision+1
         WHERE execution_id=?1 AND revision=?5 AND status IN ('admitted','running')",
        params![old.execution_id,status.as_str(),reason,ended,i64::try_from(old.revision).map_err(error)?],
    ).map_err(error)?)?;
    let unknown = status == TerminalStatus::Unknown;
    changed(tx.execute(
        "UPDATE echo_exec_lease SET state=?2,released_at=?3 WHERE lease_id=?1 AND state='active'",
        params![state.lease.owner.lease_id,if unknown { "retained_unknown" } else {"released"},
                (!unknown).then_some(&ended)],
    ).map_err(error)?)?;
    Ok(existing(tx, &old.execution_id)?.receipt)
}

pub fn settle_current_in(
    tx: &Transaction<'_>,
    execution_id: &str,
    kind: ExecutionKind,
    status: TerminalStatus,
    reason: &str,
) -> Result<()> {
    let state = existing(tx, execution_id)?;
    if state.lease.kind != kind || state.lease.owner.producer_epoch != process_epoch() {
        return Err(error("cannot settle a foreign execution"));
    }
    close_in(tx, &state, status, reason)?;
    Ok(())
}

/// 原工具仓库已获得独占恢复权后，按执行身份保留孤儿结果的不确定性。
pub fn recover_tool_in(tx: &Transaction<'_>, execution_id: &str) -> Result<()> {
    let state = existing(tx, execution_id)?;
    if state.lease.kind != ExecutionKind::Tool {
        return Err(error("not a tool execution"));
    }
    if state.receipt.status != ExecutionStatus::Terminal(TerminalStatus::Unknown) {
        close_in(tx, &state, TerminalStatus::Unknown, "owner_lost")?;
    }
    Ok(())
}

/// 只允许清理明确由产品删除流程选中的终态记录。
pub fn delete_terminal_in(
    tx: &Transaction<'_>,
    execution_id: &str,
    kind: ExecutionKind,
) -> Result<()> {
    changed(
        tx.execute(
            "DELETE FROM echo_exec_execution WHERE execution_id=?1 AND kind=?2
         AND status IN ('settled','cancelled','unknown')",
            params![execution_id, kind.as_str()],
        )
        .map_err(error)?,
    )
}

/// 当前数据库已经取得宿主独占权时才可处理旧进程的记录。
fn recover_in(tx: &Transaction<'_>, state: &State) -> Result<ExecutionReceipt> {
    let id = &state.lease.execution_id;
    if state.lease.owner.producer_epoch == process_epoch() {
        return Err(error("cannot recover a live producer"));
    }
    let status = match state.receipt.status {
        ExecutionStatus::Admitted => TerminalStatus::Cancelled,
        ExecutionStatus::Running => TerminalStatus::Unknown,
        ExecutionStatus::Terminal(_) => return Ok(state.receipt.clone()),
    };
    let receipt = close_in(tx, state, status, "owner_lost")?;
    match state.lease.kind {
        ExecutionKind::CommandCell => {
            tx.execute(
                "UPDATE echo_exec_command_cell SET phase=?2,terminal_cause='owner_lost'
                 WHERE execution_id=?1 AND terminal_cause IS NULL",
                params![id, status.as_str()],
            )
            .map_err(error)?;
        }
        ExecutionKind::Tool => {
            tx.execute(
                "UPDATE echo_exec_tool_call SET status=?2,effect_state=?3,ended_at=?4
                 WHERE execution_id=?1 AND ended_at IS NULL",
                params![
                    id,
                    status.as_str(),
                    if status == TerminalStatus::Unknown {
                        "unknown"
                    } else {
                        "not_applied"
                    },
                    now()
                ],
            )
            .map_err(error)?;
        }
        ExecutionKind::Subagent | ExecutionKind::Model => {}
    }
    Ok(receipt)
}

/// 在启动恢复事务内核对原执行代次。回执已存在时只读，不重做底层操作。
pub fn recover_execution_in(
    tx: &Transaction<'_>,
    execution_id: &str,
    kind: ExecutionKind,
    retired_epoch: &str,
) -> Result<ExecutionReceipt> {
    let original = existing(tx, execution_id)?;
    if original.lease.kind != kind || original.lease.owner.producer_epoch != retired_epoch {
        return Err(error("recovery owner does not match"));
    }
    recover_in(tx, &original)
}

/// 未经文本转码的原始执行输出。按块校验长度和完整性。
pub const CODEC_EXECUTION_BYTES: &str = "execution-bytes-v1";

fn append_in(
    tx: &Transaction<'_>,
    lease: &ExecutionLease,
    chunk: OutputChunk<'_>,
) -> Result<OutputCursor> {
    let cursor = chunk.cursor;
    required(&cursor.stream_id)?;
    if cursor.execution_id != lease.execution_id
        || chunk.bytes.len() > 16 * 1024
        || (chunk.bytes.is_empty() && !chunk.is_terminal)
    {
        return Err(error("invalid output chunk identity or size"));
    }
    if owned(tx, lease)?.status != ExecutionStatus::Running {
        return Err(error("output requires a running execution"));
    }
    let content = put_content(tx, CODEC_EXECUTION_BYTES, chunk.bytes)?;
    append_content_in(
        tx,
        cursor,
        &content,
        u64::try_from(chunk.bytes.len()).map_err(error)?,
        chunk.is_terminal,
    )
}

/// 只接收当前事务已经写入内容池的引用。调用方在同一事务中持有原执行者身份。
pub(super) fn append_content_in(
    tx: &Transaction<'_>,
    cursor: &OutputCursor,
    content: &str,
    length: u64,
    terminal: bool,
) -> Result<OutputCursor> {
    required(&cursor.stream_id)?;
    if length > 16 * 1024 || (length == 0 && !terminal) {
        return Err(error("invalid output byte count"));
    }
    // 参数、拒绝和缓存结果可以在未发起物理调用时提交。实时分块仍要求已开闸。
    let active:bool=tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM echo_exec_execution e JOIN echo_exec_lease l USING(execution_id)
         WHERE execution_id=?1 AND producer_epoch=?2 AND owner_epoch=?2 AND l.state='active'
         AND (e.status='running' OR (e.kind='tool' AND e.status='admitted' AND ?3 IN ('invocation','envelope','output','error','data'))))",
        params![cursor.execution_id,process_epoch(),cursor.stream_id],|r|r.get(0)
    ).map_err(error)?;
    if !active {
        return Err(error("inactive output owner"));
    }
    let last: Option<(Vec<u8>, i64, i64, bool)> = tx
        .query_row(
            "SELECT position,byte_offset,byte_length,is_terminal FROM echo_exec_output_chunk
         WHERE execution_id=?1 AND stream_id=?2 ORDER BY position DESC LIMIT 1",
            params![cursor.execution_id, cursor.stream_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(error)?;
    match last {
        Some((position, offset, length, false))
            if decode_sequence(&position)?.checked_add(1) == Some(cursor.position)
                && offset.checked_add(length)
                    == Some(i64::try_from(cursor.byte_offset).map_err(error)?) => {}
        None if cursor.position == 0 && cursor.byte_offset == 0 => {}
        _ => return Err(error("output stream is closed or cursor is stale")),
    }
    let next = OutputCursor {
        position: cursor
            .position
            .checked_add(1)
            .ok_or_else(|| error("chunk sequence overflow"))?,
        byte_offset: cursor
            .byte_offset
            .checked_add(length)
            .ok_or_else(|| error("output length overflow"))?,
        ..cursor.clone()
    };
    changed(
        tx.execute(
            "INSERT INTO echo_exec_output_chunk
         (execution_id,stream_id,position,byte_offset,content_ref,byte_length,is_terminal)
         VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                cursor.execution_id,
                cursor.stream_id,
                encode_sequence(cursor.position).as_slice(),
                i64::try_from(cursor.byte_offset).map_err(error)?,
                content,
                i64::try_from(length).map_err(error)?,
                terminal
            ],
        )
        .map_err(error)?,
    )?;
    Ok(next)
}

impl ExecutionStore for SqliteExecutionStore {
    fn admit(&self, request: ExecutionAdmission) -> Result<ExecutionLease> {
        self.require_scope(&request.scope_id)?;
        if matches!(
            request.kind,
            ExecutionKind::Tool | ExecutionKind::CommandCell
        ) {
            return Err(error("use typed admission for a command or tool"));
        }
        self.database
            .transaction_blocking(None, |tx| admit_in(tx, request))
    }

    fn mark_started(&self, lease: &ExecutionLease) -> Result<ExecutionReceipt> {
        self.require_scope(&lease.scope_id)?;
        if matches!(lease.kind, ExecutionKind::Tool | ExecutionKind::CommandCell) {
            return Err(error("use typed start for a command or tool"));
        }
        self.database
            .transaction_blocking(None, |tx| start_in(tx, lease))
    }

    fn request_cancel(&self, lease: &ExecutionLease) -> Result<CancelReceipt> {
        self.require_scope(&lease.scope_id)?;
        self.database
            .transaction_blocking(None, |tx| cancel_in(tx, lease))
    }

    fn append_output(
        &self,
        lease: &ExecutionLease,
        chunk: OutputChunk<'_>,
    ) -> Result<OutputCursor> {
        self.require_scope(&lease.scope_id)?;
        self.database
            .transaction_blocking(None, |tx| append_in(tx, lease, chunk))
    }

    fn settle(
        &self,
        lease: &ExecutionLease,
        settlement: ExecutionSettlement,
    ) -> Result<ExecutionReceipt> {
        self.require_scope(&lease.scope_id)?;
        if matches!(lease.kind, ExecutionKind::Tool | ExecutionKind::CommandCell) {
            return Err(error("use typed settlement for a command or tool"));
        }
        self.database.transaction_blocking(None, |tx| {
            let receipt = owned(tx, lease)?;
            if receipt.status == ExecutionStatus::Admitted
                && settlement.status == TerminalStatus::Settled
            {
                return Err(error("unstarted execution cannot report completion"));
            }
            let state = State {
                lease: lease.clone(),
                receipt,
            };
            close_in(tx, &state, settlement.status, &settlement.reason)
        })
    }

    fn receipt(&self, execution_id: &str) -> Result<Option<ExecutionReceipt>> {
        self.database.read_blocking(None, |db| {
            let Some(state) = read_state(db, execution_id)? else {
                return Ok(None);
            };
            self.require_scope(&state.lease.scope_id)?;
            Ok(Some(state.receipt))
        })
    }

    fn reconcile_after_restart(&self, scope_id: &str) -> Result<Vec<ExecutionRecovery>> {
        self.require_scope(scope_id)?;
        let mut recovered = Vec::new();
        loop {
            let page = self.database.transaction_blocking(None, |tx| {
                let mut statement = tx.prepare(
                    "SELECT execution_id FROM echo_exec_execution
                     WHERE scope_id=?1 AND status IN ('admitted','running') AND producer_epoch<>?2 LIMIT 128"
                ).map_err(error)?;
                let ids = statement.query_map(params![scope_id,process_epoch()],|r|r.get::<_,String>(0))
                    .map_err(error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(error)?;
                ids.into_iter().map(|id| {
                    let state = existing(tx,&id)?;
                    let receipt = recover_in(tx,&state)?;
                    Ok(ExecutionRecovery { previous:state.receipt.status, receipt })
                }).collect::<Result<Vec<_>>>()
            })?;
            let done = page.len() < 128;
            recovered.extend(page);
            if done {
                return Ok(recovered);
            }
        }
    }
}

impl CommandCellPersistence for SqliteExecutionStore {
    fn prepare_cell(&self, cell_id: &str, parent: Option<&str>) -> Result<ExecutionLease> {
        self.database.transaction_blocking(None, |tx| {
            let lease = admit_in(
                tx,
                ExecutionAdmission {
                    execution_id: cell_id.to_owned(),
                    scope_id: self.scope_id().to_owned(),
                    parent_execution_id: parent
                        .map(|id| echo_core::execution::agent_execution_id(self.scope_id(), id)),
                    kind: ExecutionKind::CommandCell,
                    payload_ref: None,
                },
            )?;
            changed(
                tx.execute(
                    "INSERT INTO echo_exec_command_cell(execution_id,cell_id,command_kind,phase)
                 VALUES(?1,?1,'shell','prepared')",
                    [cell_id],
                )
                .map_err(error)?,
            )?;
            Ok(lease)
        })
    }

    fn start_cell(&self, lease: &ExecutionLease) -> Result<()> {
        self.require_scope(&lease.scope_id)?;
        self.database.transaction_blocking(None, |tx| {
            start_in(tx, lease)?;
            changed(
                tx.execute(
                    "UPDATE echo_exec_command_cell SET phase='running' WHERE execution_id=?1
                 AND phase IN ('prepared','running')",
                    [&lease.execution_id],
                )
                .map_err(error)?,
            )
        })
    }

    fn cancel_cell(&self, lease: &ExecutionLease) -> Result<()> {
        if lease.kind != ExecutionKind::CommandCell {
            return Err(error("expected a command lease"));
        }
        self.request_cancel(lease)?;
        Ok(())
    }

    fn finish_observed(
        &self,
        lease: &ExecutionLease,
        observation: &CommandCellCompletion,
    ) -> Result<()> {
        let snapshot = &observation.snapshot;
        self.require_scope(&lease.scope_id)?;
        if snapshot.cell_id != lease.execution_id
            || lease.kind != ExecutionKind::CommandCell
            || !snapshot.phase.is_terminal()
        {
            return Err(error("missing original terminal command observation"));
        }
        let cause = snapshot
            .terminal_cause
            .ok_or_else(|| error("missing command terminal cause"))?;
        let status = if snapshot.effect_unknown() {
            TerminalStatus::Unknown
        } else if snapshot.phase == CommandCellPhase::Cancelled {
            TerminalStatus::Cancelled
        } else {
            TerminalStatus::Settled
        };
        self.database.transaction_blocking(None, |tx| {
            let receipt = owned(tx,lease)?;
            if receipt.status == ExecutionStatus::Admitted && !matches!(cause,
                CommandCellTerminalCause::LaunchFailed | CommandCellTerminalCause::Cancelled |
                CommandCellTerminalCause::TimedOut | CommandCellTerminalCause::WaitFailed) {
                return Err(error("unstarted command cannot report process exit"));
            }
            let state = State {lease:lease.clone(), receipt};
            close_in(tx,&state,status,cause.as_str())?;
            let content=super::put_json(tx,super::CODEC_JSON,observation)?;
            changed(tx.execute(
                "UPDATE echo_exec_command_cell SET phase=?2,exit_code=?3,total_output_bytes=?4,terminal_cause=?5,signal=?6,snapshot_ref=?7
                 WHERE execution_id=?1 AND (terminal_cause IS NULL OR
                   (phase=?2 AND exit_code IS ?3 AND total_output_bytes=?4 AND terminal_cause=?5 AND signal IS ?6 AND snapshot_ref=?7))",
                params![snapshot.cell_id,snapshot.phase.as_str(),snapshot.exit_code,i64::try_from(snapshot.total_output_bytes).map_err(error)?,cause.as_str(),observation.signal,content]
            ).map_err(error)?)
        })
    }
}

fn load_cell_completion(db: &Connection, id: &str) -> Result<CommandCellCompletion> {
    let reference: String = db
        .query_row(
            "SELECT snapshot_ref FROM echo_exec_command_cell WHERE execution_id=?1",
            [id],
            |row| row.get(0),
        )
        .map_err(error)?;
    let (codec, bytes) =
        super::get_content(db, &reference)?.ok_or_else(|| error("missing command snapshot"))?;
    if codec != super::CODEC_JSON {
        return Err(error("unexpected command snapshot codec"));
    }
    let record: CommandCellCompletion = serde_json::from_slice(&bytes).map_err(error)?;
    let cell = &record.snapshot;
    let cause = cell
        .terminal_cause
        .ok_or_else(|| error("missing command terminal cause"))?;
    let valid=db.prepare("SELECT 1 FROM echo_exec_command_cell
        WHERE execution_id=?1 AND cell_id=?1 AND phase=?2 AND exit_code IS ?3 AND total_output_bytes=?4
          AND terminal_cause=?5 AND signal IS ?6")
        .and_then(|mut stmt|stmt.exists(params![id,cell.phase.as_str(),cell.exit_code,
            i64::try_from(cell.total_output_bytes).map_err(|e|rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,cause.as_str(),record.signal]))
        .map_err(error)?;
    if !valid || cell.cell_id != id || !cell.phase.is_terminal() {
        return Err(error("command snapshot disagrees with terminal receipt"));
    }
    Ok(record)
}

impl SqliteExecutionStore {
    /// 仅供已取得独占恢复资格的宿主使用。当前代次的未结算命令不能被观察者终止。
    pub fn reconcile_cell(
        &self,
        id: &str,
        parent: Option<&str>,
    ) -> Result<Option<CommandCellRecovery>> {
        self.database.transaction_blocking(None, |tx| {
            let Some(state)=read_state(tx,id)? else {return Ok(None);};
            self.require_scope(&state.lease.scope_id)?;
            let parent=parent.map(|p|echo_core::execution::agent_execution_id(self.scope_id(),p));
            let original=tx.prepare("SELECT 1 FROM echo_exec_execution WHERE execution_id=?1 AND parent_execution_id IS ?2 AND kind='command_cell'")
                .and_then(|mut stmt|stmt.exists(params![id,parent])).map_err(error)?;
            if !original {return Err(error("foreign command recovery identity"));}
            let receipt=if matches!(state.receipt.status,ExecutionStatus::Terminal(_)) {
                state.receipt
            } else if state.lease.owner.producer_epoch == process_epoch() {
                return Ok(Some(CommandCellRecovery::Active));
            } else {
                recover_in(tx,&state)?
            };
            let ExecutionStatus::Terminal(status)=receipt.status else {return Err(error("command recovery is not terminal"));};
            if receipt.terminal_reason.as_deref()==Some("owner_lost") {
                return Ok(Some(CommandCellRecovery::OwnerLost(status)));
            }
            Ok(Some(CommandCellRecovery::Finished(Box::new(load_cell_completion(tx,id)?))))
        })
    }
}

/// 在调用者已冻结的快照中检查执行与原租约、特定执行记录和原始字节流。
/// 不取得生产者，不提交恢复。工具字段的完整性由工具仓库按描述符核验。
pub fn validate_execution_snapshot(db: &Connection) -> Result<()> {
    validate_execution_schema(db)?;
    let mut ids = db
        .prepare("SELECT execution_id,started_at IS NOT NULL FROM echo_exec_execution")
        .map_err(error)?;
    let mut rows = ids.query([]).map_err(error)?;
    while let Some(row) = rows.next().map_err(error)? {
        let id: String = row.get(0).map_err(error)?;
        let started: bool = row.get(1).map_err(error)?;
        let state = existing(db, &id)?;
        required(&state.lease.owner.lease_id)?;
        required(&state.lease.owner.producer_epoch)?;
        required(&state.receipt.scope_id)?;
        if state.lease.kind == ExecutionKind::CommandCell
            && matches!(state.receipt.status, ExecutionStatus::Terminal(_))
            && state.receipt.terminal_reason.as_deref() != Some("owner_lost")
        {
            load_cell_completion(db, &id)?;
        }
        if let Some(reason) = state.receipt.terminal_reason.as_deref() {
            required(reason)?;
        }
        if matches!(
            (started, state.receipt.status),
            (false, ExecutionStatus::Running) | (true, ExecutionStatus::Admitted)
        ) {
            return Err(error("execution start disagrees with status"));
        }
    }
    let invalid = db
        .prepare(
            "SELECT 1 FROM echo_exec_execution e
          LEFT JOIN echo_exec_execution p ON p.execution_id=e.parent_execution_id
          LEFT JOIN echo_exec_command_cell c ON c.execution_id=e.execution_id
          LEFT JOIN echo_exec_tool_call t ON t.execution_id=e.execution_id
          WHERE p.scope_id<>e.scope_id
             OR (e.kind='command_cell')<>(c.execution_id IS NOT NULL)
             OR (e.kind='tool')<>(t.execution_id IS NOT NULL)
             OR (c.execution_id IS NOT NULL AND (
                   c.cell_id<>e.execution_id OR c.terminal_cause IS NOT e.terminal_reason
                OR CASE e.status
                     WHEN 'admitted' THEN c.phase<>'prepared'
                     WHEN 'running' THEN c.phase<>'running'
                     WHEN 'cancelled' THEN c.phase<>'cancelled'
                     WHEN 'unknown' THEN c.phase NOT IN ('failed','unknown')
                     ELSE c.phase NOT IN ('succeeded','failed','launch_failed')
                   END))
             OR (t.execution_id IS NOT NULL AND (
                   (t.started_at IS NULL)<>(e.started_at IS NULL)
                OR (t.ended_at IS NULL)<>(e.ended_at IS NULL)
                OR (t.effect_state='unknown')<>(e.status='unknown')
                OR (e.status IN ('admitted','running') AND t.status<>e.status)
                OR t.arguments_ref<>'invocation'))
          LIMIT 1",
        )
        .and_then(|mut statement| statement.exists([]))
        .map_err(error)?;
    if invalid {
        return Err(error(
            "execution snapshot has inconsistent child or parent facts",
        ));
    }
    let mut chunks=db.prepare(
        "SELECT c.execution_id,c.stream_id,c.position,c.byte_offset,c.byte_length,c.is_terminal,b.codec,b.byte_length
         FROM echo_exec_output_chunk c JOIN echo_exec_execution e USING(execution_id)
         LEFT JOIN echo_agent_content_blob b ON b.content_id=c.content_ref
         WHERE e.kind<>'tool' ORDER BY c.execution_id,c.stream_id,c.position"
    ).map_err(error)?;
    let mut rows = chunks.query([]).map_err(error)?;
    type StreamEnd = ((String, String), u64, i64, bool);
    let mut previous: Option<StreamEnd> = None;
    while let Some(row) = rows.next().map_err(error)? {
        let id: String = row.get(0).map_err(error)?;
        let stream: String = row.get(1).map_err(error)?;
        let position = decode_sequence(&row.get::<_, Vec<u8>>(2).map_err(error)?)?;
        let offset: i64 = row.get(3).map_err(error)?;
        let length: i64 = row.get(4).map_err(error)?;
        let terminal: bool = row.get(5).map_err(error)?;
        let codec: String = row.get(6).map_err(error)?;
        let bytes: i64 = row.get(7).map_err(error)?;
        let next = (id, stream);
        let valid = match previous {
            Some((key, seq, end, last)) if key == next => !last && seq == position && end == offset,
            _ => position == 0 && offset == 0,
        };
        if !valid || bytes != length || codec != CODEC_EXECUTION_BYTES || (length == 0 && !terminal)
        {
            return Err(error("invalid raw output in execution snapshot"));
        }
        previous = Some((
            next,
            position
                .checked_add(1)
                .ok_or_else(|| error("position overflow"))?,
            offset
                .checked_add(length)
                .ok_or_else(|| error("offset overflow"))?,
            terminal,
        ));
    }
    Ok(())
}
