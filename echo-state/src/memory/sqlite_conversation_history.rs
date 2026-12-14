//! Frozen, byte-bounded history reads under the existing SQLite owner.

use super::SqliteConversationStore;
use crate::sqlite::{CODEC_TEXT, decode_sequence, get_content};
use crate::util::memory_io_error;
use echo_core::error::{MemoryError, Result};
use echo_core::memory::*;
use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io;

#[path = "sqlite_conversation_metadata.rs"]
mod metadata;
#[cfg(test)]
pub(super) use metadata::CHILDREN_SQL as METADATA_CHILDREN_SQL;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    d: String,
    c: String,
    e: Option<u64>,
    g: String,
    h: Option<i64>,
    o: Option<i64>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Before {
    s: String,
    o: i64,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    s: String,
    m: i64,
    f: String,
    i: Option<String>,
    n: Option<String>,
    a: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentCursor {
    r: String,
    o: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartCursor {
    reference: String,
    position: i64,
}

struct PartHeaderRow {
    position: i64,
    delta: String,
    source: String,
    request: String,
    block: String,
    provider: Option<String>,
    native_source: Option<String>,
    source_coordinates: Option<String>,
    sequence: Vec<u8>,
    phase: String,
    text: String,
    reasoning: Option<String>,
    complete: bool,
    canonical_digest: Vec<u8>,
}

type PartContentOwnerRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);
type NativeMessageHeaderRow = (
    bool,
    bool,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
);

pub(super) const PART_HEADERS_SQL: &str = "SELECT r.position,d.delta_id,s.source_id,s.request_id,s.block_id,s.provider,s.native_source_content_id,d.sequence,d.phase,d.delta_content_id,d.reasoning_content_id,d.complete,d.canonical_publication_digest,s.native_source_coordinates_id FROM echo_agent_message_block_ref r JOIN echo_agent_output_delta d ON d.delta_id=r.delta_id JOIN echo_agent_model_output_source s ON s.source_id=d.source_id WHERE r.version_id=?1 AND r.view_kind=?2 AND r.position>?3 ORDER BY r.position LIMIT ?4";

pub(super) const TOOL_CALL_HEADERS_SQL: &str = "SELECT position,call_id,call_type,function_name,provider_source_content_id,provider_source_coordinates_id,arguments_content_id,arguments_canonical_sha256 FROM echo_agent_message_tool_call WHERE version_id=?1 AND position>?2 ORDER BY position LIMIT ?3";

fn part_header_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PartHeaderRow> {
    Ok(PartHeaderRow {
        position: row.get(0)?,
        delta: row.get(1)?,
        source: row.get(2)?,
        request: row.get(3)?,
        block: row.get(4)?,
        provider: row.get(5)?,
        native_source: row.get(6)?,
        sequence: row.get(7)?,
        phase: row.get(8)?,
        text: row.get(9)?,
        reasoning: row.get(10)?,
        complete: row.get(11)?,
        canonical_digest: row.get(12)?,
        source_coordinates: row.get(13)?,
    })
}

fn assistant_phase(value: &str) -> Result<echo_core::agent::AssistantPhase> {
    use echo_core::agent::AssistantPhase;
    match value {
        "reasoning" => Ok(AssistantPhase::Reasoning),
        "commentary" => Ok(AssistantPhase::Commentary),
        "partial_answer" => Ok(AssistantPhase::PartialAnswer),
        "final_answer" => Ok(AssistantPhase::FinalAnswer),
        "unknown" => Ok(AssistantPhase::Unknown),
        _ => Err(invalid("invalid native part phase")),
    }
}

fn part_header(
    connection: &Connection,
    snapshot: &str,
    message: &Header,
    kind: &str,
    part: PartHeaderRow,
    inline: usize,
) -> Result<StoreHistoryPartHeader> {
    if part.position < 0 || part.canonical_digest.len() != 32 {
        return Err(invalid("invalid native part header identity"));
    }
    let field = |name: &str| format!("part_{name}:{kind}:{}:{}", part.position, part.delta);
    let delta = physical_reference(connection, snapshot, message, &field("delta"), &part.text)?;
    let reasoning = part
        .reasoning
        .as_ref()
        .map(|id| physical_reference(connection, snapshot, message, &field("reasoning"), id))
        .transpose()?;
    let provider_source = json_field(
        connection,
        snapshot,
        message,
        &field("source"),
        part.native_source,
        crate::sqlite::CODEC_PROVIDER_SOURCE,
        inline.min(2048),
    )?;
    let provider_coordinates = json_field(
        connection,
        snapshot,
        message,
        &field("source_coordinates"),
        part.source_coordinates,
        crate::sqlite::CODEC_JSON,
        inline.min(2048),
    )?;
    Ok(StoreHistoryPartHeader {
        provider_coordinates,
        position: part.position.to_string(),
        source_id: part.source,
        request_id: part.request,
        block_id: part.block,
        provider: part.provider,
        provider_source,
        phase: assistant_phase(&part.phase)?,
        sequence: decode_sequence(&part.sequence)?.to_string(),
        complete: part.complete,
        reasoning_present: reasoning.is_some(),
        publication_digest: CanonicalBlockPublicationDigest {
            encoding: "assistant-block-canonical-v1".into(),
            algorithm: "sha256".into(),
            hex: part
                .canonical_digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
        },
        delta,
        reasoning,
    })
}
#[derive(Clone)]
struct Header {
    id: i64,
    ordinal: i64,
    role: String,
    created: String,
    content: Option<String>,
    attachments: Option<String>,
    calls: Option<String>,
    result: Option<String>,
    native: Option<String>,
    envelope: Option<String>,
    display_content: Option<String>,
}
fn invalid(message: impl Into<String>) -> echo_core::error::ReactError {
    MemoryError::SerializationError(message.into()).into()
}
fn token<T: Serialize>(kind: &str, value: &T) -> Result<String> {
    Ok(format!("{kind}:{}", serde_json::to_string(value)?))
}
fn parse<T: serde::de::DeserializeOwned>(kind: &str, value: &str) -> Result<T> {
    if value.len() > 32768 {
        return Err(invalid("history token exceeds its bound"));
    }
    serde_json::from_str(
        value
            .strip_prefix(&format!("{kind}:"))
            .ok_or_else(|| invalid("invalid history token kind"))?,
    )
    .map_err(Into::into)
}
fn digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}
fn read_snapshot<T>(
    connection: &Connection,
    operation: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let tx = Transaction::new_unchecked(connection, TransactionBehavior::Deferred)
        .map_err(|e| memory_io_error("begin history snapshot", e))?;
    let result = operation(&tx)?;
    tx.commit()
        .map_err(|e| memory_io_error("finish history snapshot", e))?;
    Ok(result)
}
fn source(connection: &Connection, db: &str, conversation: &str) -> Result<Snapshot> {
    let generation: String = connection
        .query_row(
            "SELECT history_generation FROM echo_agent_conversation WHERE conversation_id=?1",
            params![conversation],
            |r| r.get(0),
        )
        .map_err(|e| memory_io_error("history conversation is unavailable", e))?;
    let state = SqliteConversationStore::projection_state(connection, conversation)?;
    if state
        .as_ref()
        .is_some_and(|state| state.lifecycle != ConversationProjectionLifecycle::Live)
    {
        return Err(invalid("history conversation is retired"));
    }
    let point: Option<(i64, i64)> = connection.query_row(
        "SELECT id,canonical_ordinal FROM echo_agent_message WHERE conversation_id=?1 ORDER BY canonical_ordinal DESC LIMIT 1",
        params![conversation], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(|error| memory_io_error("read history head", error))?;
    let (head, ordinal) = point.map_or((None, None), |(id, ordinal)| (Some(id), Some(ordinal)));
    Ok(Snapshot {
        d: db.into(),
        c: conversation.into(),
        e: state.map(|state| state.epoch),
        g: generation,
        h: head,
        o: ordinal,
    })
}
fn validate(connection: &Connection, db: &str, conversation: &str, text: &str) -> Result<Snapshot> {
    let frozen: Snapshot = parse("hs2", text)?;
    let current = source(connection, db, conversation)?;
    if frozen.d != current.d
        || frozen.c != current.c
        || frozen.e != current.e
        || frozen.g != current.g
        || frozen.o > current.o
        || frozen.h.is_some() != frozen.o.is_some()
        || frozen.o.is_some_and(|ordinal| ordinal < 0)
    {
        return Err(invalid("history snapshot has been invalidated"));
    }
    if let (Some(head), Some(ordinal)) = (frozen.h, frozen.o) {
        let exists: bool = connection.query_row("SELECT EXISTS(SELECT 1 FROM echo_agent_message WHERE conversation_id=?1 AND id=?2 AND canonical_ordinal=?3)",params![conversation,head,ordinal],|r|r.get(0)).map_err(|e|memory_io_error("validate history head",e))?;
        if !exists {
            return Err(invalid("history snapshot head is missing"));
        }
    }
    Ok(frozen)
}
fn public_snapshot(snapshot: &Snapshot, text: String) -> Result<StoreHistorySnapshot> {
    let frozen_message_count = match snapshot.o {
        None => 0,
        Some(ordinal) => u64::try_from(ordinal)
            .map_err(|error| invalid(error.to_string()))?
            .checked_add(1)
            .ok_or_else(|| invalid("frozen history length overflow"))?,
    };
    Ok(StoreHistorySnapshot {
        snapshot_id: text,
        database_id: snapshot.d.clone(),
        conversation_id: snapshot.c.clone(),
        conversation_epoch: snapshot.e,
        transcript_generation: snapshot.g.clone(),
        frozen_head: snapshot.h.map(|id| id.to_string()),
        frozen_message_count: frozen_message_count.to_string(),
    })
}
fn header(row: &rusqlite::Row<'_>) -> rusqlite::Result<Header> {
    Ok(Header {
        id: row.get(0)?,
        ordinal: row.get(1)?,
        role: row.get(2)?,
        created: row.get(3)?,
        content: row.get(4)?,
        attachments: row.get(5)?,
        calls: row.get(6)?,
        result: row.get(7)?,
        native: row.get(8)?,
        envelope: row.get(9)?,
        display_content: row.get(10)?,
    })
}
const HEADER: &str = "id,canonical_ordinal,role,created_at,content_id,attachments_content_id,tool_calls_content_id,tool_result_content_id,native_version_id,native_envelope_content_id,display_content_id";
fn blob_header(connection: &Connection, id: &str) -> Result<BlobHeader> {
    let (codec, length, sha): (String, i64, Vec<u8>) = connection
        .query_row(
            "SELECT codec,byte_length,sha256 FROM echo_agent_content_blob WHERE content_id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| memory_io_error("read history content header", e))?;
    let length = u64::try_from(length).map_err(|e| invalid(e.to_string()))?;
    let sha = sha.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok((codec, length, sha))
}
type BlobHeader = (String, u64, String);

struct PageBlob {
    head: BlobHeader,
    payload: Option<Vec<u8>>,
}

struct PageContent(BTreeMap<String, PageBlob>);

impl PageContent {
    fn read(connection: &Connection, wanted: BTreeMap<&str, usize>) -> Result<Self> {
        let mut statement = connection
            .prepare_cached(
                "SELECT b.content_id,b.codec,b.byte_length,b.sha256,
                        CASE WHEN b.byte_length<=wanted.value AND b.codec<>?2 THEN b.payload END
                 FROM json_each(?1) wanted
                 CROSS JOIN echo_agent_content_blob b ON b.content_id=wanted.key",
            )
            .map_err(|error| memory_io_error("prepare history contents", error))?;
        let wanted = serde_json::to_string(&wanted)?;
        let mut rows = statement
            .query(params![wanted, crate::sqlite::CODEC_MESSAGE_CONTENT])
            .map_err(|error| memory_io_error("select history contents", error))?;
        let mut contents = BTreeMap::new();
        while let Some(row) = rows
            .next()
            .map_err(|error| memory_io_error("read history contents", error))?
        {
            let (id, codec, length, digest, payload): (String, String, i64, Vec<u8>, _) =
                (|| -> rusqlite::Result<_> {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })()
                .map_err(|error| memory_io_error("decode history contents", error))?;
            let length = u64::try_from(length).map_err(|error| invalid(error.to_string()))?;
            let sha = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            contents.insert(
                id,
                PageBlob {
                    head: (codec, length, sha),
                    payload,
                },
            );
        }
        Ok(Self(contents))
    }

    fn blob(&self, id: &str) -> Result<&PageBlob> {
        self.0
            .get(id)
            .ok_or_else(|| invalid("history content is missing"))
    }

    fn payload(&self, id: &str) -> Result<&[u8]> {
        let blob = self.blob(id)?;
        let payload = blob
            .payload
            .as_deref()
            .ok_or_else(|| invalid("inline history content is missing"))?;
        if u64::try_from(payload.len()).ok() != Some(blob.head.1)
            || format!("{:x}", Sha256::digest(payload)) != blob.head.2
        {
            return Err(invalid("history content length or SHA-256 mismatch"));
        }
        Ok(payload)
    }
}

trait HistoryContent {
    fn head(&self, id: &str) -> Result<Cow<'_, BlobHeader>>;
    fn payload(&self, id: &str) -> Result<Cow<'_, [u8]>>;
}

impl HistoryContent for PageContent {
    fn head(&self, id: &str) -> Result<Cow<'_, BlobHeader>> {
        Ok(Cow::Borrowed(&self.blob(id)?.head))
    }

    fn payload(&self, id: &str) -> Result<Cow<'_, [u8]>> {
        PageContent::payload(self, id).map(Cow::Borrowed)
    }
}

impl HistoryContent for Connection {
    fn head(&self, id: &str) -> Result<Cow<'_, BlobHeader>> {
        blob_header(self, id).map(Cow::Owned)
    }

    fn payload(&self, id: &str) -> Result<Cow<'_, [u8]>> {
        let (_, payload) =
            get_content(self, id)?.ok_or_else(|| invalid("inline history content is missing"))?;
        Ok(Cow::Owned(payload))
    }
}

fn want_content<'a>(wanted: &mut BTreeMap<&'a str, usize>, id: Option<&'a str>, limit: usize) {
    if let Some(id) = id {
        let maximum = wanted.entry(id).or_default();
        *maximum = (*maximum).max(limit);
    }
}

fn page_native_headers(
    connection: &Connection,
    rows: &[Header],
) -> Result<BTreeMap<String, NativeMessageHeaderRow>> {
    let versions: BTreeSet<_> = rows
        .iter()
        .filter_map(|row| row.native.as_deref())
        .collect();
    if versions.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut statement = connection
        .prepare_cached(
            "SELECT v.version_id,v.raw_blocks_present,v.approved_blocks_present,
                    v.execution_status_content_id,v.provider_response_content_id,
                    v.tool_calls_count,v.execution_coordinates_id,v.provider_response_coordinates_id
             FROM json_each(?1) wanted
             CROSS JOIN echo_agent_message_version v ON v.version_id=wanted.value",
        )
        .map_err(|error| memory_io_error("prepare native message headers", error))?;
    let rows = statement
        .query_map([serde_json::to_string(&versions)?], |row| {
            Ok((
                row.get(0)?,
                (
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ),
            ))
        })
        .map_err(|error| memory_io_error("select native message headers", error))?;
    rows.collect::<rusqlite::Result<_>>()
        .map_err(|error| memory_io_error("read native message headers", error).into())
}

#[derive(Default)]
struct PageView {
    count: u64,
    parts: Vec<PartHeaderRow>,
}

type PageViews = BTreeMap<(String, String), PageView>;

fn page_views(
    connection: &Connection,
    rows: &[Header],
    versions: &BTreeMap<String, NativeMessageHeaderRow>,
    dialogue: bool,
) -> Result<PageViews> {
    let mut wanted = BTreeSet::new();
    for row in rows {
        let Some(version) = row.native.as_deref() else {
            continue;
        };
        let Some((raw, approved, _, _, _, coordinates, _)) = versions.get(version) else {
            continue;
        };
        if *raw && !dialogue {
            wanted.insert((version, "raw"));
        }
        if *approved && (!dialogue || (row.role == "assistant" && coordinates.is_none())) {
            wanted.insert((version, "approved"));
        }
    }
    if wanted.is_empty() {
        return Ok(BTreeMap::new());
    }
    // The primary key bounds each requested view independently, even when a view has
    // many thousands of blocks. Preserve empty views and the original prefix order.
    let mut statement = connection
        .prepare_cached(
            "WITH wanted(version_id,view_kind) AS (
             SELECT json_extract(value,'$[0]'),json_extract(value,'$[1]') FROM json_each(?1)
         )
         SELECT r.position,d.delta_id,s.source_id,s.request_id,s.block_id,s.provider,
                s.native_source_content_id,d.sequence,d.phase,d.delta_content_id,
                d.reasoning_content_id,d.complete,d.canonical_publication_digest,
                s.native_source_coordinates_id,w.version_id,w.view_kind,
                (SELECT MAX(position) FROM echo_agent_message_block_ref
                 WHERE version_id=w.version_id AND view_kind=w.view_kind)
         FROM wanted w
         LEFT JOIN echo_agent_message_block_ref r ON r.rowid IN (
             SELECT p.rowid FROM echo_agent_message_block_ref p
             JOIN echo_agent_output_delta delta ON delta.delta_id=p.delta_id
             JOIN echo_agent_model_output_source source ON source.source_id=delta.source_id
             WHERE p.version_id=w.version_id AND p.view_kind=w.view_kind
             ORDER BY p.position LIMIT 17
         )
         LEFT JOIN echo_agent_output_delta d ON d.delta_id=r.delta_id
         LEFT JOIN echo_agent_model_output_source s ON s.source_id=d.source_id
         ORDER BY w.version_id,w.view_kind,r.position",
        )
        .map_err(|error| memory_io_error("prepare history native views", error))?;
    let rows = statement
        .query_map([serde_json::to_string(&wanted)?], |row| {
            let part = row
                .get::<_, Option<i64>>(0)?
                .map(|_| part_header_row(row))
                .transpose()?;
            Ok(((row.get(14)?, row.get(15)?), row.get(16)?, part))
        })
        .map_err(|error| memory_io_error("select history native views", error))?;
    let mut views = PageViews::new();
    for row in rows {
        let (key, last, part) =
            row.map_err(|error| memory_io_error("read history native views", error))?;
        let view = views.entry(key).or_default();
        view.count = count_from_last_position(last)?;
        view.parts.extend(part);
    }
    Ok(views)
}

struct HistoryPageRead {
    versions: BTreeMap<String, NativeMessageHeaderRow>,
    views: PageViews,
    metadata: metadata::PageRoots,
    contents: PageContent,
}

impl HistoryPageRead {
    fn load(
        connection: &Connection,
        rows: &[Header],
        inline: usize,
        dialogue: bool,
    ) -> Result<Self> {
        let versions = page_native_headers(connection, rows)?;
        let views = page_views(connection, rows, &versions, dialogue)?;
        let metadata = metadata::PageRoots::load(connection, rows)?;
        let mut wanted = BTreeMap::new();
        for row in rows {
            let (_, content) = page_text_content(row, dialogue);
            want_content(&mut wanted, content.map(String::as_str), inline);
            if !dialogue {
                want_content(&mut wanted, row.calls.as_deref(), inline);
                want_content(&mut wanted, row.result.as_deref(), inline);
            }
            if let Some(version) = &row.native {
                want_content(&mut wanted, row.content.as_deref(), 0);
                want_content(&mut wanted, row.envelope.as_deref(), 2048);
                if let Some((_, _, status, response, _, coordinates, provider_coordinates)) =
                    versions.get(version)
                {
                    want_content(&mut wanted, coordinates.as_deref(), 2048);
                    want_content(&mut wanted, status.as_deref(), 2048);
                    if !dialogue {
                        want_content(&mut wanted, response.as_deref(), 2048);
                        want_content(&mut wanted, provider_coordinates.as_deref(), 2048);
                    }
                }
            } else {
                want_content(&mut wanted, row.attachments.as_deref(), inline);
            }
        }
        for view in views.values() {
            for part in view.parts.iter().take(16) {
                want_content(&mut wanted, part.native_source.as_deref(), 1024);
                want_content(&mut wanted, part.source_coordinates.as_deref(), 1024);
            }
        }
        let contents = PageContent::read(connection, wanted)?;
        Ok(Self {
            versions,
            views,
            metadata,
            contents,
        })
    }

    fn view(&self, version: &str, kind: &str) -> Option<&PageView> {
        self.views.get(&(version.to_owned(), kind.to_owned()))
    }
}

fn reference(
    snapshot_id: &str,
    row: &Header,
    field: &str,
    id: Option<&String>,
) -> Result<StoreHistoryContentRef> {
    Ok(StoreHistoryContentRef {
        reference: token(
            "hr2",
            &Reference {
                s: digest(snapshot_id),
                m: row.id,
                f: field.into(),
                i: id.cloned(),
                n: row.native.clone(),
                a: row.envelope.clone(),
            },
        )?,
        bytes: None,
        sha256: None,
    })
}
fn physical_reference(
    connection: &Connection,
    snapshot_id: &str,
    row: &Header,
    field: &str,
    id: &String,
) -> Result<StoreHistoryContentRef> {
    let head = blob_header(connection, id)?;
    physical_reference_from_head(snapshot_id, row, field, id, &head)
}

fn physical_reference_from_head(
    snapshot_id: &str,
    row: &Header,
    field: &str,
    id: &String,
    head: &BlobHeader,
) -> Result<StoreHistoryContentRef> {
    let mut result = reference(snapshot_id, row, field, Some(id))?;
    result.bytes = Some(head.1);
    result.sha256 = Some(head.2.clone());
    Ok(result)
}

fn content_owner(connection: &Connection, row: &Header, field: &str) -> Result<Option<String>> {
    match field {
        "content" => return Ok(row.content.clone()),
        "display_content" => return Ok(row.display_content.clone()),
        "tool_calls_json" => return Ok(row.calls.clone()),
        "tool_result_json" => return Ok(row.result.clone()),
        "attachments_json" if row.native.is_none() => return Ok(row.attachments.clone()),
        value if value.starts_with("metadata_text:") || value.starts_with("metadata_json:") => {
            return metadata::content_owner(connection, row, value);
        }
        "execution_status"
        | "provider_response"
        | "execution_coordinates"
        | "provider_response_coordinates" => {
            let version = row
                .native
                .as_ref()
                .ok_or_else(|| invalid("native field owner is missing"))?;
            let column = match field {
                "execution_status" => "execution_status_content_id",
                "execution_coordinates" => "execution_coordinates_id",
                "provider_response_coordinates" => "provider_response_coordinates_id",
                _ => "provider_response_content_id",
            };
            return Ok(connection
                .query_row(
                    &format!("SELECT {column} FROM echo_agent_message_version WHERE version_id=?1"),
                    [version],
                    |record| record.get(0),
                )
                .map_err(|e| memory_io_error("read native field content owner", e))?);
        }
        _ => {}
    }
    if let Some(position) = field.strip_prefix("tool_arguments:") {
        let position = position
            .parse::<i64>()
            .map_err(|error| invalid(error.to_string()))?;
        if position < 0 {
            return Err(invalid("invalid tool argument position"));
        }
        let version = row
            .native
            .as_ref()
            .ok_or_else(|| invalid("tool argument owner is not native"))?;
        let id:Option<String>=connection.query_row("SELECT arguments_content_id FROM echo_agent_message_tool_call WHERE version_id=?1 AND position=?2",params![version,position],|row|row.get(0))
            .optional().map_err(|error|memory_io_error("read native tool argument owner",error))?;
        return id
            .map(Some)
            .ok_or_else(|| invalid("tool argument position is missing"));
    }
    if let Some((coordinates, position)) = field
        .strip_prefix("tool_source_coordinates:")
        .map(|position| (true, position))
        .or_else(|| {
            field
                .strip_prefix("tool_source:")
                .map(|position| (false, position))
        })
    {
        let position = position
            .parse::<i64>()
            .map_err(|e| invalid(e.to_string()))?;
        if position < 0 {
            return Err(invalid("invalid tool-call source position"));
        }
        let version = row
            .native
            .as_ref()
            .ok_or_else(|| invalid("tool-call source has no native owner"))?;
        let column = if coordinates {
            "provider_source_coordinates_id"
        } else {
            "provider_source_content_id"
        };
        return connection.query_row(
            &format!("SELECT {column} FROM echo_agent_message_tool_call WHERE version_id=?1 AND position=?2"),
            params![version,position], |record| record.get(0),
        ).optional().map_err(|e|memory_io_error("read tool-call source owner",e))?
            .ok_or_else(||invalid("tool-call source position is missing"));
    }
    if field.starts_with("part_") {
        let mut pieces = field.splitn(4, ':');
        let name = pieces
            .next()
            .ok_or_else(|| invalid("invalid native part content kind"))?;
        let view = pieces
            .next()
            .ok_or_else(|| invalid("native part view is missing"))?;
        let position = pieces
            .next()
            .ok_or_else(|| invalid("native part position is missing"))?
            .parse::<i64>()
            .map_err(|e| invalid(e.to_string()))?;
        let delta = pieces
            .next()
            .ok_or_else(|| invalid("native part identity is missing"))?;
        if position < 0 || !matches!(view, "raw" | "approved") {
            return Err(invalid("invalid native part content coordinates"));
        }
        let version = row
            .native
            .as_ref()
            .ok_or_else(|| invalid("native part version is missing"))?;
        let record:Option<PartContentOwnerRow>=connection.query_row("SELECT d.delta_id,d.delta_content_id,d.reasoning_content_id,s.native_source_content_id,s.native_source_coordinates_id FROM echo_agent_message_block_ref r JOIN echo_agent_output_delta d ON d.delta_id=r.delta_id JOIN echo_agent_model_output_source s ON s.source_id=d.source_id WHERE r.version_id=?1 AND r.view_kind=?2 AND r.position=?3",params![version,view,position],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional().map_err(|e|memory_io_error("read native part content owner",e))?;
        let (actual, text, reasoning, source, coordinates) =
            record.ok_or_else(|| invalid("native part content owner is missing"))?;
        if actual != delta {
            return Err(invalid("native part content identity changed"));
        }
        return match name {
            "part_delta" => Ok(Some(text)),
            "part_reasoning" => Ok(reasoning),
            "part_source" => Ok(source),
            "part_source_coordinates" => Ok(coordinates),
            _ => Err(invalid("unsupported native part content kind")),
        };
    }
    Ok(None)
}

fn expected_content_codec(field: &str) -> &'static str {
    if field.starts_with("metadata_json:") {
        return crate::sqlite::CODEC_JSON;
    }
    if field.starts_with("part_source:") || field.starts_with("tool_source:") {
        crate::sqlite::CODEC_PROVIDER_SOURCE
    } else if field.starts_with("part_reasoning:")
        || field.starts_with("part_source_coordinates:")
        || field.starts_with("tool_source_coordinates:")
        || matches!(
            field,
            "execution_status"
                | "provider_response"
                | "execution_coordinates"
                | "provider_response_coordinates"
        )
    {
        crate::sqlite::CODEC_JSON
    } else {
        CODEC_TEXT
    }
}
fn text_field(
    contents: &impl HistoryContent,
    snapshot: &str,
    row: &Header,
    field: &str,
    id: Option<&String>,
    inline: usize,
) -> Result<(Option<String>, Option<StoreHistoryContentRef>)> {
    let Some(id) = id else {
        return Ok((None, None));
    };
    let head = contents.head(id)?;
    let (codec, bytes, _) = head.as_ref();
    if codec == crate::sqlite::CODEC_MESSAGE_CONTENT {
        return Ok((None, None));
    }
    if codec != CODEC_TEXT {
        return Err(invalid("history text field has a non-text codec"));
    }
    if *bytes > u64::try_from(inline).map_err(|e| invalid(e.to_string()))? {
        return Ok((
            None,
            Some(physical_reference_from_head(
                snapshot, row, field, id, &head,
            )?),
        ));
    }
    let bytes = contents.payload(id)?;
    Ok((
        Some(
            std::str::from_utf8(&bytes)
                .map_err(|e| invalid(e.to_string()))?
                .to_owned(),
        ),
        None,
    ))
}
fn view_count(
    connection: &Connection,
    version: &str,
    kind: &str,
    present: bool,
) -> Result<Option<u64>> {
    if !present {
        return Ok(None);
    };
    let last:Option<i64>=connection.query_row("SELECT MAX(position) FROM echo_agent_message_block_ref WHERE version_id=?1 AND view_kind=?2",params![version,kind],|r|r.get(0)).map_err(|e|memory_io_error("read history view count",e))?;
    count_from_last_position(last).map(Some)
}

fn count_from_last_position(last: Option<i64>) -> Result<u64> {
    last.map(|last| {
        u64::try_from(last)
            .map_err(|error| invalid(error.to_string()))?
            .checked_add(1)
            .ok_or_else(|| invalid("history view count overflow"))
    })
    .transpose()
    .map(|value| value.unwrap_or(0))
}

fn json_field<T: serde::de::DeserializeOwned>(
    contents: &impl HistoryContent,
    snapshot: &str,
    row: &Header,
    field: &str,
    id: Option<String>,
    codec: &str,
    maximum: usize,
) -> Result<StoreHistoryField<T>> {
    let Some(id) = id else {
        return Ok(StoreHistoryField::Absent);
    };
    let head = contents.head(&id)?;
    let (actual, bytes, _) = head.as_ref();
    if actual != codec {
        return Err(invalid("invalid native JSON field codec"));
    }
    let reference = physical_reference_from_head(snapshot, row, field, &id, &head)?;
    if *bytes > u64::try_from(maximum).map_err(|e| invalid(e.to_string()))? {
        return Ok(StoreHistoryField::Deferred { reference });
    }
    let value = contents.payload(&id)?;
    Ok(StoreHistoryField::Loaded {
        value: serde_json::from_slice(&value)?,
        reference,
    })
}

fn native_view(
    contents: &PageContent,
    snapshot: &str,
    row: &Header,
    kind: &str,
    view: Option<&PageView>,
    maximum: usize,
) -> Result<Option<StoreHistoryNativeView>> {
    let Some(view) = view else {
        return Ok(None);
    };
    let mut sources = Vec::<StoreHistoryNativeSource>::new();
    let mut visited = 0_u64;
    let mut complete = true;
    for part in &view.parts {
        if visited == 16 {
            complete = false;
            break;
        }
        if part.position != i64::try_from(visited).map_err(|e| invalid(e.to_string()))? {
            return Err(invalid("native view hint positions are not contiguous"));
        }
        let phase = assistant_phase(&part.phase)?;
        let sequence = decode_sequence(&part.sequence)?;
        if let Some(existing) = sources
            .iter_mut()
            .find(|item| item.source_id == part.source && item.phase == phase)
        {
            let first = existing
                .first_sequence
                .parse::<u64>()
                .map_err(|e| invalid(e.to_string()))?;
            let last = existing
                .last_sequence
                .parse::<u64>()
                .map_err(|e| invalid(e.to_string()))?;
            existing.first_sequence = first.min(sequence).to_string();
            existing.last_sequence = last.max(sequence).to_string();
            existing.has_complete |= part.complete;
        } else {
            let field = format!("part_source:{kind}:{}:{}", part.position, part.delta);
            let provider_source = json_field(
                contents,
                snapshot,
                row,
                &field,
                part.native_source.clone(),
                crate::sqlite::CODEC_PROVIDER_SOURCE,
                1024,
            )?;
            let coordinates_field = format!(
                "part_source_coordinates:{kind}:{}:{}",
                part.position, part.delta
            );
            let provider_coordinates = json_field(
                contents,
                snapshot,
                row,
                &coordinates_field,
                part.source_coordinates.clone(),
                crate::sqlite::CODEC_JSON,
                1024,
            )?;
            sources.push(StoreHistoryNativeSource {
                provider_coordinates,
                source_id: part.source.clone(),
                provider_source,
                request_id: part.request.clone(),
                block_id: part.block.clone(),
                phase,
                provider: part.provider.clone(),
                first_sequence: sequence.to_string(),
                last_sequence: sequence.to_string(),
                has_complete: part.complete,
            });
        }
        visited += 1;
        if serde_json::to_vec(&sources)?.len() > maximum {
            sources.pop();
            complete = false;
            break;
        }
    }
    complete &= visited == view.count;
    Ok(Some(StoreHistoryNativeView {
        reference: reference(snapshot, row, kind, None)?.reference,
        block_count: view.count,
        sources,
        sources_complete: complete,
    }))
}

fn small_native_metadata(
    connection: &Connection,
    contents: &PageContent,
    row: &Header,
    info: &StoreHistoryMessageInfo,
    limit: usize,
) -> Result<Option<String>> {
    if info.raw_blocks.is_some_and(|count| count > 0)
        || info.approved_blocks.is_some_and(|count| count > 0)
        || info
            .tool_calls
            .as_ref()
            .is_some_and(|calls| calls.count != "0")
    {
        return Ok(None);
    }
    if let Some(id) = row.content.as_ref()
        && contents.blob(id)?.head.0 == crate::sqlite::CODEC_MESSAGE_CONTENT
    {
        return Ok(None);
    }
    let (Some(version), Some(envelope)) = (row.native.as_deref(), row.envelope.as_deref()) else {
        return Ok(None);
    };
    let envelope_bytes = contents.blob(envelope)?.head.1;
    if envelope_bytes > 2048 {
        return Ok(None);
    }
    let envelope: serde_json::Value = serde_json::from_slice(contents.payload(envelope)?)?;
    if envelope.get("kind").and_then(serde_json::Value::as_str) != Some("projection")
        || envelope.get("value").and_then(serde_json::Value::as_str) != Some("")
    {
        return Ok(None);
    }
    let ids:Vec<Option<String>>=connection.query_row("SELECT content_id,provider_response_content_id,reasoning_text_content_id,reasoning_blocks_content_id,execution_status_content_id FROM echo_agent_message_version WHERE version_id=?1",params![version],|record|Ok(vec![record.get(0)?,record.get(1)?,record.get(2)?,record.get(3)?,record.get(4)?])).map_err(|error|memory_io_error("read small native metadata header",error))?;
    let mut size = 512u64;
    for id in ids
        .iter()
        .chain([&row.content, &row.calls, &row.result])
        .flatten()
    {
        let (_, bytes, _) = blob_header(connection, id)?;
        size = size
            .checked_add(
                bytes
                    .checked_mul(6)
                    .ok_or_else(|| invalid("native metadata size overflow"))?,
            )
            .ok_or_else(|| invalid("native metadata size overflow"))?;
    }
    if size > u64::try_from(limit).map_err(|error| invalid(error.to_string()))? {
        return Ok(None);
    }
    connection.query_row("SELECT id,conversation_id,role,content_id,attachments_content_id,tool_calls_content_id,tool_result_content_id,created_at,native_version_id,native_envelope_content_id FROM echo_agent_message WHERE id=?1",params![row.id],|record|Ok(super::read_message(connection,record))).map_err(|error|memory_io_error("read bounded native metadata",error))??.attachments_json.map(Some).ok_or_else(||invalid("native metadata is absent"))
}

type HistoryPageItem = (
    StoredMessage,
    Option<StoreHistoryContentRef>,
    BTreeMap<String, StoreHistoryContentRef>,
    StoreHistoryMessageInfo,
);

fn json_len(value: &impl Serialize) -> Result<usize> {
    #[derive(Default)]
    struct Counter(usize);

    impl io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut counter = Counter::default();
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

fn history_entry_len(key: &str, value: &impl Serialize, needs_comma: bool) -> Result<usize> {
    Ok(json_len(&key)? + 1 + json_len(value)? + usize::from(needs_comma))
}

fn page_text_content(row: &Header, dialogue: bool) -> (&'static str, Option<&String>) {
    match row.display_content.as_ref().filter(|_| dialogue) {
        Some(id) => ("display_content", Some(id)),
        None => ("content", row.content.as_ref()),
    }
}

fn page_item(
    connection: &Connection,
    read: &HistoryPageRead,
    snapshot: &str,
    row: &Header,
    inline: usize,
    dialogue: bool,
) -> Result<HistoryPageItem> {
    let contents = &read.contents;
    let (content_field, content_id) = page_text_content(row, dialogue);
    let (content, content_ref) =
        text_field(contents, snapshot, row, content_field, content_id, inline)?;
    let (calls, calls_ref) = text_field(
        contents,
        snapshot,
        row,
        "tool_calls_json",
        row.calls.as_ref().filter(|_| !dialogue),
        inline,
    )?;
    let (result, result_ref) = text_field(
        contents,
        snapshot,
        row,
        "tool_result_json",
        row.result.as_ref().filter(|_| !dialogue),
        inline,
    )?;
    let mut deferred = BTreeMap::new();
    if let Some(value) = calls_ref {
        deferred.insert("tool_calls_json".into(), value);
    }
    if let Some(value) = result_ref {
        deferred.insert("tool_result_json".into(), value);
    }
    let mut info = StoreHistoryMessageInfo {
        confirmed_answer: None,
        metadata_extensions: None,
        execution_coordinates: StoreHistoryField::Absent,
        provider_response_coordinates: StoreHistoryField::Absent,
        canonical_ordinal: u64::try_from(row.ordinal).map_err(|e| invalid(e.to_string()))?,
        native: row.native.is_some(),
        native_manifest: None,
        metadata_complete: true,
        raw_blocks: None,
        approved_blocks: None,
        execution_status: StoreHistoryField::Absent,
        provider_response: StoreHistoryField::Absent,
        tool_calls: None,
    };
    let attachments = if let Some(version) = row.native.as_deref() {
        let (
            raw,
            approved,
            status,
            response,
            tool_count,
            execution_coordinates,
            response_coordinates,
        ) = read
            .versions
            .get(version)
            .cloned()
            .ok_or_else(|| invalid("native message header is missing"))?;
        info.execution_coordinates = json_field(
            contents,
            snapshot,
            row,
            "execution_coordinates",
            execution_coordinates,
            crate::sqlite::CODEC_JSON,
            2048,
        )?;
        info.provider_response_coordinates = json_field(
            contents,
            snapshot,
            row,
            "provider_response_coordinates",
            response_coordinates.filter(|_| !dialogue),
            crate::sqlite::CODEC_JSON,
            2048,
        )?;
        info.metadata_extensions = Some(read.metadata.extensions_root(contents, snapshot, row)?);
        info.tool_calls = tool_count
            .filter(|_| !dialogue)
            .map(|count| -> Result<_> {
                Ok(StoreHistoryToolCallManifest {
                    count: u64::try_from(count)
                        .map_err(|e| invalid(e.to_string()))?
                        .to_string(),
                    reference: reference(snapshot, row, "tool_calls", None)?.reference,
                })
            })
            .transpose()?;
        let raw_view = (!dialogue && raw)
            .then(|| read.view(version, "raw"))
            .flatten();
        // Progress rows without a terminal coordinate need the approved view
        // header so the GUI can recover their original publication.
        let approved_view = (approved
            && (!dialogue
                || (row.role == "assistant"
                    && matches!(info.execution_coordinates, StoreHistoryField::Absent))))
        .then(|| read.view(version, "approved"))
        .flatten();
        info.raw_blocks = raw_view.map(|view| view.count);
        info.approved_blocks = approved_view.map(|view| view.count);
        info.execution_status = json_field(
            contents,
            snapshot,
            row,
            "execution_status",
            status,
            crate::sqlite::CODEC_JSON,
            2048,
        )?;
        info.provider_response = json_field(
            contents,
            snapshot,
            row,
            "provider_response",
            response.filter(|_| !dialogue),
            crate::sqlite::CODEC_JSON,
            2048,
        )?;
        let candidate_content = match row.content.as_ref() {
            Some(id) => {
                let head = &contents.blob(id)?.head;
                (head.0 == CODEC_TEXT)
                    .then(|| physical_reference_from_head(snapshot, row, "content", id, head))
                    .transpose()?
            }
            None => None,
        };
        info.native_manifest = Some(StoreHistoryNativeManifest {
            version_id: version.into(),
            message_digest: version.strip_prefix("msg:").unwrap_or(version).into(),
            candidate_content,
            raw: native_view(contents, snapshot, row, "raw", raw_view, inline.min(4096))?,
            approved: native_view(
                contents,
                snapshot,
                row,
                "approved",
                approved_view,
                inline.min(4096),
            )?,
        });
        if dialogue
            && row.role == "assistant"
            && (raw || approved || !matches!(info.execution_coordinates, StoreHistoryField::Absent))
        {
            info.metadata_complete = false;
            None
        } else if let Some(metadata) =
            small_native_metadata(connection, contents, row, &info, inline)?
        {
            Some(metadata)
        } else {
            info.metadata_complete = false;

            None
        }
    } else {
        let (value, pending) = text_field(
            contents,
            snapshot,
            row,
            "attachments_json",
            row.attachments.as_ref(),
            inline,
        )?;
        if let Some(pending) = pending {
            info.metadata_complete = false;
            deferred.insert("attachments_json".into(), pending);
        }
        value
    };
    info.metadata_complete &= deferred.is_empty();
    Ok((
        StoredMessage {
            id: Some(row.id),
            conversation_id: String::new(),
            role: row.role.clone(),
            created_at: row.created.clone(),
            content,
            attachments_json: attachments,
            tool_calls_json: calls,
            tool_result_json: result,
        },
        content_ref,
        deferred,
        info,
    ))
}

impl SqliteConversationStore {
    /// A bounded metadata-presence test under one original source. Callers own
    /// policy; patterns only select original node paths and read no body values.
    pub fn bounded_history_metadata_path_exists<'a>(
        &'a self,
        context: PersistenceCallContext,
        conversation: &'a str,
        snapshot: &'a str,
        message_id: &'a str,
        patterns: Vec<String>,
    ) -> BoxFuture<'a, Result<bool>> {
        let database = self.database.clone();
        let db = database.database_id().to_string();
        let conversation = conversation.to_string();
        let snapshot = snapshot.to_string();
        let message_id = message_id.to_string();
        Box::pin(async move {
            if patterns.is_empty()
                || patterns.len() > 8
                || patterns
                    .iter()
                    .any(|pattern| pattern.len() > 512 || !pattern.starts_with('/'))
            {
                return Err(invalid("invalid metadata presence selector"));
            }
            database.read(Some(context),move|connection|read_snapshot(connection,|connection|{
                let frozen=validate(connection,&db,&conversation,&snapshot)?;
                let id=message_id.parse::<i64>().map_err(|error|invalid(error.to_string()))?;
                let owner:Option<(i64,Option<String>)>=connection.query_row("SELECT canonical_ordinal,native_envelope_content_id FROM echo_agent_message WHERE conversation_id=?1 AND id=?2",params![conversation,id],|row|Ok((row.get(0)?,row.get(1)?))).optional().map_err(|error|memory_io_error("read metadata presence owner",error))?;
                let (ordinal,root)=owner.ok_or_else(||invalid("metadata presence owner missing"))?;
                if Some(ordinal)>frozen.o{return Err(invalid("metadata presence outside frozen source"));}
                let root=root.ok_or_else(||invalid("metadata presence owner has no original tree"))?;
                let mut values=vec![rusqlite::types::Value::Text(root)];let mut clauses=Vec::new();
                for pattern in patterns {
                    values.push(rusqlite::types::Value::Text(pattern.clone()));let include=values.len();
                    if pattern.contains('*'){
                        values.push(rusqlite::types::Value::Text(pattern.replacen('*',"*/*",1)));
                        clauses.push(format!("(path GLOB ?{include} AND path NOT GLOB ?{})",values.len()));
                    }else{clauses.push(format!("path GLOB ?{include}"));}
                }
                let query=format!("SELECT EXISTS(SELECT 1 FROM echo_agent_metadata_node WHERE root_content_id=?1 AND ({}))",clauses.join(" OR "));
                Ok(connection.query_row(&query,rusqlite::params_from_iter(values),|row|row.get::<_,bool>(0)).map_err(|error|memory_io_error("read metadata presence",error))?)
            })).await
        })
    }

    /// Resolve one indexed small metadata holder inside the original frozen
    /// conversation. No history prefix or large metadata body is traversed.
    pub fn bounded_history_metadata_holder<'a>(
        &'a self,
        context: PersistenceCallContext,
        conversation_id: &'a str,
        snapshot: &'a str,
        path: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>>> {
        let database = self.database.clone();
        let db = database.database_id().to_string();
        let conversation_id = conversation_id.to_string();
        let snapshot = snapshot.to_string();
        let path = path.to_string();
        let value = value.to_string();
        Box::pin(async move {
            if path.len() > 512 || !path.starts_with('/') || value.len() > 4096 {
                return Err(invalid("invalid bounded metadata holder selector"));
            }
            database.read(Some(context),move|connection|read_snapshot(connection,|connection|{
                let frozen=validate(connection,&db,&conversation_id,&snapshot)?;
                let Some(head)=frozen.o else{return Ok(None);};
                let expected_sha:Vec<u8>=Sha256::digest(value.as_bytes()).to_vec();
                let candidate:Option<(i64,String)>=connection.query_row("SELECT m.id,b.content_id FROM echo_agent_content_blob b JOIN echo_agent_metadata_node n ON n.value_content_id=b.content_id JOIN echo_agent_message m ON m.native_envelope_content_id=n.root_content_id WHERE b.codec=?1 AND b.sha256=?2 AND b.byte_length=?3 AND n.path=?4 AND m.conversation_id=?5 AND m.canonical_ordinal<=?6 ORDER BY m.canonical_ordinal ASC LIMIT 1",
                    params![CODEC_TEXT,expected_sha,i64::try_from(value.len()).map_err(|error|invalid(error.to_string()))?,path,conversation_id,head],|row|Ok((row.get(0)?,row.get(1)?)))
                    .optional().map_err(|error|memory_io_error("read bounded metadata holder",error))?;
                let Some((id,content))=candidate else{return Ok(None);};
                let(codec,bytes)=get_content(connection,&content)?.ok_or_else(||invalid("metadata holder value is missing"))?;
                if codec!=CODEC_TEXT||bytes!=value.as_bytes(){return Err(invalid("metadata holder value differs from original indexed identity"));}
                Ok(Some(id.to_string()))
            })).await
        })
    }

    /// One preceding original header from the same immutable approved view.
    /// The caller owns display policy; this adapter only applies the supplied
    /// finite phase/reasoning filter and performs an indexed LIMIT 1 query.
    pub fn bounded_history_part_predecessor<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryPartPageRequest,
        position: u64,
        eligible: Option<Vec<(echo_core::agent::AssistantPhase, bool)>>,
    ) -> BoxFuture<'a, Result<Option<StoreHistoryPartHeader>>> {
        let database = self.database.clone();
        let db = database.database_id().to_string();
        Box::pin(async move {
            if position == 0 {
                return Ok(None);
            }
            let position = i64::try_from(position).map_err(|error| invalid(error.to_string()))?;
            database.read(Some(context),move|connection|read_snapshot(connection,|connection| {
                let frozen=validate(connection,&db,&request.conversation_id,&request.snapshot)?;
                let reference:Reference=parse("hr2",&request.view_reference)?;
                if reference.s!=digest(&request.snapshot)||reference.i.is_some()||reference.f!="approved"{return Err(invalid("invalid approved predecessor view"));}
                let message=connection.query_row(&format!("SELECT {HEADER} FROM echo_agent_message WHERE conversation_id=?1 AND id=?2"),params![request.conversation_id,reference.m],header)
                    .optional().map_err(|error|memory_io_error("read approved predecessor owner",error))?.ok_or_else(||invalid("approved predecessor owner missing"))?;
                if Some(message.ordinal)>frozen.o||message.native!=reference.n||message.envelope!=reference.a{return Err(invalid("approved predecessor outside frozen source"));}
                let version=message.native.as_ref().ok_or_else(||invalid("approved predecessor version missing"))?;
                let mut values=vec![rusqlite::types::Value::Text(version.clone()),rusqlite::types::Value::Text("approved".into()),rusqlite::types::Value::Integer(position)];
                let filter=if let Some(eligible)=eligible {
                    if eligible.is_empty()||eligible.len()>5{return Err(invalid("invalid native predecessor filter"));}
                    let mut clauses=Vec::new();
                    for(phase,allow_reasoning)in eligible{
                        let phase=match phase{echo_core::agent::AssistantPhase::Reasoning=>"reasoning",echo_core::agent::AssistantPhase::Commentary=>"commentary",echo_core::agent::AssistantPhase::PartialAnswer=>"partial_answer",echo_core::agent::AssistantPhase::FinalAnswer=>"final_answer",echo_core::agent::AssistantPhase::Unknown=>"unknown"};
                        values.push(rusqlite::types::Value::Text(phase.into()));let phase_parameter=values.len();
                        clauses.push(if allow_reasoning{format!("d.phase=?{phase_parameter}")}else{format!("(d.phase=?{phase_parameter} AND d.reasoning_content_id IS NULL)")});
                    }
                    format!(" AND ({})",clauses.join(" OR "))
                }else{String::new()};
                let sql=PART_HEADERS_SQL.replace("r.position>?3 ORDER BY r.position LIMIT ?4",&format!("r.position<?3{filter} ORDER BY r.position DESC LIMIT 1"));
                let part=connection.query_row(&sql,rusqlite::params_from_iter(values),part_header_row).optional().map_err(|error|memory_io_error("read bounded approved predecessor",error))?;
                part.map(|part|part_header(connection,&request.snapshot,&message,"approved",part,2048)).transpose()
            })).await
        })
    }

    pub(super) fn history_tool_call_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryToolCallPageRequest,
    ) -> BoxFuture<'a, Result<StoreHistoryToolCallPage>> {
        let database = self.database.clone();
        let db = database.database_id().to_string();
        Box::pin(async move {
            database.read(Some(context), move |connection| {
                read_snapshot(connection, |connection| {
                    if !(1..=50).contains(&request.limit) || !(1024..=8*1024*1024).contains(&request.byte_budget) {
                        return Err(invalid("invalid tool-call page limits"));
                    }
                    let frozen=validate(connection,&db,&request.conversation_id,&request.snapshot)?;
                    let reference:Reference=parse("hr2",&request.reference)?;
                    if reference.s!=digest(&request.snapshot) || reference.i.is_some() || reference.f!="tool_calls" {
                        return Err(invalid("invalid tool-call view reference"));
                    }
                    let message=connection.query_row(
                        &format!("SELECT {HEADER} FROM echo_agent_message WHERE conversation_id=?1 AND id=?2"),
                        params![request.conversation_id,reference.m],header,
                    ).optional().map_err(|e|memory_io_error("read tool-call view owner",e))?.ok_or_else(||invalid("tool-call owner is missing"))?;
                    if Some(message.ordinal)>frozen.o || message.native!=reference.n || message.envelope!=reference.a {
                        return Err(invalid("tool-call view is outside its frozen source"));
                    }
                    let version=message.native.as_ref().ok_or_else(||invalid("tool-call view has no typed native version"))?;
                    let(count,message_digest):(Option<i64>,Vec<u8>)=connection.query_row(
                        "SELECT tool_calls_count,message_digest FROM echo_agent_message_version WHERE version_id=?1",[version],
                        |row|Ok((row.get(0)?,row.get(1)?)),
                    ).map_err(|e|memory_io_error("read tool-call version header",e))?;
                    let count=u64::try_from(count.ok_or_else(||invalid("tool-call view is absent"))?).map_err(|e|invalid(e.to_string()))?;
                    if message_digest.len()!=32 {return Err(invalid("invalid tool-call message digest"));}
                    let message_digest=message_digest.iter().map(|byte|format!("{byte:02x}")).collect::<String>();
                    if version!=&format!("msg:{message_digest}") {return Err(invalid("tool-call version/digest mismatch"));}
                    let after=match request.after.as_deref() {None=>-1,Some(value)=> {
                        let cursor:PartCursor=parse("ht1",value)?;
                        if cursor.reference!=digest(&request.reference) || cursor.position<0 || u64::try_from(cursor.position).map_err(|e|invalid(e.to_string()))?>=count {
                            return Err(invalid("tool-call cursor is outside its view"));
                        }
                        cursor.position
                    }};
                    let mut page=StoreHistoryToolCallPage {snapshot:public_snapshot(&frozen,request.snapshot.clone())?,message_id:message.id.to_string(),version_id:version.clone(),message_digest,reference:request.reference.clone(),count:count.to_string(),items:Vec::new(),has_more:false,next_after:None};
                    let take=i64::try_from(request.limit+1).map_err(|e|invalid(e.to_string()))?;
                    let mut statement=connection.prepare(TOOL_CALL_HEADERS_SQL).map_err(|e|memory_io_error("prepare bounded tool-call headers",e))?;
                    let mut records=statement.query(params![version,after,take]).map_err(|e|memory_io_error("read bounded tool-call headers",e))?;
                    let mut expected=after.checked_add(1).ok_or_else(||invalid("tool-call position overflow"))?;
                    let mut stopped_early=false;
                    while let Some(row)=records.next().map_err(|e|memory_io_error("read tool-call header row",e))? {
                        let position:i64=row.get(0).map_err(|e|memory_io_error("decode tool-call position",e))?;
                        if position!=expected || u64::try_from(position).map_err(|e|invalid(e.to_string()))?>=count {return Err(invalid("tool-call positions/count are inconsistent"));}
                        if page.items.len()==request.limit {stopped_early=true;break;}
                        let source:Option<String>=row.get(4).map_err(|e|memory_io_error("decode tool-call source",e))?;
                        let provider_source=json_field(connection,&request.snapshot,&message,&format!("tool_source:{position}"),source,crate::sqlite::CODEC_PROVIDER_SOURCE,2048)?;
                        let coordinates:Option<String>=row.get(5).map_err(|e|memory_io_error("decode tool source coordinates",e))?;
                        let provider_coordinates=json_field(connection,&request.snapshot,&message,&format!("tool_source_coordinates:{position}"),coordinates,crate::sqlite::CODEC_JSON,2048)?;
                        let arguments_id:String=row.get(6).map_err(|error|memory_io_error("decode native tool argument ref",error))?;
                        let arguments_ref=physical_reference(connection,&request.snapshot,&message,&format!("tool_arguments:{position}"),&arguments_id)?;
                        let(arguments_text,_)=text_field(connection,&request.snapshot,&message,&format!("tool_arguments:{position}"),Some(&arguments_id),2048)?;
                        let arguments=match arguments_text {Some(value)=>StoreHistoryField::Loaded{value,reference:arguments_ref},None=>StoreHistoryField::Deferred{reference:arguments_ref}};
                        let arguments_digest:Option<Vec<u8>>=row.get(7).map_err(|error|memory_io_error("decode native tool argument digest",error))?;
                        let arguments_canonical_sha256=arguments_digest.map(|value|if value.len()==32 {Ok(value.iter().map(|byte|format!("{byte:02x}")).collect::<String>())}else{Err(invalid("native tool argument digest length is invalid"))}).transpose()?;
                        page.items.push(StoreHistoryToolCallHeader {
                            arguments,arguments_canonical_sha256,
        provider_coordinates,
                            position:position.to_string(),
                            call_id:row.get(1).map_err(|e|memory_io_error("decode call id",e))?,
                            call_type:row.get(2).map_err(|e|memory_io_error("decode call type",e))?,
                            function_name:row.get(3).map_err(|e|memory_io_error("decode function name",e))?,provider_source,
                        });
                        expected=expected.checked_add(1).ok_or_else(||invalid("tool-call position overflow"))?;
                        page.has_more=u64::try_from(expected).map_err(|e|invalid(e.to_string()))?<count;
                        page.next_after=if page.has_more {Some(token("ht1",&PartCursor {reference:digest(&request.reference),position})?)}else{None};
                        if serde_json::to_vec(&page)?.len()>request.byte_budget {
                            page.items.pop();
                            if page.items.is_empty() {return Err(invalid("tool-call header exceeds byte budget"));}
                            page.has_more=true;
                            let last=page.items.last().ok_or_else(||invalid("tool-call page made no progress"))?.position.parse::<i64>().map_err(|e|invalid(e.to_string()))?;
                            page.next_after=Some(token("ht1",&PartCursor {reference:digest(&request.reference),position:last})?);stopped_early=true;break;
                        }
                    }
                    if !stopped_early && u64::try_from(expected).map_err(|e|invalid(e.to_string()))?<count {
                        return Err(invalid("tool-call headers ended before their declared count"));
                    }
                    if serde_json::to_vec(&page)?.len()>request.byte_budget {return Err(invalid("tool-call page exceeds byte budget"));}
                    Ok(page)
                })
            }).await
        })
    }

    pub(super) fn history_part_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryPartPageRequest,
    ) -> BoxFuture<'a, Result<StoreHistoryPartPage>> {
        let database = self.database.clone();
        let db = database.database_id().to_string();
        Box::pin(async move {
            database.read(Some(context),move|connection|read_snapshot(connection,|connection| {
                if !(1..=50).contains(&request.limit) || !(1024..=8*1024*1024).contains(&request.byte_budget) {return Err(invalid("invalid native part page limits"));}
                let frozen=validate(connection,&db,&request.conversation_id,&request.snapshot)?;
                let reference:Reference=parse("hr2",&request.view_reference)?;
                if reference.s!=digest(&request.snapshot) || reference.i.is_some() || !matches!(reference.f.as_str(),"raw"|"approved") {return Err(invalid("invalid native view reference"));}
                let message=connection.query_row(&format!("SELECT {HEADER} FROM echo_agent_message WHERE conversation_id=?1 AND id=?2"),params![request.conversation_id,reference.m],header).optional().map_err(|e|memory_io_error("read native view owner",e))?.ok_or_else(||invalid("native view owner is missing"))?;
                if Some(message.ordinal)>frozen.o || message.native!=reference.n || message.envelope!=reference.a {return Err(invalid("native view is outside its frozen source"));}
                let version=message.native.as_ref().ok_or_else(||invalid("native version is missing"))?;
                let(raw,approved,message_digest):(bool,bool,Vec<u8>)=connection.query_row("SELECT raw_blocks_present,approved_blocks_present,message_digest FROM echo_agent_message_version WHERE version_id=?1",[version],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).map_err(|e|memory_io_error("read native version header",e))?;
                let present=if reference.f=="raw" {raw}else{approved};
                let count=view_count(connection,version,&reference.f,present)?.ok_or_else(||invalid("native view is absent"))?;
                if message_digest.len()!=32 {return Err(invalid("invalid native message digest"));}
                let message_digest=message_digest.iter().map(|b|format!("{b:02x}")).collect::<String>();
                if version!=&format!("msg:{message_digest}") {return Err(invalid("native message version/digest mismatch"));}
                let after=match request.after.as_deref() {None=>-1,Some(value)=>{
                    let cursor:PartCursor=parse("hp1",value)?;
                    if cursor.reference!=digest(&request.view_reference) || cursor.position<0 || u64::try_from(cursor.position).map_err(|e|invalid(e.to_string()))?>=count {return Err(invalid("native part cursor is outside its view"));}
                    cursor.position
                }};
                let mut page=StoreHistoryPartPage {snapshot:public_snapshot(&frozen,request.snapshot.clone())?,message_id:message.id.to_string(),version_id:version.clone(),message_digest,view_kind:reference.f.clone(),view_reference:request.view_reference.clone(),block_count:count.to_string(),items:Vec::new(),has_more:false,next_after:None};
                let take=i64::try_from(request.limit+1).map_err(|e|invalid(e.to_string()))?;
                let mut statement=connection.prepare(PART_HEADERS_SQL).map_err(|e|memory_io_error("prepare bounded native part headers",e))?;
                let mut records=statement.query(params![version,reference.f,after,take]).map_err(|e|memory_io_error("read bounded native part headers",e))?;
                let mut expected=after.checked_add(1).ok_or_else(||invalid("native part position overflow"))?;
                while let Some(row)=records.next().map_err(|e|memory_io_error("read native part header row",e))? {
                    if page.items.len()==request.limit {page.has_more=true;break;}
                    let part=part_header_row(row).map_err(|e|memory_io_error("decode native part header",e))?;
                    if part.position!=expected {return Err(invalid("native view positions are not contiguous"));}
                    let item=part_header(connection,&request.snapshot,&message,&page.view_kind,part,2048)?;
                    let next_position=expected.checked_add(1).ok_or_else(||invalid("native part position overflow"))?;
                    page.items.push(item);page.has_more=u64::try_from(next_position).map_err(|e|invalid(e.to_string()))?<count;
                    if page.has_more {page.next_after=Some(token("hp1",&PartCursor {reference:digest(&request.view_reference),position:expected})?);}
                    else {page.next_after=None;}
                    if serde_json::to_vec(&page)?.len()>request.byte_budget {
                        page.items.pop();
                        if page.items.is_empty() {return Err(invalid("native part header exceeds page byte budget"));}
                        page.has_more=true;
                        let last=page.items.last().ok_or_else(||invalid("native part page made no progress"))?.position.parse::<i64>().map_err(|e|invalid(e.to_string()))?;
                        page.next_after=Some(token("hp1",&PartCursor {reference:digest(&request.view_reference),position:last})?);break;
                    }
                    expected=next_position;
                }
                if page.items.is_empty() && u64::try_from(after+1).map_err(|e|invalid(e.to_string()))?<count {return Err(invalid("native view ended before its declared last position"));}
                if serde_json::to_vec(&page)?.len()>request.byte_budget {return Err(invalid("native part page exceeds byte budget"));}
                Ok(page)
            })).await
        })
    }

    pub(super) fn history_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryPageRequest,
    ) -> BoxFuture<'a, Result<StoreHistoryPage>> {
        self.history_page_with_selection(context, request, None, None)
    }

    pub fn dialogue_history_page(
        &self,
        context: PersistenceCallContext,
        request: StoreHistoryPageRequest,
        include_internal: bool,
    ) -> BoxFuture<'_, Result<StoreHistoryPage>> {
        self.history_page_with_selection(context, request, Some(include_internal), None)
    }

    pub fn history_message(
        &self,
        context: PersistenceCallContext,
        request: StoreHistoryPageRequest,
        message_id: i64,
    ) -> BoxFuture<'_, Result<StoreHistoryPage>> {
        self.history_page_with_selection(context, request, None, Some(message_id))
    }

    fn history_page_with_selection<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryPageRequest,
        dialogue_include_internal: Option<bool>,
        message_id: Option<i64>,
    ) -> BoxFuture<'a, Result<StoreHistoryPage>> {
        let database = self.database.clone();
        let db = database.database_id().to_string();
        Box::pin(async move {
            database.read(Some(context),move|connection|read_snapshot(connection,|connection| {
            if !(1..=50).contains(&request.limit)||request.byte_budget<1024||request.byte_budget>8*1024*1024 {return Err(invalid("invalid history page limits"));}
            if request.snapshot.is_none()&&request.before.is_some(){return Err(invalid("history cursor requires its snapshot"));}
            let frozen=match request.snapshot.as_deref(){Some(value)=>validate(connection,&db,&request.conversation_id,value)?,None=>source(connection,&db,&request.conversation_id)?};
            let snapshot_id=token("hs2",&frozen)?;let checksum=digest(&snapshot_id);
            let before=match request.before.as_deref(){Some(value)=>{let value:Before=parse("hb2",value)?;if value.s!=checksum{return Err(invalid("history cursor belongs to another snapshot"));}Some(value.o)},None=>None};
            let mut page=StoreHistoryPage {snapshot:public_snapshot(&frozen,snapshot_id.clone())?,messages:Vec::new(),content_refs:BTreeMap::new(),deferred_fields:BTreeMap::new(),message_info:BTreeMap::new(),has_more:false,next_before_id:None};
            let Some(head)=frozen.o else{return Ok(page)};
            let limit=i64::try_from(request.limit.checked_add(1).ok_or_else(||invalid("history limit overflow"))?).map_err(|e|invalid(e.to_string()))?;
            let before_clause=if before.is_some(){"AND canonical_ordinal<?3"}else{""};
            let dialogue = dialogue_include_internal.is_some();
            let selected = if message_id.is_some() {
                "AND id=?5"
            } else if dialogue {
                "AND (role='user' OR (role='assistant' AND (
                    (native_version_id IS NULL AND (content_id IS NOT NULL OR display_content_id IS NOT NULL)
                     AND tool_calls_content_id IS NULL AND tool_result_content_id IS NULL)
                    OR EXISTS (
                        SELECT 1 FROM echo_agent_message_version v
                        LEFT JOIN echo_agent_content_blob coordinates ON coordinates.content_id=v.execution_coordinates_id
                        WHERE v.version_id=echo_agent_message.native_version_id
                          AND (CASE WHEN json_valid(CAST(coordinates.payload AS TEXT))
                                    THEN json_extract(CAST(coordinates.payload AS TEXT),'$.status') END
                               IN ('settled','cancelled','failed')
                               OR (v.execution_coordinates_id IS NULL AND (
                                   v.tool_calls_count>0 OR EXISTS (
                                       SELECT 1 FROM echo_agent_message_block_ref part
                                       WHERE part.version_id=v.version_id AND part.view_kind='approved'
                                   )))
                               OR (v.execution_status_content_id IS NULL AND v.raw_blocks_present=0
                                   AND v.approved_blocks_present=0 AND v.tool_calls_count IS NULL
                                   AND echo_agent_message.content_id IS NOT NULL))
                    )
                )))"
            } else {
                ""
            };
            let visibility = if dialogue_include_internal == Some(false) {
                "AND internal_display=0"
            } else {
                ""
            };
            let mut statement = connection.prepare_cached(&format!(
                "SELECT {HEADER} FROM echo_agent_message WHERE conversation_id=?1 AND canonical_ordinal<=?2
                 {before_clause} {visibility} {selected} ORDER BY canonical_ordinal DESC LIMIT ?4"
            )).map_err(|e|memory_io_error("prepare history page",e))?;
            let rows = if message_id.is_some() {
                statement.query_map(params![request.conversation_id, head, before, limit, message_id], header)
            } else {
                statement.query_map(params![request.conversation_id, head, before, limit], header)
            }.map_err(|e|memory_io_error("select history page",e))?;
            let headers=rows.collect::<std::result::Result<Vec<_>,_>>().map_err(|e|memory_io_error("read history page headers",e))?;
            if before.is_some_and(|before|before<0||before>head){return Err(invalid("history cursor is outside its frozen range"));}
            if !dialogue && message_id.is_none() {
            let mut expected=before.map(|before|before-1).unwrap_or(head);
            if headers.is_empty()&&expected>=0{return Err(invalid("history canonical prefix is missing"));}
            for row in &headers {if row.ordinal!=expected{return Err(invalid("history canonical range has a gap"));}expected=expected.saturating_sub(1);}
            if headers.len()<request.limit.saturating_add(1)&&headers.last().is_some_and(|row|row.ordinal>0){return Err(invalid("history canonical prefix is missing"));}
            }
            let inline = (request.byte_budget / request.limit).clamp(256, 16384);
            let candidates = &headers[..headers.len().min(request.limit)];
            let read = HistoryPageRead::load(connection, candidates, inline, dialogue)?;
            // Budget every prefix with its continuation, including the final candidate.
            page.has_more = true;
            let mut size_without_cursor = json_len(&page)? - b"null".len();
            for row in candidates {
                let (mut message, body, deferred, info) =
                    page_item(connection, &read, &snapshot_id, row, inline, dialogue)?;
                message.conversation_id = request.conversation_id.clone();
                let id = row.id.to_string();
                let cursor = token("hb2", &Before { s: checksum.clone(), o: row.ordinal })?;
                let mut item_size = json_len(&message)? + usize::from(!page.messages.is_empty());
                item_size += history_entry_len(&id, &info, !page.message_info.is_empty())?;
                if let Some(body) = &body {
                    item_size += history_entry_len(&id, body, !page.content_refs.is_empty())?;
                }
                if !deferred.is_empty() {
                    item_size += history_entry_len(&id, &deferred, !page.deferred_fields.is_empty())?;
                }
                if size_without_cursor + item_size + json_len(&cursor)? > request.byte_budget {
                    if page.messages.is_empty() {
                        return Err(invalid("history budget cannot fit one bounded row"));
                    }
                    break;
                }
                size_without_cursor += item_size;
                page.messages.push(message);
                if let Some(body)=body { page.content_refs.insert(id.clone(),body); }
                if !deferred.is_empty() { page.deferred_fields.insert(id.clone(),deferred); }
                page.message_info.insert(id, info);
                page.next_before_id = Some(cursor);
            }
            page.has_more = headers.len() > page.messages.len();
            if !page.has_more {
                page.next_before_id = None;
            }
            page.messages.reverse();
            if json_len(&page)? > request.byte_budget {
                return Err(invalid("history page exceeds byte budget"));
            }
            Ok(page)
        })).await
        })
    }
    pub(super) fn history_validate<'a>(
        &'a self,
        context: PersistenceCallContext,
        conversation_id: &'a str,
        snapshot: &'a str,
    ) -> BoxFuture<'a, Result<StoreHistorySnapshot>> {
        let database = self.database.clone();
        let db = database.database_id().to_string();
        let conversation_id = conversation_id.to_string();
        let snapshot = snapshot.to_string();
        Box::pin(async move {
            database
                .read(Some(context), move |connection| {
                    read_snapshot(connection, |connection| {
                        public_snapshot(
                            &validate(connection, &db, &conversation_id, &snapshot)?,
                            snapshot.clone(),
                        )
                    })
                })
                .await
        })
    }
    pub(super) fn history_content<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryContentRequest,
    ) -> BoxFuture<'a, Result<StoreHistoryContentChunk>> {
        let database = self.database.clone();
        let db = database.database_id().to_string();
        Box::pin(async move {
            database.read(Some(context),move|connection|read_snapshot(connection,|connection| {
            if !(4..=65536).contains(&request.limit){return Err(invalid("history content chunk must be between4 and65536 bytes"));}
            let frozen=validate(connection,&db,&request.conversation_id,&request.snapshot)?;let reference:Reference=parse("hr2",&request.reference)?;
            if reference.s!=digest(&request.snapshot){return Err(invalid("history content belongs to another snapshot"));}
            let row=connection.query_row(&format!("SELECT {HEADER} FROM echo_agent_message WHERE conversation_id=?1 AND id=?2"),params![request.conversation_id,reference.m],header).optional().map_err(|e|memory_io_error("read history content owner",e))?.ok_or_else(||invalid("history content owner is missing"))?;
            if Some(row.ordinal)>frozen.o || row.native!=reference.n || row.envelope!=reference.a {return Err(invalid("history content is outside its frozen source"));}
            let actual=content_owner(connection,&row,&reference.f)?;
            if actual!=reference.i{return Err(invalid("history content reference does not match its row"));}
            let offset=match request.cursor.as_deref(){Some(value)=>{let cursor:ContentCursor=parse("hc2",value)?;if cursor.r!=digest(&request.reference){return Err(invalid("history content cursor belongs to another reference"));}cursor.o},None=>0};
            let id=reference.i.as_deref().ok_or_else(||invalid("history bodies require a physical reference; use metadata or part pages for views"))?;
            let(codec,total,_)=blob_header(connection,id)?;
            if codec!=expected_content_codec(&reference.f) {return Err(invalid("history content codec does not match its field"));}
            if offset>total {return Err(invalid("history content cursor is out of bounds"));}
            let mut bytes=crate::sqlite::read_verified_content_range(connection,id,offset,request.limit)?
                .ok_or_else(||invalid("history content disappeared during verified range read"))?;
            let valid=match std::str::from_utf8(&bytes){Ok(_)=>bytes.len(),Err(error)if error.error_len().is_none()=>error.valid_up_to(),Err(_)=>return Err(invalid("history content cursor is not on a UTF8 boundary or content is corrupt"))};bytes.truncate(valid);
            let next=offset.checked_add(u64::try_from(bytes.len()).map_err(|e|invalid(e.to_string()))?).ok_or_else(||invalid("history content cursor overflow"))?;
            if next<total&&next==offset{return Err(invalid("history content chunk made no progress"));}
            let complete=next==total;
            let next_cursor=if complete{None}else{Some(token("hc2",&ContentCursor{r:digest(&request.reference),o:next})?)};
            Ok(StoreHistoryContentChunk{reference:request.reference,content:String::from_utf8(bytes).map_err(|e|invalid(e.to_string()))?,bytes:total,complete,next_cursor})
        })).await
        })
    }
}
