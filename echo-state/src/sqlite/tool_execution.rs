//! 工具调用、结果和有序分块。所有写入加入上层事务，提交失败时
//! 调用记录、执行租约、内容和调用者的投影一起回滚。

use super::{CODEC_JSON, decode_sequence, encode_sequence, execution, get_content, put_json};
use echo_core::agent::ToolInvocation;
use echo_core::error::{ReactError, Result};
use echo_core::execution::{
    ExecutionAdmission, ExecutionKind, OutputCursor, TerminalStatus, process_epoch,
};
use echo_core::tools::tool_execution::{
    CHUNK_PAGE_ROWS, INLINE_RESULT_CHUNK_BYTES, STREAM_BATCH_BYTES, STREAM_BATCH_CHUNKS,
    STREAM_KIND, ToolEffectState, ToolExecutionDetailChannel, ToolExecutionDetailChunk,
    ToolExecutionDetailPage, ToolExecutionStatus, ToolOutputCursor, ToolPageError,
    ToolResultDescriptor, page_budget, text_chunks,
};
use echo_core::tools::{
    ToolEffect, ToolFailure, ToolResult, ToolResultKind, artifact::ToolOutputArtifactRef,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

fn error(message: impl std::fmt::Display) -> ReactError {
    ReactError::Other(format!("tool execution: {message}"))
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

fn changed(rows: usize) -> Result<()> {
    if rows != 1 {
        return Err(error("tool call state or owner no longer matches"));
    }
    Ok(())
}

/// 记录一次原始调用。仅观察到调用不会授权重试，实际启动前再调用
/// [start_in]。本函数不带工作区、聊天或调度器类型。
pub fn admit_in(
    tx: &Transaction<'_>,
    scope_id: &str,
    execution_id: &str,
    parent_execution_id: Option<&str>,
    invocation_id: &str,
    invocation: &ToolInvocation,
) -> Result<u64> {
    if invocation_id.trim().is_empty()
        || invocation.name.trim().is_empty()
        || invocation.requested_name.trim().is_empty()
    {
        return Err(error("missing tool invocation identity"));
    }
    let _lease = execution::admit_in(
        tx,
        ExecutionAdmission {
            execution_id: execution_id.to_owned(),
            scope_id: scope_id.to_owned(),
            parent_execution_id: parent_execution_id.map(str::to_owned),
            kind: ExecutionKind::Tool,
            payload_ref: None,
        },
    )?;
    changed(
        tx.execute(
            "INSERT INTO echo_exec_tool_call
         (execution_id,invocation_id,tool_name,arguments_ref,effect_state,status)
         VALUES(?1,?2,?3,'invocation','pending','admitted')",
            params![execution_id, invocation_id, invocation.name],
        )
        .map_err(error)?,
    )?;
    let json = serde_json::to_string(invocation).map_err(error)?;
    write_field(tx, execution_id, "invocation", &json)?;
    Ok(json.len() as u64)
}

/// 确认原进程持有此调用的执行权。已丢失 owner 或已经结算的调用不得恢复执行。
pub fn start_in(tx: &Transaction<'_>, execution_id: &str) -> Result<()> {
    execution::start_current_in(tx, execution_id, ExecutionKind::Tool)?;
    changed(
        tx.execute(
            "UPDATE echo_exec_tool_call SET status='running',started_at=COALESCE(started_at,?2)
         WHERE execution_id=?1 AND status IN ('admitted','running') AND ended_at IS NULL",
            params![execution_id, now()],
        )
        .map_err(error)?,
    )
}

fn empty_cursor(execution_id: &str, stream_id: &str) -> OutputCursor {
    OutputCursor {
        execution_id: execution_id.to_owned(),
        stream_id: stream_id.to_owned(),
        position: 0,
        byte_offset: 0,
    }
}

fn tail(db: &Connection, execution_id: &str, stream_id: &str) -> Result<OutputCursor> {
    let last: Option<(Vec<u8>, i64, i64)> = db
        .query_row(
            "SELECT position,byte_offset,byte_length FROM echo_exec_output_chunk
         WHERE execution_id=?1 AND stream_id=?2 ORDER BY position DESC LIMIT 1",
            params![execution_id, stream_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(error)?;
    let mut cursor = empty_cursor(execution_id, stream_id);
    if let Some((position, offset, len)) = last {
        cursor.position = decode_sequence(&position)?
            .checked_add(1)
            .ok_or_else(|| error("tool chunk position overflow"))?;
        cursor.byte_offset = u64::try_from(offset)
            .map_err(error)?
            .checked_add(u64::try_from(len).map_err(error)?)
            .ok_or_else(|| error("tool chunk length overflow"))?;
    }
    Ok(cursor)
}

fn write_part(
    tx: &Transaction<'_>,
    cursor: &OutputCursor,
    part: &ToolExecutionDetailChunk,
    terminal: bool,
) -> Result<OutputCursor> {
    if part.text.is_empty() || part.text.len() > INLINE_RESULT_CHUNK_BYTES {
        return Err(error("invalid tool chunk size"));
    }
    let content = put_json(tx, CODEC_JSON, part)?;
    execution::append_content_in(tx, cursor, &content, part.text.len() as u64, terminal)
}

fn write_field(tx: &Transaction<'_>, id: &str, field: &str, text: &str) -> Result<()> {
    let mut next = empty_cursor(id, field);
    let mut parts = text_chunks(text).peekable();
    while let Some(text) = parts.next() {
        let part = ToolExecutionDetailChunk {
            channel: ToolExecutionDetailChannel::Result,
            text: text.to_owned(),
        };
        next = write_part(tx, &next, &part, parts.peek().is_none())?;
    }
    Ok(())
}

/// 原写者按期望偏移提交一批连续输出。成功返回新字节位置，失败保持旧游标。
pub fn append_stream_in(
    tx: &Transaction<'_>,
    execution_id: &str,
    expected_offset: u64,
    chunks: &[ToolExecutionDetailChunk],
) -> Result<u64> {
    if chunks.is_empty()
        || chunks.len() > STREAM_BATCH_CHUNKS
        || chunks
            .iter()
            .fold(0usize, |n, c| n.saturating_add(c.text.len()))
            > STREAM_BATCH_BYTES
    {
        return Err(error("invalid tool output batch"));
    }
    start_in(tx, execution_id)?;
    let mut next = tail(tx, execution_id, STREAM_KIND)?;
    if next.byte_offset != expected_offset {
        return Err(error("tool output byte offset changed"));
    }
    for chunk in chunks {
        next = write_part(tx, &next, chunk, false)?;
    }
    Ok(next.byte_offset)
}

/// 冻结最后一个实时分块。即使没有实时输出，原始终态结果也单独可读。
fn seal_stream(tx: &Transaction<'_>, id: &str) -> Result<()> {
    tx.execute(
        "UPDATE echo_exec_output_chunk SET is_terminal=1 WHERE execution_id=?1
         AND stream_id='stream' AND is_terminal=0 AND position=(
           SELECT position FROM echo_exec_output_chunk
           WHERE execution_id=?1 AND stream_id='stream' ORDER BY position DESC LIMIT 1
         )",
        [id],
    )
    .map_err(error)?;
    Ok(())
}

/// 仅在结算或恢复时对比已提交的流长度。分页查询不需要扫描整个流。
pub fn stream_extent(db: &Connection, execution_id: &str) -> Result<(u64, bool)> {
    let (bytes, count): (i64, i64) = db
        .query_row(
            "SELECT COALESCE(SUM(byte_length),0),COUNT(*) FROM echo_exec_output_chunk
         WHERE execution_id=?1 AND stream_id='stream'",
            [execution_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(error)?;
    let (bytes, count) = (
        u64::try_from(bytes).map_err(error)?,
        u64::try_from(count).map_err(error)?,
    );
    let next = tail(db, execution_id, STREAM_KIND)?;
    if (bytes, count) != (next.byte_offset, next.position) {
        return Err(error("tool output stream has a gap"));
    }
    Ok((bytes, count > 0))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultEnvelope {
    kind: ToolResultKind,
    success: bool,
    failure: Option<ToolFailure>,
    truncated: bool,
    mime_type: Option<String>,
    artifact: Option<ToolOutputArtifactRef>,
    metadata: HashMap<String, String>,
    effects: Vec<ToolEffect>,
}

/// 原执行者保存完整结果，返回有界描述符和可按需投影的结构化正文。
/// 正文与 data 完全相同时，结构化读取共享 output 的原字节。
pub fn finish_in(
    tx: &Transaction<'_>,
    id: &str,
    result: &ToolResult,
) -> Result<(ToolResultDescriptor, Option<String>)> {
    // 逻辑终态可以来自缓存或审批拒绝。不能用返回结果补造一次物理启动。
    let envelope = ResultEnvelope {
        kind: result.kind.clone(),
        success: result.success,
        failure: result.failure.clone(),
        truncated: result.truncated,
        mime_type: result.mime_type.clone(),
        artifact: result.artifact.clone(),
        metadata: result.metadata.clone(),
        effects: result.effects.clone(),
    };
    let body = serde_json::to_string(&envelope).map_err(error)?;
    let data = result
        .data
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(error)?;
    let descriptor = ToolResultDescriptor::for_result(result, data.as_deref(), body.len() as u64)?;
    write_field(tx, id, "output", &result.output)?;
    if let Some(text) = &result.error {
        write_field(tx, id, "error", text)?;
    }
    if let Some(text) = &data
        && !descriptor.data_from_output
    {
        write_field(tx, id, "data", text)?;
    }
    write_field(tx, id, "envelope", &body)?;
    let status = ToolExecutionStatus::result_status(result);
    let effect = ToolEffectState::from(result);
    let terminal = if effect == ToolEffectState::Unknown {
        TerminalStatus::Unknown
    } else if status == ToolExecutionStatus::Cancelled {
        TerminalStatus::Cancelled
    } else {
        TerminalStatus::Settled
    };
    execution::settle_current_in(tx, id, ExecutionKind::Tool, terminal, status.as_token())?;
    changed(
        tx.execute(
            "UPDATE echo_exec_tool_call SET result_ref=?2,status=?3,effect_state=?4,ended_at=?5
         WHERE execution_id=?1 AND status IN ('admitted','running') AND ended_at IS NULL",
            params![
                id,
                descriptor.digest,
                status.as_token(),
                effect.as_str(),
                now()
            ],
        )
        .map_err(error)?,
    )?;
    seal_stream(tx, id)?;
    Ok((descriptor, data))
}

/// 无最终结果时，只能报告请求者见证的失主事实或尚未启动的撤销。
pub fn orphan_in(
    tx: &Transaction<'_>,
    id: &str,
    status: ToolExecutionStatus,
) -> Result<ToolExecutionStatus> {
    if !status.is_orphan_terminal() {
        return Err(error("invalid orphan status"));
    }
    let started: bool = tx
        .query_row(
            "SELECT status='running' FROM echo_exec_tool_call
         WHERE execution_id=?1 AND ended_at IS NULL",
            [id],
            |row| row.get(0),
        )
        .map_err(error)?;
    let (status, terminal, effect) = if started || status == ToolExecutionStatus::Unknown {
        (
            ToolExecutionStatus::Unknown,
            TerminalStatus::Unknown,
            ToolEffectState::Unknown,
        )
    } else {
        (
            status,
            TerminalStatus::Cancelled,
            ToolEffectState::NotApplied,
        )
    };
    execution::settle_current_in(tx, id, ExecutionKind::Tool, terminal, status.as_token())?;
    changed(
        tx.execute(
            "UPDATE echo_exec_tool_call SET status=?2,effect_state=?3,ended_at=?4
         WHERE execution_id=?1 AND ended_at IS NULL",
            params![id, status.as_token(), effect.as_str(), now()],
        )
        .map_err(error)?,
    )?;
    seal_stream(tx, id)?;
    Ok(status)
}

/// 这里只接受已取得原生产者独占恢复权的调用。旧进程由通用执行恢复路径处理。
/// 同进程内仅有逻辑观察、尚未接纳副作用的调用可以补录原结果，不能重新接纳旧调用。
pub fn recover_in(tx: &Transaction<'_>, id: &str) -> Result<ToolExecutionStatus> {
    let (epoch, state): (String, String) = tx
        .query_row(
            "SELECT e.producer_epoch,e.status FROM echo_exec_execution e
         JOIN echo_exec_tool_call t USING(execution_id)
         WHERE e.execution_id=?1 AND e.kind='tool'",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(error)?;
    if epoch != process_epoch() {
        execution::recover_execution_in(tx, id, ExecutionKind::Tool, &epoch)?;
    } else if state == "admitted" {
        return Ok(ToolExecutionStatus::Interrupted);
    } else if state == "running" {
        execution::recover_tool_in(tx, id)?;
        changed(
            tx.execute(
                "UPDATE echo_exec_tool_call SET status='unknown',effect_state='unknown',ended_at=?2
             WHERE execution_id=?1 AND ended_at IS NULL",
                params![id, now()],
            )
            .map_err(error)?,
        )?;
    }
    seal_stream(tx, id)?;
    let status: String = tx
        .query_row(
            "SELECT status FROM echo_exec_tool_call WHERE execution_id=?1 AND result_ref IS NULL
         AND ended_at IS NOT NULL",
            [id],
            |row| row.get(0),
        )
        .map_err(error)?;
    match status.as_str() {
        "unknown" => Ok(ToolExecutionStatus::Unknown),
        "cancelled" => Ok(ToolExecutionStatus::Cancelled),
        // 同进程打开过的逻辑调用和原 owner 显式中断的调用，产品头都可能显示为
        // interrupted。已有终态须保留原类别，不能按新的进程代次改写。
        "interrupted" if state == "cancelled" => Ok(ToolExecutionStatus::Interrupted),
        _ => Err(error("invalid recovered tool state")),
    }
}

/// 清理用户明确选择的逻辑记录时，同时清理原执行记录及所有输出，保留内容池规则。
pub fn delete_in(tx: &Transaction<'_>, id: &str) -> Result<()> {
    let admitted: bool = tx
        .query_row(
            "SELECT status='admitted' FROM echo_exec_tool_call WHERE execution_id=?1",
            [id],
            |row| row.get(0),
        )
        .map_err(error)?;
    if admitted {
        orphan_in(tx, id, ToolExecutionStatus::Interrupted)?;
    }
    execution::delete_terminal_in(tx, id, ExecutionKind::Tool)
}

fn page_error(message: impl std::fmt::Display) -> ToolPageError {
    ToolPageError::InvalidOutput(message.to_string())
}

fn read_part(
    db: &Connection,
    row: &rusqlite::Row<'_>,
) -> Result<(u64, u64, bool, ToolExecutionDetailChunk)> {
    let position: Vec<u8> = row.get(0).map_err(error)?;
    let offset = u64::try_from(row.get::<_, i64>(1).map_err(error)?).map_err(error)?;
    let content_id: String = row.get(2).map_err(error)?;
    let len = usize::try_from(row.get::<_, i64>(3).map_err(error)?).map_err(error)?;
    let terminal: bool = row.get(4).map_err(error)?;
    let Some((codec, bytes)) = get_content(db, &content_id)? else {
        return Err(error("tool output content is missing"));
    };
    if codec != CODEC_JSON {
        return Err(error("unexpected tool output codec"));
    }
    let chunk: ToolExecutionDetailChunk = serde_json::from_slice(&bytes).map_err(error)?;
    if len != chunk.text.len() || len == 0 || len > INLINE_RESULT_CHUNK_BYTES {
        return Err(error("invalid tool chunk length"));
    }
    Ok((decode_sequence(&position)?, offset, terminal, chunk))
}

/// 在已有读取事务上进行键集分页。执行身份、字段、序号、累计字节与行内偏移均须匹配。
/// 读取上限同时约束 UTF-8 字节和行数，继续游标永远指向下一段未读内容。
pub fn read_page(
    db: &Connection,
    execution_id: &str,
    field: &str,
    cursor: Option<&str>,
    limit: usize,
    terminal: bool,
    expected_bytes: Option<u64>,
) -> std::result::Result<ToolExecutionDetailPage, ToolPageError> {
    let invalid = || ToolPageError::InvalidCursor(cursor.unwrap_or_default().to_owned());
    let mut next = ToolOutputCursor::parse(execution_id, field, cursor)?;
    let limit = page_budget(limit);
    let mut statement = db
        .prepare_cached(
            "SELECT position,byte_offset,content_ref,byte_length,is_terminal
         FROM echo_exec_output_chunk WHERE execution_id=?1 AND stream_id=?2 AND position>=?3
         ORDER BY position LIMIT ?4",
        )
        .map_err(page_error)?;
    let mut rows = statement
        .query(params![
            execution_id,
            field,
            encode_sequence(next.position).as_slice(),
            i64::try_from(CHUNK_PAGE_ROWS).map_err(page_error)?
        ])
        .map_err(page_error)?;
    let mut chunks = Vec::new();
    let mut remaining = limit;
    let mut end_seen = false;
    while let Some(row) = rows.next().map_err(page_error)? {
        let (position, byte_offset, last, mut chunk) = read_part(db, row).map_err(page_error)?;
        if end_seen || position != next.position {
            return Err(page_error("unexpected tool output position"));
        }
        if byte_offset.checked_add(next.offset as u64) != Some(next.consumed) {
            return Err(invalid());
        }
        if field != STREAM_KIND && chunk.channel != ToolExecutionDetailChannel::Result {
            return Err(page_error("unexpected channel for canonical tool field"));
        }
        let rest = chunk
            .text
            .get(next.offset..)
            .filter(|text| !text.is_empty())
            .ok_or_else(invalid)?;
        let count = rest.floor_char_boundary(remaining.min(rest.len()));
        if count == 0 {
            break;
        }
        let partial = count < rest.len();
        if partial || next.offset != 0 {
            chunk.text = rest.get(..count).ok_or_else(invalid)?.to_owned();
        }
        chunks.push(chunk);
        remaining = remaining.saturating_sub(count);
        next.consumed = next
            .consumed
            .checked_add(count as u64)
            .ok_or_else(invalid)?;
        if partial {
            next.offset = next.offset.checked_add(count).ok_or_else(invalid)?;
            break;
        }
        next.position = position.checked_add(1).ok_or_else(invalid)?;
        next.offset = 0;
        end_seen = last;
        if remaining == 0 {
            break;
        }
    }
    let has_more: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM echo_exec_output_chunk
          WHERE execution_id=?1 AND stream_id=?2 AND position>=?3)",
            params![
                execution_id,
                field,
                encode_sequence(next.position).as_slice()
            ],
            |row| row.get(0),
        )
        .map_err(page_error)?;
    if chunks.is_empty() && cursor.is_some() {
        let actual = tail(db, execution_id, field).map_err(page_error)?;
        if next.position != actual.position
            || next.consumed != actual.byte_offset
            || next.offset != 0
        {
            return Err(invalid());
        }
    }
    if expected_bytes
        .is_some_and(|length| next.consumed > length || (!has_more && next.consumed != length))
    {
        return Err(page_error(
            "tool body bytes disagree with the canonical descriptor",
        ));
    }
    if end_seen && has_more || terminal && !has_more && !chunks.is_empty() && !end_seen {
        return Err(page_error(
            "tool stream terminal marker disagrees with chunk sequence",
        ));
    }
    let complete = terminal && !has_more;
    Ok(ToolExecutionDetailPage {
        chunks,
        next_cursor: (!complete).then(|| next.encode(execution_id, field)),
        complete,
    })
}

/// 按原始数据边界装载单个字段，供显式详情、恢复和受限元数据读取。
pub fn load_field(
    db: &Connection,
    execution_id: &str,
    field: &str,
    expected_bytes: u64,
) -> Result<String> {
    let mut text = String::new();
    let mut cursor = None;
    loop {
        let page = read_page(
            db,
            execution_id,
            field,
            cursor.as_deref(),
            echo_core::tools::tool_execution::DEFAULT_DETAIL_PAGE_BYTES,
            true,
            Some(expected_bytes),
        )
        .map_err(error)?;
        for chunk in page.chunks {
            text.push_str(&chunk.text);
        }
        if page.complete {
            return Ok(text);
        }
        if page.next_cursor == cursor || page.next_cursor.is_none() {
            return Err(error("canonical tool read did not advance"));
        }
        cursor = page.next_cursor;
    }
}

/// 调用原文和应用展示投影分开。反序列化后复核所有原始字段，拒绝缺失或多余字段。
pub fn decode_invocation(json: &str, expected_bytes: u64) -> Result<ToolInvocation> {
    if json.len() as u64 != expected_bytes {
        return Err(error("canonical invocation byte length mismatch"));
    }
    let invocation: ToolInvocation = serde_json::from_str(json).map_err(error)?;
    validate_shape(json, &invocation)?;
    Ok(invocation)
}

fn validate_shape<T: Serialize>(text: &str, value: &T) -> Result<()> {
    let original: serde_json::Value = serde_json::from_str(text).map_err(error)?;
    if original != serde_json::to_value(value).map_err(error)? {
        return Err(error("canonical tool body has unexpected fields"));
    }
    Ok(())
}

/// 仅在显式请求详情时还原完整结果，包含结构化错误、原始效果和制品引用。
pub fn load_result(
    db: &Connection,
    id: &str,
    descriptor: &ToolResultDescriptor,
) -> Result<ToolResult> {
    let body = load_field(db, id, "envelope", descriptor.envelope_bytes)?;
    let envelope: ResultEnvelope = serde_json::from_str(&body).map_err(error)?;
    validate_shape(&body, &envelope)?;
    let output = load_field(db, id, "output", descriptor.output_bytes)?;
    let error_text = descriptor
        .error_bytes
        .map(|bytes| load_field(db, id, "error", bytes))
        .transpose()?;
    let data = match descriptor.data_source() {
        Some(("output", _)) => Some(serde_json::from_str(&output).map_err(error)?),
        Some((field, bytes)) => {
            Some(serde_json::from_str(&load_field(db, id, field, bytes)?).map_err(error)?)
        }
        None => None,
    };
    let result = ToolResult {
        kind: envelope.kind,
        success: envelope.success,
        output,
        error: error_text,
        failure: envelope.failure,
        data,
        truncated: envelope.truncated,
        mime_type: envelope.mime_type,
        artifact: envelope.artifact,
        metadata: envelope.metadata,
        effects: envelope.effects,
        model_content: Vec::new(),
    };
    let data_text = result
        .data
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(error)?;
    if &ToolResultDescriptor::for_result(&result, data_text.as_deref(), body.len() as u64)?
        != descriptor
    {
        return Err(error("tool result differs from its canonical descriptor"));
    }
    Ok(result)
}

/// 与宿主现存的展示头逐项核对，不从投影重造执行结果或外部效果。
pub struct ToolCallProjection<'a> {
    pub execution_id: &'a str,
    pub scope_id: &'a str,
    pub parent_execution_id: Option<&'a str>,
    pub invocation_id: &'a str,
    pub tool_name: &'a str,
    pub status: ToolExecutionStatus,
    pub result: Option<&'a ToolResult>,
    pub stream_bytes: Option<u64>,
}

pub fn validate_snapshot_call(db: &Connection, projection: ToolCallProjection<'_>) -> Result<()> {
    let id = projection.execution_id;
    let (status, effect, digest): (String, String, Option<String>) = db
        .query_row(
            "SELECT t.status,t.effect_state,t.result_ref FROM echo_exec_tool_call t
         JOIN echo_exec_execution e USING(execution_id)
         WHERE e.execution_id=?1 AND e.scope_id=?2 AND e.parent_execution_id IS ?3 AND
               t.invocation_id=?4 AND t.tool_name=?5 AND e.kind='tool'",
            params![
                id,
                projection.scope_id,
                projection.parent_execution_id,
                projection.invocation_id,
                projection.tool_name
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(error)?;
    let valid = if let Some(result) = projection.result {
        status == ToolExecutionStatus::result_status(result).as_token()
            && effect == ToolEffectState::from(result).as_str()
            && projection.status == ToolExecutionStatus::from(result)
            && digest.as_deref()
                == Some(echo_core::tools::tool_execution::result_digest(result)?.as_str())
    } else {
        digest.is_none()
            && match status.as_str() {
                "admitted" => matches!(
                    projection.status,
                    ToolExecutionStatus::Running | ToolExecutionStatus::Interrupted
                ),
                "running" => projection.status == ToolExecutionStatus::Running,
                _ => {
                    status == projection.status.as_token() && projection.status.is_orphan_terminal()
                }
            }
    };
    if !valid {
        return Err(error("tool projection disagrees with original execution"));
    }
    let unexpected = db
        .prepare(
            "SELECT 1 FROM echo_exec_output_chunk WHERE execution_id=?1
           AND stream_id NOT IN ('invocation','envelope','output','error','data','stream') LIMIT 1",
        )
        .and_then(|mut statement| statement.exists([id]))
        .map_err(error)?;
    if unexpected {
        return Err(error("unexpected output field in tool snapshot"));
    }
    let (bytes, streamed) = stream_extent(db, id)?;
    if streamed.then_some(bytes) != projection.stream_bytes {
        return Err(error("tool stream disagrees with projection extent"));
    }
    // 只按页校验，不把实时流复制进返回值。
    let mut page = None;
    loop {
        let result = read_page(
            db,
            id,
            STREAM_KIND,
            page.as_deref(),
            STREAM_BATCH_BYTES,
            !matches!(status.as_str(), "running" | "admitted"),
            Some(bytes),
        )
        .map_err(error)?;
        if result.complete || result.chunks.is_empty() {
            break;
        }
        if result.next_cursor.is_none() || result.next_cursor == page {
            return Err(error("tool snapshot cursor stalled"));
        }
        page = result.next_cursor;
    }
    Ok(())
}
