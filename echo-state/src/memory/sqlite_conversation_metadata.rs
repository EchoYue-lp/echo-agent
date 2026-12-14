//! Bounded native metadata extension reads; source policy belongs to the caller.
use super::*;
use crate::sqlite::transcript::{ENVELOPE_CODEC, metadata_node_key};

const COLUMNS: &str =
    "node_key,path,position,item_name,node_kind,child_count,value_content_id,logical_pointer";
pub(crate) const CHILDREN_SQL: &str = "SELECT node_key,path,position,item_name,node_kind,child_count,value_content_id,logical_pointer FROM echo_agent_metadata_node WHERE root_content_id=?1 AND parent_key=?2 AND position>?3 ORDER BY position LIMIT ?4";

struct NodeRow {
    key: Vec<u8>,
    path: String,
    position: i64,
    name: Option<String>,
    kind: String,
    count: Option<i64>,
    value: Option<String>,
    pointer: Option<String>,
}
fn node_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<NodeRow> {
    Ok(NodeRow {
        key: row.get(0)?,
        path: row.get(1)?,
        position: row.get(2)?,
        name: row.get(3)?,
        kind: row.get(4)?,
        count: row.get(5)?,
        value: row.get(6)?,
        pointer: row.get(7)?,
    })
}
fn key_text(key: &[u8]) -> String {
    key.iter().map(|byte| format!("{byte:02x}")).collect()
}
fn decode_key(text: &str) -> Result<Vec<u8>> {
    if text.len() != 64 {
        return Err(invalid("invalid metadata node key"));
    }
    let mut result = Vec::with_capacity(32);
    let mut digits = text.chars();
    while let Some(high) = digits.next() {
        let low = digits
            .next()
            .ok_or_else(|| invalid("invalid metadata node key"))?;
        let high = high
            .to_digit(16)
            .ok_or_else(|| invalid("invalid metadata key digit"))?;
        let low = low
            .to_digit(16)
            .ok_or_else(|| invalid("invalid metadata key digit"))?;
        result.push(u8::try_from(high * 16 + low).map_err(|e| invalid(e.to_string()))?);
    }
    Ok(result)
}
fn valid_pointer(path: &str) -> Result<()> {
    if !path.is_empty() && !path.starts_with('/') {
        return Err(invalid("metadata paths must be JSON Pointers"));
    }
    let mut chars = path.chars();
    while let Some(value) = chars.next() {
        if value == '~' && !matches!(chars.next(), Some('0' | '1')) {
            return Err(invalid("invalid JSON Pointer escape"));
        }
    }
    Ok(())
}
fn kind(row: &NodeRow) -> Result<StoreHistoryMetadataKind> {
    use StoreHistoryMetadataKind as K;
    if row.key.as_slice() != metadata_node_key(&row.path).as_slice() || row.position < 0 {
        return Err(invalid("metadata node key/path/position mismatch"));
    }
    let value = match row.kind.as_str() {
        "object" => K::Object,
        "array" => K::Array,
        "json" => K::Json,
        "text" => K::Text,
        "native" => K::Native,
        "projection" => K::Projection,
        _ => return Err(invalid("unknown metadata node kind")),
    };
    let container = matches!(value, K::Object | K::Array);
    let scalar = matches!(value, K::Json | K::Text);
    let logical = matches!(value, K::Native | K::Projection);
    if container != row.count.is_some()
        || scalar != row.value.is_some()
        || logical != row.pointer.is_some()
        || row.count.is_some_and(|count| count < 0)
    {
        return Err(invalid("metadata node kind/presence mismatch"));
    }
    Ok(value)
}
fn index_root(connection: &Connection, row: &Header) -> Result<String> {
    if row.native.is_none() {
        return Err(MemoryError::Unsupported(
            "native metadata extensions require a typed native message".into(),
        )
        .into());
    }
    let root = row
        .envelope
        .as_ref()
        .ok_or_else(|| invalid("native metadata envelope is missing"))?;
    if blob_header(connection, root)?.0 != ENVELOPE_CODEC {
        return Err(invalid("unsupported metadata index envelope codec"));
    }
    let key = metadata_node_key("");
    let node=connection.query_row(&format!("SELECT {COLUMNS} FROM echo_agent_metadata_node WHERE root_content_id=?1 AND node_key=?2"),params![root,&key[..]],node_row).optional().map_err(|e|memory_io_error("read metadata index root",e))?.ok_or_else(||invalid("metadata index root is unprepared or missing"))?;
    checked_root_count(&node)?;
    Ok(root.clone())
}

fn checked_root_count(node: &NodeRow) -> Result<i64> {
    if kind(node)? != StoreHistoryMetadataKind::Object
        || !node.path.is_empty()
        || node.position != 0
    {
        return Err(invalid("invalid metadata extension root"));
    }
    node.count
        .ok_or_else(|| invalid("metadata root count is missing"))
}
// A missing extension must not turn a broken parent index into a local-source claim.
// Small object membership is checked with at most 51 index entries. Larger
// objects require explicit child enumeration instead of an unbounded COUNT.
fn verify_missing(connection: &Connection, root: &str, path: &str) -> Result<()> {
    let mut unresolved = path.to_string();
    loop {
        let (parent, component) = unresolved
            .rsplit_once('/')
            .ok_or_else(|| invalid("missing metadata root"))?;
        let row=connection.query_row(&format!("SELECT {COLUMNS} FROM echo_agent_metadata_node WHERE root_content_id=?1 AND path=?2"),params![root,parent],node_row).optional().map_err(|e|memory_io_error("read missing metadata ancestor",e))?;
        if let Some(row) = row {
            match kind(&row)? {
                StoreHistoryMetadataKind::Array => {
                    let index = component
                        .parse::<u64>()
                        .map_err(|e| invalid(e.to_string()))?;
                    if index.to_string() != component {
                        return Err(invalid("invalid metadata array position"));
                    }
                    let count = u64::try_from(
                        row.count
                            .ok_or_else(|| invalid("metadata array count missing"))?,
                    )
                    .map_err(|e| invalid(e.to_string()))?;
                    if index < count {
                        return Err(invalid("metadata array index has a required child gap"));
                    }
                    return Ok(());
                }
                StoreHistoryMetadataKind::Object => {
                    let count = row
                        .count
                        .ok_or_else(|| invalid("metadata object count missing"))?;
                    if count > 50 {
                        return Err(invalid(
                            "missing metadata member needs parent enumeration within budget",
                        ));
                    }
                    let actual:i64=connection.query_row("SELECT COUNT(*) FROM (SELECT 1 FROM echo_agent_metadata_node WHERE root_content_id=?1 AND parent_key=?2 LIMIT 51)",params![root,row.key],|record|record.get(0)).map_err(|e|memory_io_error("verify bounded metadata membership",e))?;
                    if actual != count {
                        return Err(invalid("metadata object index has a child count gap"));
                    }
                    return Ok(());
                }
                StoreHistoryMetadataKind::Native | StoreHistoryMetadataKind::Projection => {
                    return Err(invalid("metadata logical reference is unread, not missing"));
                }
                _ => return Ok(()),
            }
        }
        unresolved = parent.to_string();
    }
}

fn node_reference(snapshot: &str, row: &Header, key: &[u8]) -> Result<String> {
    Ok(reference(
        snapshot,
        row,
        &format!("metadata_node:{}", key_text(key)),
        None,
    )?
    .reference)
}
fn describe(
    connection: &Connection,
    snapshot: &str,
    message: &Header,
    row: NodeRow,
) -> Result<StoreHistoryMetadataNode> {
    let kind = kind(&row)?;
    let field = match kind {
        StoreHistoryMetadataKind::Text => Some("metadata_text"),
        StoreHistoryMetadataKind::Json => Some("metadata_json"),
        _ => None,
    };
    let value = if let Some(field) = field {
        let id = row
            .value
            .as_ref()
            .ok_or_else(|| invalid("metadata scalar content is missing"))?;
        let field = format!("{field}:{}", key_text(&row.key));
        if kind == StoreHistoryMetadataKind::Json {
            Some(json_field(
                connection,
                snapshot,
                message,
                &field,
                Some(id.clone()),
                crate::sqlite::CODEC_JSON,
                2048,
            )?)
        } else {
            let (codec, bytes, sha) = blob_header(connection, id)?;
            if codec != CODEC_TEXT {
                return Err(invalid("metadata text has wrong codec"));
            }
            let reference = physical_reference(connection, snapshot, message, &field, id)?;
            if bytes > 2048 {
                Some(StoreHistoryField::Deferred { reference })
            } else {
                let (_, payload) = get_content(connection, id)?
                    .ok_or_else(|| invalid("metadata text is missing"))?;
                if format!("{:x}", Sha256::digest(&payload)) != sha {
                    return Err(invalid("metadata text digest mismatch"));
                }
                Some(StoreHistoryField::Loaded {
                    value: serde_json::Value::String(
                        String::from_utf8(payload).map_err(|e| invalid(e.to_string()))?,
                    ),
                    reference,
                })
            }
        }
    } else {
        None
    };
    Ok(StoreHistoryMetadataNode {
        reference: node_reference(snapshot, message, &row.key)?,
        path: row.path,
        position: row.position.to_string(),
        name: row.name,
        kind,
        child_count: row.count.map(|count| count.to_string()),
        value,
        logical_pointer: row.pointer,
    })
}
pub(super) struct PageRoots(BTreeMap<String, NodeRow>);

impl PageRoots {
    pub(super) fn load(connection: &Connection, rows: &[Header]) -> Result<Self> {
        let roots: BTreeSet<_> = rows
            .iter()
            .filter(|row| row.native.is_some())
            .filter_map(|row| row.envelope.as_deref())
            .collect();
        if roots.is_empty() {
            return Ok(Self(BTreeMap::new()));
        }
        let mut statement = connection
            .prepare_cached(concat!(
                "SELECT node.node_key,node.path,node.position,node.item_name,node.node_kind,node.child_count,",
                "node.value_content_id,node.logical_pointer,node.root_content_id ",
                "FROM json_each(?1) wanted CROSS JOIN echo_agent_metadata_node node ",
                "ON node.root_content_id=wanted.value AND node.node_key=?2",
            ))
            .map_err(|error| memory_io_error("prepare history metadata roots", error))?;
        let rows = statement
            .query_map(
                params![serde_json::to_string(&roots)?, &metadata_node_key("")[..]],
                |row| Ok((row.get(8)?, node_row(row)?)),
            )
            .map_err(|error| memory_io_error("select history metadata roots", error))?;
        rows.collect::<rusqlite::Result<_>>()
            .map(Self)
            .map_err(|error| memory_io_error("read history metadata roots", error).into())
    }

    pub(super) fn extensions_root(
        &self,
        contents: &PageContent,
        snapshot: &str,
        row: &Header,
    ) -> Result<StoreHistoryMetadataRoot> {
        let envelope = row
            .envelope
            .as_ref()
            .ok_or_else(|| invalid("native metadata envelope is missing"))?;
        if contents.blob(envelope)?.head.0 != ENVELOPE_CODEC {
            return Err(invalid("unsupported metadata index envelope codec"));
        }
        let node = self
            .0
            .get(envelope)
            .ok_or_else(|| invalid("metadata index root is unprepared or missing"))?;
        let count = checked_root_count(node)?;
        Ok(StoreHistoryMetadataRoot {
            reference: node_reference(snapshot, row, &node.key)?,
            child_count: count.to_string(),
        })
    }
}

pub(super) fn content_owner(
    connection: &Connection,
    message: &Header,
    field: &str,
) -> Result<Option<String>> {
    let (expected, text) = if let Some(key) = field.strip_prefix("metadata_text:") {
        ("text", key)
    } else if let Some(key) = field.strip_prefix("metadata_json:") {
        ("json", key)
    } else {
        return Err(invalid("metadata node references are not body references"));
    };
    let key = decode_key(text)?;
    let root = index_root(connection, message)?;
    let row=connection.query_row(&format!("SELECT {COLUMNS} FROM echo_agent_metadata_node WHERE root_content_id=?1 AND node_key=?2"),params![root,key],node_row).optional().map_err(|e|memory_io_error("read metadata scalar owner",e))?.ok_or_else(||invalid("metadata scalar owner is missing"))?;
    kind(&row)?;
    if row.kind != expected {
        return Err(invalid("metadata body purpose changed"));
    }
    Ok(row.value)
}
fn owner_message(
    connection: &Connection,
    frozen: &Snapshot,
    conversation: &str,
    id: i64,
) -> Result<Header> {
    let row = connection
        .query_row(
            &format!("SELECT {HEADER} FROM echo_agent_message WHERE conversation_id=?1 AND id=?2"),
            params![conversation, id],
            header,
        )
        .optional()
        .map_err(|e| memory_io_error("read metadata message owner", e))?
        .ok_or_else(|| invalid("metadata message is missing"))?;
    if Some(row.ordinal) > frozen.o {
        return Err(invalid("metadata message is outside its frozen prefix"));
    }
    Ok(row)
}
impl SqliteConversationStore {
    pub(crate) fn history_metadata_nodes<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryMetadataNodesRequest,
    ) -> BoxFuture<'a, Result<StoreHistoryMetadataNodes>> {
        let database = self.database.clone();
        let db = database.database_id().to_string();
        Box::pin(async move {
            database.read(Some(context),move |connection|read_snapshot(connection,|connection| {
            if request.selectors.len()>100 || !(1024..=8*1024*1024).contains(&request.byte_budget) {return Err(invalid("invalid metadata lookup limits"));}
            let frozen=validate(connection,&db,&request.conversation_id,&request.snapshot)?;
            let mut response=StoreHistoryMetadataNodes {snapshot:public_snapshot(&frozen,request.snapshot.clone())?,items:Vec::new()};
            for selector in request.selectors {
                valid_pointer(&selector.path)?;
                let id=selector.message_id.parse::<i64>().map_err(|e|invalid(e.to_string()))?;
                if id<=0 || id.to_string()!=selector.message_id {return Err(invalid("invalid metadata message identity"));}
                let message=owner_message(connection,&frozen,&request.conversation_id,id)?;let root=index_root(connection,&message)?;
                let row=connection.query_row(&format!("SELECT {COLUMNS} FROM echo_agent_metadata_node WHERE root_content_id=?1 AND path=?2"),params![root,selector.path],node_row).optional().map_err(|e|memory_io_error("lookup metadata path",e))?;
                if row.is_none() {verify_missing(connection,&root,&selector.path)?;}
                let node=row.map(|row|describe(connection,&request.snapshot,&message,row)).transpose()?;
                response.items.push(StoreHistoryMetadataLookup {message_id:message.id.to_string(),version_id:message.native.ok_or_else(||invalid("metadata version missing"))?,envelope_id:root,path:selector.path,node});
                if serde_json::to_vec(&response)?.len()>request.byte_budget {return Err(invalid("metadata lookup exceeds byte budget; use fewer selectors"));}
            }
            if serde_json::to_vec(&response)?.len()>request.byte_budget {return Err(invalid("metadata lookup exceeds byte budget"));}Ok(response)
        })).await
        })
    }
    pub(crate) fn history_metadata_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryMetadataPageRequest,
    ) -> BoxFuture<'a, Result<StoreHistoryMetadataPage>> {
        let database = self.database.clone();
        let db = database.database_id().to_string();
        Box::pin(async move {
            database.read(Some(context),move |connection|read_snapshot(connection,|connection| {
            if !(1..=50).contains(&request.limit) || !(1024..=8*1024*1024).contains(&request.byte_budget) {return Err(invalid("invalid metadata page limits"));}
            let frozen=validate(connection,&db,&request.conversation_id,&request.snapshot)?;let reference:Reference=parse("hr2",&request.reference)?;
            let key=decode_key(reference.f.strip_prefix("metadata_node:").ok_or_else(||invalid("expected a metadata node reference"))?)?;
            if reference.s!=digest(&request.snapshot) || reference.i.is_some() {return Err(invalid("metadata reference scope/purpose changed"));}
            let message=owner_message(connection,&frozen,&request.conversation_id,reference.m)?;
            if message.native!=reference.n || message.envelope!=reference.a {return Err(invalid("metadata reference version changed"));}
            let root=index_root(connection,&message)?;
            let parent=connection.query_row(&format!("SELECT {COLUMNS} FROM echo_agent_metadata_node WHERE root_content_id=?1 AND node_key=?2"),params![root,key],node_row).optional().map_err(|e|memory_io_error("read metadata parent",e))?.ok_or_else(||invalid("metadata parent is missing"))?;
            let count=parent.count.unwrap_or(0);kind(&parent)?;
            let after=match request.after.as_deref() {None=>-1,Some(value)=> {let cursor:PartCursor=parse("hm1",value)?;if cursor.reference!=digest(&request.reference) || cursor.position<0 || cursor.position>=count {return Err(invalid("metadata cursor is outside its parent"));}cursor.position}};
            let mut page=StoreHistoryMetadataPage {snapshot:public_snapshot(&frozen,request.snapshot.clone())?,message_id:message.id.to_string(),version_id:message.native.clone().ok_or_else(||invalid("metadata native version missing"))?,reference:request.reference.clone(),node:describe(connection,&request.snapshot,&message,parent)?,items:Vec::new(),has_more:false,next_after:None};
            let take=i64::try_from(request.limit+1).map_err(|e|invalid(e.to_string()))?;
            let mut statement=connection.prepare(CHILDREN_SQL).map_err(|e|memory_io_error("prepare metadata children",e))?;
            let mut rows=statement.query(params![root,key,after,take]).map_err(|e|memory_io_error("read metadata children",e))?;
            let mut expected=after.checked_add(1).ok_or_else(||invalid("metadata position overflow"))?;let mut stopped_early=false;
            while let Some(row)=rows.next().map_err(|e|memory_io_error("read metadata child row",e))? {
                let row=node_row(row).map_err(|e|memory_io_error("decode metadata child",e))?;
                if row.position!=expected || row.position>=count {return Err(invalid("metadata child position/count gap"));}
                if page.items.len()==request.limit {stopped_early=true;break;}
                page.items.push(describe(connection,&request.snapshot,&message,row)?);expected=expected.checked_add(1).ok_or_else(||invalid("metadata position overflow"))?;
                page.has_more=expected<count;page.next_after=if page.has_more {Some(token("hm1",&PartCursor {reference:digest(&request.reference),position:expected-1})?)}else{None};
                if serde_json::to_vec(&page)?.len()>request.byte_budget {page.items.pop();if page.items.is_empty(){return Err(invalid("metadata child exceeds byte budget"));}let last=page.items.last().ok_or_else(||invalid("metadata page made no progress"))?.position.parse::<i64>().map_err(|e|invalid(e.to_string()))?;page.has_more=true;page.next_after=Some(token("hm1",&PartCursor {reference:digest(&request.reference),position:last})?);stopped_early=true;break;}
            }
            if !stopped_early && expected<count {return Err(invalid("metadata children ended before their declared count"));}
            if serde_json::to_vec(&page)?.len()>request.byte_budget {return Err(invalid("metadata page exceeds byte budget"));}Ok(page)
        })).await
        })
    }
}
