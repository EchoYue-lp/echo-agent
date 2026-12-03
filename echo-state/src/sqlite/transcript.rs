//! Logical metadata references shared by canonical and pending messages.

use super::{
    CODEC_JSON, CODEC_MESSAGE_CONTENT, CODEC_TEXT, get_content, load_message, put_json, put_text,
    store_message,
};
use crate::memory::conversation::{project_message, restore_message};
use crate::util::memory_io_error;
use echo_core::error::{MemoryError, Result};
use echo_core::llm::types::{ContentPart, LinkedResource, Message, MessageContent};
use echo_core::memory::conversation::StoredMessage;
use rusqlite::{Connection, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub(crate) const ENVELOPE_CODEC: &str = "json/native-metadata-references-v2";
const NATIVE_FIELDS: &[&str] = &[
    "content",
    "reasoning_content",
    "execution_status",
    "approved_assistant_blocks",
    "reasoning_blocks",
    "assistant_blocks",
    "name",
    "tool_call_id",
    "tool_result_is_error",
    "provider_response",
];

/// Immutable logical references; the caller owns their database transaction.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqliteTranscriptMessageRef {
    id: Option<i64>,
    conversation_id: String,
    role: String,
    created_at: String,
    content_id: Option<String>,
    attachments_id: Option<String>,
    calls_id: Option<String>,
    result_id: Option<String>,
    native_id: Option<String>,
    envelope_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
enum JsonReference {
    Projection(String),
    Native(String),
    Content(String),
    Text(String),
    Object(BTreeMap<String, JsonReference>),
    Array(Vec<JsonReference>),
}

fn malformed(message: impl Into<String>) -> echo_core::error::ReactError {
    MemoryError::SerializationError(message.into()).into()
}

fn projection_value(message: &Message, conversation_id: &str) -> Result<Value> {
    let projected = project_message(conversation_id, message)?;
    serde_json::from_str(
        projected
            .attachments_json
            .as_deref()
            .ok_or_else(|| malformed("native projection has no metadata"))?,
    )
    .map_err(Into::into)
}

fn native_fields(message: &Message) -> Result<Value> {
    let mut value = serde_json::to_value(message)?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| malformed("native message is not an object"))?;
    object.retain(|key, _| NATIVE_FIELDS.contains(&key.as_str()));
    object.insert("content".into(), serde_json::to_value(&message.content)?);
    for key in NATIVE_FIELDS {
        object.entry((*key).to_string()).or_insert(Value::Null);
    }
    Ok(value)
}

fn child_pointer(parent: &str, key: &str) -> String {
    format!("{parent}/{}", key.replace('~', "~0").replace('/', "~1"))
}

fn encode_reference(
    connection: &Connection,
    value: &Value,
    projection: Option<&Value>,
    native: Option<&Value>,
    path: &str,
) -> Result<JsonReference> {
    if projection == Some(value) {
        return Ok(JsonReference::Projection(path.to_string()));
    }
    if native == Some(value) {
        return Ok(JsonReference::Native(path.to_string()));
    }
    match value {
        Value::Object(object) => {
            let mut references = BTreeMap::new();
            for (key, value) in object {
                references.insert(
                    key.clone(),
                    encode_reference(
                        connection,
                        value,
                        projection.and_then(|v| v.get(key)),
                        native.and_then(|v| v.get(key)),
                        &child_pointer(path, key),
                    )?,
                );
            }
            Ok(JsonReference::Object(references))
        }
        Value::Array(items) => {
            let mut references = Vec::with_capacity(items.len());
            for (index, value) in items.iter().enumerate() {
                references.push(encode_reference(
                    connection,
                    value,
                    projection.and_then(|v| v.get(index)),
                    native.and_then(|v| v.get(index)),
                    &child_pointer(path, &index.to_string()),
                )?);
            }
            Ok(JsonReference::Array(references))
        }
        Value::String(text) => Ok(JsonReference::Text(put_text(connection, text)?)),
        _ => Ok(JsonReference::Content(put_json(
            connection, CODEC_JSON, value,
        )?)),
    }
}

fn decode_reference(
    connection: &Connection,
    reference: JsonReference,
    projection: &Value,
    native: &Value,
) -> Result<Value> {
    match reference {
        JsonReference::Projection(path) => projection
            .pointer(&path)
            .cloned()
            .ok_or_else(|| malformed("missing native projection value")),
        JsonReference::Native(path) => native
            .pointer(&path)
            .cloned()
            .ok_or_else(|| malformed("missing native field value")),
        JsonReference::Content(id) => {
            let bytes = read_checked_content(connection, &id, CODEC_JSON)?;
            serde_json::from_slice(&bytes).map_err(Into::into)
        }
        JsonReference::Text(id) => {
            let bytes = read_checked_content(connection, &id, CODEC_TEXT)?;
            Ok(Value::String(
                String::from_utf8(bytes).map_err(|e| malformed(e.to_string()))?,
            ))
        }
        JsonReference::Object(references) => {
            let mut object = serde_json::Map::new();
            for (key, value) in references {
                object.insert(
                    key,
                    decode_reference(connection, value, projection, native)?,
                );
            }
            Ok(Value::Object(object))
        }
        JsonReference::Array(references) => references
            .into_iter()
            .map(|value| decode_reference(connection, value, projection, native))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
    }
}

/// Canonical Parts use the same scalar references as metadata extensions. A
/// large image/file/resource body is written once, rather than both inside an
/// aggregate JSON body and as an independently readable attachment value.
pub(super) fn store_message_content_parts(
    connection: &Connection,
    parts: &[ContentPart],
) -> Result<String> {
    let value = serde_json::to_value(parts)?;
    let reference = encode_reference(connection, &value, None, None, "")?;
    put_json(connection, CODEC_MESSAGE_CONTENT, &reference)
}

pub(super) fn load_message_content_parts(
    connection: &Connection,
    payload: &[u8],
) -> Result<MessageContent> {
    let reference: JsonReference = serde_json::from_slice(payload)?;
    if !matches!(&reference, JsonReference::Array(_)) {
        return Err(malformed("canonical Parts manifest is not an array"));
    }
    let value = decode_reference(connection, reference, &Value::Null, &Value::Null)?;
    let parts = serde_json::from_value(value)?;
    Ok(MessageContent::Parts(parts))
}

/// Explicit search uses the original `MessageContent::as_text` concatenation.
/// Image/File references remain unread; only Text and ResourceLink contribute
/// to the searchable value. This is computed from current refs, not persisted
/// as a second large projection or used as native publication approval.
pub(crate) fn message_parts_search_text(
    connection: &Connection,
    content_id: &str,
) -> Result<Option<String>> {
    let bytes = read_checked_content(connection, content_id, CODEC_MESSAGE_CONTENT)?;
    let reference: JsonReference = serde_json::from_slice(&bytes)?;
    let JsonReference::Array(parts) = reference else {
        return Err(malformed("search Parts manifest is not an array"));
    };
    let mut texts = Vec::new();
    for part in parts {
        let JsonReference::Object(mut fields) = part else {
            return Err(malformed("search Parts element is not an object"));
        };
        let kind = fields
            .remove("type")
            .ok_or_else(|| malformed("search Parts element has no type"))?;
        let kind = decode_reference(connection, kind, &Value::Null, &Value::Null)?;
        match kind.as_str() {
            Some("text") => {
                let text = fields
                    .remove("text")
                    .ok_or_else(|| malformed("search Text part has no text field"))?;
                let text = decode_reference(connection, text, &Value::Null, &Value::Null)?;
                let text = text
                    .as_str()
                    .ok_or_else(|| malformed("search Text part has a non-string text field"))?;
                texts.push(text.to_string());
            }
            Some("resource_link") => {
                let resource = fields
                    .remove("resource")
                    .ok_or_else(|| malformed("search ResourceLink has no resource field"))?;
                let value = decode_reference(connection, resource, &Value::Null, &Value::Null)?;
                let resource: LinkedResource = serde_json::from_value(value)?;
                texts.push(resource.model_text());
            }
            Some("image_url" | "file") => {}
            _ => return Err(malformed("search Parts element has an invalid type")),
        }
    }
    Ok((!texts.is_empty()).then(|| texts.join("")))
}

fn store_envelope(
    connection: &Connection,
    message: &Message,
    conversation_id: &str,
    original: &Value,
) -> Result<String> {
    let projection = projection_value(message, conversation_id)?;
    let reference = if let MessageContent::Parts(parts) = &message.content {
        // Pure Projection("") envelopes are shared by many different messages.
        // Bind this Parts envelope to its real scalar references, then let the
        // existing metadata index expose /content without another body copy.
        let object = original
            .as_object()
            .ok_or_else(|| malformed("native metadata root is not an object"))?;
        let native = native_fields(message)?;
        let mut references = BTreeMap::new();
        for (key, value) in object {
            let path = child_pointer("", key);
            let reference = if key == "content" {
                let parts_value = serde_json::to_value(parts)?;
                if *value != parts_value {
                    return Err(malformed("native Parts differ from original metadata"));
                }
                encode_reference(connection, value, None, None, &path)?
            } else {
                encode_reference(
                    connection,
                    value,
                    projection.get(key),
                    native.get(key),
                    &path,
                )?
            };
            references.insert(key.clone(), reference);
        }
        if !references.contains_key("content") {
            return Err(malformed("native Parts metadata has no content field"));
        }
        JsonReference::Object(references)
    } else if *original == projection {
        JsonReference::Projection(String::new())
    } else {
        encode_reference(
            connection,
            original,
            Some(&projection),
            Some(&native_fields(message)?),
            "",
        )?
    };
    let id = put_json(connection, ENVELOPE_CODEC, &reference)?;
    store_metadata_index(connection, &id, &reference)?;
    Ok(id)
}

fn restore_envelope(
    connection: &Connection,
    message: &Message,
    conversation_id: &str,
    id: &str,
) -> Result<String> {
    let bytes = read_checked_content(connection, id, ENVELOPE_CODEC)?;
    let reference: JsonReference = serde_json::from_slice(&bytes)?;
    let projection = projection_value(message, conversation_id)?;
    let value = match reference {
        JsonReference::Projection(path) if path.is_empty() => projection,
        other => decode_reference(connection, other, &projection, &native_fields(message)?)?,
    };
    serde_json::to_string(&value).map_err(Into::into)
}

pub(crate) fn read_checked_content(
    connection: &Connection,
    id: &str,
    expected_codec: &str,
) -> Result<Vec<u8>> {
    let (codec, bytes) = get_content(connection, id)?
        .ok_or_else(|| malformed(format!("metadata content {id} is missing")))?;
    if codec != expected_codec {
        return Err(malformed("metadata content codec mismatch"));
    }

    Ok(bytes)
}

pub(crate) fn metadata_node_key(path: &str) -> [u8; 32] {
    Sha256::digest(path.as_bytes()).into()
}

fn insert_metadata_node(
    connection: &Connection,
    root: &str,
    path: &str,
    parent: Option<&str>,
    position: usize,
    name: Option<&str>,
    node: &JsonReference,
) -> Result<()> {
    let key = metadata_node_key(path);
    let parent_key = parent.map(metadata_node_key);
    let position = i64::try_from(position).map_err(|e| malformed(e.to_string()))?;
    let (kind, count, value, pointer) = match node {
        JsonReference::Object(children) => ("object", Some(children.len()), None, None),
        JsonReference::Array(children) => ("array", Some(children.len()), None, None),
        JsonReference::Content(id) => ("json", None, Some(id.as_str()), None),
        JsonReference::Text(id) => ("text", None, Some(id.as_str()), None),
        JsonReference::Native(path) => ("native", None, None, Some(path.as_str())),
        JsonReference::Projection(path) => ("projection", None, None, Some(path.as_str())),
    };
    let count = count
        .map(i64::try_from)
        .transpose()
        .map_err(|e| malformed(e.to_string()))?;
    connection.execute("INSERT INTO echo_agent_metadata_node(root_content_id,node_key,path,parent_key,position,item_name,node_kind,child_count,value_content_id,logical_pointer) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![root,&key[..],path,parent_key.as_ref().map(|key|&key[..]),position,name,kind,count,value,pointer])
        .map_err(|e|memory_io_error("insert metadata node",e))?;
    match node {
        JsonReference::Object(children) => {
            for (position, (name, child)) in children.iter().enumerate() {
                insert_metadata_node(
                    connection,
                    root,
                    &child_pointer(path, name),
                    Some(path),
                    position,
                    Some(name),
                    child,
                )?;
            }
        }
        JsonReference::Array(children) => {
            for (position, child) in children.iter().enumerate() {
                insert_metadata_node(
                    connection,
                    root,
                    &child_pointer(path, &position.to_string()),
                    Some(path),
                    position,
                    None,
                    child,
                )?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn store_metadata_index(
    connection: &Connection,
    root: &str,
    reference: &JsonReference,
) -> Result<()> {
    use rusqlite::OptionalExtension;
    let root_key = metadata_node_key("");
    let mut extensions = BTreeMap::new();
    match reference {
        JsonReference::Projection(path) if path.is_empty() => {}
        JsonReference::Object(values) => {
            for (key, value) in values {
                if matches!(value,JsonReference::Projection(pointer) if pointer==&child_pointer("",key))
                {
                    continue;
                }
                extensions.insert(key.clone(), value);
            }
        }
        _ => {
            return Err(malformed(
                "native metadata root is not a projection or object",
            ));
        }
    }
    let count = i64::try_from(extensions.len()).map_err(|e| malformed(e.to_string()))?;
    let existing:Option<(String,Option<i64>)>=connection.query_row("SELECT node_kind,child_count FROM echo_agent_metadata_node WHERE root_content_id=?1 AND node_key=?2",params![root,&root_key[..]],|row|Ok((row.get(0)?,row.get(1)?))).optional().map_err(|e|memory_io_error("inspect metadata index root",e))?;
    if let Some((kind, stored_count)) = existing {
        if kind != "object" || stored_count != Some(count) {
            return Err(malformed("metadata index root disagrees with its envelope"));
        }
        return Ok(());
    }
    connection.execute("INSERT INTO echo_agent_metadata_node(root_content_id,node_key,path,parent_key,position,item_name,node_kind,child_count,value_content_id,logical_pointer) VALUES(?1,?2,'',NULL,0,NULL,'object',?3,NULL,NULL)",params![root,&root_key[..],count]).map_err(|e|memory_io_error("insert metadata index root",e))?;
    for (position, (name, child)) in extensions.into_iter().enumerate() {
        insert_metadata_node(
            connection,
            root,
            &child_pointer("", &name),
            Some(""),
            position,
            Some(&name),
            child,
        )?;
    }
    Ok(())
}

fn optional_text(connection: &Connection, value: Option<&str>) -> Result<Option<String>> {
    value.map(|value| put_text(connection, value)).transpose()
}

/// Normalize a message without publishing a canonical transcript row.
pub fn store_transcript_message_ref(
    connection: &Connection,
    message: &StoredMessage,
) -> Result<SqliteTranscriptMessageRef> {
    // Native content may have a large reconstructable projection; defer writing
    // it until the canonical shape is known so Parts do not copy their bodies.
    let content_id;
    let mut calls_id = None;
    let result_id = optional_text(connection, message.tool_result_json.as_deref())?;
    let mut native_id = None;
    let mut envelope_id = None;
    let parsed = message
        .attachments_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let native = parsed
        .as_ref()
        .and_then(|value| value.get("_echo_message_version"))
        .and_then(Value::as_u64)
        == Some(1);
    let attachments_id = if native {
        let restored = restore_message(message)?;
        let stored = store_message(connection, &restored, &message.created_at)?;
        let shared_content = match &restored.content {
            MessageContent::Text(text) => message.content.as_deref() == Some(text),
            MessageContent::Parts(_) => message.content == restored.text_content(),
            MessageContent::Empty => false,
        };
        if shared_content {
            content_id = connection
                .query_row(
                    "SELECT content_id FROM echo_agent_message_version WHERE version_id=?1",
                    params![stored.version_id],
                    |row| row.get(0),
                )
                .map_err(|error| memory_io_error("native text reference failed", error))?;
        } else {
            content_id = optional_text(connection, message.content.as_deref())?;
        }
        native_id = Some(stored.version_id);
        envelope_id = Some(store_envelope(
            connection,
            &restored,
            &message.conversation_id,
            parsed
                .as_ref()
                .ok_or_else(|| malformed("missing native metadata"))?,
        )?);

        None
    } else {
        // UI-only/untyped rows have no native message version: this remains a
        // single original text field, not a second canonical tool-call body.
        calls_id = optional_text(connection, message.tool_calls_json.as_deref())?;
        content_id = optional_text(connection, message.content.as_deref())?;
        optional_text(connection, message.attachments_json.as_deref())?
    };
    Ok(SqliteTranscriptMessageRef {
        id: message.id,
        conversation_id: message.conversation_id.clone(),
        role: message.role.clone(),
        created_at: message.created_at.clone(),
        content_id,
        attachments_id,
        calls_id,
        result_id,
        native_id,
        envelope_id,
    })
}

fn text(connection: &Connection, id: Option<String>) -> Result<Option<String>> {
    id.map(|id| {
        let (codec, payload) = get_content(connection, &id)?
            .ok_or_else(|| malformed(format!("missing transcript content {id}")))?;
        if codec != CODEC_TEXT {
            return Err(malformed("unexpected transcript text codec"));
        }
        String::from_utf8(payload).map_err(|error| malformed(error.to_string()))
    })
    .transpose()
}

/// Rebuild the current logical message; JSON container spelling is canonicalized.
pub fn load_transcript_message_ref(
    connection: &Connection,
    reference: SqliteTranscriptMessageRef,
) -> Result<StoredMessage> {
    let content_from_native = reference
        .content_id
        .as_deref()
        .map(|id| {
            connection
                .query_row(
                    "SELECT codec FROM echo_agent_content_blob WHERE content_id=?1",
                    [id],
                    |row| row.get::<_, String>(0),
                )
                .map(|codec| codec == CODEC_MESSAGE_CONTENT)
                .map_err(|error| memory_io_error("read transcript content shape", error))
        })
        .transpose()?
        .unwrap_or(false);
    let native_content_projection = content_from_native
        .then(|| reference.content_id.clone())
        .flatten();
    let mut message = StoredMessage {
        id: reference.id,
        conversation_id: reference.conversation_id,
        role: reference.role,
        created_at: reference.created_at,
        content: if content_from_native {
            None
        } else {
            text(connection, reference.content_id)?
        },
        attachments_json: text(connection, reference.attachments_id)?,
        tool_calls_json: text(connection, reference.calls_id)?,
        tool_result_json: text(connection, reference.result_id)?,
    };
    match (reference.native_id, reference.envelope_id) {
        (None, None) => {}
        (Some(version), Some(envelope)) => {
            let native = load_message(connection, &version)?
                .ok_or_else(|| malformed("missing canonical native version"))?;
            if content_from_native {
                let original_content_id: Option<String> = connection
                    .query_row(
                        "SELECT content_id FROM echo_agent_message_version WHERE version_id=?1",
                        [&version],
                        |row| row.get(0),
                    )
                    .map_err(|error| {
                        memory_io_error("verify native Parts projection owner", error)
                    })?;
                if original_content_id != native_content_projection {
                    return Err(malformed(
                        "transcript Parts projection belongs to another native version",
                    ));
                }
                if !matches!(&native.content, MessageContent::Parts(_)) {
                    return Err(malformed(
                        "transcript Parts projection has a different native shape",
                    ));
                }
                message.content = native.text_content();
            }
            message.tool_calls_json = native
                .tool_calls
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            message.attachments_json = Some(restore_envelope(
                connection,
                &native,
                &message.conversation_id,
                &envelope,
            )?);
        }
        _ => return Err(malformed("unpaired native/envelope references")),
    }
    if content_from_native && message.attachments_json.is_none() {
        return Err(malformed(
            "Parts projection requires a native metadata envelope",
        ));
    }
    Ok(message)
}

pub(crate) fn insert_message(
    connection: &Connection,
    message: &StoredMessage,
    ordinal: i64,
) -> Result<i64> {
    let reference = store_transcript_message_ref(connection, message)?;
    let legacy_metadata = if reference.native_id.is_none() {
        message
            .attachments_json
            .as_deref()
            .and_then(|value| serde_json::from_str::<Value>(value).ok())
    } else {
        None
    };
    let display_content_id = optional_text(
        connection,
        legacy_metadata
            .as_ref()
            .and_then(|meta| meta.get("display_content"))
            .and_then(Value::as_str),
    )?;
    let internal_display = legacy_metadata
        .as_ref()
        .and_then(|meta| meta.get("eko_visibility"))
        .and_then(Value::as_str)
        == Some("internal_agent");
    connection.execute("INSERT INTO echo_agent_message(id,conversation_id,role,content_id,attachments_content_id,tool_calls_content_id,tool_result_content_id,native_version_id,native_envelope_content_id,created_at,canonical_ordinal,display_content_id,internal_display) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",params![reference.id,reference.conversation_id,reference.role,reference.content_id,reference.attachments_id,reference.calls_id,reference.result_id,reference.native_id,reference.envelope_id,reference.created_at,ordinal,display_content_id,internal_display])
        .map_err(|error|memory_io_error("failed to insert canonical transcript message",error))?;
    Ok(connection.last_insert_rowid())
}

/// Columns: id, conversation_id, role, four content ids, created_at, native id, envelope id.
pub(crate) fn read_message(connection: &Connection, row: &Row<'_>) -> Result<StoredMessage> {
    let read = |index| {
        row.get::<_, Option<String>>(index)
            .map_err(|error| memory_io_error("failed to read canonical reference", error))
    };
    let reference = SqliteTranscriptMessageRef {
        id: Some(
            row.get(0)
                .map_err(|error| memory_io_error("message id failed", error))?,
        ),
        conversation_id: row
            .get(1)
            .map_err(|error| memory_io_error("conversation id failed", error))?,
        role: row
            .get(2)
            .map_err(|error| memory_io_error("message role failed", error))?,
        created_at: row
            .get(7)
            .map_err(|error| memory_io_error("message time failed", error))?,
        content_id: read(3)?,
        attachments_id: read(4)?,
        calls_id: read(5)?,
        result_id: read(6)?,
        native_id: read(8)?,
        envelope_id: read(9)?,
    };
    load_transcript_message_ref(connection, reference)
}
