//! SQLite persistent Store (FTS5 full-text search + optional vector search)
//!
//! Production-grade persistent storage, based on SQLite + FTS5 full-text search engine,
//! with optional vector similarity retrieval integration.
//!
//! ## Storage structure
//!
//! | Table | Purpose |
//! |----|------|
//! | `store_items` | KV main table (namespace, key, value, timestamps) |
//! | `store_fts` | FTS5 full-text index (auto-synced) |
//! | `store_vectors` | Vector table (optional, stores embedding vectors) |
//!
//! ## Quick start
//!
//! ```rust,no_run
//! use echo_core::error::Result;
//! use echo_state::memory::store::Store;
//! use echo_state::memory::SqliteStore;
//! use std::sync::Arc;
//!
//! # async fn example() -> Result<()> {
//! // Basic usage: FTS5 full-text search
//! let store = Arc::new(SqliteStore::new("~/.echo-agent/memory.db")?);
//!
//! store.put(&["alice", "memories"], "pref-001", serde_json::json!({
//!     "content": "User prefers dark theme",
//!     "importance": 8
//! })).await?;
//!
//! // FTS5 full-text search
//! let items = store.search(&["alice", "memories"], "dark theme", 5).await?;
//!
//! // With hybrid search (requires Embedder)
//! use echo_state::memory::{Embedder, HttpEmbedder};
//! let embedder: Arc<dyn Embedder> = Arc::new(HttpEmbedder::from_env());
//! let store = Arc::new(SqliteStore::with_embedder("~/.echo-agent/memory.db", embedder)?);
//! let items = store
//!     .search_with(&["alice", "memories"], echo_state::memory::SearchQuery::hybrid("theme preference", 5))
//!     .await?;
//! # Ok(())
//! # }
//! ```

use super::store::{namespace_key, parse_namespace_key};
use crate::sqlite::SqliteDatabase;
use crate::util::{expand_tilde, memory_io_error};
use echo_core::error::{MemoryError, Result};
pub use echo_core::memory::embedder::Embedder;
pub use echo_core::memory::store::{
    SearchMode, SearchQuery, Store, StoreCompareAndPutOutcome, StoreItem,
};
use echo_core::utils::time::now_secs;
use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tracing::{debug, info, warn};

// ── SqliteStore ─────────────────────────────────────────────────────────────

/// SQLite persistent Store with FTS5 full-text search and optional vector search.
///
/// Uses a single `Mutex<Connection>` to avoid opening a new connection on every
/// put/get/delete/search (P1-2.5).  SQLite serialises all writes anyway, so a
/// single connection eliminates `SQLITE_BUSY` storms under concurrent access.
pub struct SqliteStore {
    embedder: Option<Arc<dyn Embedder>>,
    conn: Arc<Mutex<Connection>>,
}

struct PreparedStoreWrite {
    value: Value,
    value_json: String,
    search_text: String,
    now: i64,
    vector_bytes: Option<Vec<u8>>,
}

impl SqliteStore {
    /// Open or create a SQLite database, auto-create tables and FTS5 index
    pub fn new(path: impl AsRef<Path>) -> Result<Self> {
        Self::open(path, None)
    }

    /// Open or create a SQLite database with vector search enabled
    pub fn with_embedder(path: impl AsRef<Path>, embedder: Arc<dyn Embedder>) -> Result<Self> {
        Self::open(path, Some(embedder))
    }

    fn open(path: impl AsRef<Path>, embedder: Option<Arc<dyn Embedder>>) -> Result<Self> {
        let path = expand_tilde(path.as_ref());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| memory_io_error("failed to create directory", e))?;
        }

        let conn = Self::open_connection_at(&path)?;
        Self::init_tables(&conn)?;

        let item_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM store_items", [], |row| row.get(0))
            .map_err(|e| memory_io_error("failed to count stored items", e))?;

        info!(
            path = %path.display(),
            items = item_count,
            vector = embedder.is_some(),
            "SqliteStore initialized"
        );

        Ok(Self {
            embedder,
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn open_connection_at(path: &Path) -> Result<Connection> {
        let conn = Connection::open(path)
            .map_err(|e| memory_io_error("failed to open SQLite database", e))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA cache_size=10000;
             PRAGMA temp_store=MEMORY;
             PRAGMA busy_timeout=5000;",
        )
        .map_err(|e| memory_io_error("SQLite PRAGMA settings failed", e))?;
        Ok(conn)
    }

    async fn run_db<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().map_err(|error| {
                MemoryError::IoError(format!("SqliteStore lock poisoned: {error}"))
            })?;
            operation(&mut guard)
        })
        .await
        .map_err(|error| {
            MemoryError::IoError(format!("SQLite store operation task failed: {error}"))
        })?
    }

    fn write_transaction_value(
        transaction: &Transaction<'_>,
        namespace: &str,
        key: &str,
        prepared: &PreparedStoreWrite,
    ) -> Result<()> {
        let importance = prepared
            .value
            .get("importance")
            .and_then(Value::as_f64)
            .unwrap_or(5.0);
        let expires_at = prepared
            .value
            .get("expires_at")
            .and_then(Value::as_u64)
            .map(i64::try_from)
            .transpose()
            .map_err(|_| {
                MemoryError::SerializationError("expires_at exceeds SQLite range".to_string())
            })?;
        transaction
            .execute(
                "INSERT INTO store_items (namespace, key, value, created_at, updated_at, importance, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)
                 ON CONFLICT(namespace, key) DO UPDATE SET
                    value = excluded.value,
                    updated_at = excluded.updated_at,
                    importance = excluded.importance,
                    expires_at = excluded.expires_at",
                params![namespace, key, prepared.value_json, prepared.now, importance, expires_at],
            )
            .map_err(|error| memory_io_error("failed to write to main table", error))?;
        transaction
            .execute(
                "DELETE FROM store_fts WHERE namespace = ?1 AND key = ?2",
                params![namespace, key],
            )
            .map_err(|error| memory_io_error("failed to delete FTS index", error))?;
        transaction
            .execute(
                "INSERT INTO store_fts (namespace, key, content) VALUES (?1, ?2, ?3)",
                params![namespace, key, prepared.search_text],
            )
            .map_err(|error| memory_io_error("failed to write FTS index", error))?;
        match prepared.vector_bytes.as_deref() {
            Some(bytes) => transaction
                .execute(
                    "INSERT INTO store_vectors (namespace, key, vector)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(namespace, key) DO UPDATE SET vector = excluded.vector",
                    params![namespace, key, bytes],
                )
                .map_err(|error| memory_io_error("failed to write to vector table", error))?,
            None => transaction
                .execute(
                    "DELETE FROM store_vectors WHERE namespace = ?1 AND key = ?2",
                    params![namespace, key],
                )
                .map_err(|error| memory_io_error("failed to clear stale vector", error))?,
        };
        Ok(())
    }

    fn init_tables(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS store_items (
                namespace TEXT NOT NULL,
                key       TEXT NOT NULL,
                value     TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (namespace, key)
            );

            CREATE INDEX IF NOT EXISTS idx_store_ns ON store_items(namespace);",
        )
        .map_err(|e| memory_io_error("failed to create main table", e))?;

        // ── Schema migration: add importance/last_accessed/expires_at columns ──
        // SQLite doesn't support IF NOT EXISTS for ALTER TABLE, so ignore "duplicate column" errors only.
        for col_sql in [
            "ALTER TABLE store_items ADD COLUMN importance REAL NOT NULL DEFAULT 5.0",
            "ALTER TABLE store_items ADD COLUMN last_accessed INTEGER",
            "ALTER TABLE store_items ADD COLUMN expires_at INTEGER",
        ] {
            if let Err(error) = conn.execute_batch(col_sql) {
                let msg = error.to_string();
                // Only ignore "duplicate column" errors (column already exists)
                if !msg.contains("duplicate column") {
                    return Err(memory_io_error("schema migration failed", error).into());
                }
            }
        }

        // FTS5 full-text index (content= external content table mode is not suitable for this scenario; use independent table)
        conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS store_fts USING fts5(
                namespace,
                key,
                content,
                tokenize='unicode61'
            );",
        )
        .map_err(|e| memory_io_error("failed to create FTS5 index", e))?;

        // Vector table (optional, for cosine similarity retrieval)
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS store_vectors (
                namespace TEXT NOT NULL,
                key       TEXT NOT NULL,
                vector    BLOB NOT NULL,
                PRIMARY KEY (namespace, key)
            );",
        )
        .map_err(|e| memory_io_error("failed to create vector table", e))?;

        Self::verify_schema(conn)?;
        Ok(())
    }

    fn verify_schema(conn: &Connection) -> Result<()> {
        let mut statement = conn
            .prepare("PRAGMA table_info(store_items)")
            .map_err(|error| memory_io_error("failed to inspect store schema", error))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            })
            .map_err(|error| memory_io_error("failed to query store schema", error))?;
        let mut columns = HashMap::new();
        for row in rows {
            let (name, data_type) =
                row.map_err(|error| memory_io_error("failed to read store schema", error))?;
            columns.insert(name, data_type.to_ascii_uppercase());
        }
        for (name, expected_type) in [
            ("namespace", "TEXT"),
            ("key", "TEXT"),
            ("value", "TEXT"),
            ("created_at", "INTEGER"),
            ("updated_at", "INTEGER"),
            ("importance", "REAL"),
            ("last_accessed", "INTEGER"),
            ("expires_at", "INTEGER"),
        ] {
            match columns.get(name) {
                Some(actual_type) if actual_type == expected_type => {}
                Some(actual_type) => {
                    return Err(MemoryError::SerializationError(format!(
                        "store_items.{name} has type {actual_type}, expected {expected_type}"
                    ))
                    .into());
                }
                None => {
                    return Err(MemoryError::SerializationError(format!(
                        "store_items is missing required column {name}"
                    ))
                    .into());
                }
            }
        }
        for table in ["store_fts", "store_vectors"] {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)",
                    params![table],
                    |row| row.get(0),
                )
                .map_err(|error| memory_io_error("failed to verify auxiliary table", error))?;
            if !exists {
                return Err(MemoryError::SerializationError(format!(
                    "required auxiliary table {table} is missing"
                ))
                .into());
            }
        }
        Ok(())
    }

    /// Extract searchable text from a JSON Value
    fn extract_searchable_text(value: &Value) -> String {
        match value {
            Value::String(s) => s.clone(),
            Value::Object(map) => {
                // Prefer the content field
                if let Some(content) = map.get("content").and_then(|v| v.as_str()) {
                    let mut text = content.to_string();
                    // Append tags
                    if let Some(tags) = map.get("tags").and_then(|v| v.as_array()) {
                        for tag in tags {
                            if let Some(t) = tag.as_str() {
                                text.push(' ');
                                text.push_str(t);
                            }
                        }
                    }
                    return text;
                }
                map.values()
                    .map(Self::extract_searchable_text)
                    .collect::<Vec<_>>()
                    .join(" ")
            }
            Value::Array(arr) => arr
                .iter()
                .map(Self::extract_searchable_text)
                .collect::<Vec<_>>()
                .join(" "),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Null => String::new(),
        }
    }

    /// Serialize an f32 vector to bytes (little-endian)
    fn vec_to_bytes(vec: &[f32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(vec.len() * 4);
        for &v in vec {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes
    }

    /// Deserialize bytes back to an f32 vector
    fn bytes_to_vec(bytes: &[u8]) -> Result<Vec<f32>> {
        if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
            return Err(MemoryError::SerializationError(
                "stored embedding has an invalid byte length".to_string(),
            )
            .into());
        }
        let (chunks, _) = bytes.as_chunks::<4>();
        let mut values = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let value = f32::from_le_bytes(*chunk);
            if !value.is_finite() {
                return Err(MemoryError::SerializationError(
                    "stored embedding contains a non-finite value".to_string(),
                )
                .into());
            }
            values.push(value);
        }
        Ok(values)
    }

    /// Cosine similarity
    fn cosine_similarity(a: &[f32], b: &[f32]) -> Result<f32> {
        if a.len() != b.len() || a.is_empty() {
            return Err(MemoryError::SerializationError(format!(
                "embedding dimension mismatch: query {}, stored {}",
                a.len(),
                b.len()
            ))
            .into());
        }
        let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
        let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm_a == 0.0 || norm_b == 0.0 {
            Err(
                MemoryError::SerializationError("embedding vector has zero magnitude".to_string())
                    .into(),
            )
        } else {
            let similarity = dot / (norm_a * norm_b);
            if similarity.is_finite() {
                Ok(similarity)
            } else {
                Err(MemoryError::SerializationError(
                    "embedding similarity is non-finite".to_string(),
                )
                .into())
            }
        }
    }
}

impl SqliteStore {
    /// Fetch complete items from the main table by key list (unified score)
    /// Fetch complete items from the main table by key list (unified score).
    /// Uses a single `WHERE key IN (...)` instead of N individual SELECTs (P1-2.6).
    fn fetch_items(
        conn: &Connection,
        namespace: &[&str],
        ns_key: &str,
        keys: &[String],
        default_score: Option<f32>,
    ) -> Result<Vec<StoreItem>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders: Vec<String> = (2..=keys.len() + 1).map(|i| format!("?{}", i)).collect();
        let sql = format!(
            "SELECT key, value, created_at, updated_at FROM store_items              WHERE namespace = ?1 AND key IN ({})",
            placeholders.join(", ")
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| {
            echo_core::error::MemoryError::IoError(format!("prepare batch fetch: {}", e))
        })?;
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::with_capacity(keys.len() + 1);
        params.push(Box::new(ns_key.to_string()));
        for k in keys {
            params.push(Box::new(k.clone()));
        }
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            params.iter().map(|p| p.as_ref()).collect();
        let rows = stmt
            .query_map(params_ref.as_slice(), |row| {
                let key: String = row.get(0)?;
                let value_str: String = row.get(1)?;
                let created_at: i64 = row.get(2)?;
                let updated_at: i64 = row.get(3)?;
                Ok((key, value_str, created_at, updated_at))
            })
            .map_err(|e| echo_core::error::MemoryError::IoError(format!("batch fetch: {}", e)))?;
        let mut raw = std::collections::HashMap::with_capacity(keys.len());
        for row in rows {
            let (key, value, created_at, updated_at) =
                row.map_err(|e| memory_io_error("failed to read batch item", e))?;
            raw.insert(key, (value, created_at, updated_at));
        }
        let score_map: std::collections::HashMap<&str, f32> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.as_str(), default_score.unwrap_or(1.0 / (i as f32 + 1.0))))
            .collect();
        let mut results = Vec::with_capacity(raw.len());
        for key in keys {
            if let Some((value_str, created_at, updated_at)) = raw.remove(key) {
                let value = serde_json::from_str::<Value>(&value_str)
                    .map_err(|e| MemoryError::SerializationError(e.to_string()))?;
                let mut item = StoreItem {
                    namespace: namespace.iter().map(|s| s.to_string()).collect(),
                    key: key.clone(),
                    value,
                    created_at: u64::try_from(created_at).map_err(|_| {
                        MemoryError::SerializationError("negative created_at".to_string())
                    })?,
                    updated_at: u64::try_from(updated_at).map_err(|_| {
                        MemoryError::SerializationError("negative updated_at".to_string())
                    })?,
                    score: score_map.get(key.as_str()).copied(),
                    importance: 5.0,
                    last_accessed: None,
                    expires_at: None,
                };
                apply_json_metadata(&mut item);
                results.push(item);
            }
        }
        Ok(results)
    }

    /// Fetch complete items from the main table by (key, score) list.
    /// Uses a single `WHERE key IN (...)` instead of N individual SELECTs (P1-2.6).
    fn fetch_items_with_scores(
        conn: &Connection,
        namespace: &[&str],
        ns_key: &str,
        keys_with_scores: &[(String, Option<f32>)],
    ) -> Result<Vec<StoreItem>> {
        if keys_with_scores.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<&String> = keys_with_scores.iter().map(|(k, _)| k).collect();
        let placeholders: Vec<String> = (2..=keys.len() + 1).map(|i| format!("?{}", i)).collect();
        let sql = format!(
            "SELECT key, value, created_at, updated_at FROM store_items              WHERE namespace = ?1 AND key IN ({})",
            placeholders.join(", ")
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| {
            echo_core::error::MemoryError::IoError(format!("prepare batch fetch: {}", e))
        })?;
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::with_capacity(keys.len() + 1);
        params.push(Box::new(ns_key.to_string()));
        for k in &keys {
            params.push(Box::new((*k).clone()));
        }
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            params.iter().map(|p| p.as_ref()).collect();
        let rows = stmt
            .query_map(params_ref.as_slice(), |row| {
                let key: String = row.get(0)?;
                let value_str: String = row.get(1)?;
                let created_at: i64 = row.get(2)?;
                let updated_at: i64 = row.get(3)?;
                Ok((key, value_str, created_at, updated_at))
            })
            .map_err(|e| echo_core::error::MemoryError::IoError(format!("batch fetch: {}", e)))?;
        let mut raw = std::collections::HashMap::with_capacity(keys.len());
        for row in rows {
            let (key, value, created_at, updated_at) =
                row.map_err(|e| memory_io_error("failed to read scored batch item", e))?;
            raw.insert(key, (value, created_at, updated_at));
        }
        let mut results = Vec::with_capacity(raw.len());
        for (rank, (key, supplied_score)) in keys_with_scores.iter().enumerate() {
            if let Some((value_str, created_at, updated_at)) = raw.remove(key) {
                let value = serde_json::from_str::<Value>(&value_str)
                    .map_err(|e| MemoryError::SerializationError(e.to_string()))?;
                let mut item = StoreItem {
                    namespace: namespace.iter().map(|s| s.to_string()).collect(),
                    key: key.clone(),
                    value,
                    created_at: u64::try_from(created_at).map_err(|_| {
                        MemoryError::SerializationError("negative created_at".to_string())
                    })?,
                    updated_at: u64::try_from(updated_at).map_err(|_| {
                        MemoryError::SerializationError("negative updated_at".to_string())
                    })?,
                    score: supplied_score.or(Some(1.0 / (rank as f32 + 1.0))),
                    importance: 5.0,
                    last_accessed: None,
                    expires_at: None,
                };
                apply_json_metadata(&mut item);
                results.push(item);
            }
        }
        Ok(results)
    }

    async fn semantic_search_impl(
        &self,
        namespace: &[&str],
        query_text: &str,
        limit: usize,
    ) -> Result<Vec<StoreItem>> {
        let ns_key = namespace_key(namespace);
        let embedder = match &self.embedder {
            Some(e) => e,
            None => {
                return Err(echo_core::error::MemoryError::Unsupported(
                    "semantic search requires an embedder-backed SqliteStore".to_string(),
                )
                .into());
            }
        };
        let query_vec = embedder
            .embed(query_text)
            .await
            .map_err(|e| echo_core::error::MemoryError::IoError(format!("embed failed: {}", e)))?;
        let query_namespace = ns_key.clone();
        let rows: Vec<(String, Vec<u8>)> = self
            .run_db(move |conn| {
                let mut stmt = conn
                    .prepare("SELECT key, vector FROM store_vectors WHERE namespace = ?1")
                    .map_err(|e| {
                        echo_core::error::MemoryError::IoError(format!("prepare vectors: {}", e))
                    })?;
                let mut rows = Vec::new();
                let mut q = stmt.query(params![&query_namespace]).map_err(|e| {
                    echo_core::error::MemoryError::IoError(format!("query vectors: {}", e))
                })?;
                while let Some(row) = q.next().map_err(|e| {
                    echo_core::error::MemoryError::IoError(format!("next vector: {}", e))
                })? {
                    let key: String = row.get(0).map_err(|e| {
                        echo_core::error::MemoryError::IoError(format!("get key: {}", e))
                    })?;
                    let blob: Vec<u8> = row.get(1).map_err(|e| {
                        echo_core::error::MemoryError::IoError(format!("get blob: {}", e))
                    })?;
                    rows.push((key, blob));
                }
                Ok(rows)
            })
            .await?;
        if query_vec.is_empty() || query_vec.iter().any(|value| !value.is_finite()) {
            return Err(MemoryError::SerializationError(
                "query embedder returned an empty or non-finite vector".to_string(),
            )
            .into());
        }
        let mut scored = Vec::new();
        for (key, blob) in rows.iter().take(Self::max_candidates()) {
            let vector = Self::bytes_to_vec(blob)?;
            let similarity = Self::cosine_similarity(&query_vec, &vector)?;
            scored.push((similarity, key.clone()));
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        scored.truncate(limit);
        let keys: Vec<String> = scored.iter().map(|(_s, k)| k.clone()).collect();
        let namespace: Vec<String> = namespace.iter().map(|part| (*part).to_string()).collect();
        self.run_db(move |conn| {
            let namespace_refs: Vec<&str> = namespace.iter().map(String::as_str).collect();
            Self::fetch_items(conn, &namespace_refs, &ns_key, &keys, None)
        })
        .await
    }

    fn max_candidates() -> usize {
        10_000
    }
}

impl Store for SqliteStore {
    fn put<'a>(
        &'a self,
        namespace: &'a [&'a str],
        key: &'a str,
        value: Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let ns_key = namespace_key(namespace);
            let value_json = serde_json::to_string(&value)
                .map_err(|e| MemoryError::SerializationError(e.to_string()))?;
            let search_text = Self::extract_searchable_text(&value);
            let now = i64::try_from(now_secs()).map_err(|_| {
                MemoryError::SerializationError(
                    "current timestamp exceeds SQLite range".to_string(),
                )
            })?;

            // Compute the embedding BEFORE opening the transaction. `Connection`
            // holds a `RefCell` cache, so a `Transaction<'_>` is `!Send` — keeping
            // an `.await` (here, the embedder call) alive across it would make the
            // whole future `!Send` and break tokio multi-thread executors.
            let vector_bytes: Option<Vec<u8>> = if let Some(ref embedder) = self.embedder {
                match embedder.embed(&search_text).await {
                    Ok(vec) => {
                        if vec.is_empty() || vec.iter().any(|value| !value.is_finite()) {
                            return Err(MemoryError::SerializationError(
                                "embedder returned an empty or non-finite vector".to_string(),
                            )
                            .into());
                        }
                        let dims = vec.len();
                        let bytes = Self::vec_to_bytes(&vec);
                        debug!(ns = %ns_key, key = %key, dims, "Vector embedding ready");
                        Some(bytes)
                    }
                    Err(e) => {
                        warn!(key = %key, error = %e, "Embedding calculation failed, item will not be added to vector index");
                        None
                    }
                }
            } else {
                None
            };

            let key = key.to_string();
            let prepared = PreparedStoreWrite {
                value,
                value_json,
                search_text,
                now,
                vector_bytes,
            };
            self.run_db(move |conn| {
                let transaction = conn
                    .transaction()
                    .map_err(|error| memory_io_error("failed to begin transaction", error))?;
                Self::write_transaction_value(&transaction, &ns_key, &key, &prepared)?;
                transaction
                    .commit()
                    .map_err(|error| memory_io_error("failed to commit transaction", error))?;
                Ok(())
            })
            .await
        })
    }

    fn compare_and_put<'a>(
        &'a self,
        namespace: &'a [&'a str],
        key: &'a str,
        expected: Option<Value>,
        value: Value,
    ) -> BoxFuture<'a, Result<StoreCompareAndPutOutcome>> {
        Box::pin(async move {
            let ns_key = namespace_key(namespace);
            let value_json = serde_json::to_string(&value)
                .map_err(|error| MemoryError::SerializationError(error.to_string()))?;
            let search_text = Self::extract_searchable_text(&value);
            let now = i64::try_from(now_secs()).map_err(|_| {
                MemoryError::SerializationError(
                    "current timestamp exceeds SQLite range".to_string(),
                )
            })?;
            let vector_bytes = if let Some(ref embedder) = self.embedder {
                match embedder.embed(&search_text).await {
                    Ok(vector) => {
                        if vector.is_empty() || vector.iter().any(|value| !value.is_finite()) {
                            return Err(MemoryError::SerializationError(
                                "embedder returned an empty or non-finite vector".to_string(),
                            )
                            .into());
                        }
                        Some(Self::vec_to_bytes(&vector))
                    }
                    Err(error) => {
                        warn!(key = %key, error = %error, "Embedding calculation failed, item will not be added to vector index");
                        None
                    }
                }
            } else {
                None
            };
            let key = key.to_string();
            let prepared = PreparedStoreWrite {
                value,
                value_json,
                search_text,
                now,
                vector_bytes,
            };
            self.run_db(move |connection| {
                let transaction = connection
                    .transaction()
                    .map_err(|error| memory_io_error("failed to begin transaction", error))?;
                let current_json = transaction
                    .query_row(
                        "SELECT value FROM store_items WHERE namespace = ?1 AND key = ?2",
                        params![ns_key, key],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|error| {
                        memory_io_error("failed to read compare-and-put value", error)
                    })?;
                let current = current_json
                    .map(|json| {
                        serde_json::from_str::<Value>(&json)
                            .map_err(|error| MemoryError::SerializationError(error.to_string()))
                    })
                    .transpose()?;
                if current != expected {
                    return Ok(StoreCompareAndPutOutcome::Mismatch);
                }
                Self::write_transaction_value(&transaction, &ns_key, &key, &prepared)?;
                transaction
                    .commit()
                    .map_err(|error| memory_io_error("failed to commit transaction", error))?;
                Ok(StoreCompareAndPutOutcome::Applied)
            })
            .await
        })
    }

    fn get<'a>(
        &'a self,
        namespace: &'a [&'a str],
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<StoreItem>>> {
        Box::pin(async move {
            let ns_key = namespace_key(namespace);
            let namespace: Vec<String> = namespace.iter().map(|part| (*part).to_string()).collect();
            let key = key.to_string();
            self.run_db(move |conn| {
                let result = conn.query_row(
                    "SELECT value, created_at, updated_at FROM store_items
                 WHERE namespace = ?1 AND key = ?2",
                    params![ns_key, key],
                    |row| {
                        let value_str: String = row.get(0)?;
                        let created_at: i64 = row.get(1)?;
                        let updated_at: i64 = row.get(2)?;
                        Ok((value_str, created_at, updated_at))
                    },
                );

                match result {
                    Ok((value_str, created_at, updated_at)) => {
                        let value: Value = serde_json::from_str(&value_str)
                            .map_err(|e| MemoryError::SerializationError(e.to_string()))?;
                        let mut item = StoreItem {
                            namespace,
                            key,
                            value,
                            created_at: u64::try_from(created_at).map_err(|_| {
                                MemoryError::SerializationError("negative created_at".to_string())
                            })?,
                            updated_at: u64::try_from(updated_at).map_err(|_| {
                                MemoryError::SerializationError("negative updated_at".to_string())
                            })?,
                            score: None,
                            importance: 5.0,
                            last_accessed: None,
                            expires_at: None,
                        };
                        apply_json_metadata(&mut item);
                        Ok(Some(item))
                    }
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(memory_io_error("query failed", e).into()),
                }
            })
            .await
        })
    }

    fn search<'a>(
        &'a self,
        namespace: &'a [&'a str],
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<StoreItem>>> {
        Box::pin(async move {
            let ns_key = namespace_key(namespace);
            let namespace: Vec<String> = namespace.iter().map(|part| (*part).to_string()).collect();
            let query = query.to_string();
            self.run_db(move |conn| {

            // FTS5 query syntax: join space-separated words with OR
            let keywords: Vec<&str> = query
                .split(|c: char| c.is_whitespace() || "，。！？、；：,.!?;:".contains(c))
                .filter(|s| !s.is_empty())
                .collect();

            if keywords.is_empty() {
                return Ok(vec![]);
            }

            let fts_query = keywords
                .iter()
                .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" OR ");

            // First try FTS5 MATCH search
            let matched_keys: Vec<(String, f64)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT f.key, bm25(store_fts) as score
                         FROM store_fts f
                         WHERE f.namespace = ?1 AND store_fts MATCH ?2
                         ORDER BY score
                         LIMIT ?3",
                    )
                    .map_err(|e| memory_io_error("FTS query preparation failed", e))?;

                let sql_limit = i64::try_from(limit).map_err(|_| {
                    MemoryError::SerializationError("search limit exceeds SQLite range".to_string())
                })?;
                let rows = stmt
                    .query_map(params![ns_key, fts_query, sql_limit], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
                    })
                    .map_err(|e| memory_io_error("FTS query failed", e))?;
                let mut matched = Vec::new();
                for row in rows {
                    matched.push(row.map_err(|e| memory_io_error("failed to read FTS row", e))?);
                }
                matched
            };

            // When FTS5 returns no results, fall back to LIKE fuzzy matching (suitable for CJK and other non-Latin scripts).
            // For multi-keyword queries, match individual keywords separately rather than requiring the original text to contain the entire contiguous substring.
            if matched_keys.is_empty() {
                debug!(namespace = %ns_key, query = %query, "FTS5 returned no results, falling back to LIKE fuzzy matching");
                let mut fallback_keys = Vec::new();
                for keyword in &keywords {
                    let like_pattern = format!("%{}%", keyword.replace('%', "\\%"));
                    let mut stmt = conn
                        .prepare(
                            "SELECT f.key FROM store_fts f
                             WHERE f.namespace = ?1 AND f.content LIKE ?2
                             LIMIT ?3",
                        )
                        .map_err(|e| memory_io_error("LIKE query preparation failed", e))?;

                    let current_limit = i64::try_from(
                        (limit.saturating_sub(fallback_keys.len())).max(1),
                    )
                    .map_err(|_| {
                        MemoryError::SerializationError(
                            "search limit exceeds SQLite range".to_string(),
                        )
                    })?;
                    let keyword_rows = stmt
                        .query_map(params![ns_key, like_pattern, current_limit], |row| {
                            row.get::<_, String>(0)
                        })
                        .map_err(|e| memory_io_error("LIKE query failed", e))?;

                    for row in keyword_rows {
                        let key = row.map_err(|e| memory_io_error("failed to read LIKE row", e))?;
                        if !fallback_keys.iter().any(|existing| existing == &key) {
                            fallback_keys.push(key);
                            if fallback_keys.len() >= limit {
                                break;
                            }
                        }
                    }

                    if fallback_keys.len() >= limit {
                        break;
                    }
                }

                let namespace_refs: Vec<&str> = namespace.iter().map(String::as_str).collect();
                return Self::fetch_items(conn, &namespace_refs, &ns_key, &fallback_keys, None);
            }

            debug!(
                namespace = %ns_key,
                query = %query,
                hits = matched_keys.len(),
                "FTS5 search"
            );

            let keys_with_scores: Vec<(String, Option<f32>)> = matched_keys
                .into_iter()
                .map(|(k, s)| (k, Some(-s as f32)))
                .collect();

            let namespace_refs: Vec<&str> = namespace.iter().map(String::as_str).collect();
            Self::fetch_items_with_scores(conn, &namespace_refs, &ns_key, &keys_with_scores)
            }).await
        })
    }

    fn delete<'a>(&'a self, namespace: &'a [&'a str], key: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let ns_key = namespace_key(namespace);
            let key = key.to_string();
            self.run_db(move |conn| {
                // Wrap all three deletes in a transaction to prevent partial deletion
                let tx = conn
                    .transaction()
                    .map_err(|e| memory_io_error("failed to begin delete transaction", e))?;

                let affected = tx
                    .execute(
                        "DELETE FROM store_items WHERE namespace = ?1 AND key = ?2",
                        params![ns_key, key],
                    )
                    .map_err(|e| memory_io_error("failed to delete from main table", e))?;

                // Clean up FTS index
                tx.execute(
                    "DELETE FROM store_fts WHERE namespace = ?1 AND key = ?2",
                    params![ns_key, key],
                )
                .map_err(|e| memory_io_error("failed to delete FTS index", e))?;

                tx.execute(
                    "DELETE FROM store_vectors WHERE namespace = ?1 AND key = ?2",
                    params![ns_key, key],
                )
                .map_err(|e| memory_io_error("failed to delete vector index", e))?;

                tx.commit()
                    .map_err(|e| memory_io_error("failed to commit delete transaction", e))?;

                Ok(affected > 0)
            })
            .await
        })
    }

    fn list_namespaces<'a>(
        &'a self,
        prefix: Option<&'a [&'a str]>,
    ) -> BoxFuture<'a, Result<Vec<Vec<String>>>> {
        Box::pin(async move {
            let prefix = prefix.map(|parts| {
                parts
                    .iter()
                    .map(|part| (*part).to_string())
                    .collect::<Vec<_>>()
            });
            self.run_db(move |conn| {
                let mut stmt = conn
                    .prepare("SELECT DISTINCT namespace FROM store_items")
                    .map_err(|e| memory_io_error("failed to query namespaces", e))?;
                let rows = stmt
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(|e| memory_io_error("failed to query namespaces", e))?;
                let mut namespaces = Vec::new();
                for row in rows {
                    let encoded =
                        row.map_err(|e| memory_io_error("failed to read namespace", e))?;
                    let namespace = parse_namespace_key(&encoded)?;
                    let matches_prefix = prefix.as_ref().is_none_or(|parts| {
                        namespace.len() >= parts.len()
                            && namespace
                                .iter()
                                .map(String::as_str)
                                .zip(parts.iter().map(String::as_str))
                                .all(|(actual, expected)| actual == expected)
                    });
                    if matches_prefix {
                        namespaces.push(namespace);
                    }
                }

                Ok(namespaces)
            })
            .await
        })
    }

    fn list<'a>(&'a self, namespace: &'a [&'a str]) -> BoxFuture<'a, Result<Vec<StoreItem>>> {
        Box::pin(async move {
            let ns_key = namespace_key(namespace);
            self.run_db(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT namespace, key, value, created_at, updated_at \
                     FROM store_items WHERE namespace = ?1",
                    )
                    .map_err(|e| memory_io_error("list items failed", e))?;
                let items = stmt
                    .query_map(params![ns_key], |row| {
                        let ns_str: String = row.get(0)?;
                        let namespace = parse_namespace_key(&ns_str).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                0,
                                rusqlite::types::Type::Text,
                                Box::new(std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    error.to_string(),
                                )),
                            )
                        })?;
                        let mut item = StoreItem {
                            namespace,
                            key: row.get(1)?,
                            value: Value::String(row.get::<_, String>(2)?),
                            created_at: u64::try_from(row.get::<_, i64>(3)?).map_err(|_| {
                                rusqlite::Error::IntegralValueOutOfRange(3, i64::MIN)
                            })?,
                            updated_at: u64::try_from(row.get::<_, i64>(4)?).map_err(|_| {
                                rusqlite::Error::IntegralValueOutOfRange(4, i64::MIN)
                            })?,
                            score: None,
                            importance: 5.0,
                            last_accessed: None,
                            expires_at: None,
                        };
                        let encoded = item.value.as_str().ok_or_else(|| {
                            rusqlite::Error::InvalidColumnType(
                                2,
                                "value".to_string(),
                                rusqlite::types::Type::Text,
                            )
                        })?;
                        item.value = serde_json::from_str(encoded).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                2,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?;
                        apply_json_metadata(&mut item);
                        Ok(item)
                    })
                    .map_err(|e| memory_io_error("list items failed", e))?;
                let mut collected = Vec::new();
                for item in items {
                    collected
                        .push(item.map_err(|e| memory_io_error("failed to read list item", e))?);
                }
                Ok(collected)
            })
            .await
        })
    }

    fn search_with<'a>(
        &'a self,
        namespace: &'a [&'a str],
        query: SearchQuery<'a>,
    ) -> BoxFuture<'a, Result<Vec<StoreItem>>> {
        Box::pin(async move {
            match query.mode {
                SearchMode::Keyword => self.search(namespace, query.text, query.limit).await,
                SearchMode::Semantic => {
                    self.semantic_search_impl(namespace, query.text, query.limit)
                        .await
                }
                SearchMode::Hybrid { vector_weight } => {
                    let keyword_items = self.search(namespace, query.text, query.limit).await?;

                    let semantic_items = match self
                        .semantic_search_impl(namespace, query.text, query.limit)
                        .await
                    {
                        Ok(items) => items,
                        Err(echo_core::error::ReactError::Memory(error))
                            if matches!(*error, MemoryError::Unsupported(_)) =>
                        {
                            // Fallback to keyword-only: rank keyword items by RRF
                            // (effectively vector_weight forced to 0.0)
                            let mut items = keyword_items;
                            items.sort_by(|a, b| {
                                b.score
                                    .unwrap_or_default()
                                    .partial_cmp(&a.score.unwrap_or_default())
                                    .unwrap_or(std::cmp::Ordering::Equal)
                            });
                            items.truncate(query.limit);
                            return Ok(items);
                        }
                        Err(err) => return Err(err),
                    };

                    // Build rank maps
                    let keyword_ranks: HashMap<&str, usize> = keyword_items
                        .iter()
                        .enumerate()
                        .map(|(i, item)| (item.key.as_str(), i))
                        .collect();
                    let semantic_ranks: HashMap<&str, usize> = semantic_items
                        .iter()
                        .enumerate()
                        .map(|(i, item)| (item.key.as_str(), i))
                        .collect();

                    let all_keys: HashSet<&str> = keyword_ranks
                        .keys()
                        .chain(semantic_ranks.keys())
                        .copied()
                        .collect();

                    let mut items: Vec<StoreItem> = all_keys
                        .iter()
                        .filter_map(|&key| {
                            let kr = keyword_ranks.get(key).copied().unwrap_or(usize::MAX);
                            let sr = semantic_ranks.get(key).copied().unwrap_or(usize::MAX);
                            let rrf = echo_core::memory::store::rrf_score(sr, kr, vector_weight);

                            let mut item = keyword_items
                                .iter()
                                .find(|i| i.key == key)
                                .or_else(|| semantic_items.iter().find(|i| i.key == key))?
                                .clone();
                            item.score = Some(rrf);
                            Some(item)
                        })
                        .collect();

                    items.sort_by(|a, b| {
                        b.score
                            .unwrap_or_default()
                            .partial_cmp(&a.score.unwrap_or_default())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                    items.truncate(query.limit);
                    Ok(items)
                }
            }
        })
    }

    fn prune_expired<'a>(&'a self, namespace: &'a [&'a str]) -> BoxFuture<'a, Result<u64>> {
        let ns_key = namespace_key(namespace);
        Box::pin(async move {
            self.run_db(move |conn| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                // Delete items where value contains an expired "expires_at" JSON field
                let now = i64::try_from(now).map_err(|_| {
                    MemoryError::SerializationError(
                        "current timestamp exceeds SQLite range".to_string(),
                    )
                })?;
                let tx = conn
                    .transaction()
                    .map_err(|e| memory_io_error("failed to begin prune transaction", e))?;
                let mut stmt = tx
                    .prepare(
                        "SELECT key FROM store_items WHERE namespace = ?1
                     AND json_extract(value, '$.expires_at') IS NOT NULL
                     AND CAST(json_extract(value, '$.expires_at') AS INTEGER) < ?2",
                    )
                    .map_err(|e| memory_io_error("failed to prepare expired item query", e))?;
                let rows = stmt
                    .query_map(params![ns_key, now], |row| row.get::<_, String>(0))
                    .map_err(|e| memory_io_error("failed to query expired items", e))?;
                let mut keys = Vec::new();
                for row in rows {
                    keys.push(row.map_err(|e| memory_io_error("failed to read expired item", e))?);
                }
                drop(stmt);
                for key in &keys {
                    tx.execute(
                        "DELETE FROM store_items WHERE namespace = ?1 AND key = ?2",
                        params![ns_key, key],
                    )
                    .map_err(|e| memory_io_error("failed to prune main item", e))?;
                    tx.execute(
                        "DELETE FROM store_fts WHERE namespace = ?1 AND key = ?2",
                        params![ns_key, key],
                    )
                    .map_err(|e| memory_io_error("failed to prune FTS item", e))?;
                    tx.execute(
                        "DELETE FROM store_vectors WHERE namespace = ?1 AND key = ?2",
                        params![ns_key, key],
                    )
                    .map_err(|e| memory_io_error("failed to prune vector item", e))?;
                }
                tx.commit()
                    .map_err(|e| memory_io_error("failed to commit prune transaction", e))?;
                u64::try_from(keys.len()).map_err(|_| {
                    MemoryError::SerializationError("expired item count exceeds u64".to_string())
                        .into()
                })
            })
            .await
        })
    }
}

// ── Utility functions ─────────────────────────────────────────────────────────

/// Apply metadata from JSON value to a StoreItem after reading from SQL.
/// Extracts `importance`, `expires_at`, and `last_accessed` if present in the JSON.
fn apply_json_metadata(item: &mut StoreItem) {
    if let Some(imp) = item.value.get("importance").and_then(|v| v.as_f64()) {
        item.importance = imp as f32;
    }
    if let Some(exp) = item.value.get("expires_at").and_then(|v| v.as_u64()) {
        item.expires_at = Some(exp);
    }
    if let Some(ts) = item.value.get("last_accessed").and_then(|v| v.as_u64()) {
        item.last_accessed = Some(ts);
    }
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    fn temp_db() -> SqliteStore {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        SqliteStore::new(dir.join("test.db")).unwrap()
    }

    #[tokio::test]
    async fn test_put_and_get() {
        let store = temp_db();
        let ns = &["user", "memories"];

        store
            .put(ns, "key1", json!({"content": "hello world"}))
            .await
            .unwrap();

        let item = store.get(ns, "key1").await.unwrap();
        assert!(item.is_some());
        let item = item.unwrap();
        assert_eq!(item.key, "key1");
        assert_eq!(item.value["content"], "hello world");
        assert_eq!(item.namespace, vec!["user", "memories"]);
    }

    #[tokio::test]
    async fn test_get_nonexistent() {
        let store = temp_db();
        let item = store.get(&["ns"], "nonexistent").await.unwrap();
        assert!(item.is_none());
    }

    #[tokio::test]
    async fn test_upsert() {
        let store = temp_db();
        let ns = &["user", "mem"];

        store.put(ns, "k1", json!({"count": 1})).await.unwrap();
        store.put(ns, "k1", json!({"count": 2})).await.unwrap();

        let item = store.get(ns, "k1").await.unwrap().unwrap();
        assert_eq!(item.value["count"], 2);
    }

    #[tokio::test]
    async fn test_delete() {
        let store = temp_db();
        let ns = &["user", "mem"];

        store.put(ns, "k1", json!({"data": "value"})).await.unwrap();

        let deleted = store.delete(ns, "k1").await.unwrap();
        assert!(deleted);

        let item = store.get(ns, "k1").await.unwrap();
        assert!(item.is_none());

        let deleted_again = store.delete(ns, "k1").await.unwrap();
        assert!(!deleted_again);
    }

    #[tokio::test]
    async fn test_fts5_search() {
        let store = temp_db();
        let ns = &["user", "memories"];

        store
            .put(
                ns,
                "k1",
                json!({"content": "Rust programming language systems-level"}),
            )
            .await
            .unwrap();
        store
            .put(
                ns,
                "k2",
                json!({"content": "Python machine learning deep learning"}),
            )
            .await
            .unwrap();
        store
            .put(ns, "k3", json!({"content": "JavaScript frontend React"}))
            .await
            .unwrap();

        let results = store.search(ns, "Rust", 5).await.unwrap();
        assert!(!results.is_empty());
        assert_eq!(results[0].key, "k1");
        assert!(results[0].score.is_some());
    }

    #[tokio::test]
    async fn test_fts5_search_multiple_keywords() {
        let store = temp_db();
        let ns = &["search", "test"];

        store
            .put(
                ns,
                "k1",
                json!({"content": "dark theme user preference settings"}),
            )
            .await
            .unwrap();
        store
            .put(
                ns,
                "k2",
                json!({"content": "light theme default configuration"}),
            )
            .await
            .unwrap();

        let results = store.search(ns, "dark theme", 5).await.unwrap();
        assert!(!results.is_empty());
        // "dark" only appears in k1
        assert_eq!(results[0].key, "k1");
    }

    #[tokio::test]
    async fn test_fts5_like_fallback_supports_cjk_spaced_keywords() {
        let store = temp_db();
        let ns = &["search", "cjk"];

        store
            .put(
                ns,
                "k1",
                json!({"content": "this memory persists after database closes"}),
            )
            .await
            .unwrap();

        let results = store.search(ns, "memory persist", 5).await.unwrap();
        assert!(!results.is_empty());
        assert_eq!(results[0].key, "k1");
    }

    #[tokio::test]
    async fn test_fts5_persists_across_store_instances() {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");
        let ns = &["persist", "fts"];

        {
            let store = SqliteStore::new(&db_path).unwrap();
            store
                .put(
                    ns,
                    "k1",
                    json!({"content": "this memory persists after database closes"}),
                )
                .await
                .unwrap();
        }

        {
            let store = SqliteStore::new(&db_path).unwrap();
            let results = store.search(ns, "memory persist", 5).await.unwrap();
            assert!(!results.is_empty());
            assert_eq!(results[0].key, "k1");
        }
    }

    #[tokio::test]
    async fn test_list_namespaces() {
        let store = temp_db();

        store
            .put(&["user1", "memories"], "k1", json!({}))
            .await
            .unwrap();
        store
            .put(&["user2", "memories"], "k2", json!({}))
            .await
            .unwrap();
        store
            .put(&["user1", "settings"], "k3", json!({}))
            .await
            .unwrap();

        let all = store.list_namespaces(None).await.unwrap();
        assert_eq!(all.len(), 3);

        let user1 = store.list_namespaces(Some(&["user1"])).await.unwrap();
        assert_eq!(user1.len(), 2);
    }

    #[tokio::test]
    async fn test_namespace_isolation() {
        let store = temp_db();

        store
            .put(&["ns1"], "key", json!({"value": "ns1"}))
            .await
            .unwrap();
        store
            .put(&["ns2"], "key", json!({"value": "ns2"}))
            .await
            .unwrap();

        let item1 = store.get(&["ns1"], "key").await.unwrap().unwrap();
        let item2 = store.get(&["ns2"], "key").await.unwrap().unwrap();

        assert_eq!(item1.value["value"], "ns1");
        assert_eq!(item2.value["value"], "ns2");
    }

    #[tokio::test]
    async fn slash_in_namespace_component_does_not_alias_nested_namespace() -> Result<()> {
        let store = temp_db();
        store.put(&["a/b"], "key", json!({"value": "flat"})).await?;
        store
            .put(&["a", "b"], "key", json!({"value": "nested"}))
            .await?;

        let flat = store.get(&["a/b"], "key").await?;
        let nested = store.get(&["a", "b"], "key").await?;
        assert!(flat.is_some_and(|item| item.value.get("value") == Some(&json!("flat"))));
        assert!(nested.is_some_and(|item| item.value.get("value") == Some(&json!("nested"))));
        let prefix = store.list_namespaces(Some(&["a"])).await?;
        assert_eq!(prefix, vec![vec!["a".to_string(), "b".to_string()]]);
        Ok(())
    }

    #[test]
    fn schema_verification_rejects_wrong_column_type() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)
            .map_err(|error| memory_io_error("failed to create test directory", error))?;
        let path = dir.join("bad-schema.db");
        let conn = Connection::open(&path)
            .map_err(|error| memory_io_error("failed to create test database", error))?;
        conn.execute_batch(
            "CREATE TABLE store_items (
                namespace TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
                created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                importance TEXT NOT NULL DEFAULT '5', last_accessed INTEGER,
                expires_at INTEGER, PRIMARY KEY (namespace, key)
             );",
        )
        .map_err(|error| memory_io_error("failed to create invalid schema", error))?;
        drop(conn);

        let error = SqliteStore::new(path).err().ok_or_else(|| {
            MemoryError::SerializationError("invalid schema was accepted".to_string())
        })?;
        assert!(error.to_string().contains("importance"));
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_vector_is_reported_instead_of_ranked() -> Result<()> {
        use crate::memory::MockEmbedder;

        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)
            .map_err(|error| memory_io_error("failed to create test directory", error))?;
        let store =
            SqliteStore::with_embedder(dir.join("test.db"), Arc::new(MockEmbedder::new(4)?))?;
        let ns = &["vector", "corrupt"];
        store.put(ns, "key", json!({"content": "value"})).await?;
        let ns_key = namespace_key(ns);
        store
            .run_db(move |conn| {
                conn.execute(
                    "UPDATE store_vectors SET vector = ?1 WHERE namespace = ?2 AND key = ?3",
                    params![vec![0_u8, 1, 2], ns_key, "key"],
                )
                .map_err(|error| memory_io_error("failed to corrupt test vector", error))?;
                Ok(())
            })
            .await?;

        let error = store
            .search_with(ns, SearchQuery::semantic("value", 5))
            .await
            .err()
            .ok_or_else(|| {
                MemoryError::SerializationError("corrupt vector was accepted".to_string())
            })?;
        assert!(error.to_string().contains("invalid byte length"));
        Ok(())
    }

    #[tokio::test]
    async fn ranked_fetch_preserves_requested_order() -> Result<()> {
        let store = temp_db();
        let ns = &["ranked"];
        store.put(ns, "first", json!({"content": "one"})).await?;
        store.put(ns, "second", json!({"content": "two"})).await?;
        let items = store
            .run_db(move |conn| {
                SqliteStore::fetch_items(
                    conn,
                    ns,
                    &namespace_key(ns),
                    &["second".to_string(), "first".to_string()],
                    None,
                )
            })
            .await?;
        assert_eq!(
            items
                .iter()
                .map(|item| item.key.as_str())
                .collect::<Vec<_>>(),
            vec!["second", "first"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn prune_expired_removes_all_indexes() -> Result<()> {
        use crate::memory::MockEmbedder;

        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)
            .map_err(|error| memory_io_error("failed to create test directory", error))?;
        let store =
            SqliteStore::with_embedder(dir.join("test.db"), Arc::new(MockEmbedder::new(4)?))?;
        let ns = &["expired"];
        store
            .put(
                ns,
                "key",
                json!({"content": "expired value", "expires_at": 1}),
            )
            .await?;
        assert_eq!(store.prune_expired(ns).await?, 1);

        let ns_key = namespace_key(ns);
        store
            .run_db(move |conn| {
                for table in ["store_items", "store_fts", "store_vectors"] {
                    let sql =
                        format!("SELECT COUNT(*) FROM {table} WHERE namespace = ?1 AND key = ?2");
                    let count: i64 = conn
                        .query_row(&sql, params![ns_key, "key"], |row| row.get(0))
                        .map_err(|error| {
                            memory_io_error("failed to inspect pruned index", error)
                        })?;
                    assert_eq!(count, 0, "stale row remains in {table}");
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_semantic_search_without_embedder_is_unsupported() {
        let store = temp_db();
        let ns = &["test", "fallback"];

        store
            .put(ns, "k1", json!({"content": "Rust programming language"}))
            .await
            .unwrap();

        let err = store
            .search_with(ns, SearchQuery::semantic("Rust", 5))
            .await
            .unwrap_err();
        assert!(format!("{err}").contains("semantic search"));
    }

    #[tokio::test]
    async fn test_with_embedder() -> Result<()> {
        use crate::memory::MockEmbedder;

        let dir = std::env::temp_dir().join(format!("echo-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder::new(4)?);
        let store = SqliteStore::with_embedder(dir.join("test.db"), embedder).unwrap();

        let ns = &["test", "vec"];
        store
            .put(ns, "k1", json!({"content": "Rust programming"}))
            .await
            .unwrap();
        store
            .put(ns, "k2", json!({"content": "Python machine learning"}))
            .await
            .unwrap();

        let results = store
            .search_with(ns, SearchQuery::semantic("Rust", 5))
            .await
            .unwrap();
        assert!(!results.is_empty());
        assert!(results[0].score.is_some());
        Ok(())
    }

    #[test]
    fn test_vec_serialization() {
        let vec = vec![1.0f32, 2.5, -3.7, 0.0];
        let bytes = SqliteStore::vec_to_bytes(&vec);
        assert_eq!(SqliteStore::bytes_to_vec(&bytes).ok(), Some(vec));
        assert!(SqliteStore::bytes_to_vec(&[1, 2, 3]).is_err());
        assert!(SqliteStore::bytes_to_vec(&f32::NAN.to_le_bytes()).is_err());
    }

    #[test]
    fn test_cosine_similarity() {
        let a = vec![1.0f32, 0.0, 0.0];
        let b = vec![1.0f32, 0.0, 0.0];
        assert!(
            SqliteStore::cosine_similarity(&a, &b).is_ok_and(|value| (value - 1.0).abs() < 1e-5)
        );

        let c = vec![0.0f32, 1.0, 0.0];
        assert!(SqliteStore::cosine_similarity(&a, &c).is_ok_and(|value| value.abs() < 1e-5));
        assert!(SqliteStore::cosine_similarity(&a, &[1.0]).is_err());
    }

    #[test]
    fn test_extract_searchable_text() {
        let value = json!({"content": "hello", "tags": ["tag1", "tag2"]});
        let text = SqliteStore::extract_searchable_text(&value);
        assert!(text.contains("hello"));
        assert!(text.contains("tag1"));
        assert!(text.contains("tag2"));
    }

    #[tokio::test]
    async fn compare_and_put_checks_and_writes_in_one_transaction() -> Result<()> {
        let store = temp_db();
        let namespace = &["cas"];
        assert_eq!(
            store
                .compare_and_put(namespace, "key", None, json!("first"))
                .await?,
            StoreCompareAndPutOutcome::Applied
        );
        assert_eq!(
            store
                .compare_and_put(namespace, "key", Some(json!("stale")), json!("lost"),)
                .await?,
            StoreCompareAndPutOutcome::Mismatch
        );
        assert_eq!(
            store.get(namespace, "key").await?.map(|item| item.value),
            Some(json!("first"))
        );
        Ok(())
    }
}

// ── SqliteMemoryKv ───────────────────────────────────────────────────────────
//
// The target Echo format stores long-term memory in the shared workspace/user
// `SqliteDatabase`, not in a private `memory.db`. `SqliteStore` above cannot be
// reused for that: it opens its own file/connection and creates `store_items` /
// `store_fts` / `store_vectors`, whose names lack the mandatory
// `echo_agent_` prefix and are therefore rejected by
// `echo_agent::sqlite::ensure_schema` when the same database is reopened by the
// shared owner.
//
// `SqliteMemoryKv` implements the same `Store` contract on the shared owner:
//
// | table | purpose |
// | --- | --- |
// | `echo_agent_memory_kv` | current value reference per (scope, key) |
// | `echo_agent_memory_kv_fts` | keyword index for `Store::search` relevance |
//
// Encoding (lossless, documented so no reader has to guess):
// - the KV row `key` is the canonical JSON tuple `[namespace, item_key]`, e.g.
//   `[["alice","memories"],"pref-001"]`. JSON string escaping keeps arbitrary
//   namespace segments and item keys unambiguous, including separators, quotes,
//   Unicode and embedded newlines. Namespace listing decodes the tuple instead
//   of splitting on a heuristic separator.
// - the KV row `revision` is the 8-byte big-endian monotone sequence of writes
//   for that row (`encode_sequence`).
// - the content payload is the original `StoreItem` value together with the
//   original timestamps and the Store metadata that has no column of its own
//   (`importance`, `last_accessed`, `expires_at`). `Store` values stay
//   JSON-encoded exactly as given; extraction, retrieval and promotion policies
//   are unchanged.

/// DDL for the memory KV current-state table, transcribed from
/// `chapters/01-数据库表设计.md` § 记忆、技能与 review.
pub const MEMORY_KV_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_agent_memory_kv (
    scope_id TEXT NOT NULL,
    key TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    value_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, key),
    FOREIGN KEY (scope_id, key) REFERENCES echo_agent_memory_kv_head(scope_id, key)
);
"#;

/// Auxiliary FTS5 index for keyword relevance.
///
/// It is not part of the design chapter's business-table list, but it is a
/// rebuildable query index for the same current rows (no independent authority,
/// no separate writer), and it keeps `Store::search` relevance-based instead of
/// pretending a `LIKE` scan is ranked.
pub const MEMORY_KV_FTS_DDL: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS echo_agent_memory_kv_fts USING fts5(
    scope_id UNINDEXED,
    namespace UNINDEXED,
    storage_key UNINDEXED,
    value_content_id UNINDEXED,
    content,
    tokenize='unicode61'
);
"#;

const MEMORY_KV_DEFAULT_IMPORTANCE: f32 = 5.0;

// FTS5 只按主行的 rowid 定位。两个 UNINDEXED 字段仅用于核对归属。
const DELETE_MEMORY_KV_FTS_ROW: &str = "DELETE FROM echo_agent_memory_kv_fts
    WHERE rowid=?1 AND scope_id=?2 AND storage_key=?3";

fn default_memory_kv_importance() -> f32 {
    MEMORY_KV_DEFAULT_IMPORTANCE
}

/// Original `Store` payload plus the metadata that the target table has no
/// column for.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StoredMemoryEntry {
    value: Value,
    created_at: u64,
    updated_at: u64,
    #[serde(default = "default_memory_kv_importance")]
    importance: f32,
    #[serde(default)]
    last_accessed: Option<u64>,
    #[serde(default)]
    expires_at: Option<u64>,
}

impl StoredMemoryEntry {
    fn new(value: Value, created_at: u64, updated_at: u64) -> Self {
        let mut entry = Self {
            value,
            created_at,
            updated_at,
            importance: MEMORY_KV_DEFAULT_IMPORTANCE,
            last_accessed: None,
            expires_at: None,
        };
        entry.refresh_metadata();
        entry
    }

    /// Values written through the old SQL/File stores carried these fields
    /// inside the JSON value; keep that read behavior identical.
    fn refresh_metadata(&mut self) {
        if let Some(importance) = self.value.get("importance").and_then(Value::as_f64) {
            self.importance = importance as f32;
        }
        if let Some(expires_at) = self.value.get("expires_at").and_then(Value::as_u64) {
            self.expires_at = Some(expires_at);
        }
        if let Some(last_accessed) = self.value.get("last_accessed").and_then(Value::as_u64) {
            self.last_accessed = Some(last_accessed);
        }
    }

    fn to_store_item(&self, namespace: &[String], key: &str, score: Option<f32>) -> StoreItem {
        StoreItem {
            namespace: namespace.to_vec(),
            key: key.to_string(),
            value: self.value.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
            score,
            importance: self.importance,
            last_accessed: self.last_accessed,
            expires_at: self.expires_at,
        }
    }

    fn is_expired(&self, now: u64) -> bool {
        if self.expires_at.is_some_and(|expires_at| expires_at <= now) {
            return true;
        }
        self.value
            .get("expires_at")
            .and_then(Value::as_u64)
            .is_some_and(|expires_at| expires_at <= now)
    }
}

fn memory_kv_storage_key(namespace: &[&str], key: &str) -> Result<String> {
    serde_json::to_string(&(namespace, key))
        .map_err(|error| MemoryError::SerializationError(error.to_string()).into())
}

fn memory_kv_parse_storage_key(raw: &str) -> Result<(Vec<String>, String)> {
    serde_json::from_str::<(Vec<String>, String)>(raw).map_err(|error| {
        MemoryError::SerializationError(format!("parse memory KV key: {error}")).into()
    })
}

fn memory_kv_namespace_prefix(namespace: &[&str]) -> String {
    // Storage key is `[<namespace JSON>,<key JSON>]`; the namespace part is an
    // exact prefix because JSON escaping is deterministic for the same array.
    format!("[{},", namespace_key(namespace))
}

fn memory_kv_timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

fn memory_kv_sql_error(context: &str, error: rusqlite::Error) -> echo_core::error::ReactError {
    memory_io_error(context, error).into()
}

fn memory_kv_search_cache_is_corrupt(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(code, message) => {
            code.code == rusqlite::ErrorCode::DatabaseCorrupt
                || message.as_deref().is_some_and(|message| {
                    message.contains("no such table:")
                        && message.contains("echo_agent_memory_kv_fts")
                })
        }
        _ => false,
    }
}

#[derive(Clone, Copy)]
enum MemoryKvSearchCacheRepair {
    ScopeRows,
    RecreateIndex,
}

/// Current semantic lifetime of one key, retained after deletion as a tombstone.
/// Revision zero means the key has never been written in this database scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteMemoryKeyWitness {
    pub semantic_revision: u64,
    pub present: bool,
    pub tip_operation_id: Option<String>,
}

/// One affected key's value and witness read under the same original owner.
#[derive(Debug, Clone, PartialEq)]
pub struct SqliteMemoryKeySnapshot {
    pub value: Option<Value>,
    pub witness: SqliteMemoryKeyWitness,
}

fn memory_kv_is_recall_telemetry(before: &Value, after: &Value) -> bool {
    let (Ok(before_typed), Ok(after_typed)) = (
        echo_core::memory::types::TypedMemoryValue::from_value(before),
        echo_core::memory::types::TypedMemoryValue::from_value(after),
    ) else {
        return false;
    };
    if after_typed.meta.recall_count != before_typed.meta.recall_count.saturating_add(1)
        || after_typed.meta.last_recalled_at.is_none()
    {
        return false;
    }
    // Recall's real CAS producer assigns the observed clock, which may move
    // backwards. Preserve all other raw fields, including unknown extensions;
    // parsing and reserializing TypedMemoryValue here would lose such facts.
    let mut before = before.clone();
    let mut after = after.clone();
    for value in [&mut before, &mut after] {
        let Some(meta) = value.get_mut("meta").and_then(Value::as_object_mut) else {
            return false;
        };
        meta.remove("recall_count");
        meta.remove("last_recalled_at");
    }
    before == after
}

/// Long-term-memory `Store` on the shared [`SqliteDatabase`] owner.
pub struct SqliteMemoryKv {
    database: SqliteDatabase,
    scope_id: String,
}

impl SqliteMemoryKv {
    /// Create current-state storage and the rebuildable FTS cache shape.
    pub fn ensure_schema(database: &SqliteDatabase) -> Result<()> {
        database.transaction_blocking(None, |transaction| {
            Self::require_head_table(transaction)?;
            transaction
                .execute_batch(MEMORY_KV_DDL)
                .map_err(|error| memory_kv_sql_error("create echo_agent_memory_kv", error))?;
            Self::ensure_search_cache_shape(transaction)
        })
    }

    fn require_head_table(connection: &Connection) -> Result<()> {
        // This is current authority, unlike FTS. Never recreate a missing head
        // table or seed it from KV/history: that would erase deletion lifetimes.
        connection.prepare("SELECT scope_id,key,semantic_revision,present,tip_operation_id FROM echo_agent_memory_kv_head LIMIT 0")
            .map_err(|error| memory_kv_sql_error("verify required memory KV head", error))?;
        Ok(())
    }

    fn search_cache_shape_is_valid(connection: &Connection) -> rusqlite::Result<bool> {
        let columns: i64 = connection.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('echo_agent_memory_kv_fts')
             WHERE name IN ('scope_id','namespace','storage_key','value_content_id','content')",
            [],
            |row| row.get(0),
        )?;
        let definition: Option<String> = connection.query_row(
            "SELECT sql FROM sqlite_schema WHERE type='table' AND name='echo_agent_memory_kv_fts'",
            [], |row| row.get(0),
        ).optional()?;
        let is_fts = definition.as_deref().is_some_and(|definition| {
            let normalized = definition
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            normalized.starts_with("create virtual table ") && normalized.contains("using fts5")
        });
        Ok(columns == 5 && is_fts)
    }

    fn ensure_search_cache_shape(connection: &Connection) -> Result<()> {
        if !Self::search_cache_shape_is_valid(connection)
            .map_err(|error| memory_kv_sql_error("inspect memory KV keyword cache shape", error))?
        {
            // FTS is disposable: a missing or damaged cache shape is rebuilt
            // from this format's current KV, never from operation history.
            connection
                .execute_batch("DROP TABLE IF EXISTS echo_agent_memory_kv_fts")
                .map_err(|error| {
                    memory_kv_sql_error("discard invalid memory KV keyword cache", error)
                })?;
        }
        connection
            .execute_batch(MEMORY_KV_FTS_DDL)
            .map_err(|error| memory_kv_sql_error("create echo_agent_memory_kv_fts", error))?;
        Ok(())
    }

    /// Validate current keys/content references before open and search. A peer
    /// can recreate this shared cache while another scope's handle stays live.
    /// The closure scans scope metadata, never decodes canonical value bodies.
    fn search_cache_out_of_sync(connection: &Connection, scope_id: &str) -> rusqlite::Result<bool> {
        let stale: i64 = connection.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM echo_agent_memory_kv k
                LEFT JOIN echo_agent_memory_kv_fts f ON f.rowid=k.rowid
                WHERE k.scope_id=?1 AND (f.rowid IS NULL OR f.scope_id IS NOT k.scope_id
                  OR f.storage_key IS NOT k.key OR f.value_content_id IS NOT k.value_content_id
                  OR f.namespace IS NOT json_extract(k.key,'$[0]'))
             ) OR EXISTS (
                SELECT 1 FROM echo_agent_memory_kv_fts f
                LEFT JOIN echo_agent_memory_kv k ON k.rowid=f.rowid
                WHERE f.scope_id=?1 AND (k.rowid IS NULL OR k.scope_id IS NOT f.scope_id)
             )",
            [scope_id],
            |row| row.get(0),
        )?;
        Ok(stale != 0)
    }

    fn rebuild_search_cache(connection: &Connection, scope_id: &str) -> Result<()> {
        connection
            .execute(
                "DELETE FROM echo_agent_memory_kv_fts WHERE scope_id=?1
                 OR rowid IN (SELECT rowid FROM echo_agent_memory_kv WHERE scope_id=?1)",
                [scope_id],
            )
            .map_err(|error| {
                memory_kv_sql_error("clear memory KV keyword cache for repair", error)
            })?;
        let mut statement = connection
            .prepare(
                "SELECT rowid,scope_id,key,value_content_id FROM echo_agent_memory_kv
             WHERE scope_id=?1 ORDER BY rowid",
            )
            .map_err(|error| {
                memory_kv_sql_error("prepare current memory KV cache repair", error)
            })?;
        let mut rows = statement
            .query([scope_id])
            .map_err(|error| memory_kv_sql_error("query current memory KV cache repair", error))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| memory_kv_sql_error("read current memory KV cache repair", error))?
        {
            let row_id: i64 = row
                .get(0)
                .map_err(|error| memory_kv_sql_error("read current memory row id", error))?;
            let scope: String = row
                .get(1)
                .map_err(|error| memory_kv_sql_error("read current memory scope", error))?;
            let storage_key: String = row
                .get(2)
                .map_err(|error| memory_kv_sql_error("read current memory key", error))?;
            let content_id: String = row.get(3).map_err(|error| {
                memory_kv_sql_error("read current memory content reference", error)
            })?;
            let (namespace, _) = memory_kv_parse_storage_key(&storage_key)?;
            let namespace_refs = namespace.iter().map(String::as_str).collect::<Vec<_>>();
            if !Self::read_key_witness(connection, &scope, &storage_key)?.present {
                return Err(MemoryError::SerializationError(
                    "cached memory value has an absent semantic head".into(),
                )
                .into());
            }
            let entry = Self::read_entry(connection, &content_id)?;
            Self::write_search_cache_row(
                connection,
                row_id,
                &scope,
                &namespace_refs,
                &storage_key,
                &content_id,
                &entry,
            )?;
        }
        Ok(())
    }

    fn write_search_cache_row(
        connection: &Connection,
        row_id: i64,
        scope_id: &str,
        namespace: &[&str],
        storage_key: &str,
        content_id: &str,
        entry: &StoredMemoryEntry,
    ) -> Result<()> {
        connection.execute(
            "INSERT INTO echo_agent_memory_kv_fts (rowid,scope_id,namespace,storage_key,value_content_id,content)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![row_id,scope_id,namespace_key(namespace),storage_key,content_id,SqliteStore::extract_searchable_text(&entry.value)],
        ).map_err(|error| memory_kv_sql_error("write memory KV keyword cache row", error))?;
        Ok(())
    }

    fn repair_search_cache(&self, repair: MemoryKvSearchCacheRepair) -> Result<()> {
        self.database.transaction_blocking(None, |transaction| {
            if matches!(repair, MemoryKvSearchCacheRepair::RecreateIndex) {
                // A corrupt inverted index can reject DELETE itself. Shape or
                // index replacement invalidates every scope's derived cache;
                // each live handle detects its own missing rows on next search.
                transaction
                    .execute_batch("DROP TABLE IF EXISTS echo_agent_memory_kv_fts")
                    .map_err(|error| {
                        memory_kv_sql_error("discard damaged memory KV keyword cache", error)
                    })?;
            }
            Self::ensure_search_cache_shape(transaction)?;
            if Self::search_cache_out_of_sync(transaction, &self.scope_id).map_err(|error| {
                memory_kv_sql_error("validate memory KV keyword cache before repair", error)
            })? {
                // Do not decode or discard other scopes. A foreign bad current
                // value cannot block this scope's repair, and a failed repair
                // rolls back without erasing a healthy peer's cache rows.
                Self::rebuild_search_cache(transaction, &self.scope_id)?;
            }
            Ok(())
        })
    }

    /// Bind the KV store to one database and business scope.
    ///
    /// Echo passes its workspace/user database and the scope key from
    /// `state::business_schema::business_scope_id`; the store never opens a
    /// second connection or file.
    pub fn new(database: SqliteDatabase, scope_id: impl Into<String>) -> Result<Self> {
        let scope_id = scope_id.into();
        if scope_id.is_empty() {
            return Err(MemoryError::SerializationError(
                "SQLite memory KV scope must not be empty".to_string(),
            )
            .into());
        }
        Self::ensure_schema(&database)?;
        database.transaction_blocking(None, |transaction| {
            if Self::search_cache_out_of_sync(transaction, &scope_id).map_err(|error| {
                memory_kv_sql_error("validate memory KV keyword cache references", error)
            })? {
                Self::rebuild_search_cache(transaction, &scope_id)?;
            }
            Ok(())
        })?;
        Ok(Self { database, scope_id })
    }

    pub fn scope_id(&self) -> &str {
        &self.scope_id
    }

    /// Shared owner used for same-transaction business writes.
    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    fn require_transaction_owner(&self, transaction: &Transaction<'_>) -> Result<()> {
        if !self.database.owns_transaction(transaction) {
            return Err(MemoryError::SerializationError(
                "memory KV transaction belongs to another physical database owner".to_string(),
            )
            .into());
        }
        Self::require_head_table(transaction)
    }

    fn read_key_witness(
        connection: &Connection,
        scope_id: &str,
        storage_key: &str,
    ) -> Result<SqliteMemoryKeyWitness> {
        let head: Option<(Vec<u8>, i64, Option<String>)> = connection.query_row(
            "SELECT semantic_revision,present,tip_operation_id FROM echo_agent_memory_kv_head WHERE scope_id=?1 AND key=?2",
            params![scope_id, storage_key], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional().map_err(|error| memory_kv_sql_error("read current memory key head", error))?;
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM echo_agent_memory_kv WHERE scope_id=?1 AND key=?2)",
                params![scope_id, storage_key],
                |row| row.get(0),
            )
            .map_err(|error| memory_kv_sql_error("verify current memory key presence", error))?;
        let Some((revision, present, tip_operation_id)) = head else {
            if exists {
                return Err(MemoryError::SerializationError(
                    "current memory KV has no semantic head".into(),
                )
                .into());
            }
            return Ok(SqliteMemoryKeyWitness {
                semantic_revision: 0,
                present: false,
                tip_operation_id: None,
            });
        };
        let semantic_revision = crate::sqlite::decode_sequence(&revision)?;
        if semantic_revision == 0
            || !matches!(present, 0 | 1)
            || (present == 1) != exists
            || tip_operation_id.as_ref().is_some_and(|tip| tip.is_empty())
        {
            return Err(MemoryError::SerializationError(
                "memory key head revision/presence is inconsistent with current KV".into(),
            )
            .into());
        }
        Ok(SqliteMemoryKeyWitness {
            semantic_revision,
            present: present == 1,
            tip_operation_id,
        })
    }

    fn advance_key_head(
        connection: &Connection,
        scope_id: &str,
        storage_key: &str,
        current: &SqliteMemoryKeyWitness,
        present: bool,
    ) -> Result<SqliteMemoryKeyWitness> {
        let semantic_revision = current.semantic_revision.checked_add(1).ok_or_else(|| {
            MemoryError::SerializationError("memory key semantic revision overflow".into())
        })?;
        let changed = if current.semantic_revision == 0 {
            connection.execute(
                "INSERT INTO echo_agent_memory_kv_head(scope_id,key,semantic_revision,present,tip_operation_id) VALUES(?1,?2,?3,?4,NULL)",
                params![scope_id, storage_key, &crate::sqlite::encode_sequence(semantic_revision)[..], i64::from(present)],
            )
        } else {
            connection.execute(
                "UPDATE echo_agent_memory_kv_head SET semantic_revision=?3,present=?4,tip_operation_id=NULL WHERE scope_id=?1 AND key=?2 AND semantic_revision=?5 AND present=?6 AND tip_operation_id IS ?7",
                params![scope_id, storage_key, &crate::sqlite::encode_sequence(semantic_revision)[..], i64::from(present), &crate::sqlite::encode_sequence(current.semantic_revision)[..], i64::from(current.present), current.tip_operation_id],
            )
        }.map_err(|error| memory_kv_sql_error("advance current memory key head", error))?;
        if changed != 1 {
            return Err(MemoryError::SerializationError(
                "memory key semantic head changed before its write".into(),
            )
            .into());
        }
        Ok(SqliteMemoryKeyWitness {
            semantic_revision,
            present,
            tip_operation_id: None,
        })
    }

    /// Read only the affected key's current value and semantic lifetime.
    pub fn key_snapshot(&self, namespace: &[&str], key: &str) -> Result<SqliteMemoryKeySnapshot> {
        let storage_key = memory_kv_storage_key(namespace, key)?;
        self.database.read_blocking(None, |connection| {
            let snapshot = connection
                .unchecked_transaction()
                .map_err(|error| memory_kv_sql_error("begin memory key read snapshot", error))?;
            let value = self.key_snapshot_on(&snapshot, &storage_key)?;
            snapshot
                .commit()
                .map_err(|error| memory_kv_sql_error("end memory key read snapshot", error))?;
            Ok(value)
        })
    }

    /// Read a bounded page of current values and their semantic revisions.
    /// The cursor is exclusive and ordered by the persisted JSON key encoding.
    pub async fn list_with_revisions_after(
        &self,
        namespace: &[&str],
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(StoreItem, u64)>> {
        let namespace_text = namespace_key(namespace);
        let lower = match after {
            Some(key) => memory_kv_storage_key(namespace, key)?,
            None => memory_kv_namespace_prefix(namespace),
        };
        // ',' ends the namespace prefix and '-' is its next ASCII byte.
        let upper = format!("[{namespace_text}-");
        let scope_id = self.scope_id.clone();
        let limit = i64::try_from(limit).map_err(|_| {
            MemoryError::SerializationError("memory KV page limit is too large".into())
        })?;
        self.run_read(move |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT key, value_content_id FROM echo_agent_memory_kv
                     WHERE scope_id = ?1 AND key > ?2 AND key < ?3
                     ORDER BY key LIMIT ?4",
                )
                .map_err(|error| memory_kv_sql_error("prepare memory KV page", error))?;
            let mut rows = statement
                .query(params![scope_id, lower, upper, limit])
                .map_err(|error| memory_kv_sql_error("query memory KV page", error))?;
            let mut entries = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|error| memory_kv_sql_error("read memory KV page row", error))?
            {
                let storage_key: String = row
                    .get(0)
                    .map_err(|error| memory_kv_sql_error("read memory KV page key", error))?;
                let content_id: String = row.get(1).map_err(|error| {
                    memory_kv_sql_error("read memory KV page content ID", error)
                })?;
                let witness = Self::read_key_witness(connection, &scope_id, &storage_key)?;
                let (namespace, key) = memory_kv_parse_storage_key(&storage_key)?;
                let item = Self::read_entry(connection, &content_id)?;
                entries.push((
                    item.to_store_item(&namespace, &key, None),
                    witness.semantic_revision,
                ));
            }
            Ok(entries)
        })
        .await
    }

    /// Read one value and its semantic revision from the same snapshot.
    pub async fn get_with_revision(
        &self,
        namespace: &[&str],
        key: &str,
    ) -> Result<Option<(StoreItem, u64)>> {
        let scope_id = self.scope_id.clone();
        let storage_key = memory_kv_storage_key(namespace, key)?;
        let namespace = namespace
            .iter()
            .map(|part| part.to_string())
            .collect::<Vec<_>>();
        let key = key.to_owned();
        self.run_read(move |connection| {
            let current = Self::read_existing(connection, &scope_id, &storage_key)?
                .map(|(_, entry)| entry.to_store_item(&namespace, &key, None));
            let revision = Self::read_key_witness(connection, &scope_id, &storage_key)?;
            Ok(current.map(|item| (item, revision.semantic_revision)))
        })
        .await
    }

    fn key_snapshot_on(
        &self,
        connection: &Connection,
        storage_key: &str,
    ) -> Result<SqliteMemoryKeySnapshot> {
        let witness = Self::read_key_witness(connection, &self.scope_id, storage_key)?;
        let value = Self::read_existing(connection, &self.scope_id, storage_key)?
            .map(|(_, entry)| entry.value);
        Ok(SqliteMemoryKeySnapshot { value, witness })
    }

    /// Original-transaction variant of [`Self::key_snapshot`].
    pub fn key_snapshot_in_transaction(
        &self,
        transaction: &Transaction<'_>,
        namespace: &[&str],
        key: &str,
    ) -> Result<SqliteMemoryKeySnapshot> {
        self.require_transaction_owner(transaction)?;
        self.key_snapshot_on(transaction, &memory_kv_storage_key(namespace, key)?)
    }

    /// Point-read the current head without decoding the canonical value.
    pub fn key_witness_in_transaction(
        &self,
        transaction: &Transaction<'_>,
        namespace: &[&str],
        key: &str,
    ) -> Result<SqliteMemoryKeyWitness> {
        self.require_transaction_owner(transaction)?;
        Self::read_key_witness(
            transaction,
            &self.scope_id,
            &memory_kv_storage_key(namespace, key)?,
        )
    }

    /// Mark one already-verified business operation as the current key tip.
    /// The caller owns that operation's receipt in this same transaction.
    pub fn set_key_tip_in_transaction(
        &self,
        transaction: &Transaction<'_>,
        namespace: &[&str],
        key: &str,
        expected: &SqliteMemoryKeyWitness,
        operation_id: &str,
    ) -> Result<bool> {
        self.require_transaction_owner(transaction)?;
        if operation_id.is_empty() {
            return Err(MemoryError::SerializationError(
                "memory operation tip must not be empty".into(),
            )
            .into());
        }
        let storage_key = memory_kv_storage_key(namespace, key)?;
        if Self::read_key_witness(transaction, &self.scope_id, &storage_key)? != *expected {
            return Ok(false);
        }
        if expected.semantic_revision == 0 {
            return Ok(false);
        }
        let changed = transaction.execute(
            "UPDATE echo_agent_memory_kv_head SET tip_operation_id=?3 WHERE scope_id=?1 AND key=?2 AND semantic_revision=?4 AND present=?5 AND tip_operation_id IS ?6",
            params![self.scope_id, storage_key, operation_id, &crate::sqlite::encode_sequence(expected.semantic_revision)[..], i64::from(expected.present), expected.tip_operation_id],
        ).map_err(|error| memory_kv_sql_error("set current memory operation tip", error))?;
        Ok(changed == 1)
    }

    /// Advance a key after the caller verified a real external source effect.
    /// No KV body changes here; this does not make that file effect SQL-atomic.
    pub fn advance_key_witness_in_transaction(
        &self,
        transaction: &Transaction<'_>,
        namespace: &[&str],
        key: &str,
        expected: &SqliteMemoryKeyWitness,
    ) -> Result<Option<SqliteMemoryKeyWitness>> {
        self.require_transaction_owner(transaction)?;
        let storage_key = memory_kv_storage_key(namespace, key)?;
        let current = Self::read_key_witness(transaction, &self.scope_id, &storage_key)?;
        if current != *expected {
            return Ok(None);
        }
        Self::advance_key_head(
            transaction,
            &self.scope_id,
            &storage_key,
            &current,
            current.present,
        )
        .map(Some)
    }

    /// Read without acquiring a second connection or starting a transaction.
    /// The caller owns the transaction and its database identity.
    pub fn read_in_transaction(
        &self,
        transaction: &Transaction<'_>,
        namespace: &[&str],
        key: &str,
    ) -> Result<Option<StoreItem>> {
        self.require_transaction_owner(transaction)?;
        let storage_key = memory_kv_storage_key(namespace, key)?;
        let namespace = namespace
            .iter()
            .map(|part| (*part).to_owned())
            .collect::<Vec<_>>();
        Ok(
            Self::read_existing(transaction, &self.scope_id, &storage_key)?
                .map(|(_, entry)| entry.to_store_item(&namespace, key, None)),
        )
    }

    /// Upsert a value and its search index in the caller's original transaction.
    pub fn put_in_transaction(
        &self,
        transaction: &Transaction<'_>,
        namespace: &[&str],
        key: &str,
        value: Value,
    ) -> Result<()> {
        self.require_transaction_owner(transaction)?;
        let storage_key = memory_kv_storage_key(namespace, key)?;
        Self::put_value(transaction, &self.scope_id, namespace, &storage_key, value)
    }

    fn put_value(
        transaction: &Transaction<'_>,
        scope_id: &str,
        namespace: &[&str],
        storage_key: &str,
        value: Value,
    ) -> Result<()> {
        let previous = Self::read_existing(transaction, scope_id, storage_key)?;
        let now = now_secs();
        let created_at = previous
            .as_ref()
            .map(|(_, entry)| entry.created_at)
            .unwrap_or(now);
        let entry = StoredMemoryEntry::new(value, created_at, now);
        Self::write_entry(
            transaction,
            scope_id,
            namespace,
            storage_key,
            &entry,
            previous.map(|(revision, _)| revision),
            false,
        )
    }

    /// Delete a current value and its search index in the original transaction.
    pub fn delete_in_transaction(
        &self,
        transaction: &Transaction<'_>,
        namespace: &[&str],
        key: &str,
    ) -> Result<bool> {
        self.require_transaction_owner(transaction)?;
        Self::delete_row(
            transaction,
            &self.scope_id,
            &memory_kv_storage_key(namespace, key)?,
        )
    }

    async fn run_read<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let database = self.database.clone();
        tokio::task::spawn_blocking(move || {
            database.read_blocking(None, |connection| {
                let snapshot = connection
                    .unchecked_transaction()
                    .map_err(|error| memory_kv_sql_error("begin memory KV read snapshot", error))?;
                Self::require_head_table(&snapshot)?;
                let value = operation(&snapshot)?;
                snapshot
                    .commit()
                    .map_err(|error| memory_kv_sql_error("end memory KV read snapshot", error))?;
                Ok(value)
            })
        })
        .await
        .map_err(|error| {
            MemoryError::IoError(format!("SQLite memory KV read task failed: {error}"))
        })?
    }

    async fn run_write<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    {
        let database = self.database.clone();
        tokio::task::spawn_blocking(move || {
            database.transaction_blocking(None, |transaction| {
                Self::require_head_table(transaction)?;
                operation(transaction)
            })
        })
        .await
        .map_err(|error| {
            MemoryError::IoError(format!("SQLite memory KV write task failed: {error}"))
        })?
    }

    fn read_existing(
        connection: &Connection,
        scope_id: &str,
        storage_key: &str,
    ) -> Result<Option<(u64, StoredMemoryEntry)>> {
        if !Self::read_key_witness(connection, scope_id, storage_key)?.present {
            return Ok(None);
        }
        let row = connection
            .query_row(
                "SELECT revision, value_content_id FROM echo_agent_memory_kv
                  WHERE scope_id = ?1 AND key = ?2",
                params![scope_id, storage_key],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|error| memory_kv_sql_error("read memory KV row", error))?;
        let (revision, content_id) = row.ok_or_else(|| {
            MemoryError::SerializationError("present memory head has no current value".into())
        })?;
        let revision = crate::sqlite::decode_sequence(&revision)?;
        let entry = Self::read_entry(connection, &content_id)?;
        Ok(Some((revision, entry)))
    }

    fn read_entry(connection: &Connection, content_id: &str) -> Result<StoredMemoryEntry> {
        let (codec, payload) =
            crate::sqlite::get_content(connection, content_id)?.ok_or_else(|| {
                MemoryError::SerializationError(format!(
                    "memory KV row references missing content {content_id}"
                ))
            })?;
        if codec != crate::sqlite::CODEC_JSON {
            return Err(MemoryError::SerializationError(format!(
                "memory KV content {content_id} has unexpected codec {codec}"
            ))
            .into());
        }
        serde_json::from_slice(&payload).map_err(|error| {
            MemoryError::SerializationError(format!("decode memory KV content: {error}")).into()
        })
    }

    fn current_row_id(
        transaction: &Transaction<'_>,
        scope_id: &str,
        storage_key: &str,
    ) -> Result<i64> {
        transaction
            .query_row(
                "SELECT rowid FROM echo_agent_memory_kv WHERE scope_id=?1 AND key=?2",
                params![scope_id, storage_key],
                |row| row.get(0),
            )
            .map_err(|error| memory_kv_sql_error("read current memory KV row id", error))
    }

    // 只移除归属一致的旧行。额外的重复行由打开和搜索时的完整校验发现。
    fn remove_search_cache_row(
        transaction: &Transaction<'_>,
        row_id: i64,
        scope_id: &str,
        storage_key: &str,
    ) -> Result<bool> {
        let removed = transaction
            .execute(
                DELETE_MEMORY_KV_FTS_ROW,
                params![row_id, scope_id, storage_key],
            )
            .map_err(|error| memory_kv_sql_error("delete memory KV keyword index row", error))?;
        Ok(removed == 1)
    }

    fn write_entry(
        transaction: &Transaction<'_>,
        scope_id: &str,
        namespace: &[&str],
        storage_key: &str,
        entry: &StoredMemoryEntry,
        previous_revision: Option<u64>,
        recall_telemetry_only: bool,
    ) -> Result<()> {
        let current_head = Self::read_key_witness(transaction, scope_id, storage_key)?;
        let revision = previous_revision
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| {
                MemoryError::SerializationError("memory KV revision overflow".to_string())
            })?;
        let content_id = crate::sqlite::put_json(transaction, crate::sqlite::CODEC_JSON, entry)?;
        if !recall_telemetry_only {
            Self::advance_key_head(transaction, scope_id, storage_key, &current_head, true)?;
        }
        transaction
            .execute(
                "INSERT INTO echo_agent_memory_kv
                    (scope_id, key, revision, value_content_id, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(scope_id, key) DO UPDATE SET
                    revision = excluded.revision,
                    value_content_id = excluded.value_content_id,
                    updated_at = excluded.updated_at",
                params![
                    scope_id,
                    storage_key,
                    &crate::sqlite::encode_sequence(revision)[..],
                    content_id,
                    memory_kv_timestamp()
                ],
            )
            .map_err(|error| memory_kv_sql_error("write memory KV row", error))?;
        // UPSERT 的 UPDATE 分支保留原 rowid。新插入可能复用已经删除的行号。
        let row_id = Self::current_row_id(transaction, scope_id, storage_key)?;
        let needs_rebuild = if current_head.present {
            !Self::remove_search_cache_row(transaction, row_id, scope_id, storage_key)?
        } else {
            transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM echo_agent_memory_kv_fts WHERE rowid=?1)",
                    [row_id],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|error| memory_kv_sql_error("check memory keyword cache slot", error))?
        };
        if needs_rebuild {
            // 缺行、错位或新行号被占用时，原事务内重建的缓存已经包含新值。
            return Self::rebuild_search_cache(transaction, scope_id);
        }
        Self::write_search_cache_row(
            transaction,
            row_id,
            scope_id,
            namespace,
            storage_key,
            &content_id,
            entry,
        )?;
        Ok(())
    }

    fn delete_row(
        transaction: &Transaction<'_>,
        scope_id: &str,
        storage_key: &str,
    ) -> Result<bool> {
        let current_head = Self::read_key_witness(transaction, scope_id, storage_key)?;
        if !current_head.present {
            return Ok(false);
        }
        let row_id = Self::current_row_id(transaction, scope_id, storage_key)?;
        if !Self::remove_search_cache_row(transaction, row_id, scope_id, storage_key)? {
            // 在语义头与主行仍一致时修复，以便按原 rowid 找回错位项。
            Self::rebuild_search_cache(transaction, scope_id)?;
            if !Self::remove_search_cache_row(transaction, row_id, scope_id, storage_key)? {
                return Err(MemoryError::SerializationError(
                    "rebuilt memory keyword cache does not match the current row".into(),
                )
                .into());
            }
        }
        Self::advance_key_head(transaction, scope_id, storage_key, &current_head, false)?;
        let removed = transaction
            .execute(
                "DELETE FROM echo_agent_memory_kv WHERE scope_id = ?1 AND key = ?2",
                params![scope_id, storage_key],
            )
            .map_err(|error| memory_kv_sql_error("delete memory KV row", error))?;
        Ok(removed > 0)
    }

    fn search_current(
        connection: &Connection,
        scope_id: &str,
        namespace: &[String],
        namespace_text: &str,
        query: &str,
        limit: usize,
        cache_repair: &mut Option<MemoryKvSearchCacheRepair>,
    ) -> Result<Vec<StoreItem>> {
        let keywords = query
            .split(|c: char| c.is_whitespace() || "，。！？、；：,.!?;:".contains(c))
            .filter(|keyword| !keyword.is_empty())
            .collect::<Vec<_>>();
        if keywords.is_empty() {
            return Ok(Vec::new());
        }
        let stale = match Self::search_cache_shape_is_valid(connection).and_then(|valid| {
            if valid {
                Self::search_cache_out_of_sync(connection, scope_id)
            } else {
                Ok(true)
            }
        }) {
            Ok(stale) => stale,
            Err(error) => {
                if memory_kv_search_cache_is_corrupt(&error) {
                    *cache_repair = Some(MemoryKvSearchCacheRepair::RecreateIndex);
                }
                return Err(memory_kv_sql_error(
                    "validate live memory KV keyword cache references",
                    error,
                ));
            }
        };
        if stale {
            *cache_repair = Some(MemoryKvSearchCacheRepair::ScopeRows);
            return Err(MemoryError::SerializationError(
                "memory KV keyword cache needs current scope rows".into(),
            )
            .into());
        }
        let mut search_error = |context, error| {
            if memory_kv_search_cache_is_corrupt(&error) {
                *cache_repair = Some(MemoryKvSearchCacheRepair::RecreateIndex);
            }
            memory_kv_sql_error(context, error)
        };
        let fts_query = keywords
            .iter()
            .map(|keyword| format!("\"{}\"", keyword.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR ");
        let sql_limit = i64::try_from(limit).map_err(|_| {
            MemoryError::SerializationError("search limit exceeds SQLite range".to_string())
        })?;
        let mut matched = Vec::<(String, f64)>::new();
        {
            let mut statement = connection
                .prepare(
                    "SELECT storage_key, bm25(echo_agent_memory_kv_fts) AS score
                           FROM echo_agent_memory_kv_fts
                          WHERE echo_agent_memory_kv_fts MATCH ?1
                            AND scope_id = ?2 AND namespace = ?3
                          ORDER BY score ASC
                          LIMIT ?4",
                )
                .map_err(|error| search_error("prepare memory KV search", error))?;
            let mut rows = statement
                .query(params![fts_query, scope_id, namespace_text, sql_limit])
                .map_err(|error| search_error("query memory KV search", error))?;
            while let Some(row) = rows
                .next()
                .map_err(|error| search_error("read memory KV search row", error))?
            {
                let storage_key: String = row
                    .get(0)
                    .map_err(|error| search_error("read memory KV search key", error))?;
                let score: f64 = row
                    .get(1)
                    .map_err(|error| search_error("read memory KV search score", error))?;
                matched.push((storage_key, score));
            }
        }
        if matched.is_empty() {
            // CJK text without a tokenizable separation still needs to
            // be findable; the fallback is ordered by keyword coverage
            // because FTS cannot rank an unindexed substring.
            for (position, keyword) in keywords.iter().enumerate() {
                let pattern = format!("%{keyword}%");
                let mut statement = connection
                    .prepare(
                        "SELECT storage_key FROM echo_agent_memory_kv_fts
                              WHERE scope_id = ?1 AND namespace = ?2 AND content LIKE ?3
                              ORDER BY storage_key ASC
                              LIMIT ?4",
                    )
                    .map_err(|error| search_error("prepare memory KV fallback search", error))?;
                let remaining =
                    i64::try_from(limit.saturating_sub(matched.len())).map_err(|_| {
                        MemoryError::SerializationError(
                            "search limit exceeds SQLite range".to_string(),
                        )
                    })?;
                let mut rows = statement
                    .query(params![scope_id, namespace_text, pattern, remaining])
                    .map_err(|error| search_error("query memory KV fallback search", error))?;
                while let Some(row) = rows
                    .next()
                    .map_err(|error| search_error("read memory KV fallback row", error))?
                {
                    let storage_key: String = row
                        .get(0)
                        .map_err(|error| search_error("read memory KV fallback key", error))?;
                    if matched.iter().all(|(existing, _)| existing != &storage_key) {
                        matched.push((storage_key, -(position as f64) - 1.0));
                        if matched.len() >= limit {
                            break;
                        }
                    }
                }
                if matched.len() >= limit {
                    break;
                }
            }
        }
        let mut items = Vec::with_capacity(matched.len());
        for (storage_key, score) in matched {
            let (stored_namespace, item_key) = memory_kv_parse_storage_key(&storage_key)?;
            if stored_namespace != namespace {
                continue;
            }
            if let Some((_, entry)) =
                SqliteMemoryKv::read_existing(connection, scope_id, &storage_key)?
            {
                items.push(entry.to_store_item(namespace, &item_key, Some(-score as f32)));
            }
        }
        Ok(items)
    }

    async fn search_once(
        &self,
        namespace: Vec<String>,
        query: String,
        limit: usize,
    ) -> Result<(Result<Vec<StoreItem>>, Option<MemoryKvSearchCacheRepair>)> {
        let namespace_refs = namespace.iter().map(String::as_str).collect::<Vec<_>>();
        let namespace_text = namespace_key(&namespace_refs);
        let scope_id = self.scope_id.clone();
        self.run_read(move |connection| {
            let mut cache_repair = None;
            let result = Self::search_current(
                connection,
                &scope_id,
                &namespace,
                &namespace_text,
                &query,
                limit,
                &mut cache_repair,
            );
            Ok((result, cache_repair))
        })
        .await
    }

    fn namespace_rows(
        connection: &Connection,
        scope_id: &str,
        namespace: &[&str],
    ) -> Result<Vec<(String, StoredMemoryEntry)>> {
        let prefix = memory_kv_namespace_prefix(namespace);
        let prefix_len = i64::try_from(prefix.chars().count()).map_err(|_| {
            MemoryError::SerializationError("memory KV namespace prefix is too long".to_string())
        })?;
        let mut statement = connection
            .prepare(
                "SELECT key, value_content_id FROM echo_agent_memory_kv
                  WHERE scope_id = ?1 AND substr(key, 1, ?2) = ?3
                  ORDER BY key ASC",
            )
            .map_err(|error| memory_kv_sql_error("prepare memory KV namespace query", error))?;
        let mut rows = statement
            .query(params![scope_id, prefix_len, prefix])
            .map_err(|error| memory_kv_sql_error("query memory KV namespace", error))?;
        let mut entries = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|error| memory_kv_sql_error("read memory KV namespace row", error))?
        {
            let storage_key: String = row
                .get(0)
                .map_err(|error| memory_kv_sql_error("read memory KV key", error))?;
            let content_id: String = row
                .get(1)
                .map_err(|error| memory_kv_sql_error("read memory KV content", error))?;
            if !Self::read_key_witness(connection, scope_id, &storage_key)?.present {
                return Err(MemoryError::SerializationError(
                    "listed memory value has an absent semantic head".into(),
                )
                .into());
            }
            entries.push((storage_key, Self::read_entry(connection, &content_id)?));
        }
        Ok(entries)
    }
}

impl Store for SqliteMemoryKv {
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn put<'a>(
        &'a self,
        namespace: &'a [&'a str],
        key: &'a str,
        value: Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let namespace: Vec<String> = namespace.iter().map(|part| (*part).to_string()).collect();
            let storage_key = memory_kv_storage_key(
                &namespace.iter().map(String::as_str).collect::<Vec<_>>(),
                key,
            )?;
            let scope_id = self.scope_id.clone();
            self.run_write(move |transaction| {
                let namespace_refs = namespace.iter().map(String::as_str).collect::<Vec<_>>();
                SqliteMemoryKv::put_value(
                    transaction,
                    &scope_id,
                    &namespace_refs,
                    &storage_key,
                    value,
                )
            })
            .await
        })
    }

    fn compare_and_put<'a>(
        &'a self,
        namespace: &'a [&'a str],
        key: &'a str,
        expected: Option<Value>,
        value: Value,
    ) -> BoxFuture<'a, Result<StoreCompareAndPutOutcome>> {
        Box::pin(async move {
            let namespace: Vec<String> = namespace.iter().map(|part| (*part).to_string()).collect();
            let storage_key = memory_kv_storage_key(
                &namespace.iter().map(String::as_str).collect::<Vec<_>>(),
                key,
            )?;
            let scope_id = self.scope_id.clone();
            self.run_write(move |transaction| {
                let previous = SqliteMemoryKv::read_existing(transaction, &scope_id, &storage_key)?;
                let current = previous.as_ref().map(|(_, entry)| entry.value.clone());
                if current != expected {
                    return Ok(StoreCompareAndPutOutcome::Mismatch);
                }
                let recall_telemetry_only = current
                    .as_ref()
                    .is_some_and(|before| memory_kv_is_recall_telemetry(before, &value));
                let now = now_secs();
                let created_at = previous
                    .as_ref()
                    .map(|(_, entry)| entry.created_at)
                    .unwrap_or(now);
                let entry = StoredMemoryEntry::new(value, created_at, now);
                let namespace_refs = namespace.iter().map(String::as_str).collect::<Vec<_>>();
                SqliteMemoryKv::write_entry(
                    transaction,
                    &scope_id,
                    &namespace_refs,
                    &storage_key,
                    &entry,
                    previous.map(|(revision, _)| revision),
                    recall_telemetry_only,
                )?;
                Ok(StoreCompareAndPutOutcome::Applied)
            })
            .await
        })
    }

    fn get<'a>(
        &'a self,
        namespace: &'a [&'a str],
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<StoreItem>>> {
        Box::pin(async move {
            let namespace: Vec<String> = namespace.iter().map(|part| (*part).to_string()).collect();
            let storage_key = memory_kv_storage_key(
                &namespace.iter().map(String::as_str).collect::<Vec<_>>(),
                key,
            )?;
            let scope_id = self.scope_id.clone();
            let item_key = key.to_string();
            self.run_read(move |connection| {
                Ok(
                    SqliteMemoryKv::read_existing(connection, &scope_id, &storage_key)?
                        .map(|(_, entry)| entry.to_store_item(&namespace, &item_key, None)),
                )
            })
            .await
        })
    }

    fn search<'a>(
        &'a self,
        namespace: &'a [&'a str],
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<StoreItem>>> {
        Box::pin(async move {
            let namespace = namespace
                .iter()
                .map(|part| (*part).to_string())
                .collect::<Vec<_>>();
            let query = query.to_string();
            let (result, cache_repair) = self
                .search_once(namespace.clone(), query.clone(), limit)
                .await?;
            let Some(cache_repair) = cache_repair else {
                return result;
            };
            let owner = Self {
                database: self.database.clone(),
                scope_id: self.scope_id.clone(),
            };
            tokio::task::spawn_blocking(move || owner.repair_search_cache(cache_repair))
                .await
                .map_err(|error| {
                    MemoryError::IoError(format!(
                        "SQLite memory search repair task failed: {error}"
                    ))
                })??;
            // One read-only retry after confirmed cache loss or damage. Authority
            // decoding/integrity errors never enter this repair path.
            let (retried, _) = self.search_once(namespace, query, limit).await?;
            retried
        })
    }

    fn delete<'a>(&'a self, namespace: &'a [&'a str], key: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let namespace: Vec<String> = namespace.iter().map(|part| (*part).to_string()).collect();
            let storage_key = memory_kv_storage_key(
                &namespace.iter().map(String::as_str).collect::<Vec<_>>(),
                key,
            )?;
            let scope_id = self.scope_id.clone();
            self.run_write(move |transaction| {
                SqliteMemoryKv::delete_row(transaction, &scope_id, &storage_key)
            })
            .await
        })
    }

    fn list_namespaces<'a>(
        &'a self,
        prefix: Option<&'a [&'a str]>,
    ) -> BoxFuture<'a, Result<Vec<Vec<String>>>> {
        Box::pin(async move {
            let prefix: Option<Vec<String>> = prefix.map(|parts| {
                parts
                    .iter()
                    .map(|part| (*part).to_string())
                    .collect::<Vec<_>>()
            });
            let scope_id = self.scope_id.clone();
            self.run_read(move |connection| {
                let mut statement = connection
                    .prepare(
                        "SELECT key FROM echo_agent_memory_kv WHERE scope_id = ?1 ORDER BY key ASC",
                    )
                    .map_err(|error| {
                        memory_kv_sql_error("prepare memory KV namespace list", error)
                    })?;
                let mut rows = statement
                    .query(params![scope_id])
                    .map_err(|error| memory_kv_sql_error("query memory KV namespaces", error))?;
                let mut namespaces = Vec::<Vec<String>>::new();
                while let Some(row) = rows
                    .next()
                    .map_err(|error| memory_kv_sql_error("read memory KV namespace", error))?
                {
                    let storage_key: String = row
                        .get(0)
                        .map_err(|error| memory_kv_sql_error("read memory KV key", error))?;
                    let (namespace, _) = memory_kv_parse_storage_key(&storage_key)?;
                    let matches_prefix = prefix.as_ref().is_none_or(|parts| {
                        namespace.len() >= parts.len()
                            && namespace
                                .iter()
                                .map(String::as_str)
                                .zip(parts.iter().map(String::as_str))
                                .all(|(actual, expected)| actual == expected)
                    });
                    if matches_prefix && !namespaces.contains(&namespace) {
                        namespaces.push(namespace);
                    }
                }
                Ok(namespaces)
            })
            .await
        })
    }

    fn list<'a>(&'a self, namespace: &'a [&'a str]) -> BoxFuture<'a, Result<Vec<StoreItem>>> {
        Box::pin(async move {
            let namespace: Vec<String> = namespace.iter().map(|part| (*part).to_string()).collect();
            let scope_id = self.scope_id.clone();
            self.run_read(move |connection| {
                let namespace_refs = namespace.iter().map(String::as_str).collect::<Vec<_>>();
                let mut items = Vec::new();
                for (storage_key, entry) in
                    SqliteMemoryKv::namespace_rows(connection, &scope_id, &namespace_refs)?
                {
                    let (_, item_key) = memory_kv_parse_storage_key(&storage_key)?;
                    items.push(entry.to_store_item(&namespace, &item_key, None));
                }
                Ok(items)
            })
            .await
        })
    }

    fn prune_expired<'a>(&'a self, namespace: &'a [&'a str]) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            let namespace_refs: Vec<String> =
                namespace.iter().map(|part| (*part).to_string()).collect();
            let scope_id = self.scope_id.clone();
            self.run_write(move |transaction| {
                let refs = namespace_refs
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>();
                let entries = SqliteMemoryKv::namespace_rows(transaction, &scope_id, &refs)?;
                let now = now_secs();
                let mut removed = 0_u64;
                for (storage_key, entry) in entries {
                    if entry.is_expired(now)
                        && SqliteMemoryKv::delete_row(transaction, &scope_id, &storage_key)?
                    {
                        removed = removed.saturating_add(1);
                    }
                }
                Ok(removed)
            })
            .await
        })
    }

    fn dedup_by_content<'a>(&'a self, namespace: &'a [&'a str]) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            let namespace_refs: Vec<String> =
                namespace.iter().map(|part| (*part).to_string()).collect();
            let scope_id = self.scope_id.clone();
            self.run_write(move |transaction| {
                let refs = namespace_refs
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>();
                let entries = SqliteMemoryKv::namespace_rows(transaction, &scope_id, &refs)?;
                let mut newest: HashMap<u64, (String, u64)> = HashMap::new();
                let mut removals = Vec::new();
                for (storage_key, entry) in &entries {
                    let hash = echo_core::utils::hash::fnv1a_64(entry.value.to_string().as_bytes());
                    match newest.get(&hash) {
                        Some((existing_key, existing_updated_at))
                            if entry.updated_at >= *existing_updated_at =>
                        {
                            removals.push(existing_key.clone());
                            newest.insert(hash, (storage_key.clone(), entry.updated_at));
                        }
                        Some(_) => removals.push(storage_key.clone()),
                        None => {
                            newest.insert(hash, (storage_key.clone(), entry.updated_at));
                        }
                    }
                }
                let mut removed = 0_u64;
                for storage_key in removals {
                    if SqliteMemoryKv::delete_row(transaction, &scope_id, &storage_key)? {
                        removed = removed.saturating_add(1);
                    }
                }
                Ok(removed)
            })
            .await
        })
    }
}

#[cfg(test)]
mod memory_kv_tests {
    use super::*;
    use serde_json::json;

    fn temp_root() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("echo-memory-kv-{}", uuid::Uuid::new_v4()));
        if let Err(error) = std::fs::create_dir_all(&root) {
            panic!("create temp memory kv dir: {error}");
        }
        root
    }

    fn memory_database() -> SqliteDatabase {
        match SqliteDatabase::open_in_memory(
            crate::sqlite::DatabaseKind::Workspace,
            "test-generation",
            Some("workspace-test"),
        ) {
            Ok(database) => database,
            Err(error) => panic!("open in-memory database: {error}"),
        }
    }

    fn file_database(root: &std::path::Path) -> SqliteDatabase {
        match SqliteDatabase::open_workspace(
            root.join("workspace.db"),
            "test-generation",
            "workspace-test",
        ) {
            Ok(database) => database,
            Err(error) => panic!("open workspace database: {error}"),
        }
    }

    fn kv(database: SqliteDatabase) -> SqliteMemoryKv {
        match SqliteMemoryKv::new(database, "workspace-test") {
            Ok(store) => store,
            Err(error) => panic!("bind memory kv: {error}"),
        }
    }

    #[tokio::test]
    async fn put_get_list_delete_round_trips_with_metadata() {
        let store = kv(memory_database());
        let namespace = &["user", "memories"];
        store
            .put(
                namespace,
                "pref-1",
                json!({"content": "dark theme", "importance": 8.0, "expires_at": 4_000_000_000u64}),
            )
            .await
            .map_err(|error| panic!("put failed: {error}"))
            .ok();
        let item = store
            .get(namespace, "pref-1")
            .await
            .map_err(|error| panic!("get failed: {error}"))
            .ok()
            .flatten();
        let item = match item {
            Some(item) => item,
            None => panic!("stored item disappeared"),
        };
        assert_eq!(item.value["content"], json!("dark theme"));
        assert_eq!(item.importance, 8.0);
        assert_eq!(item.expires_at, Some(4_000_000_000));
        assert_eq!(item.created_at, item.updated_at);

        // Update keeps created_at but advances updated_at/revision.
        store
            .put(namespace, "pref-1", json!({"content": "light theme"}))
            .await
            .map_err(|error| panic!("second put failed: {error}"))
            .ok();
        let updated = store
            .get(namespace, "pref-1")
            .await
            .map_err(|error| panic!("get failed: {error}"))
            .ok()
            .flatten();
        let updated = match updated {
            Some(item) => item,
            None => panic!("updated item disappeared"),
        };
        assert_eq!(updated.value["content"], json!("light theme"));
        assert_eq!(updated.created_at, item.created_at);

        let listed = store
            .list(namespace)
            .await
            .map_err(|error| panic!("list failed: {error}"))
            .ok()
            .unwrap_or_default();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed.first().map(|item| item.key.as_str()), Some("pref-1"));

        assert_eq!(
            store
                .delete(namespace, "pref-1")
                .await
                .map_err(|error| panic!("delete failed: {error}"))
                .ok(),
            Some(true)
        );
        assert!(
            store
                .get(namespace, "pref-1")
                .await
                .map_err(|error| panic!("get failed: {error}"))
                .ok()
                .flatten()
                .is_none()
        );
        assert_eq!(
            store
                .delete(namespace, "pref-1")
                .await
                .map_err(|error| panic!("second delete failed: {error}"))
                .ok(),
            Some(false)
        );
    }

    #[tokio::test]
    async fn namespace_and_key_encoding_is_lossless() {
        let store = kv(memory_database());
        let awkward_namespace = &["team/a,b", "记忆", "\"quoted\""];
        let awkward_key = "key,with[\"json\"]and记忆";
        store
            .put(awkward_namespace, awkward_key, json!({"content": "value"}))
            .await
            .map_err(|error| panic!("put failed: {error}"))
            .ok();
        let item = store
            .get(awkward_namespace, awkward_key)
            .await
            .map_err(|error| panic!("get failed: {error}"))
            .ok()
            .flatten();
        assert_eq!(
            item.map(|item| item.namespace),
            Some(
                awkward_namespace
                    .iter()
                    .map(|part| (*part).to_string())
                    .collect::<Vec<_>>()
            )
        );
        let namespaces = store
            .list_namespaces(Some(&["team/a,b", "记忆"]))
            .await
            .map_err(|error| panic!("list namespaces failed: {error}"))
            .ok()
            .unwrap_or_default();
        assert_eq!(namespaces.len(), 1);
        assert_eq!(
            namespaces
                .first()
                .map(|namespace| namespace.get(2).cloned()),
            Some(Some("\"quoted\"".to_string()))
        );
        assert!(
            store
                .list_namespaces(Some(&["team/a"]))
                .await
                .map_err(|error| panic!("prefix list failed: {error}"))
                .ok()
                .unwrap_or_default()
                .is_empty(),
            "namespace prefix must match segments, not raw characters"
        );
    }

    #[tokio::test]
    async fn compare_and_put_is_atomic_and_reports_mismatch() {
        let store = kv(memory_database());
        let namespace = &["cas"];
        assert_eq!(
            store
                .compare_and_put(namespace, "k", None, json!({"v": 1}))
                .await
                .map_err(|error| panic!("compare_and_put failed: {error}"))
                .ok(),
            Some(StoreCompareAndPutOutcome::Applied)
        );
        assert_eq!(
            store
                .compare_and_put(namespace, "k", None, json!({"v": 2}))
                .await
                .map_err(|error| panic!("compare_and_put failed: {error}"))
                .ok(),
            Some(StoreCompareAndPutOutcome::Mismatch)
        );
        assert_eq!(
            store
                .compare_and_put(namespace, "k", Some(json!({"v": 1})), json!({"v": 3}))
                .await
                .map_err(|error| panic!("compare_and_put failed: {error}"))
                .ok(),
            Some(StoreCompareAndPutOutcome::Applied)
        );
        let item = store
            .get(namespace, "k")
            .await
            .map_err(|error| panic!("get failed: {error}"))
            .ok()
            .flatten();
        assert_eq!(item.map(|item| item.value), Some(json!({"v": 3})));
    }

    #[tokio::test]
    async fn keyword_search_returns_relevance_ordered_matches() {
        let store = kv(memory_database());
        let namespace = &["user", "memory"];
        for (key, content) in [
            ("a", "the build uses cargo and rust"),
            ("b", "unrelated note about coffee"),
            ("c", "cargo cargo cargo build"),
        ] {
            store
                .put(namespace, key, json!({"content": content}))
                .await
                .map_err(|error| panic!("put failed: {error}"))
                .ok();
        }
        let results = store
            .search(namespace, "cargo build", 10)
            .await
            .map_err(|error| panic!("search failed: {error}"))
            .ok()
            .unwrap_or_default();
        assert!(!results.is_empty(), "keyword search returned no matches");
        assert!(
            results.iter().all(|item| item.key != "b"
                || item.value["content"] == json!("unrelated note about coffee")),
            "search must not invent matches for unrelated content"
        );
        assert!(
            results.iter().any(|item| item.key == "c"),
            "the strongest match must be returned"
        );
        assert!(results.iter().all(|item| item.score.is_some()));
        // Searching another namespace must not leak rows.
        assert!(
            store
                .search(&["other"], "cargo", 10)
                .await
                .map_err(|error| panic!("search failed: {error}"))
                .ok()
                .unwrap_or_default()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn semantic_and_hybrid_search_fail_closed() {
        let store = kv(memory_database());
        let namespace = &["user"];
        let semantic = store
            .search_with(namespace, SearchQuery::semantic("anything", 5))
            .await;
        assert!(
            semantic.is_err(),
            "semantic search must not silently degrade"
        );
        let hybrid = store
            .search_with(namespace, SearchQuery::hybrid("anything", 5))
            .await;
        assert!(hybrid.is_err(), "hybrid search must not silently degrade");
    }

    #[tokio::test]
    async fn prune_and_dedup_operate_on_current_rows() {
        let store = kv(memory_database());
        let namespace = &["maintenance"];
        store
            .put(
                namespace,
                "expired",
                json!({"content": "old", "expires_at": 1u64}),
            )
            .await
            .map_err(|error| panic!("put failed: {error}"))
            .ok();
        store
            .put(namespace, "live", json!({"content": "new"}))
            .await
            .map_err(|error| panic!("put failed: {error}"))
            .ok();
        assert_eq!(
            store
                .prune_expired(namespace)
                .await
                .map_err(|error| panic!("prune failed: {error}"))
                .ok(),
            Some(1)
        );
        store
            .put(namespace, "dup-a", json!({"content": "same"}))
            .await
            .map_err(|error| panic!("put failed: {error}"))
            .ok();
        store
            .put(namespace, "dup-b", json!({"content": "same"}))
            .await
            .map_err(|error| panic!("put failed: {error}"))
            .ok();
        assert_eq!(
            store
                .dedup_by_content(namespace)
                .await
                .map_err(|error| panic!("dedup failed: {error}"))
                .ok(),
            Some(1)
        );
        assert_eq!(
            store
                .list(namespace)
                .await
                .map_err(|error| panic!("list failed: {error}"))
                .ok()
                .unwrap_or_default()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn values_persist_across_database_reopen() {
        let root = temp_root();
        {
            let store = kv(file_database(&root));
            store
                .put(&["user", "memories"], "durable", json!({"content": "kept"}))
                .await
                .map_err(|error| panic!("put failed: {error}"))
                .ok();
        }
        let reopened = kv(file_database(&root));
        let item = reopened
            .get(&["user", "memories"], "durable")
            .await
            .map_err(|error| panic!("get after reopen failed: {error}"))
            .ok()
            .flatten();
        assert_eq!(
            item.map(|item| item.value),
            Some(json!({"content": "kept"}))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn schema_is_idempotent_and_prefixed() {
        let root = temp_root();
        let database = file_database(&root);
        SqliteMemoryKv::ensure_schema(&database)
            .map_err(|error| panic!("first ensure failed: {error}"))
            .ok();
        SqliteMemoryKv::ensure_schema(&database)
            .map_err(|error| panic!("second ensure failed: {error}"))
            .ok();
        let tables = database
            .read_blocking(None, |connection| {
                let mut statement = connection
                    .prepare("SELECT name FROM sqlite_schema WHERE type='table'")
                    .map_err(|error| memory_io_error("prepare table list", error))?;
                let names = statement
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(|error| memory_io_error("query table list", error))?;
                let mut collected = Vec::new();
                for name in names {
                    collected.push(name.map_err(|error| memory_io_error("read table", error))?);
                }
                Ok(collected)
            })
            .map_err(|error| panic!("list tables failed: {error}"))
            .ok()
            .unwrap_or_default();
        assert!(tables.iter().any(|name| name == "echo_agent_memory_kv"));
        assert!(
            tables.iter().any(|name| name == "echo_agent_memory_kv_fts"),
            "keyword index must exist with the echo_agent_ prefix"
        );
        assert!(
            tables
                .iter()
                .all(|name| name.starts_with("echo_agent_") || name.starts_with("sqlite_")),
            "database must contain only echo_agent_ prefixed tables"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
    fn integrity_database() -> Result<SqliteDatabase> {
        SqliteDatabase::open_in_memory_core(
            crate::sqlite::DatabaseKind::Workspace,
            "memory-integrity-test",
            Some("integrity-workspace"),
        )
    }

    fn damage_memory_payload(
        database: &SqliteDatabase,
        scope: &str,
        namespace: &[&str],
        key: &str,
    ) -> Result<()> {
        let storage_key = memory_kv_storage_key(namespace, key)?;
        database.transaction_blocking(None, |connection| {
            let content_id: String = connection.query_row(
                "SELECT value_content_id FROM echo_agent_memory_kv WHERE scope_id=?1 AND key=?2",
                params![scope,storage_key], |row| row.get(0),
            ).map_err(|error| memory_kv_sql_error("read corruption fixture content reference",error))?;
            let payload:Vec<u8> = connection.query_row("SELECT payload FROM echo_agent_content_blob WHERE content_id=?1",[&content_id],|row|row.get(0))
                .map_err(|error|memory_kv_sql_error("read corruption fixture payload",error))?;
            let before=String::from_utf8(payload).map_err(|error|MemoryError::SerializationError(error.to_string()))?;
            let after=before.replace("cargo one","cargo two");
            assert_ne!(before,after,"fixture must change the actual stored value");
            assert_eq!(before.len(),after.len(),"damage must retain valid length and JSON");
            let _:Value=serde_json::from_str(&after).map_err(|error|MemoryError::SerializationError(error.to_string()))?;
            connection.execute("UPDATE echo_agent_content_blob SET payload=?1 WHERE content_id=?2",params![after.as_bytes(),content_id])
                .map_err(|error|memory_kv_sql_error("damage a valid JSON authority row",error))?;
            Ok(())
        })
    }

    fn check_cache(database: &SqliteDatabase, scope: &str) -> Result<()> {
        database.read_blocking(None, |connection| {
            let stale = SqliteMemoryKv::search_cache_out_of_sync(connection, scope)
                .map_err(|error| memory_kv_sql_error("check cache after memory write", error))?;
            assert!(!stale, "unexpected stale cache in {scope}");
            Ok(())
        })
    }

    #[tokio::test]
    async fn rowid_write_rebuilds_missing_or_displaced_rows_in_the_original_transaction()
    -> Result<()> {
        for damage in ["missing", "moved", "wrong_scope", "wrong_key"] {
            for delete in [false, true] {
                let database = integrity_database()?;
                let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
                let peer = SqliteMemoryKv::new(database.clone(), "scope-b")?;
                let ns = &["notes"];
                store.put(ns, "one", json!("original")).await?;
                store.put(ns, "two", json!("neighbor")).await?;
                peer.put(ns, "one", json!("foreign")).await?;
                let peer_before = peer.key_snapshot(ns, "one")?;
                let key = memory_kv_storage_key(ns, "one")?;
                database.transaction_blocking(None, |tx| {
                    let row_id = SqliteMemoryKv::current_row_id(tx, store.scope_id(), &key)?;
                    let sql = match damage {
                        "missing" => "DELETE FROM echo_agent_memory_kv_fts WHERE rowid=?1",
                        "moved" => {
                            "UPDATE echo_agent_memory_kv_fts SET rowid=900000 WHERE rowid=?1"
                        }
                        "wrong_scope" => {
                            "UPDATE echo_agent_memory_kv_fts SET scope_id='scope-b' WHERE rowid=?1"
                        }
                        _ => {
                            "UPDATE echo_agent_memory_kv_fts SET storage_key='stale' WHERE rowid=?1"
                        }
                    };
                    assert_eq!(
                        tx.execute(sql, [row_id])
                            .map_err(|e| memory_kv_sql_error("damage one FTS row", e))?,
                        1
                    );
                    // 第二个缺口区分实际重建与仅覆盖目标行。
                    tx.execute(
                        "DELETE FROM echo_agent_memory_kv_fts WHERE scope_id=?1 AND storage_key=?2",
                        params![store.scope_id(), memory_kv_storage_key(ns, "two")?],
                    )
                    .map_err(|e| memory_kv_sql_error("remove neighboring FTS row", e))?;
                    if delete {
                        assert!(store.delete_in_transaction(tx, ns, "one")?);
                        assert!(!store.delete_in_transaction(tx, ns, "one")?);
                    } else {
                        store.put_in_transaction(tx, ns, "one", json!("updated"))?;
                        assert_eq!(
                            SqliteMemoryKv::current_row_id(tx, store.scope_id(), &key)?,
                            row_id
                        );
                    }
                    let witness = store.key_witness_in_transaction(tx, ns, "one")?;
                    assert_eq!(witness.semantic_revision, 2);
                    assert_eq!(witness.present, !delete);
                    Ok(())
                })?;
                // 在 search 有机会自愈前检查，不能以搜索成功替代写路径校验。
                check_cache(&database, store.scope_id())?;
                check_cache(&database, peer.scope_id())?;
                assert_eq!(peer.key_snapshot(ns, "one")?, peer_before);
                assert_eq!(peer.search(ns, "foreign", 5).await?.len(), 1);
                assert!(store.search(ns, "foreign", 5).await?.is_empty());
                assert!(store.search(ns, "original", 5).await?.is_empty());
                assert_eq!(store.search(ns, "neighbor", 5).await?.len(), 1);
                assert_eq!(store.search(ns, "updated", 5).await?.is_empty(), delete);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn rowid_duplicate_is_repaired_on_search_or_reopen_and_reused_slot_is_safe() -> Result<()>
    {
        for delete in [false, true] {
            let database = integrity_database()?;
            let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
            let ns = &["notes"];
            store.put(ns, "one", json!("original")).await?;
            database.transaction_blocking(None, |tx| {
                tx.execute(
                    "INSERT INTO echo_agent_memory_kv_fts
                    (rowid,scope_id,namespace,storage_key,value_content_id,content)
                    SELECT 900000,scope_id,json_extract(key,'$[0]'),key,value_content_id,'phantom'
                    FROM echo_agent_memory_kv WHERE scope_id=?1",
                    [store.scope_id()],
                )
                .map_err(|e| memory_kv_sql_error("duplicate FTS entry", e))?;
                Ok(())
            })?;
            if delete {
                assert!(store.delete(ns, "one").await?);
            } else {
                assert_eq!(
                    store
                        .compare_and_put(ns, "one", Some(json!("original")), json!("updated"))
                        .await?,
                    StoreCompareAndPutOutcome::Applied
                );
            }
            let before = store.key_snapshot(ns, "one")?;
            if delete {
                let _reopened = SqliteMemoryKv::new(database.clone(), store.scope_id())?;
                check_cache(&database, store.scope_id())?;
            }
            assert!(store.search(ns, "phantom", 5).await?.is_empty());
            check_cache(&database, store.scope_id())?;
            assert_eq!(store.key_snapshot(ns, "one")?, before);
            assert_eq!(store.search(ns, "updated", 5).await?.is_empty(), delete);
        }

        let database = integrity_database()?;
        let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
        database.transaction_blocking(None, |tx| {
            // 空主表的下一个 rowid 被损坏的派生行占用。
            tx.execute(
                "INSERT INTO echo_agent_memory_kv_fts
                (rowid,scope_id,namespace,storage_key,value_content_id,content)
                VALUES (1,'scope-a','[]','stale','missing','phantom')",
                [],
            )
            .map_err(|e| memory_kv_sql_error("occupy next memory row id", e))?;
            store.put_in_transaction(tx, &["notes"], "new", json!("replacement"))
        })?;
        check_cache(&database, store.scope_id())?;
        assert_eq!(store.search(&["notes"], "replacement", 5).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn rowid_rebuild_failure_rolls_back_cache_value_and_head() -> Result<()> {
        let database = integrity_database()?;
        let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
        let peer = SqliteMemoryKv::new(database.clone(), "scope-b")?;
        let ns = &["notes"];
        store.put(ns, "one", json!("original")).await?;
        store.put(ns, "bad", json!("cargo one")).await?;
        peer.put(ns, "one", json!("foreign")).await?;
        let before = store.key_snapshot(ns, "one")?;
        let authority = live_scope_authority_refs(&database)?;
        damage_memory_payload(&database, store.scope_id(), ns, "bad")?;
        database.transaction_blocking(None, |tx| {
            let row_id = SqliteMemoryKv::current_row_id(
                tx,
                store.scope_id(),
                &memory_kv_storage_key(ns, "one")?,
            )?;
            tx.execute(
                "DELETE FROM echo_agent_memory_kv_fts WHERE rowid=?1",
                [row_id],
            )
            .map_err(|e| memory_kv_sql_error("force repair before commit", e))?;
            Ok(())
        })?;
        assert!(store.put(ns, "one", json!("changed")).await.is_err());
        assert!(store.delete(ns, "one").await.is_err());
        assert_eq!(store.key_snapshot(ns, "one")?, before);
        assert_eq!(live_scope_authority_refs(&database)?, authority);
        check_cache(&database, peer.scope_id())?;
        database.read_blocking(None, |connection| {
            let texts = connection
                .query_row(
                    "SELECT group_concat(content) FROM echo_agent_memory_kv_fts WHERE scope_id=?1",
                    [store.scope_id()],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|e| memory_kv_sql_error("check rolled-back FTS repair", e))?;
            assert_eq!(texts, "cargo one");
            Ok(())
        })
    }

    // 用同一合法值批量填充两个作用域，避免把逐条建夹具的耗时算给被测写入。
    fn seed_fts_cost_rows(tx: &Transaction<'_>, total: i64) -> Result<()> {
        let entry = StoredMemoryEntry::new(json!("initial"), 1, 1);
        let content_id = crate::sqlite::put_json(tx, crate::sqlite::CODEC_JSON, &entry)?;
        let revision = crate::sqlite::encode_sequence(1);
        for scope in ["scope-a", "scope-b"] {
            tx.execute(
                "WITH RECURSIVE seq(n) AS (
                        VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<?1
                     )
                     INSERT INTO echo_agent_memory_kv_head(scope_id,key,semantic_revision,present)
                     SELECT ?2,json_array(json_array('notes'),printf('k%05d',n)),?3,1 FROM seq",
                params![total / 2, scope, revision.as_slice()],
            )
            .map_err(|e| memory_kv_sql_error("seed memory key heads", e))?;
        }
        tx.execute(
            "INSERT INTO echo_agent_memory_kv(scope_id,key,revision,value_content_id,updated_at)
                 SELECT scope_id,key,semantic_revision,?1,?2 FROM echo_agent_memory_kv_head
                 ORDER BY scope_id,key",
            params![content_id, memory_kv_timestamp()],
        )
        .map_err(|e| memory_kv_sql_error("seed memory cost rows", e))?;
        let count = tx
            .execute(
                "INSERT INTO echo_agent_memory_kv_fts
                    (rowid,scope_id,namespace,storage_key,value_content_id,content)
                 SELECT rowid,scope_id,json_extract(key,'$[0]'),key,value_content_id,'initial'
                 FROM echo_agent_memory_kv ORDER BY rowid",
                [],
            )
            .map_err(|e| memory_kv_sql_error("seed memory cost index", e))?;
        assert_eq!(i64::try_from(count).ok(), Some(total));
        Ok(())
    }

    // progress_handler 需要独占可变连接。先在独立内存库完成同一套建库和填充，
    // 再装探针并开始测量事务。应用连接的原 owner 和 deadline 回调保持不变。
    fn fts_cost_connection(total: i64) -> Result<Connection> {
        let mut connection = Connection::open_in_memory()
            .map_err(|e| memory_kv_sql_error("open FTS cost database", e))?;
        connection
            .execute_batch("PRAGMA foreign_keys=ON")
            .map_err(|e| memory_kv_sql_error("enable FTS fixture foreign keys", e))?;
        crate::sqlite::ensure_core_schema(
            &connection,
            crate::sqlite::DatabaseKind::Workspace,
            "memory-integrity-test",
            Some("integrity-workspace"),
        )?;
        let tx = connection
            .transaction()
            .map_err(|e| memory_kv_sql_error("start FTS fixture transaction", e))?;
        tx.execute_batch(MEMORY_KV_DDL)
            .map_err(|e| memory_kv_sql_error("initialize FTS cost rows", e))?;
        SqliteMemoryKv::ensure_search_cache_shape(&tx)?;
        seed_fts_cost_rows(&tx, total)?;
        tx.commit()
            .map_err(|e| memory_kv_sql_error("commit FTS cost fixture", e))?;
        Ok(connection)
    }

    fn assert_cost_snapshot(
        tx: &Transaction<'_>,
        scope: &str,
        storage_key: &str,
        expected: &SqliteMemoryKeySnapshot,
    ) -> Result<()> {
        let witness = SqliteMemoryKv::read_key_witness(tx, scope, storage_key)?;
        let value =
            SqliteMemoryKv::read_existing(tx, scope, storage_key)?.map(|(_, entry)| entry.value);
        assert_eq!(witness, expected.witness);
        assert_eq!(value, expected.value);
        Ok(())
    }

    #[test]
    fn rowid_hot_write_keeps_peer_scope_and_scales() -> Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};

        const LEGACY_DELETE: &str =
            "DELETE FROM echo_agent_memory_kv_fts WHERE scope_id=?1 AND storage_key=?2";
        let ns = &["notes"];
        let mut baseline = None;
        for total in [1_000_i64, 10_000, 50_000] {
            let database = integrity_database()?;
            let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
            let peer = SqliteMemoryKv::new(database.clone(), "scope-b")?;
            database.transaction_blocking(None, |tx| seed_fts_cost_rows(tx, total))?;

            let mut connection = fts_cost_connection(total)?;
            let steps = Arc::new(AtomicU64::new(0));
            let counter = steps.clone();
            connection
                .progress_handler(
                    1,
                    Some(move || {
                        counter.fetch_add(1, Ordering::Relaxed);
                        false
                    }),
                )
                .map_err(|e| memory_kv_sql_error("install memory cost probe", e))?;
            let measured = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| memory_kv_sql_error("start FTS measurement", e))?;

            // 只统计闭包中执行的 SQL。两库的探针外校验、准备和提交不计入步数。
            let measure = |operation: &dyn Fn() -> Result<()>| -> Result<u64> {
                steps.store(0, Ordering::Relaxed);
                operation()?;
                let count = steps.load(Ordering::Relaxed);
                assert!(
                    count > 0,
                    "SQLite progress probe did not observe any operations"
                );
                Ok(count)
            };
            let costs = database.transaction_blocking(None, |owner_tx| {
                let tx = &measured;
                let scope = store.scope_id();
                let storage_key = memory_kv_storage_key(ns, "k00001")?;
                let row_id = SqliteMemoryKv::current_row_id(tx, scope, &storage_key)?;
                for (sql, args) in [
                    (LEGACY_DELETE, params![scope, storage_key]),
                    (DELETE_MEMORY_KV_FTS_ROW, params![row_id, scope, storage_key]),
                ] {
                    let detail: String = tx
                        .query_row(&format!("EXPLAIN QUERY PLAN {sql}"), args, |row| row.get(3))
                        .map_err(|e| memory_kv_sql_error("explain cache removal", e))?;
                    eprintln!("V13 rows={total} sql={sql} plan={detail}");
                }

                // 在同一夹具执行原删除并回滚，保留原始的健康索引。
                tx.execute_batch("SAVEPOINT legacy_scan")
                    .map_err(|e| memory_kv_sql_error("save FTS cost fixture", e))?;
                let legacy = measure(&|| {
                    let changed = tx.execute(LEGACY_DELETE, params![scope, storage_key])
                        .map_err(|e| memory_kv_sql_error("legacy FTS scan", e))?;
                    assert_eq!(changed, 1);
                    Ok(())
                })?;
                tx.execute_batch("ROLLBACK TO legacy_scan; RELEASE legacy_scan")
                    .map_err(|e| memory_kv_sql_error("restore FTS cost fixture", e))?;

                let mut max_update = 0_u64;
                let mut max_delete = 0_u64;
                for index in [1, total / 4, total / 2] {
                    let key = format!("k{index:05}");
                    let peer_before = peer.key_snapshot_in_transaction(owner_tx, ns, &key)?;
                    assert_eq!(peer_before.value, Some(json!("initial")));
                    // 原 owner 上走公开入口。独立连接上计量相同的生产写入函数，
                    // 逐步比较值、语义头及另一作用域，禁止借用外库事务调用公开入口。
                    let encoded = memory_kv_storage_key(ns, &key)?;
                    assert_cost_snapshot(tx, peer.scope_id(), &encoded, &peer_before)?;
                    let update = measure(&|| {
                        SqliteMemoryKv::require_head_table(tx)?;
                        SqliteMemoryKv::put_value(tx, scope, ns, &encoded, json!("updated"))
                    })?;
                    store.put_in_transaction(owner_tx, ns, &key, json!("updated"))?;
                    let updated = store.key_snapshot_in_transaction(owner_tx, ns, &key)?;
                    assert_eq!(updated.value, Some(json!("updated")));
                    assert_eq!(updated.witness.semantic_revision, 2);
                    assert_cost_snapshot(tx, scope, &encoded, &updated)?;
                    assert_cost_snapshot(tx, peer.scope_id(), &encoded, &peer_before)?;
                    assert_eq!(peer.key_snapshot_in_transaction(owner_tx, ns, &key)?, peer_before);
                    let delete = measure(&|| {
                        SqliteMemoryKv::require_head_table(tx)?;
                        assert!(SqliteMemoryKv::delete_row(tx, scope, &encoded)?);
                        Ok(())
                    })?;
                    assert!(store.delete_in_transaction(owner_tx, ns, &key)?);
                    let deleted = store.key_snapshot_in_transaction(owner_tx, ns, &key)?;
                    assert_eq!(deleted.value, None);
                    assert_eq!(deleted.witness.semantic_revision, 3);
                    assert_cost_snapshot(tx, scope, &encoded, &deleted)?;
                    assert_cost_snapshot(tx, peer.scope_id(), &encoded, &peer_before)?;
                    assert_eq!(peer.key_snapshot_in_transaction(owner_tx, ns, &key)?, peer_before);
                    eprintln!(
                        "V13 rows={total} key={key} steps legacy={legacy} update={update} delete={delete}"
                    );
                    max_update = max_update.max(update);
                    max_delete = max_delete.max(delete);
                }
                assert!(!store.delete_in_transaction(owner_tx, ns, "absent")?);
                let miss = measure(&|| {
                    SqliteMemoryKv::require_head_table(tx)?;
                    let absent = memory_kv_storage_key(ns, "absent")?;
                    assert!(!SqliteMemoryKv::delete_row(tx, scope, &absent)?);
                    Ok(())
                })?;
                eprintln!("V13 rows={total} steps missing_delete={miss}");
                Ok((legacy, max_update, max_delete, miss))
            })?;
            measured
                .commit()
                .map_err(|e| memory_kv_sql_error("commit FTS measurement", e))?;
            connection
                .progress_handler(0, None::<fn() -> bool>)
                .map_err(|e| memory_kv_sql_error("remove memory cost probe", e))?;
            for scope in [store.scope_id(), peer.scope_id()] {
                let stale = SqliteMemoryKv::search_cache_out_of_sync(&connection, scope)
                    .map_err(|e| memory_kv_sql_error("verify measured FTS cache", e))?;
                assert!(!stale, "unexpected stale measured cache in {scope}");
            }
            check_cache(&database, store.scope_id())?;
            check_cache(&database, peer.scope_id())?;
            let (legacy, update, delete, miss) = costs;
            let (old, put0, delete0, miss0) = *baseline.get_or_insert(costs);
            if total > 1_000 {
                // 总行数放大 10/50 倍。原扫描应明显增长，实际单行写允许
                // B-tree 层数、缓存和 FTS 分段差异，不允许同阶增长。
                assert!(legacy >= old.saturating_mul(if total == 10_000 { 5 } else { 25 }));
                assert!(
                    update <= put0.saturating_mul(3),
                    "rows={total}, update={update}, base={put0}"
                );
                assert!(
                    delete <= delete0.saturating_mul(3),
                    "rows={total}, delete={delete}, base={delete0}"
                );
                assert!(
                    miss <= miss0.saturating_mul(3),
                    "rows={total}, missing={miss}, base={miss0}"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_memory_reads_reject_same_length_valid_json_damage() -> Result<()> {
        let database = integrity_database()?;
        let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
        store
            .put(&["notes"], "one", json!({"content":"cargo one"}))
            .await?;
        damage_memory_payload(&database, "scope-a", &["notes"], "one")?;
        assert!(store.get(&["notes"], "one").await.is_err());
        assert!(store.list(&["notes"]).await.is_err());
        assert!(store.search(&["notes"], "cargo", 10).await.is_err());
        // The cache key/ref closure is healthy: normal open must not parse all
        // values or rebuild FTS. An actual authority read still fails loudly.
        let reopened = SqliteMemoryKv::new(database.clone(), "scope-a")?;
        assert!(reopened.get(&["notes"], "one").await.is_err());
        assert!(reopened.search(&["notes"], "absent", 10).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn missing_or_stale_search_cache_rebuilds_from_current_values_on_reopen() -> Result<()> {
        for damage in ["drop", "clear", "partial", "reference", "shape", "orphan"] {
            let database = integrity_database()?;
            let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
            store
                .put(&["notes"], "one", json!({"content":"cargo one"}))
                .await?;
            store
                .put(&["notes"], "two", json!({"content":"cargo second"}))
                .await?;
            let authority:Vec<(String,Vec<u8>,String)>=database.read_blocking(None,|connection| {
                let mut statement=connection.prepare("SELECT key,revision,value_content_id FROM echo_agent_memory_kv ORDER BY key")
                    .map_err(|error|memory_kv_sql_error("prepare current authority fingerprint",error))?;
                let rows=statement.query_map([],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)))
                    .map_err(|error|memory_kv_sql_error("query current authority fingerprint",error))?;
                rows.collect::<std::result::Result<Vec<_>,_>>().map_err(|error|memory_kv_sql_error("read current authority fingerprint",error))
            })?;
            database.transaction_blocking(None,|connection| {
                let sql=match damage {
                    "drop"=>"DROP TABLE echo_agent_memory_kv_fts",
                    "clear"=>"DELETE FROM echo_agent_memory_kv_fts",
                    "partial"=>"DELETE FROM echo_agent_memory_kv_fts WHERE rowid=(SELECT min(rowid) FROM echo_agent_memory_kv_fts)",
                    "shape"=>"DROP TABLE echo_agent_memory_kv_fts; CREATE TABLE echo_agent_memory_kv_fts(scope_id TEXT,namespace TEXT,storage_key TEXT,value_content_id TEXT,content TEXT)",
                    "orphan"=>r#"INSERT INTO echo_agent_memory_kv_fts(rowid,scope_id,namespace,storage_key,value_content_id,content) VALUES(900000,'scope-a','["notes"]','[["notes"],"ghost"]','missing','cargo phantom')"#,
                    _=>"UPDATE echo_agent_memory_kv_fts SET value_content_id='missing-cache-reference'",
                };
                connection.execute_batch(sql).map_err(|error|memory_kv_sql_error("damage disposable search cache",error))
            })?;
            let reopened = SqliteMemoryKv::new(database.clone(), "scope-a")?;
            assert_eq!(
                reopened.search(&["notes"], "cargo", 10).await?.len(),
                2,
                "case={damage}"
            );
            assert_eq!(
                reopened
                    .get(&["notes"], "one")
                    .await?
                    .map(|entry| entry.value),
                Some(json!({"content":"cargo one"}))
            );
            let after:Vec<(String,Vec<u8>,String)>=database.read_blocking(None,|connection| {
                let mut statement=connection.prepare("SELECT key,revision,value_content_id FROM echo_agent_memory_kv ORDER BY key")
                    .map_err(|error|memory_kv_sql_error("prepare repaired authority fingerprint",error))?;
                let rows=statement.query_map([],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)))
                    .map_err(|error|memory_kv_sql_error("query repaired authority fingerprint",error))?;
                rows.collect::<std::result::Result<Vec<_>,_>>().map_err(|error|memory_kv_sql_error("read repaired authority fingerprint",error))
            })?;
            assert_eq!(
                authority, after,
                "repair must not rewrite current KV/revision/content; case={damage}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn missing_search_table_is_repaired_once_for_an_existing_store() -> Result<()> {
        let database = integrity_database()?;
        let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
        let peer = SqliteMemoryKv::new(database.clone(), "scope-b")?;
        store
            .put(&["notes"], "one", json!({"content":"cargo one"}))
            .await?;
        peer.put(&["notes"], "peer", json!({"content":"scope-b private"}))
            .await?;
        database.transaction_blocking(None, |connection| {
            connection
                .execute_batch("DROP TABLE echo_agent_memory_kv_fts")
                .map_err(|error| memory_kv_sql_error("remove active FTS cache", error))
        })?;
        assert_eq!(store.search(&["notes"], "cargo", 5).await?.len(), 1);
        assert_eq!(peer.search(&["notes"], "private", 5).await?.len(), 1);
        assert!(store.search(&["notes"], "private", 5).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn cache_repair_does_not_replace_bad_authority_or_decode_other_scopes() -> Result<()> {
        let database = integrity_database()?;
        let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
        let peer = SqliteMemoryKv::new(database.clone(), "scope-b")?;
        store
            .put(&["notes"], "one", json!({"content":"cargo one"}))
            .await?;
        peer.put(&["notes"], "bad", json!({"content":"cargo one private"}))
            .await?;
        damage_memory_payload(&database, "scope-b", &["notes"], "bad")?;
        database.transaction_blocking(None, |connection| {
            connection
                .execute_batch("DELETE FROM echo_agent_memory_kv_fts")
                .map_err(|error| {
                    memory_kv_sql_error("clear cache before scope-local repair", error)
                })
        })?;
        let reopened = SqliteMemoryKv::new(database.clone(), "scope-a")?;
        assert_eq!(reopened.search(&["notes"], "cargo", 5).await?.len(), 1);
        assert!(SqliteMemoryKv::new(database.clone(), "scope-b").is_err());
        assert!(peer.get(&["notes"], "bad").await.is_err());
        Ok(())
    }

    type LiveScopeAuthorityRef = (String, String, Vec<u8>, String);

    fn live_scope_authority_refs(database: &SqliteDatabase) -> Result<Vec<LiveScopeAuthorityRef>> {
        database.read_blocking(None, |connection| {
            let mut statement = connection.prepare(
                "SELECT scope_id,key,revision,value_content_id FROM echo_agent_memory_kv ORDER BY scope_id,key",
            ).map_err(|error| memory_kv_sql_error("prepare live-scope authority references", error))?;
            let rows = statement.query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            }).map_err(|error| memory_kv_sql_error("read live-scope authority references", error))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|error| memory_kv_sql_error("decode live-scope authority references", error))
        })
    }

    fn damage_live_scope_cache(database: &SqliteDatabase, damage: &str) -> Result<()> {
        database.transaction_blocking(None, |connection| {
            let sql = match damage {
                "drop" => "DROP TABLE echo_agent_memory_kv_fts",
                "shape" => "DROP TABLE echo_agent_memory_kv_fts; CREATE TABLE echo_agent_memory_kv_fts(scope_id TEXT,namespace TEXT,storage_key TEXT,value_content_id TEXT,content TEXT)",
                "partial" => "DELETE FROM echo_agent_memory_kv_fts WHERE scope_id='scope-b' AND storage_key='[[\"notes\"],\"two\"]'",
                "clear" => "DELETE FROM echo_agent_memory_kv_fts WHERE scope_id='scope-b'",
                _ => return Err(MemoryError::SerializationError("unknown live-scope cache fixture".into()).into()),
            };
            connection.execute_batch(sql)
                .map_err(|error| memory_kv_sql_error("damage a live-scope disposable cache", error))
        })
    }

    #[tokio::test]
    async fn live_scope_search_recovers_after_another_scope_recreates_the_global_cache()
    -> Result<()> {
        for damage in ["drop", "shape"] {
            let database = integrity_database()?;
            let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
            let peer = SqliteMemoryKv::new(database.clone(), "scope-b")?;
            for (key, content) in [("one", "cargo one scopea"), ("two", "cargo two scopea")] {
                store
                    .put(&["notes"], key, json!({"content": content}))
                    .await?;
            }
            for (key, content) in [("one", "cargo one scopeb"), ("two", "cargo two scopeb")] {
                peer.put(&["notes"], key, json!({"content": content}))
                    .await?;
            }
            assert_eq!(store.search(&["notes"], "cargo", 10).await?.len(), 2);
            assert_eq!(peer.search(&["notes"], "cargo", 10).await?.len(), 2);
            let authority = live_scope_authority_refs(&database)?;
            damage_live_scope_cache(&database, damage)?;
            let reopened = SqliteMemoryKv::new(database.clone(), "scope-a")?;
            assert_eq!(reopened.search(&["notes"], "scopea", 10).await?.len(), 2);
            assert_eq!(
                peer.list(&["notes"]).await?.len(),
                2,
                "the old scope-b handle still has its current authority; case={damage}"
            );
            let mut restored = peer.search(&["notes"], "scopeb", 10).await?;
            restored.sort_by(|left, right| left.key.cmp(&right.key));
            assert_eq!(
                restored
                    .iter()
                    .map(|item| (item.key.as_str(), item.value.clone()))
                    .collect::<Vec<_>>(),
                vec![
                    ("one", json!({"content": "cargo one scopeb"})),
                    ("two", json!({"content": "cargo two scopeb"}))
                ],
                "recreating the global cache for scope-a must not silently hide a live scope-b; case={damage}"
            );
            // Alternate both original handles and the new scope-a handle. A
            // local repair must preserve the peer's already restored cache.
            for (reader, own, foreign) in [
                (&store, "scopea", "scopeb"),
                (&peer, "scopeb", "scopea"),
                (&reopened, "scopea", "scopeb"),
                (&peer, "scopeb", "scopea"),
            ] {
                assert_eq!(
                    reader.search(&["notes"], own, 10).await?.len(),
                    2,
                    "case={damage}"
                );
                assert!(
                    reader.search(&["notes"], foreign, 10).await?.is_empty(),
                    "scope leak; case={damage}"
                );
                let counts: (i64, i64) = database.read_blocking(None, |connection| {
                    connection.query_row("SELECT (SELECT count(*) FROM echo_agent_memory_kv_fts WHERE scope_id='scope-a'),(SELECT count(*) FROM echo_agent_memory_kv_fts WHERE scope_id='scope-b')", [], |row| Ok((row.get(0)?, row.get(1)?)))
                        .map_err(|error| memory_kv_sql_error("read alternating live-scope cache counts", error))
                })?;
                assert_eq!(
                    counts,
                    (2, 2),
                    "repair must not keep discarding the other live scope; case={damage}"
                );
            }
            assert_eq!(
                live_scope_authority_refs(&database)?,
                authority,
                "cache recovery must not rewrite current authority; case={damage}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn live_scope_search_repairs_partial_and_empty_cache_without_reopening() -> Result<()> {
        for damage in ["partial", "clear"] {
            let database = integrity_database()?;
            let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
            let peer = SqliteMemoryKv::new(database.clone(), "scope-b")?;
            store
                .put(&["notes"], "foreign", json!({"content": "cargo scopea"}))
                .await?;
            peer.put(&["notes"], "one", json!({"content": "cargo one scopeb"}))
                .await?;
            peer.put(&["notes"], "two", json!({"content": "cargo two scopeb"}))
                .await?;
            let authority = live_scope_authority_refs(&database)?;
            damage_live_scope_cache(&database, damage)?;
            let mut keys = peer
                .search(&["notes"], "cargo", 10)
                .await?
                .into_iter()
                .map(|item| item.key)
                .collect::<Vec<_>>();
            keys.sort();
            assert_eq!(
                keys,
                vec!["one", "two"],
                "even a nonempty partial result must detect missing current cache rows; case={damage}"
            );
            assert_eq!(store.search(&["notes"], "scopea", 10).await?.len(), 1);
            assert!(peer.search(&["notes"], "scopea", 10).await?.is_empty());
            assert_eq!(
                live_scope_authority_refs(&database)?,
                authority,
                "case={damage}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn live_scope_cache_repair_isolates_a_damaged_foreign_authority_and_fails_its_owner()
    -> Result<()> {
        for damage in ["drop", "shape", "clear"] {
            let database = integrity_database()?;
            let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
            let peer = SqliteMemoryKv::new(database.clone(), "scope-b")?;
            store
                .put(&["notes"], "one", json!({"content": "cargo one scopea"}))
                .await?;
            peer.put(
                &["notes"],
                "one",
                json!({"content": "cargo one damagedforeign"}),
            )
            .await?;
            damage_memory_payload(&database, "scope-b", &["notes"], "one")?;
            let authority = live_scope_authority_refs(&database)?;
            damage_live_scope_cache(&database, damage)?;
            let reopened = SqliteMemoryKv::new(database.clone(), "scope-a")?;
            assert_eq!(
                reopened.search(&["notes"], "scopea", 10).await?.len(),
                1,
                "scope-a repair must not parse the damaged scope-b value; case={damage}"
            );
            assert!(
                peer.search(&["notes"], "cargo", 10).await.is_err(),
                "a missing peer cache must expose the actual authority failure, not return a false empty result; case={damage}"
            );
            assert!(peer.get(&["notes"], "one").await.is_err());
            assert_eq!(
                store.search(&["notes"], "scopea", 10).await?.len(),
                1,
                "failed peer repair must not discard the healthy scope cache; case={damage}"
            );
            assert_eq!(
                live_scope_authority_refs(&database)?,
                authority,
                "bad authority must remain untouched; case={damage}"
            );
        }
        Ok(())
    }

    fn mark_key_tip(
        store: &SqliteMemoryKv,
        key: &str,
        operation: &str,
    ) -> Result<SqliteMemoryKeyWitness> {
        store.database().transaction_blocking(None, |transaction| {
            let current = store.key_witness_in_transaction(transaction, &["notes"], key)?;
            assert!(store.set_key_tip_in_transaction(
                transaction,
                &["notes"],
                key,
                &current,
                operation
            )?);
            store.key_witness_in_transaction(transaction, &["notes"], key)
        })
    }

    #[tokio::test]
    async fn key_head_raw_writes_same_value_aba_delete_recreate_and_clear_keep_lifetimes()
    -> Result<()> {
        let database = integrity_database()?;
        let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
        let never = store.key_snapshot(&["notes"], "key")?;
        assert_eq!(
            never.witness,
            SqliteMemoryKeyWitness {
                semantic_revision: 0,
                present: false,
                tip_operation_id: None
            }
        );
        store
            .put(&["notes"], "key", json!({"content": "cargo A"}))
            .await?;
        let first = mark_key_tip(&store, "key", "original-operation")?;
        assert_eq!(first.semantic_revision, 1);
        store
            .put(&["notes"], "key", json!({"content": "cargo A"}))
            .await?;
        let same = store.key_snapshot(&["notes"], "key")?;
        assert_eq!(
            same.witness.semantic_revision, 2,
            "ordinary same-value put starts another semantic lifetime"
        );
        assert_eq!(same.witness.tip_operation_id, None);
        store
            .put(&["notes"], "key", json!({"content": "cargo B"}))
            .await?;
        store
            .put(&["notes"], "key", json!({"content": "cargo A"}))
            .await?;
        let aba = store.key_snapshot(&["notes"], "key")?;
        assert_eq!(aba.value, same.value);
        assert_eq!(aba.witness.semantic_revision, 4);
        assert_ne!(aba.witness, first);
        assert!(store.delete(&["notes"], "key").await?);
        let absent = store.key_snapshot(&["notes"], "key")?;
        assert_eq!(absent.value, None);
        assert!(!absent.witness.present);
        assert_eq!(absent.witness.semantic_revision, 5);
        assert_ne!(
            absent.witness, never.witness,
            "a tombstone must not become never-seen absence"
        );
        assert!(!store.delete(&["notes"], "key").await?);
        assert_eq!(store.key_snapshot(&["notes"], "key")?, absent);
        store
            .put(&["notes"], "key", json!({"content": "cargo A"}))
            .await?;
        assert_eq!(
            store
                .key_snapshot(&["notes"], "key")?
                .witness
                .semantic_revision,
            6
        );
        // Store has no separate clear API: clearing a namespace uses its real
        // delete path and must retain the same per-key tombstones.
        for item in store.list(&["notes"]).await? {
            assert!(store.delete(&["notes"], &item.key).await?);
        }
        assert_eq!(
            store
                .key_snapshot(&["notes"], "key")?
                .witness
                .semantic_revision,
            7
        );
        assert!(store.list(&["notes"]).await?.is_empty());
        assert!(!database.transaction_blocking(None, |transaction| {
            store.set_key_tip_in_transaction(transaction, &["notes"], "key", &first, "stale-tip")
        })?);
        Ok(())
    }

    #[tokio::test]
    async fn key_head_recall_cas_preserves_tip_but_other_raw_or_unknown_changes_do_not()
    -> Result<()> {
        use echo_core::memory::types::{MemoryMeta, TypedMemoryValue};
        let database = integrity_database()?;
        let store = SqliteMemoryKv::new(database, "scope-a")?;
        let mut value = TypedMemoryValue::new("cargo fact", MemoryMeta::default()).to_value()?;
        value["meta"]["last_recalled_at"] = json!(9_000_000_000_u64);
        value["unknown_fact"] = json!({"integer": u64::MAX, "review": true});
        store.put(&["notes"], "key", value.clone()).await?;
        let reviewed = mark_key_tip(&store, "key", "reviewed-tip")?;
        let mut recalled = value.clone();
        recalled["meta"]["recall_count"] = json!(1);
        recalled["meta"]["last_recalled_at"] = json!(1);
        assert_eq!(
            store
                .compare_and_put(&["notes"], "key", Some(value), recalled.clone())
                .await?,
            StoreCompareAndPutOutcome::Applied
        );
        assert_eq!(
            store.key_snapshot(&["notes"], "key")?.witness,
            reviewed,
            "real recall CAS may observe a backwards clock without replacing the fact"
        );
        let mut changed_unknown = recalled.clone();
        changed_unknown["meta"]["recall_count"] = json!(2);
        changed_unknown["unknown_fact"]["review"] = json!(false);
        assert_eq!(
            store
                .compare_and_put(&["notes"], "key", Some(recalled), changed_unknown.clone())
                .await?,
            StoreCompareAndPutOutcome::Applied
        );
        let changed = store.key_snapshot(&["notes"], "key")?;
        assert_eq!(
            changed.witness.semantic_revision,
            reviewed.semantic_revision + 1
        );
        assert_eq!(
            changed.witness.tip_operation_id, None,
            "unknown original facts cannot disappear in typed projection"
        );
        let marked = mark_key_tip(&store, "key", "new-tip")?;
        let mut raw_telemetry = changed_unknown;
        raw_telemetry["meta"]["recall_count"] = json!(3);
        raw_telemetry["meta"]["last_recalled_at"] = json!(2);
        store.put(&["notes"], "key", raw_telemetry.clone()).await?;
        let raw = store.key_snapshot(&["notes"], "key")?;
        assert_eq!(raw.witness.semantic_revision, marked.semantic_revision + 1);
        assert_eq!(
            raw.witness.tip_operation_id, None,
            "ordinary put is not the real recall CAS path"
        );
        let mut jumped = raw_telemetry.clone();
        jumped["meta"]["recall_count"] = json!(9);
        assert_eq!(
            store
                .compare_and_put(&["notes"], "key", Some(raw_telemetry), jumped)
                .await?,
            StoreCompareAndPutOutcome::Applied
        );
        assert_eq!(
            store
                .key_snapshot(&["notes"], "key")?
                .witness
                .semantic_revision,
            raw.witness.semantic_revision + 1
        );
        let mut saturated = store
            .key_snapshot(&["notes"], "key")?
            .value
            .ok_or_else(|| MemoryError::NotFound("recall saturation value".into()))?;
        saturated["meta"]["recall_count"] = json!(u32::MAX);
        saturated["meta"]["last_recalled_at"] = json!(99);
        store.put(&["notes"], "key", saturated.clone()).await?;
        let saturated_tip = mark_key_tip(&store, "key", "saturated-recall")?;
        let mut observed = saturated.clone();
        observed["meta"]["last_recalled_at"] = json!(2);
        assert_eq!(
            store
                .compare_and_put(&["notes"], "key", Some(saturated), observed)
                .await?,
            StoreCompareAndPutOutcome::Applied
        );
        assert_eq!(
            store.key_snapshot(&["notes"], "key")?.witness,
            saturated_tip
        );
        Ok(())
    }

    #[tokio::test]
    async fn key_head_tombstone_and_operation_tip_survive_user_database_reopen() -> Result<()> {
        let root = temp_root();
        let path = root.join("user.sqlite");
        let tombstone = {
            let database = SqliteDatabase::open_user_core(&path, "key-head-reopen")?;
            let store = SqliteMemoryKv::new(database, "scope-a")?;
            store
                .put(&["notes"], "key", json!({"content": "original"}))
                .await?;
            assert!(store.delete(&["notes"], "key").await?);
            mark_key_tip(
                &store,
                "key",
                "deleted-operation-with-independent-retention",
            )?
        };
        let database = SqliteDatabase::open_user_core(&path, "key-head-reopen")?;
        let store = SqliteMemoryKv::new(database, "scope-a")?;
        let after = store.key_snapshot(&["notes"], "key")?;
        assert_eq!(after.value, None);
        assert_eq!(after.witness, tombstone);
        assert_eq!(tombstone.semantic_revision, 2);
        store
            .put(&["notes"], "key", json!({"content": "original"}))
            .await?;
        assert_eq!(
            store.key_snapshot(&["notes"], "key")?.witness,
            SqliteMemoryKeyWitness {
                semantic_revision: 3,
                present: true,
                tip_operation_id: None,
            }
        );
        drop(store);
        std::fs::remove_dir_all(&root).map_err(|error| {
            MemoryError::IoError(format!("remove user memory witness root: {error}"))
        })?;
        Ok(())
    }

    #[tokio::test]
    async fn key_head_ttl_and_dedup_removal_preserve_tombstones() -> Result<()> {
        let store = SqliteMemoryKv::new(integrity_database()?, "scope-a")?;
        store
            .put(
                &["notes"],
                "expired",
                json!({"content": "old", "expires_at": 1_u64}),
            )
            .await?;
        let expired = store.key_snapshot(&["notes"], "expired")?;
        assert_eq!(store.prune_expired(&["notes"]).await?, 1);
        let removed = store.key_snapshot(&["notes"], "expired")?;
        assert!(!removed.witness.present);
        assert_eq!(
            removed.witness.semantic_revision,
            expired.witness.semantic_revision + 1
        );
        for key in ["duplicate-a", "duplicate-b"] {
            store
                .put(&["notes"], key, json!({"content": "same"}))
                .await?;
        }
        assert_eq!(store.dedup_by_content(&["notes"]).await?, 1);
        let heads = [
            store.key_snapshot(&["notes"], "duplicate-a")?,
            store.key_snapshot(&["notes"], "duplicate-b")?,
        ];
        assert_eq!(heads.iter().filter(|head| head.witness.present).count(), 1);
        assert!(
            heads
                .iter()
                .any(|head| !head.witness.present && head.witness.semantic_revision == 2)
        );
        let gone = if heads[0].witness.present {
            "duplicate-b"
        } else {
            "duplicate-a"
        };
        store
            .put(&["notes"], gone, json!({"content": "same"}))
            .await?;
        assert_eq!(
            store
                .key_snapshot(&["notes"], gone)?
                .witness
                .semantic_revision,
            3
        );
        Ok(())
    }

    #[tokio::test]
    async fn key_head_hot_advance_foreign_owner_overflow_and_outer_rollback_are_atomic()
    -> Result<()> {
        let database = integrity_database()?;
        let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
        let absent = store.key_snapshot(&["notes"], "hot-only")?;
        database.transaction_blocking(None, |transaction| {
            let current = store
                .advance_key_witness_in_transaction(
                    transaction,
                    &["notes"],
                    "hot-only",
                    &absent.witness,
                )?
                .ok_or_else(|| {
                    MemoryError::SerializationError("hot source witness was stale".into())
                })?;
            assert!(!current.present);
            assert_eq!(current.semantic_revision, 1);
            assert!(store.set_key_tip_in_transaction(
                transaction,
                &["notes"],
                "hot-only",
                &current,
                "hot-source-tip"
            )?);
            assert!(
                store
                    .advance_key_witness_in_transaction(
                        transaction,
                        &["notes"],
                        "hot-only",
                        &absent.witness
                    )?
                    .is_none()
            );
            Ok(())
        })?;
        assert_eq!(
            store
                .get(&["notes"], "hot-only")
                .await?
                .map(|item| item.value),
            None
        );
        store
            .put(&["notes"], "key", json!({"content": "cargo A"}))
            .await?;
        mark_key_tip(&store, "key", "original")?;
        let before = store.key_snapshot(&["notes"], "key")?;
        let failed: Result<()> = database.transaction_blocking(None, |transaction| {
            store.put_in_transaction(
                transaction,
                &["notes"],
                "key",
                json!({"content": "cargo B"}),
            )?;
            let current = store.key_witness_in_transaction(transaction, &["notes"], "key")?;
            assert!(store.set_key_tip_in_transaction(
                transaction,
                &["notes"],
                "key",
                &current,
                "rolled-back"
            )?);
            Err(MemoryError::SerializationError("injected outer business failure".into()).into())
        });
        assert!(failed.is_err());
        assert_eq!(store.key_snapshot(&["notes"], "key")?, before);
        assert_eq!(
            store
                .search(&["notes"], "cargo", 10)
                .await?
                .first()
                .map(|item| item.value.clone()),
            before.value
        );
        let foreign = integrity_database()?;
        assert!(
            foreign
                .transaction_blocking(None, |transaction| store.key_witness_in_transaction(
                    transaction,
                    &["notes"],
                    "key"
                ))
                .is_err()
        );
        let storage_key = memory_kv_storage_key(&["notes"], "key")?;
        database.transaction_blocking(None, |transaction| {
            transaction.execute("UPDATE echo_agent_memory_kv_head SET semantic_revision=?3 WHERE scope_id=?1 AND key=?2", params!["scope-a", storage_key, &crate::sqlite::encode_sequence(u64::MAX)[..]])
                .map_err(|error| memory_kv_sql_error("set checked semantic overflow fixture", error))?;
            Ok(())
        })?;
        let maximum = store.key_snapshot(&["notes"], "key")?;
        assert!(
            store
                .put(&["notes"], "key", json!({"content": "overflow"}))
                .await
                .is_err()
        );
        assert!(store.delete(&["notes"], "key").await.is_err());
        assert_eq!(store.key_snapshot(&["notes"], "key")?, maximum);
        Ok(())
    }

    #[tokio::test]
    async fn key_head_missing_table_presence_damage_and_metadata_only_reads_fail_closed()
    -> Result<()> {
        let database = integrity_database()?;
        let store = SqliteMemoryKv::new(database.clone(), "scope-a")?;
        store
            .put(&["notes"], "one", json!({"content": "cargo one"}))
            .await?;
        let before = store.key_snapshot(&["notes"], "one")?;
        damage_memory_payload(&database, "scope-a", &["notes"], "one")?;
        assert_eq!(
            database.transaction_blocking(None, |transaction| store.key_witness_in_transaction(
                transaction,
                &["notes"],
                "one"
            ))?,
            before.witness,
            "head/tip inspection must not parse current or historical payloads"
        );
        assert!(store.key_snapshot(&["notes"], "one").is_err());
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute(
                    "UPDATE echo_agent_memory_kv_head SET present=0 WHERE scope_id='scope-a'",
                    [],
                )
                .map_err(|error| memory_kv_sql_error("damage current head presence", error))?;
            Ok(())
        })?;
        let error = store
            .key_snapshot(&["notes"], "one")
            .err()
            .ok_or_else(|| MemoryError::SerializationError("bad presence was accepted".into()))?;
        assert!(
            error.to_string().contains("presence"),
            "presence must fail before unrelated payload damage: {error}"
        );
        let empty_database = integrity_database()?;
        let empty = SqliteMemoryKv::new(empty_database.clone(), "scope-a")?;
        empty_database.transaction_blocking(None, |transaction| {
            transaction
                .execute_batch("DROP TABLE echo_agent_memory_kv_head")
                .map_err(|error| memory_kv_sql_error("remove empty required head table", error))
        })?;
        assert!(SqliteMemoryKv::ensure_schema(&empty_database).is_err());
        assert!(empty.get(&["notes"], "absent").await.is_err());
        assert!(empty.list(&["notes"]).await.is_err());
        assert!(empty.search(&["notes"], "cargo", 10).await.is_err());
        assert!(SqliteMemoryKv::new(empty_database, "scope-a").is_err());
        Ok(())
    }
}
