//! SQLite-backed [`RunStore`] implementation.
//!
//! Echo injects this store instead of [`super::JsonlRunStore`]: a production
//! trace must land in the same business database owner as the rest of the
//! session/task state, and a debug/diagnostic feature is not an exception that
//! may fall back to line-oriented JSONL files.
//!
//! Layout (columns transcribed verbatim from
//! `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/chapters/01-数据库表设计.md`):
//!
//! - `echo_agent_trace_run` — one row per run. The payload content stores the
//!   [`Run`] **without its event list**: the header keeps the mutable head
//!   fields (identity, session/turn correlation, status, input, final output,
//!   error, token usage, timings, timestamps) plus the durable event count.
//!   Events are never inlined here, so a run with tens of thousands of events
//!   does not turn every header update into a rewrite of the whole history.
//! - `echo_agent_trace_event` — one row per event, addressed by the
//!   `(scope_id, trace_run_id, position)` keyset with `position` encoded as the
//!   8-byte big-endian sequence used everywhere else in this format. Appending
//!   one event inserts one row and updates the header; it never rewrites the
//!   accumulated event rows.
//!
//! Semantics are the ones [`super::JsonlRunStore`] provides, because callers
//! (react loop, subagent traces, diagnostics) already rely on them:
//! [`RunStore::save`] merges with the persisted head, preserves a terminal
//! status, preserves an already longer event history, applies the content
//! retention policy and prunes to [`SqliteRunStore::DEFAULT_MAX_RUNS`];
//! [`RunStore::load`] returns the header plus the ordered events;
//! [`RunStore::list_by_session`], [`RunStore::list_all`],
//! [`RunStore::list_by_parent_run`] read small summaries newest-first; the
//! `list_all` limit and session/parent filters run in SQL before decoding;
//! [`RunStore::append_event`] and [`RunStore::finalize_run`] mutate one run
//! under the row's own `(scope_id, trace_run_id)` identity.
//!
//! The rows are scoped by `scope_id` (workspace id, or a stable `user` marker
//! for the user-level database) so one database may hold several workspaces
//! without mixing their traces. `created_at` is the run start time formatted in
//! fixed-width UTC nanoseconds, so the `idx_trace_run_page` index doubles as the
//! newest-first page order.

use chrono::{DateTime, Utc};
use echo_core::utils::retention::ContentRetentionPolicy;
use serde::{Deserialize, Serialize};

use crate::error::ReactError;
use crate::sqlite::rusqlite::{OptionalExtension, params};
use crate::sqlite::{
    CODEC_JSON, DatabaseKind, SqliteDatabase, decode_sequence, encode_sequence, get_content,
    put_json, read_verified_content_range,
};

use super::{
    Result, Run, RunEvent, RunStatus, RunStore, RunSummary, TraceEventContentPage,
    TraceEventContentRef, TraceEventPage, TraceEventPageItem, TraceEventSnapshot, TraceRunHeader,
    TraceRunHeaderPage, apply_run_finalization, apply_run_retention, is_terminal,
    validate_terminal_status,
};

/// DDL for the trace tables, transcribed verbatim from the table-design chapter.
///
/// Every statement is `IF NOT EXISTS`, so [`ensure_trace_schema`] is idempotent
/// and safe to run while opening a database that already carries these tables.
pub const TRACE_RUN_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_agent_trace_run (
    scope_id TEXT NOT NULL,
    trace_run_id TEXT NOT NULL,
    status TEXT NOT NULL,
    session_id TEXT NOT NULL,
    parent_run_id TEXT,
    summary_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL,
    event_count BLOB NOT NULL CHECK (typeof(event_count)='blob' AND length(event_count)=8),
    history_epoch TEXT NOT NULL,
    PRIMARY KEY (scope_id, trace_run_id)
);
CREATE INDEX IF NOT EXISTS idx_trace_run_page ON echo_agent_trace_run(scope_id, created_at, trace_run_id);
CREATE INDEX IF NOT EXISTS idx_trace_run_session ON echo_agent_trace_run(scope_id, session_id, created_at, trace_run_id);
CREATE INDEX IF NOT EXISTS idx_trace_run_parent ON echo_agent_trace_run(scope_id, parent_run_id, created_at, trace_run_id);

CREATE TABLE IF NOT EXISTS echo_agent_trace_event (
    scope_id TEXT NOT NULL,
    trace_run_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    descriptor_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    position BLOB NOT NULL CHECK (typeof(position) = 'blob' AND length(position) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (scope_id, trace_run_id, position),
    FOREIGN KEY (scope_id, trace_run_id) REFERENCES echo_agent_trace_run(scope_id, trace_run_id) ON DELETE CASCADE
);
"#;

/// The stable scope marker for databases that are not workspace-scoped.
const USER_SCOPE: &str = "user";

/// Create the trace tables in `database` (idempotent).
pub fn ensure_trace_schema(database: &SqliteDatabase) -> Result<()> {
    database.transaction_blocking(None, |transaction| {
        transaction.execute_batch(TRACE_RUN_DDL).map_err(|error| {
            ReactError::Other(format!("create SQLite trace schema failed: {error}"))
        })
    })
}

/// Persisted run head: the complete [`Run`] **minus** its event list.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredRunHeader {
    run: Run,
    event_count: u64,
}

/// Small immutable witness for the queryable head and captured event bound.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredRunSummary {
    summary: RunSummary,
    event_count: u64,
}

/// Which event rows a save has to write.
enum EventPlan {
    /// The persisted history is longer than the incoming one; keep it untouched.
    KeepExisting,
    /// Replace every event row with this list.
    Rewrite(Vec<RunEvent>),
}

/// SQLite-backed [`RunStore`].
#[derive(Clone)]
pub struct SqliteRunStore {
    database: SqliteDatabase,
    scope_id: String,
    retention: ContentRetentionPolicy,
    max_runs: usize,
}

impl SqliteRunStore {
    /// Bound the number of retained runs per scope, mirroring `JsonlRunStore`.
    pub const DEFAULT_MAX_RUNS: usize = 1_024;

    /// Derive the trace scope a database owner should use.
    ///
    /// A workspace database scopes by its identified workspace; the user-level
    /// database uses one constant so global rows never collide with workspace
    /// rows even when a workspace id is absent.
    pub fn scope_for(database: &SqliteDatabase) -> String {
        match database.kind() {
            DatabaseKind::Workspace => database
                .workspace_id()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .unwrap_or(USER_SCOPE)
                .to_string(),
            DatabaseKind::User => USER_SCOPE.to_string(),
        }
    }

    /// Create a store over `database` and make sure the trace tables exist.
    pub fn new(database: SqliteDatabase, scope_id: impl Into<String>) -> Result<Self> {
        let scope_id = scope_id.into();
        if scope_id.trim().is_empty() {
            return Err(ReactError::Other(
                "SQLite trace scope id must not be empty".to_string(),
            ));
        }
        ensure_trace_schema(&database)?;
        Ok(Self {
            database,
            scope_id,
            retention: ContentRetentionPolicy::default(),
            max_runs: Self::DEFAULT_MAX_RUNS,
        })
    }

    /// Convenience constructor that derives the scope from the database owner.
    pub fn for_database(database: SqliteDatabase) -> Result<Self> {
        let scope_id = Self::scope_for(&database);
        Self::new(database, scope_id)
    }

    /// Apply a custom content-retention policy to writes and reads.
    pub fn with_retention_policy(mut self, retention: ContentRetentionPolicy) -> Self {
        self.retention = retention;
        self
    }

    /// Bound the durable runs retained for this scope.
    pub fn with_max_runs(mut self, max_runs: usize) -> Self {
        self.max_runs = max_runs.max(1);
        self
    }

    /// The scope these rows belong to.
    pub fn scope_id(&self) -> &str {
        &self.scope_id
    }

    /// The database owner these rows live in.
    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    /// Run one blocking operation on the shared SQLite owner.
    async fn blocking<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Self) -> Result<T> + Send + 'static,
    {
        let store = self.clone();
        tokio::task::spawn_blocking(move || operation(store))
            .await
            .map_err(|error| ReactError::Other(format!("SQLite trace task failed: {error}")))?
    }

    fn save_sync(&self, run: Run) -> Result<()> {
        let mut incoming = run;
        apply_run_retention(&mut incoming, &self.retention);
        self.database.transaction_blocking(None, |transaction| {
            let existing = load_header(transaction, &self.scope_id, &incoming.run_id)?;
            let (mut header, plan, event_count) = plan_save(existing, incoming);
            header.events.clear();
            write_header(
                transaction,
                &self.scope_id,
                &header,
                event_count,
                matches!(&plan, EventPlan::Rewrite(_)),
            )?;
            if let EventPlan::Rewrite(events) = plan {
                replace_events(transaction, &self.scope_id, &header.run_id, &events)?;
            }
            prune_runs(transaction, &self.scope_id, self.max_runs)?;
            Ok(())
        })
    }

    fn load_sync(&self, run_id: &str) -> Result<Option<Run>> {
        self.database.read_blocking(None, |connection| {
            let Some(header) = load_header(connection, &self.scope_id, run_id)? else {
                return Ok(None);
            };
            let mut run = header.run;
            run.events = load_events(connection, &self.scope_id, run_id)?;
            if u64::try_from(run.events.len()).unwrap_or(u64::MAX) != header.event_count {
                return Err(ReactError::Other(
                    "SQLite trace event rows disagree with current event count".into(),
                ));
            }
            apply_run_retention(&mut run, &self.retention);
            Ok(Some(run))
        })
    }

    fn summaries_sync(
        &self,
        session: Option<&str>,
        parent: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<RunSummary>> {
        self.database.read_blocking(None, |connection| {
            // Choose a separate indexed statement for each public query, rather
            // than filtering a whole scope's decoded headers or using OR filters.
            let (sql, key) = if let Some(session)=session {
                ("SELECT summary_content_id,trace_run_id,status,session_id,parent_run_id,event_count FROM echo_agent_trace_run WHERE scope_id=?1 AND session_id=?2 ORDER BY created_at DESC,trace_run_id DESC LIMIT ?3",session)
            } else if let Some(parent)=parent {
                ("SELECT summary_content_id,trace_run_id,status,session_id,parent_run_id,event_count FROM echo_agent_trace_run WHERE scope_id=?1 AND parent_run_id=?2 ORDER BY created_at DESC,trace_run_id DESC LIMIT ?3",parent)
            } else {
                ("SELECT summary_content_id,trace_run_id,status,session_id,parent_run_id,event_count FROM echo_agent_trace_run WHERE scope_id=?1 AND ?2='' ORDER BY created_at DESC,trace_run_id DESC LIMIT ?3","")
            };
            let bound=limit.map(|limit|i64::try_from(limit).unwrap_or(i64::MAX)).unwrap_or(i64::MAX);
            let mut statement=connection.prepare(sql).map_err(|error|ReactError::Other(format!("prepare SQLite trace summaries: {error}")))?;
            let mut rows=statement.query(params![self.scope_id,key,bound]).map_err(|error|ReactError::Other(error.to_string()))?;
            let mut summaries=Vec::new();
            while let Some(row)=rows.next().map_err(|error|ReactError::Other(error.to_string()))? {
                let id:String=row.get(0).map_err(|error|ReactError::Other(error.to_string()))?;
                let payload=read_small_json_content(connection,&id,65_536)?;
                let witness:StoredRunSummary=serde_json::from_slice(&payload).map_err(|error|ReactError::Other(format!("decode SQLite trace summary: {error}")))?;
                let mut summary=witness.summary;
                let event_count:Vec<u8>=row.get(5).map_err(sql_error)?;
                if witness.event_count!=decode_sequence(&event_count)? {return Err(page_error("trace summary event boundary disagrees with its row"));}
                let run_id:String=row.get(1).map_err(|error|ReactError::Other(error.to_string()))?;
                let status:String=row.get(2).map_err(|error|ReactError::Other(error.to_string()))?;
                let session:String=row.get(3).map_err(|error|ReactError::Other(error.to_string()))?;
                let parent:Option<String>=row.get(4).map_err(|error|ReactError::Other(error.to_string()))?;
                if summary.run_id!=run_id || status_token(summary.status)!=status || summary.session_id!=session || summary.parent_run_id!=parent {
                    return Err(ReactError::Other("SQLite trace summary disagrees with current indexed identity/status".into()));
                }
                summary.input_preview=self.retention.sanitize_text(&summary.input_preview).chars().take(80).collect();
                summaries.push(summary);
            }
            Ok(summaries)
        })
    }

    fn append_event_sync(&self, run_id: &str, event: RunEvent) -> Result<()> {
        let mut safe_event = event;
        safe_event.apply_retention(&self.retention);
        self.database.transaction_blocking(None, |transaction| {
            let Some(mut header) = load_header(transaction, &self.scope_id, run_id)? else {
                return Err(run_not_found(run_id));
            };
            let position = next_position(transaction, &self.scope_id, run_id)?;
            let content_id = put_event_content(transaction, &safe_event)?;
            insert_event(
                transaction,
                &self.scope_id,
                run_id,
                position,
                &content_id,
                event_type(&safe_event),
            )?;
            // `push_event` only updates the run-level aggregates here because the
            // header never carries the event list.
            header.run.push_event(safe_event);
            let event_count = position.saturating_add(1);
            write_header(transaction, &self.scope_id, &header.run, event_count, false)?;
            Ok(())
        })
    }

    fn finalize_sync(
        &self,
        run_id: &str,
        status: RunStatus,
        output: Option<&str>,
        error: Option<&str>,
    ) -> Result<bool> {
        validate_terminal_status(status)?;
        self.database.transaction_blocking(None, |transaction| {
            let Some(header) = load_header(transaction, &self.scope_id, run_id)? else {
                return Ok(false);
            };
            let existing_count = usize::try_from(header.event_count).unwrap_or(usize::MAX);
            let mut run = header.run;
            run.events = load_events(transaction, &self.scope_id, run_id)?;
            apply_run_finalization(&mut run, status, output, error, &self.retention);
            let tail = run
                .events
                .get(existing_count..)
                .unwrap_or_default()
                .to_vec();
            let event_count = u64::try_from(run.events.len()).unwrap_or(u64::MAX);
            let mut header_run = run;
            header_run.events.clear();
            write_header(transaction, &self.scope_id, &header_run, event_count, false)?;
            if !tail.is_empty() {
                let mut position = next_position(transaction, &self.scope_id, &header_run.run_id)?;
                for event in tail {
                    let content_id = put_event_content(transaction, &event)?;
                    insert_event(
                        transaction,
                        &self.scope_id,
                        &header_run.run_id,
                        position,
                        &content_id,
                        event_type(&event),
                    )?;
                    position = position.saturating_add(1);
                }
            }
            Ok(true)
        })
    }
}

#[async_trait::async_trait]
impl RunStore for SqliteRunStore {
    async fn save(&self, run: Run) -> Result<()> {
        self.blocking(move |store| store.save_sync(run)).await
    }

    async fn load(&self, run_id: &str) -> Result<Option<Run>> {
        let run_id = run_id.to_string();
        self.blocking(move |store| store.load_sync(&run_id)).await
    }

    async fn load_trace_header(&self, run_id: &str) -> Result<Option<TraceRunHeader>> {
        let run_id = run_id.to_owned();
        self.blocking(move |store| {
            store.database.read_blocking(None, |connection| {
                let view = connection.unchecked_transaction().map_err(sql_error)?;
                selected_header(&view, &store, &run_id)
            })
        })
        .await
    }

    async fn list_trace_headers_page(
        &self,
        parent_run_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<TraceRunHeaderPage> {
        let parent_run_id = parent_run_id.to_owned();
        let cursor = cursor.map(str::to_owned);
        self.blocking(move |store| {
            store.database.read_blocking(None, |connection| {
                let view = connection.unchecked_transaction().map_err(sql_error)?;
                read_header_page(&view, &store, &parent_run_id, cursor.as_deref(), limit)
            })
        })
        .await
    }

    async fn read_event_page(
        &self,
        snapshot: &TraceEventSnapshot,
        cursor: Option<&str>,
        max_events: usize,
        max_bytes: usize,
    ) -> Result<TraceEventPage> {
        let snapshot = snapshot.clone();
        let cursor = cursor.map(str::to_owned);
        self.blocking(move |store| {
            store.database.read_blocking(None, |connection| {
                let view = connection.unchecked_transaction().map_err(sql_error)?;
                read_event_page(
                    &view,
                    &store,
                    &snapshot,
                    cursor.as_deref(),
                    max_events,
                    max_bytes,
                )
            })
        })
        .await
    }

    async fn read_event_content(
        &self,
        reference: &TraceEventContentRef,
        offset: u64,
        limit: usize,
    ) -> Result<TraceEventContentPage> {
        let reference = reference.clone();
        self.blocking(move |store| {
            store.database.read_blocking(None, |connection| {
                let view = connection.unchecked_transaction().map_err(sql_error)?;
                validate_snapshot(&view, &store, &reference.snapshot)?;
                if !(1..=65_536).contains(&limit)
                    || offset > reference.byte_length
                    || reference.position >= reference.snapshot.event_count
                {
                    return Err(page_error("invalid trace content range"));
                }
                let (event_type, current) =
                    event_reference(&view, &reference.snapshot, reference.position)?;
                if current != reference {
                    return Err(page_error(
                        "trace content reference disagrees with its scoped event",
                    ));
                }
                let _ = event_type;
                let bytes =
                    read_verified_content_range(&view, &reference.content_id, offset, limit)?
                        .ok_or_else(|| page_error("trace event content is missing"))?;
                let next = offset
                    .checked_add(
                        u64::try_from(bytes.len())
                            .map_err(|error| page_error(&error.to_string()))?,
                    )
                    .ok_or_else(|| page_error("trace content offset overflow"))?;
                if next > reference.byte_length
                    || (bytes.is_empty() && next < reference.byte_length)
                {
                    return Err(page_error(
                        "trace content range disagrees with canonical byte length",
                    ));
                }
                Ok(TraceEventContentPage {
                    bytes,
                    next_offset: (next < reference.byte_length).then_some(next),
                    complete: next == reference.byte_length,
                })
            })
        })
        .await
    }

    async fn list_by_session(&self, session_id: &str) -> Result<Vec<RunSummary>> {
        let session_id = session_id.to_owned();
        self.blocking(move |store| store.summaries_sync(Some(&session_id), None, None))
            .await
    }
    async fn list_all(&self, limit: usize) -> Result<Vec<RunSummary>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.blocking(move |store| store.summaries_sync(None, None, Some(limit)))
            .await
    }
    async fn list_by_parent_run(&self, parent_run_id: &str) -> Result<Vec<RunSummary>> {
        let parent_run_id = parent_run_id.to_owned();
        self.blocking(move |store| store.summaries_sync(None, Some(&parent_run_id), None))
            .await
    }

    /// Insert exactly one event row and move the run head forward.
    async fn append_event(&self, run_id: &str, event: RunEvent) -> Result<()> {
        let run_id = run_id.to_string();
        self.blocking(move |store| store.append_event_sync(&run_id, event))
            .await
    }

    async fn finalize_run(
        &self,
        run_id: &str,
        status: RunStatus,
        output: Option<&str>,
        error: Option<&str>,
    ) -> Result<bool> {
        let run_id = run_id.to_string();
        let output = output.map(str::to_string);
        let error = error.map(str::to_string);
        self.blocking(move |store| {
            store.finalize_sync(&run_id, status, output.as_deref(), error.as_deref())
        })
        .await
    }
}

fn sql_error(error: crate::sqlite::rusqlite::Error) -> ReactError {
    ReactError::Other(format!("SQLite trace page: {error}"))
}

fn page_error(message: &str) -> ReactError {
    ReactError::Other(format!("SQLite trace page: {message}"))
}

fn put_event_content(
    connection: &crate::sqlite::rusqlite::Connection,
    event: &RunEvent,
) -> Result<String> {
    put_json(connection, CODEC_JSON, event)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct StoredEventDescriptor {
    scope_id: String,
    run_id: String,
    position: u64,
    event_type: String,
    content_id: String,
    byte_length: u64,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
struct HeaderCursor {
    store_id: String,
    scope_id: String,
    parent_run_id: String,
    upper: (String, String),
    before: Option<(String, String)>,
}

fn read_header_page(
    connection: &crate::sqlite::rusqlite::Connection,
    store: &SqliteRunStore,
    parent: &str,
    cursor: Option<&str>,
    limit: usize,
) -> Result<TraceRunHeaderPage> {
    if !(1..=256).contains(&limit) {
        return Err(page_error("trace header page limit is outside 1..=256"));
    }
    let mut cursor = if let Some(cursor) = cursor {
        let cursor: HeaderCursor = serde_json::from_str(
            cursor
                .strip_prefix("trace-head-v1:")
                .ok_or_else(|| page_error("invalid trace header cursor"))?,
        )
        .map_err(|error| page_error(&error.to_string()))?;
        if cursor.store_id != store.database.database_id()
            || cursor.scope_id != store.scope_id
            || cursor.parent_run_id != parent
            || cursor
                .before
                .as_ref()
                .is_some_and(|key| key > &cursor.upper)
        {
            return Err(page_error(
                "trace header cursor belongs to another store/parent or forwards beyond its upper key",
            ));
        }
        cursor
    } else {
        let upper:Option<(String,String)>=connection.query_row("SELECT created_at,trace_run_id FROM echo_agent_trace_run WHERE scope_id=?1 AND parent_run_id=?2 ORDER BY created_at DESC,trace_run_id DESC LIMIT 1",params![store.scope_id,parent],|row|Ok((row.get(0)?,row.get(1)?))).optional().map_err(sql_error)?;
        let Some(upper) = upper else {
            return Ok(TraceRunHeaderPage {
                items: Vec::new(),
                next_cursor: None,
                complete: true,
            });
        };
        HeaderCursor {
            store_id: store.database.database_id().to_owned(),
            scope_id: store.scope_id.clone(),
            parent_run_id: parent.to_owned(),
            upper,
            before: None,
        }
    };
    let before = cursor.before.as_ref().unwrap_or(&cursor.upper);
    let sql = if cursor.before.is_none() {
        "SELECT created_at,trace_run_id FROM echo_agent_trace_run WHERE scope_id=?1 AND parent_run_id=?2 AND (created_at,trace_run_id)<= (?3,?4) AND (created_at,trace_run_id)<= (?5,?6) ORDER BY created_at DESC,trace_run_id DESC LIMIT ?7"
    } else {
        "SELECT created_at,trace_run_id FROM echo_agent_trace_run WHERE scope_id=?1 AND parent_run_id=?2 AND (created_at,trace_run_id)<= (?3,?4) AND (created_at,trace_run_id)< (?5,?6) ORDER BY created_at DESC,trace_run_id DESC LIMIT ?7"
    };
    let mut statement = connection.prepare(sql).map_err(sql_error)?;
    let rows = statement
        .query_map(
            params![
                store.scope_id,
                parent,
                cursor.upper.0,
                cursor.upper.1,
                before.0,
                before.1,
                i64::try_from(limit + 1).map_err(|error| page_error(&error.to_string()))?
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .map_err(sql_error)?;
    let keys = rows
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(sql_error)?;
    let has_more = keys.len() > limit;
    let mut items = Vec::new();
    for key in keys.into_iter().take(limit) {
        let header = selected_header(connection, store, &key.1)?
            .ok_or_else(|| page_error("selected trace header disappeared"))?;
        if header.summary.parent_run_id.as_deref() != Some(parent) {
            return Err(page_error(
                "selected trace header disagrees with parent roster",
            ));
        }
        items.push(header);
        cursor.before = Some(key);
    }
    let next_cursor = if has_more {
        Some(format!(
            "trace-head-v1:{}",
            serde_json::to_string(&cursor).map_err(|error| page_error(&error.to_string()))?
        ))
    } else {
        None
    };
    Ok(TraceRunHeaderPage {
        items,
        next_cursor,
        complete: !has_more,
    })
}

fn event_type(event: &RunEvent) -> &'static str {
    match event {
        RunEvent::BudgetDecision { .. } => "budget_decision",
        RunEvent::LlmCall { .. } => "llm_call",
        RunEvent::ContextCompression { .. } => "context_compression",
        RunEvent::ToolCall { .. } => "tool_call",
        RunEvent::ToolExecutionSkipped { .. } => "tool_execution_skipped",
        RunEvent::ToolResult { .. } => "tool_result",
        RunEvent::ToolError { .. } => "tool_error",
        RunEvent::Error { .. } => "error",
        RunEvent::Checkpoint { .. } => "checkpoint",
        RunEvent::CheckpointResumed { .. } => "checkpoint_resumed",
        RunEvent::TranscriptProjectionSettlement { .. } => "transcript_projection_settlement",
        RunEvent::PermissionDecision { .. } => "permission_decision",
        RunEvent::FileRead { .. } => "file_read",
        RunEvent::FileEdit { .. } => "file_edit",
        RunEvent::TestRun { .. } => "test_run",
        RunEvent::PhaseTransition { .. } => "phase_transition",
        RunEvent::SubagentRun { .. } => "subagent_run",
    }
}

type SelectedHeaderRow = (String, String, String, Option<String>, Vec<u8>, String);

fn selected_header(
    connection: &crate::sqlite::rusqlite::Connection,
    store: &SqliteRunStore,
    run_id: &str,
) -> Result<Option<TraceRunHeader>> {
    let row: Option<SelectedHeaderRow> = connection.query_row(
        "SELECT summary_content_id,status,session_id,parent_run_id,event_count,history_epoch FROM echo_agent_trace_run WHERE scope_id=?1 AND trace_run_id=?2",
        params![store.scope_id, run_id],
        |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?)),
    ).optional().map_err(sql_error)?;
    let Some((content_id, status, session, parent, count, epoch)) = row else {
        return Ok(None);
    };
    let witness: StoredRunSummary =
        serde_json::from_slice(&read_small_json_content(connection, &content_id, 65_536)?)
            .map_err(|error| page_error(&format!("decode selected trace summary: {error}")))?;
    let mut summary = witness.summary;
    let count = decode_sequence(&count)?;
    if count != witness.event_count {
        return Err(page_error(
            "selected trace event boundary disagrees with its immutable summary",
        ));
    }
    if summary.run_id != run_id
        || status_token(summary.status) != status
        || summary.session_id != session
        || summary.parent_run_id != parent
        || epoch.is_empty()
    {
        return Err(page_error(
            "selected trace summary disagrees with current indexed identity/status",
        ));
    }
    summary.input_preview = store
        .retention
        .sanitize_text(&summary.input_preview)
        .chars()
        .take(80)
        .collect();
    Ok(Some(TraceRunHeader {
        summary,
        snapshot: TraceEventSnapshot {
            store_id: store.database.database_id().to_owned(),
            scope_id: store.scope_id.clone(),
            run_id: run_id.to_owned(),
            history_epoch: epoch,
            event_count: count,
        },
    }))
}

fn validate_snapshot(
    connection: &crate::sqlite::rusqlite::Connection,
    store: &SqliteRunStore,
    snapshot: &TraceEventSnapshot,
) -> Result<()> {
    if snapshot.store_id != store.database.database_id() || snapshot.scope_id != store.scope_id {
        return Err(page_error(
            "trace snapshot belongs to another database or scope",
        ));
    }
    let row: Option<(String, Vec<u8>)> = connection.query_row(
        "SELECT history_epoch,event_count FROM echo_agent_trace_run WHERE scope_id=?1 AND trace_run_id=?2",
        params![store.scope_id,snapshot.run_id], |row|Ok((row.get(0)?,row.get(1)?)),
    ).optional().map_err(sql_error)?;
    let Some((epoch, count)) = row else {
        return Err(page_error("trace snapshot run is missing"));
    };
    if epoch != snapshot.history_epoch || decode_sequence(&count)? < snapshot.event_count {
        return Err(page_error(
            "trace snapshot was replaced or points beyond the current event boundary",
        ));
    }
    Ok(())
}

type EventReferenceRow = (String, String, String, i64, i64, Vec<u8>, String);

fn event_reference(
    connection: &crate::sqlite::rusqlite::Connection,
    snapshot: &TraceEventSnapshot,
    position: u64,
) -> Result<(String, TraceEventContentRef)> {
    let row: Option<EventReferenceRow> = connection.query_row(
        "SELECT e.event_type,e.payload_content_id,c.codec,c.byte_length,length(c.payload),c.sha256,e.descriptor_content_id FROM echo_agent_trace_event e JOIN echo_agent_content_blob c ON c.content_id=e.payload_content_id WHERE e.scope_id=?1 AND e.trace_run_id=?2 AND e.position=?3",
        params![snapshot.scope_id,snapshot.run_id,encode_sequence(position).to_vec()],
        |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get(6)?)),
    ).optional().map_err(sql_error)?;
    let Some((event_type, content_id, codec, bytes, physical, sha, descriptor)) = row else {
        return Err(page_error("selected trace event or its content is missing"));
    };
    if codec != CODEC_JSON
        || bytes < 0
        || bytes != physical
        || sha.len() != 32
        || event_type.len() > 64
    {
        return Err(page_error(
            "invalid selected trace event content descriptor",
        ));
    }
    let reference = TraceEventContentRef {
        snapshot: snapshot.clone(),
        position,
        content_id,
        byte_length: u64::try_from(bytes).map_err(|error| page_error(&error.to_string()))?,
        sha256: sha.iter().map(|byte| format!("{byte:02x}")).collect(),
    };
    let witness: StoredEventDescriptor =
        serde_json::from_slice(&read_small_json_content(connection, &descriptor, 4096)?)
            .map_err(|error| page_error(&error.to_string()))?;
    let expected = StoredEventDescriptor {
        scope_id: snapshot.scope_id.clone(),
        run_id: snapshot.run_id.clone(),
        position,
        event_type: event_type.clone(),
        content_id: reference.content_id.clone(),
        byte_length: reference.byte_length,
        sha256: reference.sha256.clone(),
    };
    if witness != expected {
        return Err(page_error(
            "trace event descriptor disagrees with its indexed row/content",
        ));
    }
    Ok((event_type, reference))
}

#[derive(Serialize, Deserialize)]
struct EventCursor {
    snapshot: TraceEventSnapshot,
    next_position: u64,
}

fn read_event_page(
    connection: &crate::sqlite::rusqlite::Connection,
    store: &SqliteRunStore,
    snapshot: &TraceEventSnapshot,
    cursor: Option<&str>,
    max_events: usize,
    max_bytes: usize,
) -> Result<TraceEventPage> {
    if !(1..=256).contains(&max_events) || !(1..=65_536).contains(&max_bytes) {
        return Err(page_error(
            "trace page budgets are outside 1..=256 events / 1..=65536 bytes",
        ));
    }
    validate_snapshot(connection, store, snapshot)?;
    let start = if let Some(cursor) = cursor {
        let cursor: EventCursor = serde_json::from_str(
            cursor
                .strip_prefix("trace-page-v1:")
                .ok_or_else(|| page_error("invalid trace event cursor"))?,
        )
        .map_err(|error| page_error(&error.to_string()))?;
        if cursor.snapshot != *snapshot || cursor.next_position >= snapshot.event_count {
            return Err(page_error(
                "trace cursor belongs to another snapshot or forwards beyond its boundary",
            ));
        }
        cursor.next_position
    } else {
        0
    };
    let mut statement = connection.prepare("SELECT position FROM echo_agent_trace_event WHERE scope_id=?1 AND trace_run_id=?2 AND position>=?3 AND position<?4 ORDER BY position LIMIT ?5").map_err(sql_error)?;
    let positions = statement
        .query_map(
            params![
                snapshot.scope_id,
                snapshot.run_id,
                encode_sequence(start).to_vec(),
                encode_sequence(snapshot.event_count).to_vec(),
                i64::try_from(max_events).map_err(|error| page_error(&error.to_string()))?
            ],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .map_err(sql_error)?;
    let mut items = Vec::new();
    let mut consumed = 0usize;
    let mut next = start;
    for position in positions {
        let position = decode_sequence(&position.map_err(sql_error)?)?;
        if position != next {
            return Err(page_error("trace event timeline has a gap"));
        }
        let (kind, reference) = event_reference(connection, snapshot, position)?;
        let byte_length = usize::try_from(reference.byte_length)
            .map_err(|error| page_error(&error.to_string()))?;
        if byte_length <= max_bytes && byte_length > max_bytes.saturating_sub(consumed) {
            break;
        }

        let canonical_json = if byte_length <= max_bytes {
            let bytes = read_json_content(connection, &reference.content_id)?;
            let json = String::from_utf8(bytes).map_err(|error| page_error(&error.to_string()))?;
            let event: RunEvent =
                serde_json::from_str(&json).map_err(|error| page_error(&error.to_string()))?;
            if event_type(&event) != kind {
                return Err(page_error("trace event type disagrees with decoded event"));
            }
            consumed = consumed
                .checked_add(json.len())
                .ok_or_else(|| page_error("trace page byte count overflow"))?;
            Some(json)
        } else {
            None
        };
        items.push(TraceEventPageItem {
            position,
            event_type: kind,
            canonical_json,
            content_ref: reference,
        });
        next = next
            .checked_add(1)
            .ok_or_else(|| page_error("trace event position overflow"))?;
    }
    if items.is_empty() && next < snapshot.event_count {
        return Err(page_error("trace event timeline is missing its next row"));
    }
    let complete = next == snapshot.event_count;
    let next_cursor = if complete {
        None
    } else {
        Some(format!(
            "trace-page-v1:{}",
            serde_json::to_string(&EventCursor {
                snapshot: snapshot.clone(),
                next_position: next
            })
            .map_err(|error| page_error(&error.to_string()))?
        ))
    };
    Ok(TraceEventPage {
        snapshot: snapshot.clone(),
        items,
        next_cursor,
        complete,
    })
}

fn run_not_found(run_id: &str) -> ReactError {
    ReactError::Other(format!("run '{run_id}' not found"))
}

/// Decide the persisted head and event plan for one incoming run.
///
/// This mirrors `merge_run` for a store whose head carries the aggregates but
/// not the events: a longer persisted history wins (and the incoming head keeps
/// the persisted aggregates), and an already terminal run keeps its terminal
/// state, so a late or replayed save can never resurrect a finished run.
fn plan_save(existing: Option<StoredRunHeader>, mut incoming: Run) -> (Run, EventPlan, u64) {
    let incoming_count = u64::try_from(incoming.events.len()).unwrap_or(u64::MAX);
    let Some(existing) = existing else {
        let events = std::mem::take(&mut incoming.events);
        return (incoming, EventPlan::Rewrite(events), incoming_count);
    };
    let keep_existing_events = existing.event_count > incoming_count;
    if keep_existing_events {
        incoming.events.clear();
        incoming.token_usage = existing.run.token_usage;
        incoming.timings.llm_duration_ms = existing.run.timings.llm_duration_ms;
    }
    if is_terminal(existing.run.status) {
        incoming.status = existing.run.status;
        incoming.final_output = existing.run.final_output;
        incoming.error = existing.run.error;
        incoming.finished_at = existing.run.finished_at;
    }
    if keep_existing_events {
        (incoming, EventPlan::KeepExisting, existing.event_count)
    } else {
        let count = u64::try_from(incoming.events.len()).unwrap_or(u64::MAX);
        let events = std::mem::take(&mut incoming.events);
        (incoming, EventPlan::Rewrite(events), count)
    }
}

/// One run head, read from its content reference.
fn load_header(
    connection: &crate::sqlite::rusqlite::Connection,
    scope_id: &str,
    run_id: &str,
) -> Result<Option<StoredRunHeader>> {
    let content_id = connection
        .query_row(
            "SELECT payload_content_id,status,session_id,parent_run_id,event_count FROM echo_agent_trace_run \
             WHERE scope_id = ?1 AND trace_run_id = ?2",
            params![scope_id, run_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_,Vec<u8>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(|error| {
            ReactError::Other(format!(
                "read SQLite trace head for '{run_id}' failed: {error}"
            ))
        })?;
    let Some((content_id, status, session, parent, event_count)) = content_id else {
        return Ok(None);
    };
    let payload = read_json_content(connection, &content_id)?;
    let header: StoredRunHeader = serde_json::from_slice(&payload).map_err(|error| {
        ReactError::Other(format!(
            "decode SQLite trace head for '{run_id}' failed: {error}"
        ))
    })?;
    if header.run.run_id != run_id
        || status_token(header.run.status) != status
        || header.run.session_id != session
        || header.run.parent_run_id != parent
        || header.event_count != decode_sequence(&event_count)?
        || !header.run.events.is_empty()
    {
        return Err(ReactError::Other(
            "SQLite trace header disagrees with current indexed identity/status".into(),
        ));
    }
    Ok(Some(header))
}

/// Every event of one run, in `position` order.
fn load_events(
    connection: &crate::sqlite::rusqlite::Connection,
    scope_id: &str,
    run_id: &str,
) -> Result<Vec<RunEvent>> {
    let mut statement = connection
        .prepare(
            "SELECT payload_content_id FROM echo_agent_trace_event \
             WHERE scope_id = ?1 AND trace_run_id = ?2 ORDER BY position",
        )
        .map_err(|error| {
            ReactError::Other(format!("prepare SQLite trace events failed: {error}"))
        })?;
    let mut rows = statement
        .query(params![scope_id, run_id])
        .map_err(|error| ReactError::Other(format!("query SQLite trace events failed: {error}")))?;
    let mut events = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| ReactError::Other(format!("read SQLite trace events failed: {error}")))?
    {
        let content_id: String = row.get(0).map_err(|error| {
            ReactError::Other(format!("read SQLite trace event identity failed: {error}"))
        })?;
        let payload = read_json_content(connection, &content_id)?;
        let event: RunEvent = serde_json::from_slice(&payload).map_err(|error| {
            ReactError::Other(format!(
                "decode SQLite trace event of '{run_id}' failed: {error}"
            ))
        })?;
        events.push(event);
    }
    Ok(events)
}

fn read_json_content(
    connection: &crate::sqlite::rusqlite::Connection,
    content_id: &str,
) -> Result<Vec<u8>> {
    let Some((codec, payload)) = get_content(connection, content_id)? else {
        return Err(ReactError::Other(format!(
            "SQLite trace content '{content_id}' is missing"
        )));
    };
    if codec != CODEC_JSON {
        return Err(ReactError::Other(format!(
            "SQLite trace content '{content_id}' has unexpected codec '{codec}'"
        )));
    }
    Ok(payload)
}

fn read_small_json_content(
    connection: &crate::sqlite::rusqlite::Connection,
    content_id: &str,
    limit: i64,
) -> Result<Vec<u8>> {
    let row:Option<(String,i64,i64)>=connection.query_row("SELECT codec,byte_length,length(payload) FROM echo_agent_content_blob WHERE content_id=?1",[content_id],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional().map_err(sql_error)?;
    let Some((codec, length, physical)) = row else {
        return Err(page_error("small trace content is missing"));
    };
    if codec != CODEC_JSON || length < 0 || length != physical || length > limit {
        return Err(page_error(
            "small trace content descriptor exceeds its bound or disagrees with stored bytes",
        ));
    }
    read_json_content(connection, content_id)
}

/// Insert or update one run head; `created_at` stays at the first observed
/// start time so the page order cannot be rewritten by a later save.
fn write_header(
    transaction: &crate::sqlite::rusqlite::Transaction<'_>,
    scope_id: &str,
    run: &Run,
    event_count: u64,
    reset_events: bool,
) -> Result<()> {
    let header = StoredRunHeader {
        run: {
            let mut head = run.clone();
            head.events.clear();
            head
        },
        event_count,
    };
    let content_id = put_json(transaction, CODEC_JSON, &header)?;
    let summary_content_id = put_json(
        transaction,
        CODEC_JSON,
        &StoredRunSummary {
            summary: run.summary(),
            event_count,
        },
    )?;
    transaction
        .execute(
            "INSERT INTO echo_agent_trace_run \
                 (scope_id, trace_run_id, status, payload_content_id, created_at, session_id, parent_run_id, summary_content_id, event_count, history_epoch) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT(scope_id, trace_run_id) DO UPDATE SET \
                 status = excluded.status, \
                 payload_content_id = excluded.payload_content_id, \
                 session_id = excluded.session_id, parent_run_id = excluded.parent_run_id, \
                 summary_content_id = excluded.summary_content_id, event_count = excluded.event_count, \
                 history_epoch = CASE WHEN ?11 THEN excluded.history_epoch ELSE echo_agent_trace_run.history_epoch END",
            params![
                scope_id,
                run.run_id,
                status_token(run.status),
                content_id,
                created_at_text(run.started_at),
                run.session_id, run.parent_run_id, summary_content_id, encode_sequence(event_count).to_vec(), uuid::Uuid::new_v4().to_string(), reset_events,
            ],
        )
        .map_err(|error| {
            ReactError::Other(format!(
                "write SQLite trace head '{}' failed: {error}",
                run.run_id
            ))
        })?;
    Ok(())
}

fn replace_events(
    transaction: &crate::sqlite::rusqlite::Transaction<'_>,
    scope_id: &str,
    run_id: &str,
    events: &[RunEvent],
) -> Result<()> {
    transaction
        .execute(
            "DELETE FROM echo_agent_trace_event WHERE scope_id = ?1 AND trace_run_id = ?2",
            params![scope_id, run_id],
        )
        .map_err(|error| {
            ReactError::Other(format!(
                "replace SQLite trace events '{run_id}' failed: {error}"
            ))
        })?;
    for (index, event) in events.iter().enumerate() {
        let position = u64::try_from(index).unwrap_or(u64::MAX);
        let content_id = put_event_content(transaction, event)?;
        insert_event(
            transaction,
            scope_id,
            run_id,
            position,
            &content_id,
            event_type(event),
        )?;
    }
    Ok(())
}

fn insert_event(
    transaction: &crate::sqlite::rusqlite::Transaction<'_>,
    scope_id: &str,
    run_id: &str,
    position: u64,
    content_id: &str,
    event_type: &str,
) -> Result<()> {
    let (length, sha): (i64, Vec<u8>) = transaction
        .query_row(
            "SELECT byte_length,sha256 FROM echo_agent_content_blob WHERE content_id=?1",
            [content_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(sql_error)?;
    if length < 0 || sha.len() != 32 {
        return Err(page_error("invalid new trace event body descriptor"));
    }
    let descriptor = StoredEventDescriptor {
        scope_id: scope_id.to_owned(),
        run_id: run_id.to_owned(),
        position,
        event_type: event_type.to_owned(),
        content_id: content_id.to_owned(),
        byte_length: u64::try_from(length).map_err(|error| page_error(&error.to_string()))?,
        sha256: sha.iter().map(|byte| format!("{byte:02x}")).collect(),
    };
    let descriptor_content_id = put_json(transaction, CODEC_JSON, &descriptor)?;
    transaction
        .execute(
            "INSERT INTO echo_agent_trace_event \
                 (scope_id, trace_run_id, position, payload_content_id, event_type, descriptor_content_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                scope_id,
                run_id,
                encode_sequence(position).to_vec(),
                content_id, event_type, descriptor_content_id
            ],
        )
        .map_err(|error| {
            ReactError::Other(format!(
                "insert SQLite trace event {position} of '{run_id}' failed: {error}"
            ))
        })?;
    Ok(())
}

/// Next free event position for one run (`MAX(position) + 1`, or `0`).
fn next_position(
    transaction: &crate::sqlite::rusqlite::Transaction<'_>,
    scope_id: &str,
    run_id: &str,
) -> Result<u64> {
    let stored: Option<Vec<u8>> = transaction
        .query_row(
            "SELECT position FROM echo_agent_trace_event \
             WHERE scope_id = ?1 AND trace_run_id = ?2 ORDER BY position DESC LIMIT 1",
            params![scope_id, run_id],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()
        .map_err(|error| {
            ReactError::Other(format!(
                "read SQLite trace event position of '{run_id}' failed: {error}"
            ))
        })?;
    match stored {
        Some(bytes) => {
            let last = decode_sequence(&bytes)?;
            Ok(last.saturating_add(1))
        }
        None => Ok(0),
    }
}

/// Keep at most `max_runs` heads per scope, deleting the oldest first.
fn prune_runs(
    transaction: &crate::sqlite::rusqlite::Transaction<'_>,
    scope_id: &str,
    max_runs: usize,
) -> Result<()> {
    // Collect first: the read cursor must be closed before the deletes below can
    // modify the same table.
    let ids = {
        let mut statement = transaction
            .prepare(
                "SELECT trace_run_id FROM echo_agent_trace_run \
                 WHERE scope_id = ?1 ORDER BY created_at ASC, trace_run_id ASC",
            )
            .map_err(|error| {
                ReactError::Other(format!("prepare SQLite trace pruning failed: {error}"))
            })?;
        let mut rows = statement.query(params![scope_id]).map_err(|error| {
            ReactError::Other(format!("query SQLite trace pruning failed: {error}"))
        })?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next().map_err(|error| {
            ReactError::Other(format!(
                "read SQLite trace pruning identity failed: {error}"
            ))
        })? {
            ids.push(
                row.get::<_, String>(0)
                    .map_err(|error| ReactError::Other(format!("read run id failed: {error}")))?,
            );
        }
        ids
    };
    if ids.len() <= max_runs {
        return Ok(());
    }
    let expired = ids.len().saturating_sub(max_runs);
    for run_id in ids.into_iter().take(expired) {
        transaction
            .execute(
                "DELETE FROM echo_agent_trace_run WHERE scope_id = ?1 AND trace_run_id = ?2",
                params![scope_id, run_id],
            )
            .map_err(|error| {
                ReactError::Other(format!("prune SQLite trace run '{run_id}' failed: {error}"))
            })?;
    }
    Ok(())
}

/// Fixed-width UTC timestamp used for the `created_at` page order.
fn created_at_text(started_at: DateTime<Utc>) -> String {
    started_at.format("%Y-%m-%dT%H:%M:%S%.9fZ").to_string()
}

/// Stable on-disk spelling of a run status (`RunStatus`'s serde spelling).
fn status_token(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Pending => "pending",
        RunStatus::Running => "running",
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::DatabaseKind;

    fn temp_database(
        path: &std::path::Path,
    ) -> std::result::Result<SqliteDatabase, Box<dyn std::error::Error>> {
        Ok(SqliteDatabase::open_workspace_core(
            path,
            "trace-test-generation",
            "workspace-trace",
        )?)
    }

    fn make_run(run_id: &str, session_id: &str) -> Run {
        Run {
            run_id: run_id.to_string(),
            parent_run_id: None,
            agent_name: "echo".to_string(),
            model: "test-model".to_string(),
            provider: Some("test-provider".to_string()),
            turn_id: Some(format!("turn-{run_id}")),
            execution_id: None,
            session_id: session_id.to_string(),
            status: RunStatus::Running,
            input: format!("input of {run_id}"),
            events: Vec::new(),
            final_output: None,
            error: None,
            token_usage: Default::default(),
            timings: Default::default(),
            started_at: Utc::now(),
            finished_at: None,
        }
    }

    fn llm_event(prompt: u32, completion: u32) -> RunEvent {
        RunEvent::LlmCall {
            messages: 1,
            prompt_tokens: prompt,
            completion_tokens: completion,
            cached_prompt_tokens: 0,
            cache_creation_prompt_tokens: 0,
            usage_reported: true,
            estimated_context_tokens: usize::try_from(prompt).unwrap_or(usize::MAX),
            protected_context_tokens: 0,
            protected_message_count: 0,
            context_limit_tokens: 1000,
            context_breakdown: Default::default(),
            cache_fingerprint: Default::default(),
            duration_ms: 7,
        }
    }

    fn canonical(run: &Run) -> serde_json::Value {
        serde_json::to_value(run).unwrap_or(serde_json::Value::Null)
    }

    fn count_rows(database: &SqliteDatabase, sql: &str) -> std::result::Result<i64, ReactError> {
        database.read_blocking(None, |connection| {
            connection
                .query_row(sql, [], |row| row.get::<_, i64>(0))
                .map_err(|error| ReactError::Other(error.to_string()))
        })
    }

    #[tokio::test]
    async fn event_and_parent_pages_do_not_decode_a_hundred_thousand_unselected_bad_bodies()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let store = SqliteRunStore::new(
            temp_database(&directory.path().join("state.sqlite"))?,
            "scope",
        )?;
        let mut run = make_run("selected", "session");
        run.parent_run_id = Some("parent".into());
        run.push_event(llm_event(2, 3));
        store.save(run).await?;
        store.database.transaction_blocking(None,|transaction| {
            let bad=put_json(transaction,CODEC_JSON,&serde_json::json!({"invalid":"unselected authority"}))?;
            let mut insert=transaction.prepare("INSERT INTO echo_agent_trace_event(scope_id,trace_run_id,event_type,descriptor_content_id,position,payload_content_id) VALUES('scope','selected','error',?1,?2,?1)").map_err(sql_error)?;
            for position in 1..=100_000u64 {insert.execute(params![bad,encode_sequence(position).to_vec()]).map_err(sql_error)?;}
            let summary_id:String=transaction.query_row("SELECT summary_content_id FROM echo_agent_trace_run WHERE trace_run_id='selected'",[],|row|row.get(0)).map_err(sql_error)?;
            let mut summary:StoredRunSummary=serde_json::from_slice(&read_json_content(transaction,&summary_id)?).map_err(|error|page_error(&error.to_string()))?;
            summary.event_count=100_001;
            let summary_id=put_json(transaction,CODEC_JSON,&summary)?;
            transaction.execute("UPDATE echo_agent_trace_run SET event_count=?1,summary_content_id=?2 WHERE trace_run_id='selected'",params![encode_sequence(100_001).to_vec(),summary_id]).map_err(sql_error)?;
            transaction.execute("WITH RECURSIVE n(v) AS (SELECT 1 UNION ALL SELECT v+1 FROM n WHERE v<100000) INSERT INTO echo_agent_trace_run(scope_id,trace_run_id,status,session_id,parent_run_id,summary_content_id,payload_content_id,created_at,event_count,history_epoch) SELECT 'scope',printf('unselected-%06d',v),'running','session','parent',?1,?1,'0000',?2,'fixture' FROM n",params![bad,encode_sequence(0).to_vec()]).map_err(sql_error)?;
            Ok(())
        })?;
        let roster = store.list_trace_headers_page("parent", None, 1).await?;
        assert_eq!(roster.items.len(), 1);
        assert_eq!(roster.items[0].summary.run_id, "selected");
        assert!(!roster.complete);
        let header = store
            .load_trace_header("selected")
            .await?
            .ok_or("missing selected header")?;
        let page = store
            .read_event_page(&header.snapshot, None, 1, 4096)
            .await?;
        assert_eq!(page.items.len(), 1);
        assert!(
            page.items[0]
                .canonical_json
                .as_ref()
                .is_some_and(|json| json.contains("llm_call"))
        );
        assert!(!page.complete);
        assert!(
            store
                .read_event_page(&header.snapshot, page.next_cursor.as_deref(), 1, 4096)
                .await
                .is_err()
        );
        assert!(
            store
                .list_trace_headers_page("parent", roster.next_cursor.as_deref(), 1)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn large_event_is_one_exact_reference_with_verified_bounded_ranges()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use sha2::{Digest, Sha256};
        let directory = tempfile::tempdir()?;
        let payload = "文🙂".repeat(1_500_000);
        // This storage/range fixture deliberately retains one >10MB value.
        // The normal 16,384-character policy would truncate it before SQLite
        // sees it; only this store gets the exact fixture character allowance.
        let retention = ContentRetentionPolicy {
            max_string_chars: payload.chars().count(),
            ..ContentRetentionPolicy::default()
        };
        let store = SqliteRunStore::new(
            temp_database(&directory.path().join("state.sqlite"))?,
            "scope",
        )?
        .with_retention_policy(retention);
        let mut run = make_run("large", "session");
        let event = RunEvent::ToolCall {
            call_id: "call".into(),
            name: "large".into(),
            args: Some(serde_json::json!({"payload":payload,"integer":u64::MAX})),
            risk: None,
            duration_ms: 1,
        };
        run.push_event(event.clone());
        store.save(run).await?;
        let header = store
            .load_trace_header("large")
            .await?
            .ok_or("missing header")?;
        let page = store
            .read_event_page(&header.snapshot, None, 1, 1024)
            .await?;
        let item = page.items.first().ok_or("missing event descriptor")?;
        assert!(item.canonical_json.is_none());
        assert!(item.content_ref.byte_length > 10_000_000);
        assert!(page.complete);
        let mut bytes = Vec::new();
        let mut offset = 0;
        loop {
            let part = store
                .read_event_content(&item.content_ref, offset, 65_536)
                .await?;
            assert!(part.bytes.len() <= 65_536);
            bytes.extend(part.bytes);
            if let Some(next) = part.next_offset {
                offset = next;
            } else {
                assert!(part.complete);
                break;
            }
        }
        let digest = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(digest, item.content_ref.sha256);
        assert!(String::from_utf8(bytes.clone())?.contains("18446744073709551615"));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes)?,
            serde_json::to_value(event)?
        );
        store.database.transaction_blocking(None,|transaction| {
            transaction.execute("UPDATE echo_agent_content_blob SET payload=zeroblob(length(payload)) WHERE content_id=?1",[&item.content_ref.content_id]).map_err(sql_error)?;
            Ok(())
        })?;
        assert!(
            store
                .read_event_content(&item.content_ref, 65_536, 1024)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn event_snapshot_is_stable_across_append_and_rejects_replacement_foreign_and_forward_cursors()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let store = SqliteRunStore::new(
            temp_database(&directory.path().join("state.sqlite"))?,
            "scope",
        )?;
        let mut run = make_run("selected", "session");
        for n in 0..3 {
            run.push_event(RunEvent::Checkpoint { id: format!("{n}") });
        }
        store.save(run).await?;
        let header = store
            .load_trace_header("selected")
            .await?
            .ok_or("missing header")?;
        let first = store
            .read_event_page(&header.snapshot, None, 1, 1024)
            .await?;
        store
            .append_event("selected", RunEvent::Checkpoint { id: "later".into() })
            .await?;
        let rest = store
            .read_event_page(&header.snapshot, first.next_cursor.as_deref(), 10, 4096)
            .await?;
        assert_eq!(
            rest.items
                .iter()
                .map(|item| item.position)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(rest.complete);
        let foreign = SqliteRunStore::new(store.database.clone(), "other-scope")?;
        assert!(
            foreign
                .read_event_page(&header.snapshot, None, 1, 1024)
                .await
                .is_err()
        );
        assert!(
            foreign
                .read_event_content(&first.items[0].content_ref, 0, 1)
                .await
                .is_err()
        );
        let forward = format!(
            "trace-page-v1:{}",
            serde_json::to_string(&EventCursor {
                snapshot: header.snapshot.clone(),
                next_position: header.snapshot.event_count
            })?
        );
        assert!(
            store
                .read_event_page(&header.snapshot, Some(&forward), 1, 1024)
                .await
                .is_err()
        );
        let loaded = store
            .load("selected")
            .await?
            .ok_or("missing original full capability")?;
        assert_eq!(loaded.events.len(), 4);
        store.save(loaded).await?;
        assert!(
            store
                .read_event_page(&header.snapshot, first.next_cursor.as_deref(), 1, 1024)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn trace_header_event_and_range_pages_never_block_the_async_executor()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let store = SqliteRunStore::new(
            temp_database(&directory.path().join("state.sqlite"))?,
            "scope",
        )?;
        let mut run = make_run("selected", "session");
        run.push_event(llm_event(1, 2));
        store.save(run).await?;
        let header = store
            .load_trace_header("selected")
            .await?
            .ok_or("missing header")?;
        let page = store
            .read_event_page(&header.snapshot, None, 1, 4096)
            .await?;
        let reference = &page.items.first().ok_or("missing event")?.content_ref;
        for operation in 0..4 {
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
            let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
            let database = store.database.clone();
            let holder = std::thread::spawn(move || {
                database.read_blocking(None, |_| {
                    ready_tx
                        .send(())
                        .map_err(|error| page_error(&error.to_string()))?;
                    release_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .map_err(|error| page_error(&error.to_string()))?;
                    Ok(())
                })
            });
            ready_rx.recv_timeout(std::time::Duration::from_secs(2))?;
            let pending = async {
                match operation {
                    0 => {
                        store.load_trace_header("selected").await?;
                    }
                    1 => {
                        store
                            .read_event_page(&header.snapshot, None, 1, 4096)
                            .await?;
                    }
                    2 => {
                        store.read_event_content(reference, 0, 10).await?;
                    }
                    _ => {
                        store.list_trace_headers_page("none", None, 1).await?;
                    }
                }
                Ok::<(), ReactError>(())
            };
            tokio::pin!(pending);
            tokio::select! {
                result=&mut pending=>{return Err(format!("page operation {operation} blocked executor until database guard expired: {result:?}").into());},
                _=tokio::time::sleep(std::time::Duration::from_millis(10))=>release_tx.send(())?,
            }
            pending.await?;
            holder.join().map_err(|_| "database holder panicked")??;
        }
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_queries_use_summaries_and_filter_before_decoding_unrelated_heads()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let store = SqliteRunStore::new(
            temp_database(&directory.path().join("state.sqlite"))?,
            "workspace-trace",
        )?;
        let old = make_run("old-unrelated", "other-session");
        let mut latest = make_run("latest-wanted", "wanted-session");
        latest.started_at = old.started_at + chrono::TimeDelta::seconds(1);
        latest.parent_run_id = Some("wanted-parent".into());
        store.save(old).await?;
        store.save(latest).await?;
        store.database.transaction_blocking(None,|transaction|{
            let bad=put_json(transaction,CODEC_JSON,&serde_json::json!({"bad":"authority"}))?;
            transaction.execute("UPDATE echo_agent_trace_run SET payload_content_id=?1,summary_content_id=?1 WHERE trace_run_id='old-unrelated'",[bad]).map_err(|error|ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        assert_eq!(
            store
                .list_all(1)
                .await?
                .first()
                .map(|run| run.run_id.as_str()),
            Some("latest-wanted")
        );
        assert_eq!(store.list_by_session("wanted-session").await?.len(), 1);
        assert_eq!(store.list_by_parent_run("wanted-parent").await?.len(), 1);
        assert!(store.list_all(2).await.is_err());
        assert!(store.load("old-unrelated").await.is_err());
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_does_not_block_the_async_executor_while_database_owner_is_busy()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let store = SqliteRunStore::new(
            temp_database(&directory.path().join("state.sqlite"))?,
            "workspace-trace",
        )?;
        store.save(make_run("live", "session")).await?;
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let database = store.database.clone();
        let holder = std::thread::spawn(move || {
            database.read_blocking(None, |_| {
                ready_tx
                    .send(())
                    .map_err(|error| ReactError::Other(error.to_string()))?;
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .map_err(|error| ReactError::Other(error.to_string()))?;
                Ok(())
            })
        });
        ready_rx.recv_timeout(std::time::Duration::from_secs(2))?;
        let pending = store.list_all(1);
        tokio::pin!(pending);
        tokio::select! {
            result=&mut pending=> {return Err(format!("async executor could not release the database owner: {result:?}").into());},
            _=tokio::time::sleep(std::time::Duration::from_millis(10))=>release_tx.send(())?,
        }
        assert_eq!(pending.await?.len(), 1);
        holder.join().map_err(|_| "database holder panicked")??;
        Ok(())
    }

    #[tokio::test]
    async fn saved_run_round_trips_through_reopen_with_lists()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("state.sqlite");
        let run_id = "run-round-trip";
        let mut run = make_run(run_id, "session-a");
        run.push_event(llm_event(10, 5));
        run.push_event(llm_event(2, 1));
        let mut subagent = make_run("run-subagent", "session-a");
        subagent.parent_run_id = Some(run_id.to_string());
        subagent.started_at = run.started_at + chrono::TimeDelta::milliseconds(5);
        let mut other_session = make_run("run-other-session", "session-b");
        other_session.started_at = run.started_at + chrono::TimeDelta::milliseconds(9);

        {
            let store = SqliteRunStore::new(temp_database(&path)?, "workspace-trace")?;
            store.save(run.clone()).await?;
            store.save(subagent.clone()).await?;
            store.save(other_session.clone()).await?;
            let loaded = store.load(run_id).await?.ok_or("run missing after save")?;
            assert_eq!(canonical(&loaded), canonical(&run));
            assert_eq!(loaded.events.len(), 2);
            assert_eq!(loaded.token_usage.prompt_tokens, 12);

            let session = store.list_by_session("session-a").await?;
            assert_eq!(
                session
                    .iter()
                    .map(|summary| summary.run_id.as_str())
                    .collect::<Vec<_>>(),
                vec!["run-subagent", run_id]
            );
            let children = store.list_by_parent_run(run_id).await?;
            assert_eq!(
                children
                    .iter()
                    .map(|summary| summary.run_id.as_str())
                    .collect::<Vec<_>>(),
                vec!["run-subagent"]
            );
            let all = store.list_all(2).await?;
            assert_eq!(all.len(), 2);
            assert_eq!(
                all.first().map(|summary| summary.run_id.as_str()),
                Some("run-other-session")
            );
            assert_eq!(
                all.get(1).map(|summary| summary.run_id.as_str()),
                Some("run-subagent")
            );
            // The head must not carry the event list; events are their own rows.
            let head_events = count_rows(
                store.database(),
                "SELECT COUNT(*) FROM echo_agent_trace_event WHERE trace_run_id = 'run-round-trip'",
            )?;
            assert_eq!(head_events, 2);
            store.database().read_blocking(None, |connection| {
                let payload: Vec<u8> = connection
                    .query_row(
                        "SELECT c.payload FROM echo_agent_trace_run r \
                         JOIN echo_agent_content_blob c ON c.content_id = r.payload_content_id \
                         WHERE r.trace_run_id = 'run-round-trip'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|error| ReactError::Other(error.to_string()))?;
                let header: StoredRunHeader = serde_json::from_slice(&payload)
                    .map_err(|error| ReactError::Other(error.to_string()))?;
                assert!(header.run.events.is_empty());
                assert_eq!(header.event_count, 2);
                Ok(())
            })?;
        }

        // Re-open the same file with a fresh owner and store instance.
        let reopened = SqliteRunStore::new(temp_database(&path)?, "workspace-trace")?;
        let loaded = reopened
            .load(run_id)
            .await?
            .ok_or("run missing after reopen")?;
        assert_eq!(canonical(&loaded), canonical(&run));
        let session = reopened.list_by_session("session-a").await?;
        assert_eq!(session.len(), 2);
        assert_eq!(reopened.list_all(1).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn append_single_event_is_durable_and_load_includes_it()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("state.sqlite");
        let store = SqliteRunStore::new(temp_database(&path)?, "workspace-trace")?;
        let run = make_run("run-append", "session-append");
        store.save(run).await?;
        let event = llm_event(3, 4);
        store.append_event("run-append", event.clone()).await?;

        let loaded = store.load("run-append").await?.ok_or("run missing")?;
        assert_eq!(loaded.events.len(), 1);
        assert_eq!(loaded.token_usage.prompt_tokens, 3);
        assert_eq!(loaded.token_usage.completion_tokens, 4);
        assert_eq!(loaded.timings.llm_duration_ms, 7);

        let event_rows = count_rows(
            &store.database,
            "SELECT COUNT(*) FROM echo_agent_trace_event WHERE trace_run_id = 'run-append'",
        )?;
        assert_eq!(event_rows, 1);
        assert!(matches!(
            store.append_event("run-missing", event).await,
            Err(ReactError::Other(message)) if message.contains("not found")
        ));
        Ok(())
    }

    #[tokio::test]
    async fn finalize_appends_only_the_new_event_and_keeps_terminal_state()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("state.sqlite");
        let store = SqliteRunStore::new(temp_database(&path)?, "workspace-trace")?;
        let mut run = make_run("run-finalize", "session-finalize");
        run.push_event(llm_event(1, 1));
        store.save(run).await?;
        assert!(
            store
                .finalize_run("run-finalize", RunStatus::Failed, None, Some("boom"))
                .await?
        );
        let loaded = store.load("run-finalize").await?.ok_or("run missing")?;
        assert_eq!(loaded.status, RunStatus::Failed);
        assert_eq!(loaded.error.as_deref(), Some("boom"));
        assert_eq!(loaded.events.len(), 2);
        assert!(
            matches!(loaded.events.get(1), Some(RunEvent::Error { message }) if message == "boom")
        );
        // A later terminal save cannot resurrect the finished run.
        let mut replay = loaded.clone();
        replay.status = RunStatus::Completed;
        replay.final_output = Some("late".to_string());
        store.save(replay).await?;
        let reloaded = store.load("run-finalize").await?.ok_or("run missing")?;
        assert_eq!(reloaded.status, RunStatus::Failed);
        assert_eq!(reloaded.final_output, None);
        Ok(())
    }

    #[tokio::test]
    async fn retention_prunes_oldest_runs_per_scope()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("state.sqlite");
        let store = SqliteRunStore::new(temp_database(&path)?, "workspace-trace")?.with_max_runs(2);
        for (index, offset) in [0_i64, 1, 2].into_iter().enumerate() {
            let mut run = make_run(&format!("run-{index}"), "session-retention");
            run.started_at += chrono::TimeDelta::milliseconds(offset);
            store.save(run).await?;
        }
        let remaining = store.list_all(10).await?;
        assert_eq!(remaining.len(), 2);
        assert_eq!(
            remaining
                .iter()
                .map(|summary| summary.run_id.as_str())
                .collect::<Vec<_>>(),
            vec!["run-2", "run-1"]
        );
        assert!(store.load("run-0").await?.is_none());
        Ok(())
    }

    #[test]
    fn schema_creation_is_idempotent_and_uses_the_designed_columns()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let database =
            SqliteDatabase::open_in_memory_core(DatabaseKind::Workspace, "trace", Some("scope"))?;
        ensure_trace_schema(&database)?;
        ensure_trace_schema(&database)?;
        database.read_blocking(None, |connection| {
            let columns = |table: &str| -> std::result::Result<Vec<String>, ReactError> {
                let mut statement = connection
                    .prepare(&format!("PRAGMA table_info({table})"))
                    .map_err(|error| ReactError::Other(error.to_string()))?;
                let mut rows = statement
                    .query([])
                    .map_err(|error| ReactError::Other(error.to_string()))?;
                let mut names = Vec::new();
                while let Some(row) = rows
                    .next()
                    .map_err(|error| ReactError::Other(error.to_string()))?
                {
                    names.push(
                        row.get::<_, String>(1)
                            .map_err(|error| ReactError::Other(error.to_string()))?,
                    );
                }
                Ok(names)
            };
            assert_eq!(
                columns("echo_agent_trace_run")?,
                vec![
                    "scope_id",
                    "trace_run_id",
                    "status",
                    "session_id",
                    "parent_run_id",
                    "summary_content_id",
                    "payload_content_id",
                    "created_at",
                    "event_count",
                    "history_epoch"
                ]
            );
            assert_eq!(
                columns("echo_agent_trace_event")?,
                vec![
                    "scope_id",
                    "trace_run_id",
                    "event_type",
                    "descriptor_content_id",
                    "position",
                    "payload_content_id"
                ]
            );
            Ok(())
        })?;
        Ok(())
    }
}
