//! Immutable content, output provenance and message versions.
//!
//! The old checkpoint stored `assistant_blocks` and `approved_assistant_blocks`
//! as two full arrays inside one JSON string. Here each distinct block value is
//! stored once as an `output_delta`; both views are ordered references into the
//! same rows, so an identical approved array costs only its reference list.
//!
//! Fidelity rules enforced by this module:
//! - `None`, `Some([])` and `Some([..])` stay distinguishable (`*_blocks_present`);
//! - `MessageContent::Empty` and `MessageContent::Text("")` stay distinguishable
//!   through a tagged codec, because the public serde form maps both to `""`;
//! - a stored version is only returned when its reconstructed value re-serializes
//!   to the recorded digest, so a lossy mapping fails loudly instead of silently
//!   dropping provider fields.

use std::collections::HashMap;
use std::fmt::Write as _;

use echo_core::agent::{AssistantMessageBlock, AssistantPhase};
use echo_core::error::{MemoryError, Result};
use echo_core::llm::types::{
    Message, MessageContent, ProviderOutputSource, ProviderResponseMetadata, ReasoningBlock, Role,
    ToolCall,
};
use echo_core::memory::{
    StoreHistoryExecutionCoordinates, StoreHistoryProviderResponseCoordinates,
    StoreHistoryProviderSourceCoordinates,
};
use echo_core::utils::canonical_json::canonical_json_bytes;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::util::memory_io_error;

/// Fixed integrity windows add only hashes, not another copy of body bytes.
pub const CONTENT_HASH_WINDOW_BYTES: usize = 65_536;

/// Codec for raw UTF-8 text payloads.
pub const CODEC_TEXT: &str = "text/utf-8";
/// Codec for canonical JSON payloads whose byte layout is not contractual.
pub const CODEC_JSON: &str = "json/canonical";
/// Codec for a Parts manifest whose scalar bodies remain individually addressable.
pub const CODEC_MESSAGE_CONTENT: &str = "json/message-content-parts-references-v1";
/// Codec for a complete `ProviderOutputSource` object.
pub const CODEC_PROVIDER_SOURCE: &str = "json/provider-output-source-v1";

const VIEW_RAW: &str = "raw";
const VIEW_APPROVED: &str = "approved";

/// Result of storing one message version.
#[derive(Debug, Clone)]
pub struct StoredMessageVersion {
    /// Immutable version identifier derived from the canonical message digest.
    pub version_id: String,
    /// SHA-256 over the canonical serialized message.
    pub message_digest: [u8; 32],
    /// True when an identical version already existed and was reused.
    pub reused: bool,
}

/// Store an immutable message version and its ordered block references.
///
/// Re-storing an unchanged message returns the existing version: the window and
/// transcript then reference the same rows instead of copying the body.
pub fn store_message(
    connection: &Connection,
    message: &Message,
    created_at: &str,
) -> Result<StoredMessageVersion> {
    let canonical = canonical_json_bytes(message).map_err(|error| {
        MemoryError::SerializationError(format!("failed to serialize message: {error}"))
    })?;
    let message_digest: [u8; 32] = Sha256::digest(&canonical).into();
    let version_id = format!("msg:{}", hex(&message_digest));

    let exists = connection
        .query_row(
            "SELECT 1 FROM echo_agent_message_version WHERE version_id = ?1",
            params![version_id],
            |_| Ok(()),
        )
        .optional()
        .map_err(|error| memory_io_error("failed to inspect message version", error))?
        .is_some();
    if exists {
        return Ok(StoredMessageVersion {
            version_id,
            message_digest,
            reused: true,
        });
    }

    let content_id = match &message.content {
        MessageContent::Empty => None,
        MessageContent::Text(text) => Some(put_text(connection, text)?),
        MessageContent::Parts(parts) => Some(super::transcript::store_message_content_parts(
            connection, parts,
        )?),
    };
    let tool_calls_count = message
        .tool_calls
        .as_ref()
        .map(|calls| i64::try_from(calls.len()))
        .transpose()
        .map_err(|error| MemoryError::Unsupported(format!("too many tool calls: {error}")))?;
    let provider_response_content_id = message
        .provider_response
        .as_ref()
        .map(|response| put_json(connection, CODEC_JSON, response))
        .transpose()?;
    let provider_response_coordinates_id = message
        .provider_response
        .as_ref()
        .map(|value| {
            put_json(
                connection,
                CODEC_JSON,
                &StoreHistoryProviderResponseCoordinates::from(value),
            )
        })
        .transpose()?;
    let reasoning_text_content_id = message
        .reasoning_content
        .as_ref()
        .map(|text| put_content(connection, CODEC_TEXT, text.as_bytes()))
        .transpose()?;
    let reasoning_blocks_content_id = message
        .reasoning_blocks
        .as_ref()
        .map(|blocks| put_json(connection, CODEC_JSON, blocks))
        .transpose()?;
    let execution_status_content_id = message
        .execution_status
        .as_ref()
        .map(|status| put_json(connection, CODEC_JSON, status))
        .transpose()?;
    let execution_coordinates_id = message
        .execution_status
        .as_ref()
        .map(|value| {
            put_json(
                connection,
                CODEC_JSON,
                &StoreHistoryExecutionCoordinates::from(value),
            )
        })
        .transpose()?;

    let role = message.role.as_str().to_string();
    let raw_present = message.assistant_blocks.is_some();
    let approved_present = message.approved_assistant_blocks.is_some();

    connection.execute(
        "INSERT INTO echo_agent_message_version
         (version_id,message_digest,role,content_id,participant_name,tool_call_id,tool_result_is_error,
          provider_response_content_id,reasoning_text_content_id,reasoning_blocks_content_id,execution_status_content_id,
          raw_blocks_present,approved_blocks_present,origin_version_id,created_at,tool_calls_count,
          execution_coordinates_id,provider_response_coordinates_id)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,NULL,?14,?15,?16,?17)",
        params![version_id,message_digest.as_slice(),role,content_id,message.name,message.tool_call_id,
            message.tool_result_is_error.map(bool_to_i64),provider_response_content_id,reasoning_text_content_id,
            reasoning_blocks_content_id,execution_status_content_id,bool_to_i64(raw_present),bool_to_i64(approved_present),
            created_at,tool_calls_count,execution_coordinates_id,provider_response_coordinates_id],
    ).map_err(|error|memory_io_error("failed to insert message version",error))?;

    insert_tool_call_headers(connection, &version_id, message.tool_calls.as_deref())?;

    let raw = message.assistant_blocks.as_deref();
    let approved = message.approved_assistant_blocks.as_deref();
    let raw_index =
        insert_view_with_origin(connection, &version_id, VIEW_RAW, raw, &HashMap::new())?;
    if let Some(raw) = raw.filter(|blocks| !blocks.is_empty() && Some(*blocks) == approved) {
        // Equality includes every provider and reasoning field, plus the order.
        // The approved view can reference the already written raw deltas in one statement.
        let copied = connection
            .execute(
                "INSERT INTO echo_agent_message_block_ref (version_id, view_kind, position, delta_id)
                 SELECT version_id, ?2, position, delta_id
                 FROM echo_agent_message_block_ref
                 WHERE version_id = ?1 AND view_kind = ?3",
                params![version_id, VIEW_APPROVED, VIEW_RAW],
            )
            .map_err(|error| memory_io_error("failed to reference identical approved blocks", error))?;
        if copied != raw.len() {
            return Err(MemoryError::SerializationError(
                "raw output reference count changed while storing the approved view".into(),
            )
            .into());
        }
    } else {
        insert_view_with_origin(connection, &version_id, VIEW_APPROVED, approved, &raw_index)?;
    }

    Ok(StoredMessageVersion {
        version_id,
        message_digest,
        reused: false,
    })
}

fn insert_tool_call_headers(
    connection: &Connection,
    version_id: &str,
    calls: Option<&[ToolCall]>,
) -> Result<()> {
    let Some(calls) = calls else {
        return Ok(());
    };
    let mut statement = connection.prepare(
        "INSERT INTO echo_agent_message_tool_call (version_id,position,call_id,call_type,function_name,provider_source_content_id,provider_source_coordinates_id,arguments_canonical_sha256,arguments_content_id) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
    ).map_err(|error| memory_io_error("prepare tool-call headers", error))?;
    for (position, call) in calls.iter().enumerate() {
        let position = i64::try_from(position).map_err(|error| {
            MemoryError::Unsupported(format!("tool-call position exceeds SQLite range: {error}"))
        })?;
        let source = call
            .provider_source
            .as_ref()
            .map(|source| put_json(connection, CODEC_PROVIDER_SOURCE, source))
            .transpose()?;
        let coordinates = call
            .provider_source
            .as_ref()
            .map(|value| {
                put_json(
                    connection,
                    CODEC_JSON,
                    &StoreHistoryProviderSourceCoordinates::from(value),
                )
            })
            .transpose()?;
        // Raw arguments are stored once, independently of the array. Their
        // logical JSON digest is only an approval witness; invalid JSON stays
        // exact raw text and has no invented canonical approval digest.
        let arguments_id = put_text(connection, &call.function.arguments)?;
        let arguments_digest = tool_arguments_digest(&call.function.arguments)?;
        statement
            .execute(params![
                version_id,
                position,
                call.id,
                call.call_type,
                call.function.name,
                source,
                coordinates,
                arguments_digest.map(|digest| digest.to_vec()),
                arguments_id
            ])
            .map_err(|error| memory_io_error("insert tool-call header", error))?;
    }
    Ok(())
}

fn tool_arguments_digest(raw: &str) -> Result<Option<[u8; 32]>> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Ok(None);
    };
    let canonical = canonical_json_bytes(&value).map_err(|error| {
        MemoryError::SerializationError(format!("canonical tool-call arguments: {error}"))
    })?;
    Ok(Some(Sha256::digest(canonical).into()))
}

fn load_tool_calls(
    connection: &Connection,
    version_id: &str,
    count: Option<i64>,
) -> Result<Option<Vec<ToolCall>>> {
    if count.is_some_and(|count| count < 0) {
        return Err(MemoryError::SerializationError("tool-call count is negative".into()).into());
    }
    let mut statement=connection.prepare("SELECT position,call_id,call_type,function_name,arguments_content_id,arguments_canonical_sha256,provider_source_content_id FROM echo_agent_message_tool_call WHERE version_id=?1 ORDER BY position")
        .map_err(|error|memory_io_error("prepare complete typed tool-call load",error))?;
    let mut rows = statement
        .query([version_id])
        .map_err(|error| memory_io_error("query complete typed tool calls", error))?;
    let mut calls = Vec::new();
    let mut expected = 0i64;
    while let Some(row) = rows
        .next()
        .map_err(|error| memory_io_error("read complete typed tool call", error))?
    {
        let position: i64 = row
            .get(0)
            .map_err(|error| memory_io_error("decode typed call position", error))?;
        if position != expected || count.is_none_or(|count| position >= count) {
            return Err(MemoryError::SerializationError(
                "tool-call position/count/presence mismatch".into(),
            )
            .into());
        }
        let arguments_id: String = row
            .get(4)
            .map_err(|error| memory_io_error("decode typed call arguments reference", error))?;
        let digest: Option<Vec<u8>> = row
            .get(5)
            .map_err(|error| memory_io_error("decode typed call arguments proof", error))?;
        let (codec, payload) = get_content(connection, &arguments_id)?.ok_or_else(|| {
            MemoryError::SerializationError("tool-call arguments content is missing".into())
        })?;
        if codec != CODEC_TEXT {
            return Err(MemoryError::SerializationError(
                "tool-call arguments have a non-text codec".into(),
            )
            .into());
        }
        let arguments = String::from_utf8(payload)
            .map_err(|error| MemoryError::SerializationError(error.to_string()))?;
        if tool_arguments_digest(&arguments)?
            .as_ref()
            .map(|digest| digest.as_slice())
            != digest.as_deref()
        {
            return Err(MemoryError::SerializationError(
                "tool-call argument canonical proof mismatch".into(),
            )
            .into());
        }
        let source: Option<String> = row
            .get(6)
            .map_err(|error| memory_io_error("decode typed call source reference", error))?;
        let provider_source = source
            .map(|id| -> Result<ProviderOutputSource> {
                let (codec, payload) = get_content(connection, &id)?.ok_or_else(|| {
                    MemoryError::SerializationError("typed tool-call source is missing".into())
                })?;
                if codec != CODEC_PROVIDER_SOURCE {
                    return Err(MemoryError::SerializationError(
                        "typed tool-call source codec mismatch".into(),
                    )
                    .into());
                }
                serde_json::from_slice::<ProviderOutputSource>(&payload).map_err(|error| {
                    MemoryError::SerializationError(format!(
                        "decode typed tool-call source: {error}"
                    ))
                    .into()
                })
            })
            .transpose()?;
        calls.push(ToolCall {
            provider_source,
            id: row
                .get(1)
                .map_err(|error| memory_io_error("decode typed call id", error))?,
            call_type: row
                .get(2)
                .map_err(|error| memory_io_error("decode typed call type", error))?,
            function: echo_core::llm::types::FunctionCall {
                name: row
                    .get(3)
                    .map_err(|error| memory_io_error("decode typed call function name", error))?,
                arguments,
            },
        });
        expected = expected
            .checked_add(1)
            .ok_or_else(|| MemoryError::Unsupported("tool-call position overflow".into()))?;
    }
    if Some(expected) != count && !(count.is_none() && expected == 0) {
        return Err(MemoryError::SerializationError(
            "tool-call headers ended before declared count".into(),
        )
        .into());
    }
    Ok(count.map(|_| calls))
}

/// Load a message version and prove it still round-trips to its recorded digest.
///
/// Returns `None` when the version does not exist.
pub fn load_message(connection: &Connection, version_id: &str) -> Result<Option<Message>> {
    let row = connection
        .query_row(
            "SELECT message_digest,role,content_id,participant_name,tool_call_id,tool_result_is_error,
                    provider_response_content_id,reasoning_text_content_id,reasoning_blocks_content_id,
                    execution_status_content_id,raw_blocks_present,approved_blocks_present,tool_calls_count
             FROM echo_agent_message_version WHERE version_id=?1",
            params![version_id],
            |row| Ok((row.get::<_,Vec<u8>>(0)?,row.get::<_,String>(1)?,row.get::<_,Option<String>>(2)?,
                row.get::<_,Option<String>>(3)?,row.get::<_,Option<String>>(4)?,row.get::<_,Option<i64>>(5)?,
                row.get::<_,Option<String>>(6)?,row.get::<_,Option<String>>(7)?,row.get::<_,Option<String>>(8)?,
                row.get::<_,Option<String>>(9)?,row.get::<_,i64>(10)?,row.get::<_,i64>(11)?,row.get::<_,Option<i64>>(12)?)),
        )
        .optional()
        .map_err(|error| memory_io_error("failed to read message version", error))?;
    let Some((
        stored_digest,
        role,
        content_id,
        participant_name,
        tool_call_id,
        tool_result_is_error,
        provider_response_content_id,
        reasoning_text_content_id,
        reasoning_blocks_content_id,
        execution_status_content_id,
        raw_present,
        approved_present,
        tool_calls_count,
    )) = row
    else {
        return Ok(None);
    };

    let content = match content_id {
        None => MessageContent::Empty,
        Some(content_id) => {
            let (codec, payload) = get_content(connection, &content_id)?
                .ok_or_else(|| MemoryError::SerializationError("message content missing".into()))?;
            if codec == CODEC_TEXT {
                MessageContent::Text(
                    String::from_utf8(payload)
                        .map_err(|e| MemoryError::SerializationError(e.to_string()))?,
                )
            } else if codec == CODEC_MESSAGE_CONTENT {
                super::transcript::load_message_content_parts(connection, &payload)?
            } else {
                return Err(MemoryError::SerializationError(
                    "unexpected message content codec".into(),
                )
                .into());
            }
        }
    };
    let tool_calls = load_tool_calls(connection, version_id, tool_calls_count)?;
    let provider_response = match provider_response_content_id {
        None => None,
        Some(content_id) => Some(decode_json::<ProviderResponseMetadata>(
            connection,
            &content_id,
            "provider_response",
        )?),
    };
    let reasoning_content = match reasoning_text_content_id {
        None => None,
        Some(content_id) => Some(
            String::from_utf8(read_payload(connection, &content_id)?).map_err(|error| {
                MemoryError::SerializationError(format!("reasoning text is not UTF-8: {error}"))
            })?,
        ),
    };
    let reasoning_blocks = match reasoning_blocks_content_id {
        None => None,
        Some(content_id) => Some(decode_json::<Vec<ReasoningBlock>>(
            connection,
            &content_id,
            "reasoning_blocks",
        )?),
    };
    let execution_status = match execution_status_content_id {
        None => None,
        Some(content_id) => Some(decode_json::<echo_core::agent::ExecutionStatus>(
            connection,
            &content_id,
            "execution_status",
        )?),
    };
    let mut verified_blocks = (raw_present == 1 && approved_present == 1).then(HashMap::new);
    let assistant_blocks = if raw_present == 1 {
        Some(load_view(
            connection,
            version_id,
            VIEW_RAW,
            verified_blocks.as_mut(),
        )?)
    } else {
        None
    };
    let approved_assistant_blocks = if approved_present == 1 {
        Some(load_view(
            connection,
            version_id,
            VIEW_APPROVED,
            verified_blocks.as_mut(),
        )?)
    } else {
        None
    };

    let message = Message {
        role: Role::from(role),
        content,
        tool_calls,
        name: participant_name,
        tool_call_id,
        tool_result_is_error: match tool_result_is_error {
            None => None,
            Some(0) => Some(false),
            Some(1) => Some(true),
            Some(other) => {
                return Err(MemoryError::SerializationError(format!(
                    "message_version.tool_result_is_error has invalid value {other}"
                ))
                .into());
            }
        },
        provider_response,
        reasoning_content,
        reasoning_blocks,
        assistant_blocks,
        execution_status,
        approved_assistant_blocks,
    };

    let canonical = canonical_json_bytes(&message).map_err(|error| {
        MemoryError::SerializationError(format!("failed to re-serialize message: {error}"))
    })?;
    let recomputed: [u8; 32] = Sha256::digest(&canonical).into();
    if recomputed.as_slice() != stored_digest.as_slice() {
        return Err(MemoryError::SerializationError(format!(
            "message version {version_id} does not round-trip: stored digest differs from \
             reconstructed value"
        ))
        .into());
    }

    Ok(Some(message))
}

/// Store bytes as immutable content, reusing an identical `(codec, sha256, length)` row.
///
/// The full payload is compared before reuse; a digest collision is reported
/// instead of aliasing two different bodies.
pub fn put_content(connection: &Connection, codec: &str, payload: &[u8]) -> Result<String> {
    let digest: [u8; 32] = Sha256::digest(payload).into();
    let byte_length = i64::try_from(payload.len()).map_err(|error| {
        MemoryError::Unsupported(format!("content payload exceeds SQLite range: {error}"))
    })?;

    let mut existing: Vec<(String, Vec<u8>)> = Vec::new();
    {
        let mut statement = connection
            .prepare_cached(
                "SELECT content_id, payload FROM echo_agent_content_blob
                 WHERE codec = ?1 AND sha256 = ?2 AND byte_length = ?3",
            )
            .map_err(|error| memory_io_error("failed to prepare content lookup", error))?;
        let mut rows = statement
            .query(params![codec, &digest[..], byte_length])
            .map_err(|error| memory_io_error("failed to query content", error))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| memory_io_error("failed to read content row", error))?
        {
            let content_id: String = row
                .get(0)
                .map_err(|error| memory_io_error("failed to read content id", error))?;
            let bytes: Vec<u8> = row
                .get(1)
                .map_err(|error| memory_io_error("failed to read content payload", error))?;
            existing.push((content_id, bytes));
        }
    }

    for (content_id, bytes) in &existing {
        if bytes == payload {
            verify_content_hash_windows(connection, content_id, payload)?;
            return Ok(content_id.clone());
        }
    }
    if !existing.is_empty() {
        return Err(MemoryError::SerializationError(
            "content digest collision: identical sha256 with different bytes; refusing to alias"
                .to_string(),
        )
        .into());
    }

    let content_id = format!("content:{}", Uuid::new_v4());
    if payload.len() <= CONTENT_HASH_WINDOW_BYTES {
        connection.execute(
            "INSERT INTO echo_agent_content_blob (content_id, codec, payload, byte_length, sha256)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![content_id, codec, payload, byte_length, &digest[..]],
        ).map_err(|error| memory_io_error("failed to insert short content", error))?;
        return Ok(content_id);
    }
    // Preserve the public &Connection API while keeping blob and integrity
    // windows atomic both inside an owner transaction and for a direct caller.
    connection
        .execute_batch("SAVEPOINT echo_agent_content_insert")
        .map_err(|error| memory_io_error("begin atomic content insertion", error))?;
    let insertion = (|| -> Result<()> {
        connection.execute(
            "INSERT INTO echo_agent_content_blob (content_id, codec, payload, byte_length, sha256)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![content_id, codec, payload, byte_length, &digest[..]],
        ).map_err(|error| memory_io_error("failed to insert content", error))?;
        for (index, window) in payload.chunks(CONTENT_HASH_WINDOW_BYTES).enumerate() {
            let index = i64::try_from(index)
                .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
            let length = i64::try_from(window.len())
                .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
            let sha: [u8; 32] = Sha256::digest(window).into();
            connection.execute("INSERT INTO echo_agent_content_hash_window(content_id,window_index,byte_length,sha256) VALUES(?1,?2,?3,?4)",
                params![content_id,index,length,sha.as_slice()])
                .map_err(|error|memory_io_error("insert immutable content hash window",error))?;
        }
        Ok(())
    })();
    if let Err(error) = insertion {
        if let Err(cleanup) = connection.execute_batch(
            "ROLLBACK TO echo_agent_content_insert; RELEASE echo_agent_content_insert",
        ) {
            tracing::warn!(%cleanup,"content insertion rollback could not release its savepoint");
        }
        return Err(error);
    }
    connection
        .execute_batch("RELEASE echo_agent_content_insert")
        .map_err(|error| memory_io_error("commit atomic content insertion", error))?;
    Ok(content_id)
}

/// Verify all integrity metadata against already loaded canonical bytes.
/// Backup inspection reuses its payload buffer rather than reading it twice.
pub(super) fn verify_content_hash_windows(
    connection: &Connection,
    content_id: &str,
    payload: &[u8],
) -> Result<()> {
    let mut statement=connection.prepare_cached("SELECT window_index,byte_length,sha256 FROM echo_agent_content_hash_window WHERE content_id=?1 ORDER BY window_index")
        .map_err(|error|memory_io_error("prepare content hash-window verification",error))?;
    let mut rows = statement
        .query([content_id])
        .map_err(|error| memory_io_error("query content hash windows", error))?;
    let windows = payload
        .chunks(CONTENT_HASH_WINDOW_BYTES)
        .filter(|_| payload.len() > CONTENT_HASH_WINDOW_BYTES);
    for (index, window) in windows.enumerate() {
        let row = rows
            .next()
            .map_err(|error| memory_io_error("read content hash window", error))?
            .ok_or_else(|| {
                MemoryError::SerializationError(format!(
                    "content {content_id} is missing a hash window"
                ))
            })?;
        let actual_index: i64 = row
            .get(0)
            .map_err(|error| memory_io_error("decode content hash-window index", error))?;
        let length: i64 = row
            .get(1)
            .map_err(|error| memory_io_error("decode content hash-window length", error))?;
        let sha: Vec<u8> = row
            .get(2)
            .map_err(|error| memory_io_error("decode content hash-window digest", error))?;
        let digest: [u8; 32] = Sha256::digest(window).into();
        if usize::try_from(actual_index).ok() != Some(index)
            || usize::try_from(length).ok() != Some(window.len())
            || sha.as_slice() != digest.as_slice()
        {
            return Err(MemoryError::SerializationError(format!(
                "content {content_id} has invalid hash-window metadata"
            ))
            .into());
        }
    }
    if rows
        .next()
        .map_err(|error| memory_io_error("check trailing content hash windows", error))?
        .is_some()
    {
        return Err(MemoryError::SerializationError(format!(
            "content {content_id} has unexpected hash windows"
        ))
        .into());
    }
    Ok(())
}

/// Read at most 64 KiB, verifying only the one or two fixed hash windows that
/// cover the requested bytes. Body bytes remain stored only once in the blob.
/// Offsets/counts are bytes; callers apply their existing UTF-8 boundary rule.
pub fn read_verified_content_range(
    connection: &Connection,
    content_id: &str,
    offset: u64,
    limit: usize,
) -> Result<Option<Vec<u8>>> {
    if !(1..=CONTENT_HASH_WINDOW_BYTES).contains(&limit) {
        return Err(MemoryError::Unsupported(
            "verified content ranges require 1..=65536 bytes".into(),
        )
        .into());
    }
    let header: Option<(i64, i64)> = connection
        .query_row(
            "SELECT rowid,byte_length FROM echo_agent_content_blob WHERE content_id=?1",
            [content_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| memory_io_error("read verified content range header", error))?;
    let Some((rowid, recorded)) = header else {
        return Ok(None);
    };
    let blob = connection
        .blob_open("main", "echo_agent_content_blob", "payload", rowid, true)
        .map_err(|error| memory_io_error("open verified content blob", error))?;
    if usize::try_from(recorded).ok() != Some(blob.len()) {
        return Err(MemoryError::SerializationError(format!(
            "content {content_id} has an invalid byte length"
        ))
        .into());
    }
    let total = u64::try_from(recorded)
        .map_err(|error| MemoryError::SerializationError(error.to_string()))?;
    if offset > total {
        return Err(
            MemoryError::Unsupported("content range offset is outside its body".into()).into(),
        );
    }
    if total
        <= u64::try_from(CONTENT_HASH_WINDOW_BYTES)
            .map_err(|error| MemoryError::Unsupported(error.to_string()))?
    {
        let (_, payload) = get_content(connection, content_id)?.ok_or_else(|| {
            MemoryError::SerializationError("content disappeared during range read".into())
        })?;
        let start =
            usize::try_from(offset).map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        return Ok(Some(payload.into_iter().skip(start).take(limit).collect()));
    }
    let end = offset
        .checked_add(
            u64::try_from(limit).map_err(|error| MemoryError::Unsupported(error.to_string()))?,
        )
        .ok_or_else(|| MemoryError::Unsupported("content range overflow".into()))?
        .min(total);
    if end == offset {
        return Ok(Some(Vec::new()));
    }
    let window_bytes = u64::try_from(CONTENT_HASH_WINDOW_BYTES)
        .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
    let first = offset / window_bytes;
    let last = end.saturating_sub(1) / window_bytes;
    let mut statement=connection.prepare("SELECT window_index,byte_length,sha256 FROM echo_agent_content_hash_window WHERE content_id=?1 AND window_index BETWEEN ?2 AND ?3 ORDER BY window_index")
        .map_err(|error|memory_io_error("prepare bounded content hash windows",error))?;
    let mut rows = statement
        .query(params![
            content_id,
            i64::try_from(first).map_err(|error| MemoryError::Unsupported(error.to_string()))?,
            i64::try_from(last).map_err(|error| MemoryError::Unsupported(error.to_string()))?
        ])
        .map_err(|error| memory_io_error("query bounded content hash windows", error))?;
    let mut result = Vec::with_capacity(limit);
    for expected in first..=last {
        let row = rows
            .next()
            .map_err(|error| memory_io_error("read bounded content hash window", error))?
            .ok_or_else(|| {
                MemoryError::SerializationError(format!(
                    "content {content_id} is missing a requested hash window"
                ))
            })?;
        let index: i64 = row
            .get(0)
            .map_err(|error| memory_io_error("decode requested hash-window index", error))?;
        let length: i64 = row
            .get(1)
            .map_err(|error| memory_io_error("decode requested hash-window length", error))?;
        let sha: Vec<u8> = row
            .get(2)
            .map_err(|error| memory_io_error("decode requested hash-window digest", error))?;
        let window_start = expected.checked_mul(window_bytes).ok_or_else(|| {
            MemoryError::Unsupported("content hash-window offset overflow".into())
        })?;
        let expected_length = window_bytes.min(total.saturating_sub(window_start));
        if u64::try_from(index).ok() != Some(expected)
            || u64::try_from(length).ok() != Some(expected_length)
        {
            return Err(MemoryError::SerializationError(format!(
                "content {content_id} has an invalid requested hash window"
            ))
            .into());
        }
        let start = usize::try_from(window_start)
            .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        let window_len =
            usize::try_from(length).map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        let mut bytes = vec![0; window_len];
        blob.read_at_exact(&mut bytes, start)
            .map_err(|error| memory_io_error("read bounded verified content bytes", error))?;
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        if sha.as_slice() != digest.as_slice() {
            return Err(MemoryError::SerializationError(format!(
                "content {content_id} hash window disagrees with its bytes"
            ))
            .into());
        }
        let from = usize::try_from(offset.saturating_sub(window_start))
            .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        let to = usize::try_from(
            end.min(window_start.checked_add(expected_length).ok_or_else(|| {
                MemoryError::Unsupported("content hash-window end overflow".into())
            })?)
            .saturating_sub(window_start),
        )
        .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        let selected = bytes.get(from..to).ok_or_else(|| {
            MemoryError::SerializationError("verified content window bounds changed".into())
        })?;
        result.extend_from_slice(selected);
    }
    if rows
        .next()
        .map_err(|error| memory_io_error("check bounded content hash-window end", error))?
        .is_some()
    {
        return Err(MemoryError::SerializationError(
            "duplicate content hash-window metadata".into(),
        )
        .into());
    }
    Ok(Some(result))
}

/// Read one immutable content row and verify its recorded length and digest.
///
/// Callers beyond message hydration (KV, receipts and business records) also
/// depend on this boundary, so syntactically valid damaged JSON must not become
/// a new current value. Partial-content readers retain their own bounded API.
pub fn get_content(connection: &Connection, content_id: &str) -> Result<Option<(String, Vec<u8>)>> {
    let row: Option<(String, Vec<u8>, i64, Vec<u8>)> = connection
        .prepare_cached(
            "SELECT codec, payload, byte_length, sha256 FROM echo_agent_content_blob WHERE content_id = ?1",
        )
        .and_then(|mut statement| statement.query_row(
            params![content_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ))
        .optional()
        .map_err(|error| memory_io_error("failed to read content", error))?;
    let Some((codec, payload, byte_length, recorded_digest)) = row else {
        return Ok(None);
    };
    if usize::try_from(byte_length).ok() != Some(payload.len()) {
        return Err(MemoryError::SerializationError(format!(
            "content {content_id} byte length disagrees with its immutable payload"
        ))
        .into());
    }
    let digest: [u8; 32] = Sha256::digest(&payload).into();
    if recorded_digest.as_slice() != digest.as_slice() {
        return Err(MemoryError::SerializationError(format!(
            "content {content_id} SHA-256 disagrees with its immutable payload"
        ))
        .into());
    }
    verify_content_hash_windows(connection, content_id, &payload)?;
    Ok(Some((codec, payload)))
}

/// Store UTF-8 text content.
pub fn put_text(connection: &Connection, text: &str) -> Result<String> {
    put_content(connection, CODEC_TEXT, text.as_bytes())
}

/// Store a JSON value with the given codec.
pub fn put_json<T: Serialize + ?Sized>(
    connection: &Connection,
    codec: &str,
    value: &T,
) -> Result<String> {
    let bytes = canonical_json_bytes(value).map_err(|error| {
        MemoryError::SerializationError(format!("failed to serialize content: {error}"))
    })?;
    put_content(connection, codec, &bytes)
}

/// Encode the unsigned 64-bit sequence into its lossless ordered form.
pub fn encode_sequence(sequence: u64) -> [u8; 8] {
    sequence.to_be_bytes()
}

/// Decode an unsigned 64-bit sequence from its stored form.
pub fn decode_sequence(bytes: &[u8]) -> Result<u64> {
    let array: [u8; 8] = bytes.try_into().map_err(|_| {
        MemoryError::SerializationError(format!(
            "sequence must be exactly 8 bytes, got {}",
            bytes.len()
        ))
    })?;
    Ok(u64::from_be_bytes(array))
}

fn read_payload(connection: &Connection, content_id: &str) -> Result<Vec<u8>> {
    get_content(connection, content_id)?
        .map(|(_, bytes)| bytes)
        .ok_or_else(|| {
            MemoryError::SerializationError(format!("missing content row {content_id}")).into()
        })
}

fn decode_json<T: for<'de> serde::Deserialize<'de>>(
    connection: &Connection,
    content_id: &str,
    field: &str,
) -> Result<T> {
    let bytes = read_payload(connection, content_id)?;
    serde_json::from_slice(&bytes).map_err(|error| {
        MemoryError::SerializationError(format!("failed to decode {field}: {error}")).into()
    })
}

fn insert_view_with_origin(
    connection: &Connection,
    version_id: &str,
    view: &str,
    blocks: Option<&[AssistantMessageBlock]>,
    origin: &HashMap<(String, String, u64), String>,
) -> Result<HashMap<(String, String, u64), String>> {
    let mut index = HashMap::new();
    let Some(blocks) = blocks else {
        return Ok(index);
    };
    let mut statement = connection
        .prepare_cached(
            "INSERT INTO echo_agent_message_block_ref (version_id, view_kind, position, delta_id)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .map_err(|error| memory_io_error("failed to prepare block references", error))?;
    for (position, block) in blocks.iter().enumerate() {
        let coordinates = (
            block.request_id.clone(),
            block.block_id.clone(),
            block.sequence,
        );
        let transformed_from = origin
            .get(&coordinates)
            .map(String::as_str)
            .filter(|_| view == VIEW_APPROVED);
        let delta_id = store_delta(connection, block, transformed_from)?;
        let position = i64::try_from(position).map_err(|error| {
            MemoryError::Unsupported(format!("block position exceeds SQLite range: {error}"))
        })?;
        statement
            .execute(params![version_id, view, position, delta_id])
            .map_err(|error| memory_io_error("failed to insert block reference", error))?;
        index.entry(coordinates).or_insert(delta_id);
    }
    Ok(index)
}

fn store_delta(
    connection: &Connection,
    block: &AssistantMessageBlock,
    transformed_from: Option<&str>,
) -> Result<String> {
    let source_id = ensure_output_source(connection, block)?;
    let record = serde_json::to_vec(block).map_err(|error| {
        MemoryError::SerializationError(format!("failed to serialize output block: {error}"))
    })?;
    let record_digest: [u8; 32] = Sha256::digest(&record).into();
    let canonical_publication_digest: [u8; 32] = Sha256::digest(
        canonical_json_bytes(block)
            .map_err(|error| MemoryError::SerializationError(error.to_string()))?,
    )
    .into();

    let mut hasher = Sha256::new();
    hasher.update(source_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(encode_sequence(block.sequence));
    hasher.update(record_digest);
    let delta_id = format!("delta:{}", hex(&hasher.finalize()));

    let exists = connection
        .query_row(
            "SELECT 1 FROM echo_agent_output_delta WHERE delta_id = ?1",
            params![delta_id],
            |_| Ok(()),
        )
        .optional()
        .map_err(|error| memory_io_error("failed to inspect output delta", error))?
        .is_some();
    if exists {
        return Ok(delta_id);
    }

    let delta_content_id = put_text(connection, &block.delta)?;
    let reasoning_content_id = block
        .reasoning
        .as_ref()
        .map(|reasoning| put_json(connection, CODEC_JSON, reasoning))
        .transpose()?;
    connection
        .execute(
            "INSERT INTO echo_agent_output_delta
                (delta_id, source_id, sequence, phase, delta_content_id, complete,
                 reasoning_content_id, record_digest, transformed_from_delta_id, canonical_publication_digest)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                delta_id,
                source_id,
                &encode_sequence(block.sequence)[..],
                phase_str(block.phase),
                delta_content_id,
                bool_to_i64(block.complete),
                reasoning_content_id,
                &record_digest[..],
                transformed_from,
                &canonical_publication_digest[..],
            ],
        )
        .map_err(|error| memory_io_error("failed to insert output delta", error))?;
    Ok(delta_id)
}

fn ensure_output_source(connection: &Connection, block: &AssistantMessageBlock) -> Result<String> {
    let native_content_id = block
        .provider_source
        .as_ref()
        .map(|source| put_json(connection, CODEC_PROVIDER_SOURCE, source))
        .transpose()?;
    let native_source_coordinates_id = block
        .provider_source
        .as_ref()
        .map(|value| {
            put_json(
                connection,
                CODEC_JSON,
                &StoreHistoryProviderSourceCoordinates::from(value),
            )
        })
        .transpose()?;

    // The public source key covers the full native object plus the outer
    // request/block/provider identity: two blocks are never merged just because
    // their text matches.
    let identity = serde_json::json!({
        "request_id": &block.request_id,
        "block_id": &block.block_id,
        "provider": &block.provider,
        "native_source": &block.provider_source,
    });
    let identity_bytes = serde_json::to_vec(&identity).map_err(|error| {
        MemoryError::SerializationError(format!("failed to serialize output source: {error}"))
    })?;
    let source_id = format!("source:{}", hex(&Sha256::digest(&identity_bytes)));

    let existing = connection
        .query_row(
            "SELECT request_id, block_id, provider FROM echo_agent_model_output_source WHERE source_id = ?1",
            params![source_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| memory_io_error("failed to inspect output source", error))?;

    match existing {
        Some((request_id, block_id, provider)) => {
            if request_id != block.request_id
                || block_id != block.block_id
                || provider != block.provider
            {
                return Err(MemoryError::SerializationError(format!(
                    "output source {source_id} collides with different provenance"
                ))
                .into());
            }
            Ok(source_id)
        }
        None => {
            connection
                .execute(
                    "INSERT INTO echo_agent_model_output_source
                        (source_id, request_id, block_id, provider,
                         native_source_content_id, native_source_coordinates_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        source_id,
                        block.request_id,
                        block.block_id,
                        block.provider,
                        native_content_id,
                        native_source_coordinates_id,
                    ],
                )
                .map_err(|error| memory_io_error("failed to insert output source", error))?;
            Ok(source_id)
        }
    }
}

fn load_view(
    connection: &Connection,
    version_id: &str,
    view: &str,
    mut verified_blocks: Option<&mut HashMap<String, AssistantMessageBlock>>,
) -> Result<Vec<AssistantMessageBlock>> {
    let mut statement = connection
        .prepare(
            "SELECT s.request_id, s.block_id, s.provider, s.native_source_content_id,
                    d.sequence, d.phase, d.delta_content_id, d.complete, d.reasoning_content_id,
                    d.canonical_publication_digest, d.delta_id
             FROM echo_agent_message_block_ref r
             JOIN echo_agent_output_delta d ON d.delta_id = r.delta_id
             JOIN echo_agent_model_output_source s ON s.source_id = d.source_id
             WHERE r.version_id = ?1 AND r.view_kind = ?2
             ORDER BY r.position ASC",
        )
        .map_err(|error| memory_io_error("failed to prepare block view", error))?;
    let mut rows = statement
        .query(params![version_id, view])
        .map_err(|error| memory_io_error("failed to query block view", error))?;

    let mut blocks = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| memory_io_error("failed to read block row", error))?
    {
        // References in either view still select their own order and delta ID.
        // A shared immutable delta needs one body read and digest check per message.
        let delta_id: Option<String> = verified_blocks
            .as_ref()
            .map(|_| row.get(10))
            .transpose()
            .map_err(|error| memory_io_error("failed to read delta identity", error))?;
        if let Some(block) = verified_blocks
            .as_ref()
            .and_then(|cache| cache.get(delta_id.as_deref()?))
        {
            blocks.push(block.clone());
            continue;
        }
        let native_source_content_id: Option<String> = row
            .get(3)
            .map_err(|error| memory_io_error("failed to read source id", error))?;
        let provider_source = match native_source_content_id {
            None => None,
            Some(content_id) => Some(decode_json::<ProviderOutputSource>(
                connection,
                &content_id,
                "provider_source",
            )?),
        };
        let sequence: Vec<u8> = row
            .get(4)
            .map_err(|error| memory_io_error("failed to read sequence", error))?;
        let phase: String = row
            .get(5)
            .map_err(|error| memory_io_error("failed to read phase", error))?;
        let delta_content_id: String = row
            .get(6)
            .map_err(|error| memory_io_error("failed to read delta content", error))?;
        let reasoning_content_id: Option<String> = row
            .get(8)
            .map_err(|error| memory_io_error("failed to read reasoning content", error))?;

        let block = AssistantMessageBlock {
            provider_source,
            block_id: row
                .get(1)
                .map_err(|error| memory_io_error("failed to read block id", error))?,
            request_id: row
                .get(0)
                .map_err(|error| memory_io_error("failed to read request id", error))?,
            sequence: decode_sequence(&sequence)?,
            phase: phase_from_str(&phase)?,
            delta: String::from_utf8(read_payload(connection, &delta_content_id)?).map_err(
                |error| {
                    MemoryError::SerializationError(format!("output delta is not UTF-8: {error}"))
                },
            )?,
            complete: row
                .get::<_, i64>(7)
                .map_err(|error| memory_io_error("failed to read completeness", error))?
                == 1,
            provider: row
                .get(2)
                .map_err(|error| memory_io_error("failed to read provider", error))?,
            reasoning: match reasoning_content_id {
                None => None,
                Some(content_id) => Some(decode_json::<ReasoningBlock>(
                    connection,
                    &content_id,
                    "reasoning",
                )?),
            },
        };
        let expected: Vec<u8> = row.get(9).map_err(|error| {
            memory_io_error("failed to read canonical publication digest", error)
        })?;
        let actual = Sha256::digest(canonical_json_bytes(&block).map_err(|error| {
            MemoryError::SerializationError(format!("failed to encode publication block: {error}"))
        })?);
        if expected.as_slice() != actual.as_slice() {
            return Err(MemoryError::SerializationError(
                "canonical publication digest mismatch".to_string(),
            )
            .into());
        }
        if let (Some(cache), Some(delta_id)) = (verified_blocks.as_mut(), delta_id) {
            cache.insert(delta_id, block.clone());
        }
        blocks.push(block);
    }
    Ok(blocks)
}

fn phase_str(phase: AssistantPhase) -> &'static str {
    match phase {
        AssistantPhase::Reasoning => "reasoning",
        AssistantPhase::Commentary => "commentary",
        AssistantPhase::PartialAnswer => "partial_answer",
        AssistantPhase::FinalAnswer => "final_answer",
        AssistantPhase::Unknown => "unknown",
    }
}

fn phase_from_str(value: &str) -> Result<AssistantPhase> {
    match value {
        "reasoning" => Ok(AssistantPhase::Reasoning),
        "commentary" => Ok(AssistantPhase::Commentary),
        "partial_answer" => Ok(AssistantPhase::PartialAnswer),
        "final_answer" => Ok(AssistantPhase::FinalAnswer),
        "unknown" => Ok(AssistantPhase::Unknown),
        other => {
            Err(MemoryError::SerializationError(format!("unknown assistant phase: {other}")).into())
        }
    }
}

fn bool_to_i64(value: bool) -> i64 {
    if value { 1 } else { 0 }
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // Writing into a String cannot fail; the result is ignored rather than
        // unwrapped so this stays panic-free.
        let _ = write!(output, "{byte:02x}");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::db::{DatabaseKind, SqliteDatabase};
    use echo_core::llm::LlmApiProtocol;
    use echo_core::llm::types::{ContentPart, ImageUrl, LinkedResource};

    fn database() -> Result<SqliteDatabase> {
        SqliteDatabase::open_in_memory(DatabaseKind::Workspace, "generation-1", Some("ws-1"))
    }

    fn block(sequence: u64, delta: &str) -> AssistantMessageBlock {
        AssistantMessageBlock {
            provider_source: Some(ProviderOutputSource {
                protocol: LlmApiProtocol::ChatCompletions,
                request_id: "req-1".to_string(),
                item_id: "item-1".to_string(),
                output_index: 0,
                content_index: Some(0),
                content_kind: Some("output_text".to_string()),
                phase: None,
            }),
            block_id: "block-1".to_string(),
            request_id: "req-1".to_string(),
            sequence,
            phase: AssistantPhase::FinalAnswer,
            delta: delta.to_string(),
            complete: true,
            provider: Some("openai".to_string()),
            reasoning: None,
        }
    }

    #[test]
    fn content_read_rejects_same_length_valid_json_damage() -> Result<()> {
        let database = database()?;
        let content_id = database.transaction_blocking(None, |connection| {
            put_json(connection, CODEC_JSON, &serde_json::json!({"value":"one"}))
        })?;
        database.transaction_blocking(None, |connection| {
            connection
                .execute(
                    "UPDATE echo_agent_content_blob SET payload=?1 WHERE content_id=?2",
                    params![br#"{"value":"two"}"#.as_slice(), content_id],
                )
                .map_err(|error| memory_io_error("inject same-length content damage", error))?;
            Ok(())
        })?;
        let read = database.read_blocking(None, |connection| get_content(connection, &content_id));
        let error = read.err().ok_or_else(|| {
            MemoryError::SerializationError("damaged JSON content was accepted".into())
        })?;
        assert!(error.to_string().contains("SHA-256"));
        Ok(())
    }

    #[test]
    fn content_read_checks_recorded_length_after_storage_damage() -> Result<()> {
        let database = database()?;
        let content_id =
            database.transaction_blocking(None, |connection| put_text(connection, "中文🚀"))?;
        database.transaction_blocking(None, |connection| {
            // Model an on-disk damaged row, rather than an ordinary application
            // UPDATE (which is correctly prevented by the table CHECK).
            connection
                .execute_batch("PRAGMA ignore_check_constraints=ON")
                .map_err(|error| memory_io_error("enable length corruption fixture", error))?;
            let mutation = connection.execute(
                "UPDATE echo_agent_content_blob SET byte_length=byte_length+1 WHERE content_id=?1",
                [&content_id],
            );
            connection
                .execute_batch("PRAGMA ignore_check_constraints=OFF")
                .map_err(|error| memory_io_error("restore length constraints", error))?;
            mutation
                .map_err(|error| memory_io_error("inject recorded-length corruption", error))?;
            Ok(())
        })?;
        let read = database.read_blocking(None, |connection| get_content(connection, &content_id));
        let error = read.err().ok_or_else(|| {
            MemoryError::SerializationError("damaged content length was accepted".into())
        })?;
        assert!(error.to_string().contains("byte length"));
        Ok(())
    }

    #[test]
    fn cached_content_reads_reset_after_early_window_error_and_rebind_ids() -> Result<()> {
        let database = database()?;
        database.read_blocking(None, |connection| {
            let payload = vec![b'x'; CONTENT_HASH_WINDOW_BYTES * 2 + 7];
            let other_payload = br#"{"cached":"different content"}"#;
            let content_id = put_content(connection, CODEC_TEXT, &payload)?;
            let other_id = put_content(connection, CODEC_JSON, other_payload)?;
            assert_eq!(put_content(connection, CODEC_TEXT, &payload)?, content_id);
            assert_eq!(
                get_content(connection, &content_id)?,
                Some((CODEC_TEXT.into(), payload.clone()))
            );
            assert_eq!(
                get_content(connection, &other_id)?,
                Some((CODEC_JSON.into(), other_payload.to_vec()))
            );

            // Fail on the first of several windows, leaving unread rows when
            // verification returns. The next call must reset and rebind the
            // cached statement rather than reuse that row or content identity.
            connection.execute(
                "UPDATE echo_agent_content_hash_window SET sha256=zeroblob(32) WHERE content_id=?1 AND window_index=0",
                [&content_id],
            ).map_err(|error| memory_io_error("damage cached first hash window", error))?;
            // The damaged window must be rejected by both whole-content reads
            // and dedup reuse, with the original verification category.
            let read_error = get_content(connection, &content_id).err().ok_or_else(|| {
                MemoryError::SerializationError("damaged cached hash window was accepted".into())
            })?;
            assert!(read_error.to_string().contains("invalid hash-window metadata"));
            let dedup_error = put_content(connection, CODEC_TEXT, &payload).err().ok_or_else(|| {
                MemoryError::SerializationError("dedup reused a damaged cached hash window".into())
            })?;
            assert!(dedup_error.to_string().contains("invalid hash-window metadata"));
            assert_eq!(put_content(connection, CODEC_JSON, other_payload)?, other_id);
            assert_eq!(
                get_content(connection, &other_id)?,
                Some((CODEC_JSON.into(), other_payload.to_vec()))
            );
            assert!(get_content(connection, "content:missing-after-cached-error")?.is_none());

            let first_window = payload.chunks(CONTENT_HASH_WINDOW_BYTES).next().ok_or_else(|| {
                MemoryError::SerializationError("cached reset fixture has no first window".into())
            })?;
            let digest: [u8; 32] = Sha256::digest(first_window).into();
            connection.execute(
                "UPDATE echo_agent_content_hash_window SET sha256=?1 WHERE content_id=?2 AND window_index=0",
                params![digest.as_slice(), content_id],
            ).map_err(|error| memory_io_error("repair cached first hash window", error))?;
            assert_eq!(put_content(connection, CODEC_TEXT, &payload)?, content_id);
            assert_eq!(
                get_content(connection, &content_id)?,
                Some((CODEC_TEXT.into(), payload))
            );
            Ok(())
        })
    }

    #[test]
    fn short_content_uses_only_whole_digest_at_size_boundaries() -> Result<()> {
        for length in [
            0,
            1,
            CONTENT_HASH_WINDOW_BYTES - 1,
            CONTENT_HASH_WINDOW_BYTES,
            CONTENT_HASH_WINDOW_BYTES + 1,
        ] {
            let database = database()?;
            database.read_blocking(None, |connection| {
                let payload = vec![b'd'; length];
                let content_id = put_content(connection, CODEC_TEXT, &payload)?;
                assert_eq!(put_content(connection, CODEC_TEXT, &payload)?, content_id);
                assert_eq!(
                    get_content(connection, &content_id)?,
                    Some((CODEC_TEXT.into(), payload.clone()))
                );
                verify_content_hash_windows(connection, &content_id, &payload)?;
                assert_eq!(
                    read_verified_content_range(connection, &content_id, 0, CONTENT_HASH_WINDOW_BYTES)?,
                    Some(payload[..length.min(CONTENT_HASH_WINDOW_BYTES)].to_vec())
                );
                let window_count: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM echo_agent_content_hash_window WHERE content_id=?1",
                    [&content_id],
                    |row| row.get(0),
                ).map_err(|error| memory_io_error("count boundary hash windows", error))?;
                assert_eq!(window_count, if length <= CONTENT_HASH_WINDOW_BYTES { 0 } else { 2 });
                if length <= CONTENT_HASH_WINDOW_BYTES {
                    connection.execute(
                        "INSERT INTO echo_agent_content_hash_window(content_id,window_index,byte_length,sha256) VALUES(?1,0,1,zeroblob(32))",
                        [&content_id],
                    ).map_err(|error| memory_io_error("add unexpected empty-content hash window", error))?;
                } else {
                    let window_index = i64::from(length > CONTENT_HASH_WINDOW_BYTES);
                    connection.execute(
                        "UPDATE echo_agent_content_hash_window SET sha256=zeroblob(32) WHERE content_id=?1 AND window_index=?2",
                        params![content_id, window_index],
                    ).map_err(|error| memory_io_error("damage boundary content hash window", error))?;
                }
                // The full-body SHA remains correct: success here must still
                // depend on the independently stored window metadata.
                let recorded: Vec<u8> = connection.query_row(
                    "SELECT sha256 FROM echo_agent_content_blob WHERE content_id=?1",
                    [&content_id], |row| row.get(0),
                ).map_err(|error| memory_io_error("read intact boundary content digest", error))?;
                let computed: [u8; 32] = Sha256::digest(&payload).into();
                assert_eq!(recorded.as_slice(), computed.as_slice());
                let expected = if length <= CONTENT_HASH_WINDOW_BYTES { "unexpected hash windows" } else { "invalid hash-window metadata" };
                let read_error = get_content(connection, &content_id).err().ok_or_else(|| {
                    MemoryError::SerializationError(format!("accepted damaged hash window for {length} bytes"))
                })?;
                assert!(read_error.to_string().contains(expected), "{read_error}");
                let dedup_error = put_content(connection, CODEC_TEXT, &payload).err().ok_or_else(|| {
                    MemoryError::SerializationError(format!("dedup accepted damaged hash window for {length} bytes"))
                })?;
                assert!(dedup_error.to_string().contains(expected), "{dedup_error}");
                assert!(verify_content_hash_windows(connection, &content_id, &payload).is_err());
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn long_content_keeps_window_index_length_presence_and_tail_checks() -> Result<()> {
        for length in [CONTENT_HASH_WINDOW_BYTES + 1, 2 * CONTENT_HASH_WINDOW_BYTES] {
            for defect in ["index", "length", "missing", "trailing"] {
                let database = database()?;
                database.read_blocking(None, |connection| {
                    let payload = vec![b'w'; length];
                    let content_id = put_content(connection, CODEC_TEXT, &payload)?;
                    let last_index = i64::from(length > CONTENT_HASH_WINDOW_BYTES);
                    let sql = match defect {
                        "index" => "UPDATE echo_agent_content_hash_window SET window_index=window_index+2 WHERE content_id=?1 AND window_index=?2",
                        "length" => "UPDATE echo_agent_content_hash_window SET byte_length=CASE WHEN byte_length=1 THEN 2 ELSE byte_length-1 END WHERE content_id=?1 AND window_index=?2",
                        "missing" => "DELETE FROM echo_agent_content_hash_window WHERE content_id=?1 AND window_index=?2",
                        _ => "INSERT INTO echo_agent_content_hash_window(content_id,window_index,byte_length,sha256) VALUES(?1,?2+1,1,zeroblob(32))",
                    };
                    connection.execute(sql, params![content_id, last_index])
                        .map_err(|error| memory_io_error("damage required content window metadata", error))?;
                    assert!(
                        get_content(connection, &content_id).is_err(),
                        "whole-content read accepted {defect} for {length} bytes"
                    );
                    assert!(
                        put_content(connection, CODEC_TEXT, &payload).is_err(),
                        "dedup accepted {defect} for {length} bytes"
                    );
                    assert!(verify_content_hash_windows(connection, &content_id, &payload).is_err());
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    #[test]
    fn verified_ranges_hash_only_covered_windows_of_large_bodies() -> Result<()> {
        let database = database()?;
        let payload = vec![b'a'; 10 * 1024 * 1024 + 7];
        let content_id = database.transaction_blocking(None, |connection| {
            put_content(connection, CODEC_TEXT, &payload)
        })?;
        let mut damaged = payload.clone();
        let last = damaged
            .last_mut()
            .ok_or_else(|| MemoryError::Unsupported("test body is empty".into()))?;
        *last = b'b';
        database.transaction_blocking(None, |connection| {
            connection
                .execute(
                    "UPDATE echo_agent_content_blob SET payload=?1 WHERE content_id=?2",
                    params![damaged, content_id],
                )
                .map_err(|error| memory_io_error("damage an unrelated last window", error))?;
            Ok(())
        })?;
        // A whole-blob get would fail because the last window was damaged.
        assert!(
            database
                .read_blocking(None, |connection| get_content(connection, &content_id))
                .is_err()
        );
        let offset = CONTENT_HASH_WINDOW_BYTES.saturating_sub(5);
        let part = database
            .read_blocking(None, |connection| {
                read_verified_content_range(
                    connection,
                    &content_id,
                    u64::try_from(offset)
                        .map_err(|error| MemoryError::Unsupported(error.to_string()))?,
                    CONTENT_HASH_WINDOW_BYTES,
                )
            })?
            .ok_or_else(|| MemoryError::SerializationError("verified range is missing".into()))?;
        assert_eq!(
            part,
            payload
                .iter()
                .skip(offset)
                .take(CONTENT_HASH_WINDOW_BYTES)
                .copied()
                .collect::<Vec<_>>()
        );
        let last_offset = u64::try_from(payload.len().saturating_sub(3))
            .map_err(|error| MemoryError::Unsupported(error.to_string()))?;
        assert!(
            database
                .read_blocking(None, |connection| read_verified_content_range(
                    connection,
                    &content_id,
                    last_offset,
                    4
                ))
                .is_err()
        );
        database.transaction_blocking(None,|connection| {
            connection.execute("DELETE FROM echo_agent_content_hash_window WHERE content_id=?1 AND window_index=0",[&content_id])
                .map_err(|error|memory_io_error("remove required hash-window metadata",error))?;
            Ok(())
        })?;
        assert!(
            database
                .read_blocking(None, |connection| read_verified_content_range(
                    connection,
                    &content_id,
                    0,
                    4
                ))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn content_windows_and_blob_share_one_commit_even_without_an_outer_transaction() -> Result<()> {
        let database = database()?;
        database.transaction_blocking(None,|connection|Ok(connection.execute_batch(
            "CREATE TRIGGER reject_second_hash_window BEFORE INSERT ON echo_agent_content_hash_window WHEN NEW.window_index=1 BEGIN SELECT RAISE(ABORT,'injected hash-window write failure'); END;"
        ).map_err(|error|memory_io_error("install hash-window failure fixture",error))?))?;
        let bytes = vec![b'x'; CONTENT_HASH_WINDOW_BYTES + 1];
        assert!(
            database
                .read_blocking(None, |connection| put_content(
                    connection, CODEC_TEXT, &bytes
                ))
                .is_err()
        );
        let counts:(i64,i64)=database.read_blocking(None,|connection|connection.query_row(
            "SELECT (SELECT COUNT(*) FROM echo_agent_content_blob),(SELECT COUNT(*) FROM echo_agent_content_hash_window)",[],|row|Ok((row.get(0)?,row.get(1)?))
        ).map_err(|error|memory_io_error("count failed atomic content insertion",error).into()))?;
        assert_eq!(counts, (0, 0));
        Ok(())
    }

    #[test]
    fn typed_tool_calls_keep_presence_order_raw_arguments_and_source_without_array_copy()
    -> Result<()> {
        let database = database()?;
        let raw = r#" {"big":18446744073709551615,"nested":[null,false,"中文🚀"]} "#.to_string();
        let large = serde_json::to_string(&serde_json::json!({"payload":"字".repeat(700_000)}))?;
        let calls = vec![
            ToolCall {
                provider_source: Some(ProviderOutputSource {
                    protocol: LlmApiProtocol::ChatCompletions,
                    request_id: "opaque request coordinate 🚀".repeat(100),
                    item_id: "opaque-item".into(),
                    output_index: 3,
                    content_index: Some(2),
                    content_kind: Some("function_call".into()),
                    phase: None,
                }),
                id: "valid".into(),
                call_type: "function".into(),
                function: echo_core::llm::types::FunctionCall {
                    name: "lookup".into(),
                    arguments: raw,
                },
            },
            ToolCall {
                provider_source: None,
                id: "invalid".into(),
                call_type: "custom".into(),
                function: echo_core::llm::types::FunctionCall {
                    name: "raw".into(),
                    arguments: " { invalid JSON 🚀".into(),
                },
            },
            ToolCall {
                provider_source: None,
                id: "large".into(),
                call_type: "function".into(),
                function: echo_core::llm::types::FunctionCall {
                    name: "large".into(),
                    arguments: large.clone(),
                },
            },
        ];
        let calls_array = canonical_json_bytes(&calls)
            .map_err(|error| MemoryError::SerializationError(error.to_string()))?;
        let message = Message::assistant_with_tools(calls);
        let version = database.transaction_blocking(None, |connection| {
            store_message(connection, &message, "test")
        })?;
        let loaded = database
            .read_blocking(None, |connection| {
                load_message(connection, &version.version_id)
            })?
            .ok_or_else(|| {
                MemoryError::SerializationError("typed tool-call message disappeared".into())
            })?;
        assert_eq!(
            serde_json::to_value(&message)?,
            serde_json::to_value(loaded)?
        );
        let (whole_array_copies,raw_large_copies):(i64,i64)=database.read_blocking(None,|connection|connection.query_row(
            "SELECT (SELECT count(*) FROM echo_agent_content_blob WHERE payload=?1),(SELECT count(*) FROM echo_agent_content_blob WHERE codec=?2 AND payload=?3)",
            params![calls_array,CODEC_TEXT,large.as_bytes()],|row|Ok((row.get(0)?,row.get(1)?))
        ).map_err(|error|memory_io_error("check single physical argument body",error).into()))?;
        assert_eq!(whole_array_copies, 0);
        assert_eq!(raw_large_copies, 1);
        let valid:Option<Vec<u8>>=database.read_blocking(None,|connection|connection.query_row(
            "SELECT arguments_canonical_sha256 FROM echo_agent_message_tool_call WHERE version_id=?1 AND position=0",[&version.version_id],|row|row.get(0)
        ).map_err(|error|memory_io_error("read valid logical argument digest",error).into()))?;
        let expected = tool_arguments_digest(
            r#"{"nested":[null,false,"中文🚀"],"big":18446744073709551615}"#,
        )?;
        assert_eq!(
            valid.as_deref(),
            expected.as_ref().map(|digest| digest.as_slice())
        );
        assert!(
            valid.is_some(),
            "valid large integer arguments require their actual logical digest"
        );
        let invalid:Option<Vec<u8>>=database.read_blocking(None,|connection|connection.query_row(
            "SELECT arguments_canonical_sha256 FROM echo_agent_message_tool_call WHERE version_id=?1 AND position=1",[&version.version_id],|row|row.get(0)
        ).map_err(|error|memory_io_error("read invalid-JSON proof absence",error).into()))?;
        assert!(
            invalid.is_none(),
            "invalid original JSON must not acquire a fabricated approval digest"
        );
        let stored = crate::memory::conversation::project_message("typed-calls", &message)?;
        let reference = database.transaction_blocking(None, |connection| {
            super::super::transcript::store_transcript_message_ref(connection, &stored)
        })?;
        assert!(
            serde_json::to_value(&reference)?
                .get("calls_id")
                .is_some_and(serde_json::Value::is_null)
        );
        let restored = database.read_blocking(None, |connection| {
            super::super::transcript::load_transcript_message_ref(connection, reference)
        })?;
        let restored = crate::memory::conversation::restore_message(&restored)?;
        assert_eq!(
            serde_json::to_value(restored)?,
            serde_json::to_value(message)?
        );
        for presence in [None, Some(Vec::new())] {
            let mut message = Message::assistant("presence".into());
            message.tool_calls = presence;
            let version = database.transaction_blocking(None, |connection| {
                store_message(connection, &message, "test")
            })?;
            let restored = database
                .read_blocking(None, |connection| {
                    load_message(connection, &version.version_id)
                })?
                .ok_or_else(|| {
                    MemoryError::SerializationError("presence message disappeared".into())
                })?;
            assert_eq!(
                serde_json::to_value(restored)?,
                serde_json::to_value(message)?
            );
        }
        Ok(())
    }

    #[test]
    fn parts_share_scalar_bodies_and_keep_small_text_readable_beside_damaged_large_attachments()
    -> Result<()> {
        let database = database()?;
        let body = format!("data:image/png;base64,{}", "A".repeat(5 * 1024 * 1024));
        let mut message = Message::user("unused".into());
        message.content = MessageContent::Parts(vec![
            ContentPart::Text {
                text: "小段文字🚀".into(),
            },
            ContentPart::ImageUrl {
                image_url: ImageUrl {
                    url: body.clone(),
                    detail: Some("auto".into()),
                },
            },
            ContentPart::File {
                name: "附件.bin".into(),
                content: body.clone(),
            },
            ContentPart::ResourceLink {
                resource: Box::new(LinkedResource {
                    annotations: Some(serde_json::json!({"audience": ["user"]})),
                    description: Some("资源说明".into()),
                    mime_type: None,
                    name: "原资源".into(),
                    size: Some(i64::MAX),
                    title: Some(String::new()),
                    uri: "opaque:resource/😀".into(),
                    meta: Some(serde_json::json!({"opaque": body, "counter": u64::MAX})),
                }),
            },
            ContentPart::Text {
                text: String::new(),
            },
        ]);
        let mut row = crate::memory::conversation::project_message("parts", &message)?;
        let mut metadata: serde_json::Value = serde_json::from_str(
            row.attachments_json
                .as_deref()
                .ok_or_else(|| MemoryError::NotFound("projected Parts metadata".into()))?,
        )?;
        metadata
            .as_object_mut()
            .ok_or_else(|| MemoryError::SerializationError("metadata is not an object".into()))?
            .insert(
                "attachments".into(),
                serde_json::json!([{"name": "image", "url": body}]),
            );
        row.attachments_json = Some(serde_json::to_string(&metadata)?);
        let reference = database.transaction_blocking(None, |connection| {
            super::super::transcript::store_transcript_message_ref(connection, &row)
        })?;
        let stored_shape = serde_json::to_value(&reference)?;
        let content_id = stored_shape
            .get("content_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| MemoryError::NotFound("Parts content manifest".into()))?;
        let envelope_id = stored_shape
            .get("envelope_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| MemoryError::NotFound("Parts metadata envelope".into()))?;
        let version_id = stored_shape
            .get("native_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| MemoryError::NotFound("Parts version".into()))?;
        let (codec, manifest) = database
            .read_blocking(None, |connection| get_content(connection, content_id))?
            .ok_or_else(|| MemoryError::NotFound("Parts manifest".into()))?;
        assert_eq!(codec, CODEC_MESSAGE_CONTENT);
        assert!(manifest.len() < CONTENT_HASH_WINDOW_BYTES);
        assert_eq!(
            database.read_blocking(None, |connection| {
                super::super::transcript::message_parts_search_text(connection, content_id)
            })?,
            message.content.as_text(),
            "explicit search preserves the original ordered Text/ResourceLink concatenation"
        );
        let copies: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT count(*) FROM echo_agent_content_blob WHERE byte_length>65536",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| memory_io_error("count large Parts bodies", error).into())
        })?;
        assert_eq!(
            copies, 1,
            "canonical Parts, UI attachments and projection must share one large scalar body"
        );
        let restored = database.read_blocking(None, |connection| {
            super::super::transcript::load_transcript_message_ref(connection, reference.clone())
        })?;
        assert_eq!(restored.content, row.content);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                restored
                    .attachments_json
                    .as_deref()
                    .ok_or_else(|| MemoryError::NotFound("restored metadata".into()))?
            )?,
            metadata
        );
        assert_eq!(
            serde_json::to_value(crate::memory::conversation::restore_message(&restored)?)?,
            serde_json::to_value(&message)?
        );
        let (small_id, large_id): (String, String) = database.read_blocking(None, |connection| {
            connection.query_row(
                "SELECT (SELECT value_content_id FROM echo_agent_metadata_node WHERE root_content_id=?1 AND path='/content/0/text'),(SELECT value_content_id FROM echo_agent_metadata_node WHERE root_content_id=?1 AND path='/content/1/image_url/url')",
                [envelope_id], |row| Ok((row.get(0)?, row.get(1)?)),
            ).map_err(|error| memory_io_error("read original Parts scalar identities", error).into())
        })?;
        // A distinct message must not share the pure Projection("") index root.
        let mut peer = message.clone();
        if let MessageContent::Parts(parts) = &mut peer.content {
            parts[0] = ContentPart::Text {
                text: "另一段文字".into(),
            };
        }
        let peer_row = crate::memory::conversation::project_message("parts", &peer)?;
        let peer_ref = database.transaction_blocking(None, |connection| {
            super::super::transcript::store_transcript_message_ref(connection, &peer_row)
        })?;
        assert_ne!(
            serde_json::to_value(peer_ref)?.get("envelope_id"),
            stored_shape.get("envelope_id")
        );
        // An explicit UI projection override, including None, remains exact.
        for content in [None, Some(String::new()), Some("覆盖展示".into())] {
            let mut overridden = row.clone();
            overridden.content = content.clone();
            let reference = database.transaction_blocking(None, |connection| {
                super::super::transcript::store_transcript_message_ref(connection, &overridden)
            })?;
            let restored = database.read_blocking(None, |connection| {
                super::super::transcript::load_transcript_message_ref(connection, reference)
            })?;
            assert_eq!(restored.content, content);
        }
        database.transaction_blocking(None, |connection| {
            connection.execute("UPDATE echo_agent_content_blob SET payload=zeroblob(byte_length) WHERE content_id=?1", [&large_id]).map_err(|error| memory_io_error("damage original large Parts body", error))?; Ok(())
        })?;
        let (_, small) = database
            .read_blocking(None, |connection| get_content(connection, &small_id))?
            .ok_or_else(|| MemoryError::NotFound("small Parts text".into()))?;
        assert_eq!(small, "小段文字🚀".as_bytes());
        assert!(
            database
                .read_blocking(None, |connection| load_message(connection, version_id))
                .is_err()
        );
        assert!(
            database
                .read_blocking(None, |connection| {
                    super::super::transcript::load_transcript_message_ref(connection, reference)
                })
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn identical_content_is_stored_once() -> Result<()> {
        let database = database()?;
        let first = database.read_blocking(None, |connection| put_text(connection, "same text"))?;
        let second =
            database.read_blocking(None, |connection| put_text(connection, "same text"))?;
        assert_eq!(first, second);
        let count: i64 = database.read_blocking(None, |connection| {
            let count = connection
                .query_row("SELECT COUNT(*) FROM echo_agent_content_blob", [], |row| {
                    row.get(0)
                })
                .map_err(|error| memory_io_error("count failed", error))?;
            Ok(count)
        })?;
        assert_eq!(count, 1);
        Ok(())
    }

    #[test]
    fn canonical_publication_digest_is_verified_on_body_read() -> Result<()> {
        let database = database()?;
        let mut message = Message::assistant("candidate".into());
        message.assistant_blocks = Some(vec![block(u64::MAX, "原文🙂")]);
        message.approved_assistant_blocks = Some(Vec::new());
        let version = database.transaction_blocking(None, |connection| {
            store_message(connection, &message, "time")
        })?;
        let loaded = database.read_blocking(None, |connection| {
            load_message(connection, &version.version_id)
        })?;
        assert_eq!(
            serde_json::to_value(loaded)?,
            serde_json::to_value(Some(message))?
        );
        database.transaction_blocking(None, |connection| {
            connection
                .execute(
                    "UPDATE echo_agent_output_delta SET canonical_publication_digest=zeroblob(32)",
                    [],
                )
                .map_err(|e| memory_io_error("corrupt canonical digest fixture", e))?;
            Ok(())
        })?;
        assert!(
            database
                .read_blocking(None, |connection| load_message(
                    connection,
                    &version.version_id
                ))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn raw_and_approved_share_delta_rows() -> Result<()> {
        let database = database()?;
        let blocks = vec![block(0, "hello"), block(1, "world")];
        let message = Message {
            role: Role::Assistant,
            content: MessageContent::Text("helloworld".to_string()),
            assistant_blocks: Some(blocks.clone()),
            approved_assistant_blocks: Some(blocks),
            ..Message::default()
        };

        let version = database.read_blocking(None, |connection| {
            store_message(connection, &message, "2026-11-12")
        })?;

        let deltas: i64 = database.read_blocking(None, |connection| {
            let deltas = connection
                .query_row("SELECT COUNT(*) FROM echo_agent_output_delta", [], |row| {
                    row.get(0)
                })
                .map_err(|error| memory_io_error("count failed", error))?;
            Ok(deltas)
        })?;
        assert_eq!(deltas, 2, "approved view must reference, not copy, deltas");

        let refs: i64 = database.read_blocking(None, |connection| {
            let refs = connection
                .query_row(
                    "SELECT COUNT(*) FROM echo_agent_message_block_ref",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| memory_io_error("count failed", error))?;
            Ok(refs)
        })?;
        assert_eq!(refs, 4, "both views keep their ordered references");

        let loaded = database
            .read_blocking(None, |connection| {
                load_message(connection, &version.version_id)
            })?
            .ok_or_else(|| MemoryError::SerializationError("version missing".to_string()))?;
        assert_eq!(
            loaded.assistant_blocks.as_deref(),
            message.assistant_blocks.as_deref()
        );
        assert_eq!(
            loaded.approved_assistant_blocks.as_deref(),
            message.approved_assistant_blocks.as_deref()
        );
        Ok(())
    }

    #[test]
    fn absent_and_empty_projections_stay_distinct() -> Result<()> {
        let database = database()?;
        let absent = Message {
            role: Role::Assistant,
            content: MessageContent::Text("x".to_string()),
            assistant_blocks: None,
            approved_assistant_blocks: None,
            ..Message::default()
        };
        let empty = Message {
            role: Role::Assistant,
            content: MessageContent::Text("x".to_string()),
            assistant_blocks: None,
            approved_assistant_blocks: Some(Vec::new()),
            ..Message::default()
        };

        let absent_version =
            database.read_blocking(None, |connection| store_message(connection, &absent, "t"))?;
        let empty_version =
            database.read_blocking(None, |connection| store_message(connection, &empty, "t"))?;
        assert_ne!(absent_version.version_id, empty_version.version_id);

        let loaded_absent = database
            .read_blocking(None, |connection| {
                load_message(connection, &absent_version.version_id)
            })?
            .ok_or_else(|| MemoryError::SerializationError("absent version missing".to_string()))?;
        let loaded_empty = database
            .read_blocking(None, |connection| {
                load_message(connection, &empty_version.version_id)
            })?
            .ok_or_else(|| MemoryError::SerializationError("empty version missing".to_string()))?;
        assert!(loaded_absent.approved_assistant_blocks.is_none());
        assert_eq!(
            loaded_empty
                .approved_assistant_blocks
                .as_deref()
                .map(<[echo_core::agent::AssistantMessageBlock]>::len),
            Some(0)
        );
        Ok(())
    }

    #[test]
    fn empty_text_content_is_not_conflated_with_absent_content() -> Result<()> {
        let database = database()?;
        let text_empty = Message {
            role: Role::User,
            content: MessageContent::Text(String::new()),
            ..Message::default()
        };
        let empty = Message {
            role: Role::User,
            content: MessageContent::Empty,
            ..Message::default()
        };
        let text_version = database.read_blocking(None, |connection| {
            store_message(connection, &text_empty, "t")
        })?;
        let empty_version =
            database.read_blocking(None, |connection| store_message(connection, &empty, "t"))?;
        assert_ne!(text_version.version_id, empty_version.version_id);

        let loaded = database
            .read_blocking(None, |connection| {
                load_message(connection, &text_version.version_id)
            })?
            .ok_or_else(|| MemoryError::SerializationError("text version missing".to_string()))?;
        assert!(matches!(loaded.content, MessageContent::Text(ref text) if text.is_empty()));
        Ok(())
    }

    #[test]
    fn unsigned_sequence_round_trips_at_the_extremes() -> Result<()> {
        for value in [0u64, 9_007_199_254_740_993, i64::MAX as u64, u64::MAX] {
            let encoded = encode_sequence(value);
            assert_eq!(decode_sequence(&encoded)?, value);
        }
        assert!(encode_sequence(9_007_199_254_740_993) > encode_sequence(9_007_199_254_740_992));
        assert!(encode_sequence(u64::MAX) > encode_sequence(i64::MAX as u64));
        Ok(())
    }

    #[test]
    fn block_reference_into_an_absent_view_is_rejected() -> Result<()> {
        let database = database()?;
        let message = Message {
            role: Role::Assistant,
            content: MessageContent::Text("x".to_string()),
            assistant_blocks: None,
            approved_assistant_blocks: Some(vec![block(0, "x")]),
            ..Message::default()
        };
        let version =
            database.read_blocking(None, |connection| store_message(connection, &message, "t"))?;

        let outcome = database.transaction_blocking(None, |transaction| {
            let delta_id: String = transaction
                .query_row("SELECT delta_id FROM echo_agent_output_delta LIMIT 1", [], |row| {
                    row.get(0)
                })
                .map_err(|error| memory_io_error("delta lookup failed", error))?;
            transaction
                .execute(
                    "INSERT INTO echo_agent_message_block_ref (version_id, view_kind, position, delta_id)
                     VALUES (?1, 'raw', 0, ?2)",
                    params![version.version_id, delta_id],
                )
                .map_err(|error| memory_io_error("unexpected insert", error))?;
            Ok(())
        });
        assert!(
            outcome.is_err(),
            "the presence trigger must reject a ref into an absent view"
        );
        Ok(())
    }
}
