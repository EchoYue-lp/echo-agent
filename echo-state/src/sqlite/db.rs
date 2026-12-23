//! Shared SQLite database owner.
//!
//! Conversation, runtime-state and journal facts that live in the same database
//! root must share one connection owner so that a single explicit transaction can
//! cover them. Opening two connections on the same path does *not* make two
//! writes atomic, so this type is the only supported entry point for the new
//! format.
//!
//! Concurrency contract:
//! - one writer owner per normalized database root (a single `Connection` behind
//!   a mutex), matching SQLite's single-writer WAL model;
//! - reads and writes run on a blocking task, never on an async executor;
//! - the caller's absolute deadline bounds lock waiting and the operation itself,
//!   and is never re-applied after a commit (a committed write must not be
//!   reported as a timeout);
//! - no transaction is held across IPC, network or model calls.

use echo_core::utils::blocking::{
    BlockingFileOperationKey, BlockingFileOperationScope, run_keyed_file_operation_with_deadline,
};
use echo_core::utils::fs::{
    ExistingRegularFileGuard, SharedFileLease, matching_existing_regular_len,
    open_existing_regular_guard, try_exclusive_file_lease, try_shared_file_lease,
    try_shared_file_lease_existing_parent,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, LazyLock, Mutex, TryLockError, Weak,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::Duration;

use echo_core::error::{MemoryError, Result};
use echo_core::memory::conversation::PersistenceCallContext;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use super::schema::{OwnerSchema, SchemaScope, SqliteApplicationSchema, ensure_journal_schema};
use crate::util::{expand_tilde, memory_io_error};

/// Upper bound for one call's SQLite busy wait.
///
/// The caller's remaining budget always shortens this; the constant only keeps a
/// generous caller deadline from turning every lock wait into a multi-minute
/// stall inside one blocking task.
const MAX_BUSY_TIMEOUT_MS: u128 = 5_000;

/// Which data scope a database file belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseKind {
    /// Workspace scope: transcript, runtime state, task journal facts.
    Workspace,
    /// User scope: user-level chat event journal facts.
    User,
}

impl DatabaseKind {
    /// Stable on-disk spelling used by `echo_agent_database_metadata.database_kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::User => "user",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "workspace" => Ok(Self::Workspace),
            "user" => Ok(Self::User),
            other => Err(MemoryError::SerializationError(format!(
                "unknown SQLite database_kind: {other}"
            ))
            .into()),
        }
    }
}

static OWNERS: LazyLock<Mutex<HashMap<PathBuf, Weak<DatabaseInner>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct DatabaseInner {
    path: PathBuf,
    database_id: String,
    kind: DatabaseKind,
    product_data_generation: String,
    workspace_id: Option<String>,
    schema: OwnerSchema,
    file_guard: Option<ExistingRegularFileGuard>,
    connection: Mutex<Connection>,
    connection_identity: AtomicUsize,
    committed_row_transactions: AtomicU64,
    // Fields drop in declaration order: close SQLite before releasing its lease.
    _lifetime_lease: Option<SharedFileLease>,
}

/// A shared, deadline-aware SQLite database handle.
#[derive(Clone)]
pub struct SqliteDatabase {
    inner: Arc<DatabaseInner>,
    // Request resources belong to a temporary handle, never the shared owner
    // registry: retaining a host here must not create a persistent owner cycle.
    resources: Vec<Arc<dyn std::any::Any + Send + Sync>>,
}

impl SqliteDatabase {
    /// Remove a retired workspace database after its original owners drained.
    /// The registry lock and exclusive sidecar lease exclude new owners and
    /// require all cooperating processes to close their connections first.
    /// Scope validation protects a user's unrelated file at the reserved path.
    pub fn remove_closed_workspace(
        path: impl AsRef<Path>,
        product_data_generation: &str,
        workspace_id: &str,
    ) -> Result<bool> {
        Self::remove_closed_workspace_with_schema(
            path,
            product_data_generation,
            workspace_id,
            OwnerSchema::Framework(SchemaScope::Core),
        )
    }

    /// Remove a retired application database using its own identity validator.
    pub fn remove_closed_application_workspace(
        path: impl AsRef<Path>,
        product_data_generation: &str,
        workspace_id: &str,
        schema: &'static SqliteApplicationSchema,
    ) -> Result<bool> {
        Self::remove_closed_workspace_with_schema(
            path,
            product_data_generation,
            workspace_id,
            OwnerSchema::Application(schema),
        )
    }

    fn remove_closed_workspace_with_schema(
        path: impl AsRef<Path>,
        product_data_generation: &str,
        workspace_id: &str,
        schema: OwnerSchema,
    ) -> Result<bool> {
        let requested = expand_tilde(path.as_ref());
        let metadata = match std::fs::symlink_metadata(&requested) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(memory_io_error("inspect workspace SQLite removal", error).into());
            }
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(MemoryError::Unsupported(
                "workspace SQLite removal requires its original regular file".into(),
            )
            .into());
        }
        let path = canonical_database_path(&requested)?;
        let mut owners = OWNERS
            .lock()
            .map_err(|_| MemoryError::IoError("SQLite owner registry poisoned".into()))?;
        owners.retain(|_, owner| owner.strong_count() > 0);
        if owners
            .get(&path)
            .is_some_and(|owner| owner.strong_count() > 0)
        {
            return Err(MemoryError::Unsupported(
                "workspace SQLite database still has a live owner".into(),
            )
            .into());
        }
        // An idle connection still owns SQLite's WAL namespace. Checkpoint
        // success alone cannot authorize unlinking it, even in a local app.
        let _removal_lease = try_exclusive_file_lease(&path)
            .map_err(|error| memory_io_error("acquire workspace SQLite removal lease", error))?;
        let guard = open_existing_regular_guard(&path)
            .map_err(|error| memory_io_error("bind workspace SQLite removal identity", error))?;
        let connection =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|error| memory_io_error("inspect retired workspace SQLite", error))?;
        // Removal only needs the always-present core identity; a journal-free
        // (Echo) database must still be removable.
        if schema
            .inspect(
                &connection,
                DatabaseKind::Workspace,
                product_data_generation,
                Some(workspace_id),
            )?
            .is_none()
        {
            return Err(MemoryError::Unsupported(
                "workspace SQLite removal has no owned format identity".into(),
            )
            .into());
        }
        drop(connection);
        // Merge any committed WAL first so a later unlink error leaves a usable
        // database. This is not permission to discard an active writer's WAL.
        let connection =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(|error| memory_io_error("open retired workspace SQLite cleanup", error))?;
        connection
            .busy_timeout(Duration::ZERO)
            .map_err(|error| memory_io_error("bound retired workspace SQLite cleanup", error))?;
        let (busy, _, _): (i64, i64, i64) = connection
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|error| memory_io_error("checkpoint retired workspace SQLite", error))?;
        if busy != 0 {
            return Err(MemoryError::Unsupported(
                "retired workspace SQLite still has active WAL users".into(),
            )
            .into());
        }
        drop(connection);
        matching_existing_regular_len(&path, &guard)
            .map_err(|error| memory_io_error("workspace SQLite changed during cleanup", error))?;
        for suffix in ["-wal", "-shm"] {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            echo_core::utils::fs::remove_file_durable(Path::new(&name)).map_err(|error| {
                memory_io_error("remove retired workspace SQLite sidecar", error)
            })?;
        }
        echo_core::utils::fs::remove_file_durable(&path)
            .map_err(|error| memory_io_error("remove retired workspace SQLite", error))?;
        owners.remove(&path);
        Ok(true)
    }

    /// Open (or create) a workspace database at `path`.
    ///
    /// `workspace_id` is persisted in `database_metadata` and is the only scope
    /// identity the file may carry; a different workspace must not reuse it.
    pub fn open_workspace(
        path: impl AsRef<Path>,
        product_data_generation: impl Into<String>,
        workspace_id: &str,
    ) -> Result<Self> {
        Self::open(
            path,
            DatabaseKind::Workspace,
            product_data_generation.into(),
            Some(workspace_id),
            OwnerSchema::Framework(SchemaScope::Full),
        )
    }

    /// Open a workspace database that only gets the business/core tables.
    ///
    /// Echo uses this: the generic journal tables must not exist merely because
    /// the application persisted conversations and task state.
    pub fn open_workspace_core(
        path: impl AsRef<Path>,
        product_data_generation: impl Into<String>,
        workspace_id: &str,
    ) -> Result<Self> {
        Self::open(
            path,
            DatabaseKind::Workspace,
            product_data_generation.into(),
            Some(workspace_id),
            OwnerSchema::Framework(SchemaScope::Core),
        )
    }

    /// Open or create a database managed by an application format.
    pub fn open_application(
        path: impl AsRef<Path>,
        kind: DatabaseKind,
        product_data_generation: impl Into<String>,
        workspace_id: Option<&str>,
        schema: &'static SqliteApplicationSchema,
    ) -> Result<Self> {
        Self::open(
            path,
            kind,
            product_data_generation.into(),
            workspace_id,
            OwnerSchema::Application(schema),
        )
    }

    /// Open an existing current-format workspace without creating or repairing it.
    ///
    /// `None` means the path is absent and has no live owner. Invalid files,
    /// aliases, changed physical identities and mismatched scopes are errors.
    /// This synchronous admission belongs on the caller's blocking I/O path,
    /// just like [`Self::open_workspace_core`]. Optional journal tables are not
    /// created and all returned handles use the ordinary shared owner registry.
    pub fn open_existing_workspace_core(
        path: impl AsRef<Path>,
        product_data_generation: impl Into<String>,
        workspace_id: &str,
    ) -> Result<Option<Self>> {
        Self::open_existing_workspace_with_schema(
            path,
            product_data_generation,
            workspace_id,
            OwnerSchema::Framework(SchemaScope::Core),
        )
    }

    /// Open an existing application workspace without creating or repairing it.
    pub fn open_existing_application_workspace(
        path: impl AsRef<Path>,
        product_data_generation: impl Into<String>,
        workspace_id: &str,
        schema: &'static SqliteApplicationSchema,
    ) -> Result<Option<Self>> {
        Self::open_existing_workspace_with_schema(
            path,
            product_data_generation,
            workspace_id,
            OwnerSchema::Application(schema),
        )
    }

    fn open_existing_workspace_with_schema(
        path: impl AsRef<Path>,
        product_data_generation: impl Into<String>,
        workspace_id: &str,
        schema: OwnerSchema,
    ) -> Result<Option<Self>> {
        if workspace_id.is_empty() {
            return Err(MemoryError::Unsupported(
                "a workspace SQLite database requires a non-empty workspace id".into(),
            )
            .into());
        }
        let requested = expand_tilde(path.as_ref());
        let path = canonical_existing_database_path(&requested)?;
        let generation = product_data_generation.into();
        let mut owners = OWNERS
            .lock()
            .map_err(|_| MemoryError::IoError("SQLite owner registry poisoned".into()))?;
        owners.retain(|_, owner| owner.strong_count() > 0);
        if let Some(inner) = owners.get(&path).and_then(Weak::upgrade) {
            drop(owners);
            if inner.database_id.trim().is_empty() {
                return Err(MemoryError::Unsupported(
                    "existing SQLite owner has no current-format identity".into(),
                )
                .into());
            }
            return Self::from_registered_owner(
                inner,
                DatabaseKind::Workspace,
                &generation,
                Some(workspace_id),
                schema,
            )
            .map(Some);
        }
        // Bind the original no-follow file before taking its lifetime lease.
        // Missing paths never acquire a lease or create an empty replacement.
        let file_guard = match open_existing_regular_guard(&requested) {
            Ok(guard) => guard,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(memory_io_error("bind existing SQLite physical file", error).into());
            }
        };
        matching_existing_regular_len(&path, &file_guard)
            .map_err(|error| memory_io_error("verify existing SQLite canonical file", error))?;
        let mut lifetime_lease = Some(
            try_shared_file_lease_existing_parent(&path)
                .map_err(|error| memory_io_error("acquire SQLite owner lifetime lease", error))?,
        );
        let connection = open_existing_connection(&path, &requested, &file_guard)?;
        let database_id = schema
            .inspect(
                &connection,
                DatabaseKind::Workspace,
                &generation,
                Some(workspace_id),
            )?
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                MemoryError::Unsupported(
                    "existing SQLite file has no current-format identity".into(),
                )
            })?;
        configure_connection(&connection)?;
        matching_existing_regular_len(&requested, &file_guard).map_err(|error| {
            memory_io_error("existing SQLite file changed during admission", error)
        })?;
        matching_existing_regular_len(&path, &file_guard)
            .map_err(|error| memory_io_error("existing SQLite canonical file changed", error))?;
        let database = Self::from_owned_connection(
            connection,
            path.clone(),
            DatabaseKind::Workspace,
            generation,
            Some(workspace_id),
            database_id,
            schema,
            Some(file_guard),
            &mut lifetime_lease,
        )?;
        owners.insert(path, Arc::downgrade(&database.inner));
        Ok(Some(database))
    }

    /// Open (or create) a user-scope database at `path`.
    pub fn open_user(
        path: impl AsRef<Path>,
        product_data_generation: impl Into<String>,
    ) -> Result<Self> {
        Self::open(
            path,
            DatabaseKind::User,
            product_data_generation.into(),
            None,
            OwnerSchema::Framework(SchemaScope::Full),
        )
    }

    /// Open a user-scope database without the optional journal tables.
    pub fn open_user_core(
        path: impl AsRef<Path>,
        product_data_generation: impl Into<String>,
    ) -> Result<Self> {
        Self::open(
            path,
            DatabaseKind::User,
            product_data_generation.into(),
            None,
            OwnerSchema::Framework(SchemaScope::Core),
        )
    }

    fn open(
        path: impl AsRef<Path>,
        kind: DatabaseKind,
        product_data_generation: String,
        workspace_id: Option<&str>,
        schema: OwnerSchema,
    ) -> Result<Self> {
        let path = expand_tilde(path.as_ref());
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|error| memory_io_error("failed to create SQLite directory", error))?;
        }

        let path = canonical_database_path(&path)?;
        let mut owners = OWNERS
            .lock()
            .map_err(|_| MemoryError::IoError("SQLite owner registry poisoned".into()))?;
        owners.retain(|_, owner| owner.strong_count() > 0);
        if let Some(inner) = owners.get(&path).and_then(Weak::upgrade) {
            // Retain the original owner before releasing the registry. Never
            // wait for its connection while holding OWNERS: a retained owner
            // may need that registry during its own operation/retirement.
            drop(owners);
            return Self::from_registered_owner(
                inner,
                kind,
                &product_data_generation,
                workspace_id,
                schema,
            );
        }
        let mut lifetime_lease = Some(
            try_shared_file_lease(&path)
                .map_err(|error| memory_io_error("acquire SQLite owner lifetime lease", error))?,
        );
        let connection = Connection::open(&path)
            .map_err(|e| memory_io_error("failed to open SQLite database", e))?;
        let database = Self::from_connection(
            connection,
            path.clone(),
            kind,
            product_data_generation,
            workspace_id,
            &mut lifetime_lease,
            schema,
        )?;
        owners.insert(path, Arc::downgrade(&database.inner));
        Ok(database)
    }

    fn from_registered_owner(
        inner: Arc<DatabaseInner>,
        kind: DatabaseKind,
        product_data_generation: &str,
        workspace_id: Option<&str>,
        schema: OwnerSchema,
    ) -> Result<Self> {
        if inner.kind != kind
            || inner.product_data_generation != product_data_generation
            || inner.workspace_id.as_deref() != workspace_id
            || !inner.schema.same_format(schema)
        {
            return Err(MemoryError::Unsupported(
                "SQLite owner scope, workspace or product generation mismatch".into(),
            )
            .into());
        }
        inner.run(None, |connection| {
            let identity =
                schema
                    .core()
                    .inspect(connection, kind, product_data_generation, workspace_id)?;
            if identity.as_deref() != Some(inner.database_id.as_str()) {
                return Err(
                    MemoryError::Unsupported("live SQLite owner identity changed".into()).into(),
                );
            }
            if matches!(schema, OwnerSchema::Framework(SchemaScope::Full)) {
                // Full consumers alone opt in after Core authority is valid.
                ensure_journal_schema(connection, kind)?;
            }
            inner.verify_file()
        })?;
        Ok(Self {
            inner,
            resources: Vec::new(),
        })
    }

    /// Open an in-memory database. Only intended for tests and offline tooling:
    /// WAL is reported as `memory` because the database has no persistent file.
    pub fn open_in_memory(
        kind: DatabaseKind,
        product_data_generation: impl Into<String>,
        workspace_id: Option<&str>,
    ) -> Result<Self> {
        Self::open_in_memory_scoped(
            kind,
            product_data_generation,
            workspace_id,
            OwnerSchema::Framework(SchemaScope::Full),
        )
    }

    /// In-memory database with only the core tables (application/business tests).
    pub fn open_in_memory_core(
        kind: DatabaseKind,
        product_data_generation: impl Into<String>,
        workspace_id: Option<&str>,
    ) -> Result<Self> {
        Self::open_in_memory_scoped(
            kind,
            product_data_generation,
            workspace_id,
            OwnerSchema::Framework(SchemaScope::Core),
        )
    }

    fn open_in_memory_scoped(
        kind: DatabaseKind,
        product_data_generation: impl Into<String>,
        workspace_id: Option<&str>,
        schema: OwnerSchema,
    ) -> Result<Self> {
        let connection = Connection::open_in_memory()
            .map_err(|error| memory_io_error("failed to open in-memory SQLite database", error))?;
        Self::from_connection(
            connection,
            PathBuf::from(":memory:"),
            kind,
            product_data_generation.into(),
            workspace_id,
            &mut None,
            schema,
        )
    }

    fn from_connection(
        connection: Connection,
        path: PathBuf,
        kind: DatabaseKind,
        product_data_generation: String,
        workspace_id: Option<&str>,
        lifetime_lease: &mut Option<SharedFileLease>,
        schema: OwnerSchema,
    ) -> Result<Self> {
        schema.inspect(&connection, kind, &product_data_generation, workspace_id)?;
        // Apply durability settings before creating any schema or publishing its owner.
        configure_connection(&connection)?;
        let database_id =
            schema.initialize(&connection, kind, &product_data_generation, workspace_id)?;

        let file_guard = if path == Path::new(":memory:") {
            None
        } else {
            Some(
                open_existing_regular_guard(&path)
                    .map_err(|e| memory_io_error("failed to bind SQLite physical file", e))?,
            )
        };
        Self::from_owned_connection(
            connection,
            path,
            kind,
            product_data_generation,
            workspace_id,
            database_id,
            schema,
            file_guard,
            lifetime_lease,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn from_owned_connection(
        connection: Connection,
        path: PathBuf,
        kind: DatabaseKind,
        product_data_generation: String,
        workspace_id: Option<&str>,
        database_id: String,
        schema: OwnerSchema,
        file_guard: Option<ExistingRegularFileGuard>,
        lifetime_lease: &mut Option<SharedFileLease>,
    ) -> Result<Self> {
        let database = Self {
            inner: Arc::new(DatabaseInner {
                path,
                database_id,
                kind,
                product_data_generation,
                workspace_id: workspace_id.map(str::to_string),
                schema,
                file_guard,
                connection: Mutex::new(connection),
                connection_identity: AtomicUsize::new(0),
                committed_row_transactions: AtomicU64::new(0),
                _lifetime_lease: lifetime_lease.take(),
            }),
            resources: Vec::new(),
        };
        // Arc keeps the Connection at a stable address for the owner's entire
        // lifetime. Transactions borrow that Connection; no pointer is ever
        // dereferenced through this identity and no second lock is needed.
        {
            let connection = database.inner.connection.lock().map_err(|_| {
                MemoryError::IoError("SQLite connection lock poisoned during initialization".into())
            })?;
            database.inner.connection_identity.store(
                std::ptr::from_ref::<Connection>(&connection) as usize,
                Ordering::Relaxed,
            );
        }
        Ok(database)
    }

    pub(super) fn schema(&self) -> OwnerSchema {
        self.inner.schema
    }

    /// 当前物理 owner 创建后，经过本库事务入口且实际更改行的成功提交数。
    /// 同一连接的克隆共享计数。用于观测，不是可恢复的业务序号或跨进程计数。
    pub fn committed_row_transactions(&self) -> u64 {
        self.inner
            .committed_row_transactions
            .load(Ordering::Relaxed)
    }

    /// Test whether this owner was opened with the given application schema.
    pub fn uses_application_schema(&self, schema: &'static SqliteApplicationSchema) -> bool {
        self.schema().same_format(OwnerSchema::Application(schema))
    }

    /// Retain a request's existing resources through its actual blocking I/O.
    ///
    /// Use the returned handle for one accepted operation, rather than storing
    /// it in a long-lived host. Cancellation may drop the caller future while
    /// a started transaction still commits or rolls back; the dispatched task
    /// retains these resources until that work has really ended.
    pub fn retaining<R>(&self, resource: R) -> Self
    where
        R: Send + Sync + 'static,
    {
        let mut resources = self.resources.clone();
        resources.push(Arc::new(resource));
        Self {
            inner: Arc::clone(&self.inner),
            resources,
        }
    }

    /// A joint transaction requires this exact live owner, not only equal paths or ids.
    pub fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Verify the physical owner of an active transaction without re-locking it.
    /// A backup preserves logical database IDs but has a different Connection.
    pub fn owns_transaction(&self, transaction: &Transaction<'_>) -> bool {
        std::ptr::from_ref::<Connection>(transaction) as usize
            == self.inner.connection_identity.load(Ordering::Relaxed)
    }

    fn operation_key(&self) -> BlockingFileOperationKey {
        BlockingFileOperationKey::new(
            "shared-sqlite",
            self.inner.path.clone(),
            BlockingFileOperationScope::Collection(self.inner.database_id.clone()),
        )
    }

    /// Normalized database path this handle owns.
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Persisted `echo_agent_database_metadata.database_id`.
    pub fn database_id(&self) -> &str {
        &self.inner.database_id
    }

    /// Data scope this database was created for.
    pub fn kind(&self) -> DatabaseKind {
        self.inner.kind
    }

    /// Workspace identity bound at database creation; user databases have none.
    pub fn workspace_id(&self) -> Option<&str> {
        self.inner.workspace_id.as_deref()
    }

    /// Product-data generation recorded at creation time.
    pub fn product_data_generation(&self) -> &str {
        &self.inner.product_data_generation
    }

    /// Run one blocking read operation under the caller's deadline.
    pub async fn read<T, F>(
        &self,
        context: Option<PersistenceCallContext>,
        operation: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        let resources = self.resources.clone();
        run_keyed_file_operation_with_deadline(
            self.operation_key(),
            call_deadline(context)?,
            move || {
                let _resources = resources;
                inner.run(context, operation)
            },
        )
        .await
        .map_err(map_owner_error)?
    }

    /// Run one blocking mutation under the caller's deadline.
    pub async fn write<T, F>(
        &self,
        context: Option<PersistenceCallContext>,
        operation: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        let resources = self.resources.clone();
        run_keyed_file_operation_with_deadline(
            self.operation_key(),
            call_deadline(context)?,
            move || {
                let _resources = resources;
                inner.run(context, operation)
            },
        )
        .await
        .map_err(map_owner_error)?
    }

    /// Run one mutation inside an explicit `BEGIN IMMEDIATE` transaction.
    ///
    /// The transaction commits before this returns. A failure rolls back; a
    /// commit failure is reported as the real error rather than a timeout.
    pub async fn transaction<T, F>(
        &self,
        context: Option<PersistenceCallContext>,
        operation: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        let resources = self.resources.clone();
        run_keyed_file_operation_with_deadline(
            self.operation_key(),
            call_deadline(context)?,
            move || {
                let _resources = resources;
                inner.transaction(context, operation)
            },
        )
        .await
        .map_err(map_owner_error)?
    }

    /// Synchronous read used by stores that already run on a blocking task.
    pub fn read_blocking<T>(
        &self,
        context: Option<PersistenceCallContext>,
        operation: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        self.inner.run(context, operation)
    }

    /// Synchronous transaction used by stores that already run on a blocking
    /// task.
    pub fn transaction_blocking<T>(
        &self,
        context: Option<PersistenceCallContext>,
        operation: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.inner.transaction(context, operation)
    }
}

fn call_deadline(context: Option<PersistenceCallContext>) -> Result<Option<std::time::Instant>> {
    context
        .map(|context| {
            std::time::Instant::now()
                .checked_add(context.remaining_duration()?)
                .ok_or_else(|| {
                    MemoryError::SerializationError("SQLite admission deadline overflow".into())
                        .into()
                })
        })
        .transpose()
}

fn map_owner_error(
    error: echo_core::utils::blocking::BlockingFileOperationError,
) -> echo_core::error::ReactError {
    match error {
        echo_core::utils::blocking::BlockingFileOperationError::DeadlineExceeded => {
            MemoryError::DeadlineExceeded(
                "SQLite operation expired before physical execution".into(),
            )
            .into()
        }
        error => MemoryError::IoError(format!("SQLite operation owner failed: {error}")).into(),
    }
}

impl DatabaseInner {
    fn verify_file(&self) -> Result<()> {
        if let Some(guard) = self.file_guard.as_ref() {
            matching_existing_regular_len(&self.path, guard)
                .map_err(|e| memory_io_error("SQLite physical file changed", e))?;
        }
        Ok(())
    }

    fn lock(
        &self,
        context: Option<PersistenceCallContext>,
    ) -> Result<std::sync::MutexGuard<'_, Connection>> {
        loop {
            if let Some(context) = context {
                context.ensure_not_expired()?;
            }
            match self.connection.try_lock() {
                Ok(guard) => {
                    self.verify_file()?;
                    return Ok(guard);
                }
                Err(TryLockError::Poisoned(_)) => {
                    return Err(
                        MemoryError::IoError("SQLite connection lock poisoned".into()).into(),
                    );
                }
                Err(TryLockError::WouldBlock) => {
                    let pause = match context {
                        Some(ctx) => ctx.remaining_duration()?.min(Duration::from_millis(1)),
                        None => Duration::from_millis(1),
                    };
                    std::thread::park_timeout(pause);
                }
            }
        }
    }

    fn run<T>(
        &self,
        context: Option<PersistenceCallContext>,
        operation: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        let mut guard = self.lock(context)?;
        let deadline = apply_call_deadline(&mut guard, context)?;
        let result = operation(&guard);
        deadline.disable();
        result
    }

    fn transaction<T>(
        &self,
        context: Option<PersistenceCallContext>,
        operation: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut guard = self.lock(context)?;
        let deadline = apply_call_deadline(&mut guard, context)?;
        let before = guard.total_changes();
        let transaction = match guard.transaction_with_behavior(TransactionBehavior::Immediate) {
            Ok(transaction) => transaction,
            Err(error) => {
                deadline.disable();
                // A failed BEGIN has not applied a durable write. Preserve the
                // caller's deadline category when its bounded busy wait expires.
                if matches!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                ) && let Some(context) = context
                {
                    match context.remaining_duration() {
                        Err(error) => return Err(error.into()),
                        Ok(remaining) if remaining <= Duration::from_millis(1) => {
                            std::thread::park_timeout(remaining);
                            context.ensure_not_expired()?;
                        }
                        _ => {}
                    }
                }
                return Err(memory_io_error("failed to begin SQLite transaction", error).into());
            }
        };
        let result = operation(&transaction);
        deadline.disable();
        let result = result?;
        if let Some(context) = context {
            context.ensure_not_expired()?;
        }
        transaction
            .commit()
            .map_err(|e| memory_io_error("failed to commit SQLite transaction", e))?;
        if guard.total_changes() != before {
            self.committed_row_transactions
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(result)
    }
}

struct CallDeadline(Arc<AtomicBool>);
impl CallDeadline {
    fn disable(&self) {
        self.0.store(false, Ordering::Release);
    }
}
impl Drop for CallDeadline {
    fn drop(&mut self) {
        self.disable();
    }
}

/// The actual SQLite open has no CREATE permission. The retained no-follow
/// guard binds the connection admission before schema inspection or PRAGMAs.
fn open_existing_connection(
    path: &Path,
    requested: &Path,
    file_guard: &ExistingRegularFileGuard,
) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| memory_io_error("open existing SQLite database without creation", error))?;
    matching_existing_regular_len(requested, file_guard)
        .map_err(|error| memory_io_error("verify opened SQLite requested file", error))?;
    matching_existing_regular_len(path, file_guard)
        .map_err(|error| memory_io_error("verify opened SQLite canonical file", error))?;
    Ok(connection)
}

fn configure_connection(connection: &Connection) -> Result<()> {
    connection
        .execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             PRAGMA foreign_keys=ON;
             PRAGMA busy_timeout=5000;",
        )
        .map_err(|error| memory_io_error("SQLite PRAGMA configuration failed", error))?;
    Ok(())
}

/// Resolve absent ancestors without creating them, so a deleted live owner's
/// registry identity is checked before absence can be reported.
fn canonical_existing_database_path(path: &Path) -> Result<PathBuf> {
    let mut current = std::path::absolute(path)
        .map_err(|error| memory_io_error("resolve existing SQLite path", error))?;
    let mut missing = Vec::new();
    loop {
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if missing.is_empty() && (!metadata.is_file() || metadata.file_type().is_symlink())
                {
                    return Err(MemoryError::Unsupported(
                        "existing SQLite path must name its original regular file".into(),
                    )
                    .into());
                }
                let mut normalized = std::fs::canonicalize(&current)
                    .map_err(|error| memory_io_error("normalize existing SQLite root", error))?;
                for name in missing.into_iter().rev() {
                    normalized.push(name);
                }
                return Ok(normalized);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = current.file_name().ok_or_else(|| {
                    MemoryError::Unsupported("existing SQLite root has no filename".into())
                })?;
                missing.push(name.to_os_string());
                if !current.pop() {
                    return Err(memory_io_error("normalize existing SQLite root", error).into());
                }
            }
            Err(error) => {
                return Err(memory_io_error("inspect existing SQLite root", error).into());
            }
        }
    }
}

fn canonical_database_path(path: &Path) -> Result<PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(path).is_ok() {
                return Err(
                    MemoryError::Unsupported("SQLite path is an unresolved alias".into()).into(),
                );
            }
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let parent = std::fs::canonicalize(parent)
                .map_err(|e| memory_io_error("failed to normalize SQLite root", e))?;
            let filename = path
                .file_name()
                .ok_or_else(|| MemoryError::Unsupported("SQLite root has no filename".into()))?;
            Ok(parent.join(filename))
        }
        Err(error) => Err(memory_io_error("failed to normalize SQLite path", error).into()),
    }
}

/// Bound this call's lock wait by the caller's remaining budget.
///
/// The deadline is checked before durable work only. After a successful commit
/// the operation must report its real result even if the deadline has since
/// elapsed, otherwise a committed write would look like a timeout.
fn apply_call_deadline(
    connection: &mut Connection,
    context: Option<PersistenceCallContext>,
) -> Result<CallDeadline> {
    let millis = match context {
        Some(context) => u64::try_from(
            context
                .remaining_duration()?
                .as_millis()
                .clamp(1, MAX_BUSY_TIMEOUT_MS),
        )
        .map_err(|e| memory_io_error("invalid SQLite busy budget", e))?,
        None => u64::try_from(MAX_BUSY_TIMEOUT_MS).unwrap_or(5000),
    };
    connection
        .busy_timeout(Duration::from_millis(millis))
        .map_err(|e| memory_io_error("failed to bound SQLite lock wait", e))?;
    let active = Arc::new(AtomicBool::new(true));
    let callback = active.clone();
    connection
        .progress_handler(
            1000,
            Some(move || {
                callback.load(Ordering::Acquire)
                    && context.is_some_and(|ctx| ctx.remaining_duration().is_err())
            }),
        )
        .map_err(|e| memory_io_error("failed to bind SQLite SQL deadline", e))?;
    Ok(CallDeadline(active))
}

#[cfg(test)]
#[path = "db_existing_tests.rs"]
mod existing_tests;

#[cfg(test)]
mod tests {
    use super::*;

    async fn cancelled_transaction_retains_request_resource(rollback: bool) -> Result<()> {
        struct RequestResource {
            released: Arc<AtomicBool>,
            finished: Option<tokio::sync::oneshot::Sender<()>>,
        }
        impl Drop for RequestResource {
            fn drop(&mut self) {
                self.released.store(true, Ordering::Release);
                if let Some(finished) = self.finished.take() {
                    let _ = finished.send(());
                }
            }
        }

        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "request-resource",
            Some("workspace-a"),
        )?;
        database.read_blocking(None, |connection| {
            connection
                .execute_batch("CREATE TABLE request_resource_probe(value INTEGER NOT NULL)")
                .map_err(|error| memory_io_error("prepare resource fixture", error))?;
            Ok(())
        })?;
        let released = Arc::new(AtomicBool::new(false));
        let hook_called = Arc::new(AtomicBool::new(false));
        let released_at_hook = Arc::new(AtomicBool::new(true));
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let request = database.retaining(RequestResource {
            released: Arc::clone(&released),
            finished: Some(finished_tx),
        });
        assert!(database.same_owner(&request));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let hook_released = Arc::clone(&released);
        let called = Arc::clone(&hook_called);
        let observed = Arc::clone(&released_at_hook);
        {
            let mut connection = database
                .inner
                .connection
                .lock()
                .map_err(|_| MemoryError::IoError("test connection lock poisoned".into()))?;
            if rollback {
                connection
                    .rollback_hook(Some(move || {
                        called.store(true, Ordering::Release);
                        observed.store(hook_released.load(Ordering::Acquire), Ordering::Release);
                    }))
                    .map_err(|error| memory_io_error("install resource rollback witness", error))?;
            } else {
                connection
                    .commit_hook(Some(move || {
                        called.store(true, Ordering::Release);
                        observed.store(hook_released.load(Ordering::Acquire), Ordering::Release);
                        false
                    }))
                    .map_err(|error| memory_io_error("install resource commit witness", error))?;
            }
        }
        let task = tokio::spawn(async move {
            request
                .transaction(None, move |transaction| {
                    transaction
                        .execute("INSERT INTO request_resource_probe VALUES(1)", [])
                        .map_err(|error| memory_io_error("write resource fixture", error))?;
                    let _ = entered_tx.send(());
                    release_rx
                        .recv_timeout(Duration::from_secs(10))
                        .map_err(|error| {
                            memory_io_error("await started transaction release", error)
                        })?;
                    if rollback {
                        Err(MemoryError::IoError("requested test rollback".into()).into())
                    } else {
                        Ok(())
                    }
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(10), entered_rx)
            .await
            .map_err(|error| memory_io_error("wait for resource transaction", error))?
            .map_err(|error| memory_io_error("resource transaction did not start", error))?;
        task.abort();
        assert!(task.await.is_err_and(|error| error.is_cancelled()));
        assert!(
            !released.load(Ordering::Acquire),
            "dropping the caller must retain the started operation's original resources"
        );
        release_tx
            .send(())
            .map_err(|error| memory_io_error("release resource transaction", error))?;
        tokio::time::timeout(Duration::from_secs(10), finished_rx)
            .await
            .map_err(|error| memory_io_error("wait for request resource settlement", error))?
            .map_err(|error| memory_io_error("request resource settlement missing", error))?;
        assert!(hook_called.load(Ordering::Acquire));
        assert!(
            !released_at_hook.load(Ordering::Acquire),
            "resources must remain alive during actual commit or rollback"
        );
        let count = database
            .read(None, |connection| {
                connection
                    .query_row("SELECT COUNT(*) FROM request_resource_probe", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .map_err(|error| memory_io_error("inspect resource transaction outcome", error))
                    .map_err(Into::into)
            })
            .await?;
        assert_eq!(count, i64::from(!rollback));
        assert!(released.load(Ordering::Acquire));
        Ok(())
    }

    #[tokio::test]
    async fn retained_resource_survives_cancel_until_commit() -> Result<()> {
        cancelled_transaction_retains_request_resource(false).await
    }

    #[tokio::test]
    async fn retained_resource_survives_cancel_until_rollback() -> Result<()> {
        cancelled_transaction_retains_request_resource(true).await
    }

    #[test]
    fn sqlite_workspace_idle_owner_child() -> Result<()> {
        use std::io::{Read, Write};

        let Some(directory) = std::env::var_os("ECHO_SQLITE_IDLE_OWNER_CHILD_DIR") else {
            return Ok(());
        };
        let database = SqliteDatabase::open_workspace(
            Path::new(&directory).join("state.sqlite"),
            "generation-1",
            "workspace-a",
        )?;
        println!("SQLITE_IDLE_OWNER_READY");
        std::io::stdout()
            .flush()
            .map_err(|error| memory_io_error("flush child readiness", error))?;
        let mut release = [0_u8; 1];
        std::io::stdin()
            .read_exact(&mut release)
            .map_err(|error| memory_io_error("await child owner release", error))?;
        database.read_blocking(None, |connection| {
            let identity: String = connection
                .query_row(
                    "SELECT database_id FROM echo_agent_database_metadata",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| memory_io_error("read retained child database", error))?;
            assert_eq!(identity, database.database_id());
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn sqlite_workspace_delete_refuses_idle_owner_in_another_process() -> Result<()> {
        use std::io::{BufRead, Write};
        use std::process::{Child, Command, Stdio};

        struct ChildOwner(Child);
        impl Drop for ChildOwner {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let directory =
            std::env::temp_dir().join(format!("echo-sqlite-idle-owner-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory)
            .map_err(|error| memory_io_error("create idle owner directory", error))?;
        let path = directory.join("state.sqlite");
        let initial = SqliteDatabase::open_workspace(&path, "generation-1", "workspace-a")?;
        let identity = initial.database_id().to_string();
        drop(initial);
        let stderr = std::fs::File::create(directory.join("child.stderr"))
            .map_err(|error| memory_io_error("create child stderr", error))?;
        let mut child = ChildOwner(
            Command::new(
                std::env::current_exe()
                    .map_err(|error| memory_io_error("resolve idle owner child program", error))?,
            )
            .args([
                "--exact",
                "sqlite::db::tests::sqlite_workspace_idle_owner_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("ECHO_SQLITE_IDLE_OWNER_CHILD_DIR", &directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .map_err(|error| memory_io_error("start idle owner child", error))?,
        );
        let stdout = child
            .0
            .stdout
            .take()
            .ok_or_else(|| MemoryError::IoError("child stdout missing".into()))?;
        let mut output = std::fs::File::create(directory.join("child.stdout"))
            .map_err(|error| memory_io_error("create child stdout log", error))?;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || -> std::io::Result<()> {
            for line in std::io::BufReader::new(stdout).lines() {
                let line = line?;
                writeln!(output, "{line}")?;
                if line.contains("SQLITE_IDLE_OWNER_READY") {
                    let _ = ready_tx.send(());
                }
            }
            Ok(())
        });
        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|error| memory_io_error("wait for idle owner readiness", error))?;
        let concurrent = SqliteDatabase::open_workspace(&path, "generation-1", "workspace-a")?;
        assert_eq!(concurrent.database_id(), identity);
        drop(concurrent);
        let removed = SqliteDatabase::remove_closed_workspace(&path, "generation-1", "workspace-a");
        assert!(
            removed.is_err(),
            "an idle SQLite owner in another process must prevent unlink: {removed:?}"
        );
        assert!(path.is_file());
        child
            .0
            .stdin
            .take()
            .ok_or_else(|| MemoryError::IoError("child stdin missing".into()))?
            .write_all(&[1])
            .map_err(|error| memory_io_error("release child owner", error))?;
        let status = child
            .0
            .wait()
            .map_err(|error| memory_io_error("reap idle owner child", error))?;
        reader
            .join()
            .map_err(|_| MemoryError::IoError("child readiness reader failed".into()))?
            .map_err(|error| memory_io_error("preserve idle owner child output", error))?;
        assert!(status.success(), "idle owner child failed: {status}");
        assert!(SqliteDatabase::remove_closed_workspace(
            &path,
            "generation-1",
            "workspace-a"
        )?);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn sqlite_open_refuses_active_removal_lease_before_creating_database() -> Result<()> {
        let directory = std::env::temp_dir().join(format!(
            "echo-sqlite-removal-lease-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory)
            .map_err(|error| memory_io_error("create removal lease directory", error))?;
        let path = directory.join("state.sqlite");
        let lease = echo_core::utils::fs::try_exclusive_file_lease(&path)
            .map_err(|error| memory_io_error("acquire removal lease", error))?;
        assert!(
            SqliteDatabase::open_workspace(&path, "generation-1", "workspace-a").is_err(),
            "a concurrent opener must not create a database while deletion holds its lease"
        );
        assert!(!path.exists());
        drop(lease);
        let owner = SqliteDatabase::open_workspace(&path, "generation-1", "workspace-a")?;
        assert!(path.is_file());
        drop(owner);
        assert!(SqliteDatabase::remove_closed_workspace(
            &path,
            "generation-1",
            "workspace-a"
        )?);
        assert!(echo_core::utils::fs::try_exclusive_file_lease(&path).is_ok());
        Ok(())
    }

    #[test]
    fn sqlite_workspace_removal_preserves_foreign_scope_and_unowned_files() -> Result<()> {
        let directory =
            std::env::temp_dir().join(format!("echo-sqlite-remove-scope-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory)
            .map_err(|error| memory_io_error("create removal scope directory", error))?;
        let path = directory.join("state.sqlite");
        let owner = SqliteDatabase::open_workspace(&path, "generation-1", "workspace-a")?;
        drop(owner);
        let original = std::fs::read(&path)
            .map_err(|error| memory_io_error("read owned database bytes", error))?;
        assert!(
            SqliteDatabase::remove_closed_workspace(&path, "generation-2", "workspace-a").is_err()
        );
        assert!(
            SqliteDatabase::remove_closed_workspace(&path, "generation-1", "workspace-b").is_err()
        );
        assert_eq!(
            std::fs::read(&path)
                .map_err(|error| memory_io_error("read retained database bytes", error))?,
            original
        );
        let user_path = directory.join("user.sqlite");
        drop(SqliteDatabase::open_user(&user_path, "generation-1")?);
        assert!(
            SqliteDatabase::remove_closed_workspace(&user_path, "generation-1", "workspace-a")
                .is_err()
        );
        let unknown = directory.join("user.txt");
        std::fs::write(&unknown, b"user-owned content")
            .map_err(|error| memory_io_error("write unknown file", error))?;
        assert!(
            SqliteDatabase::remove_closed_workspace(&unknown, "generation-1", "workspace-a")
                .is_err()
        );
        assert_eq!(
            std::fs::read(&unknown).map_err(|error| memory_io_error("read unknown file", error))?,
            b"user-owned content"
        );
        #[cfg(unix)]
        {
            let alias = directory.join("alias.sqlite");
            std::os::unix::fs::symlink(&path, &alias)
                .map_err(|error| memory_io_error("create removal alias", error))?;
            assert!(
                SqliteDatabase::remove_closed_workspace(&alias, "generation-1", "workspace-a")
                    .is_err()
            );
            assert!(path.is_file());
        }
        assert!(!SqliteDatabase::remove_closed_workspace(
            directory.join("missing.sqlite"),
            "generation-1",
            "workspace-a"
        )?);
        Ok(())
    }

    #[test]
    fn canonical_path_aliases_share_one_live_owner() -> Result<()> {
        let directory =
            std::env::temp_dir().join(format!("echo-sqlite-owner-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory)
            .map_err(|e| memory_io_error("test directory failed", e))?;
        let path = directory.join("state.sqlite");
        let first = SqliteDatabase::open_workspace(&path, "generation-1", "workspace-a")?;
        let second = SqliteDatabase::open_workspace(
            directory.join(".").join("state.sqlite"),
            "generation-1",
            "workspace-a",
        )?;
        assert!(
            Arc::ptr_eq(&first.inner, &second.inner),
            "same physical root must share one connection/transaction owner"
        );
        assert!(SqliteDatabase::open_user(&path, "generation-1").is_err());
        Ok(())
    }

    #[test]
    fn live_owner_reopens_core_and_explicitly_adds_full_journal_for_both_kinds() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("echo-key-head-owner-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root)
            .map_err(|error| memory_io_error("prepare live-owner head fixture", error))?;
        for kind in [DatabaseKind::Workspace, DatabaseKind::User] {
            let workspace = (kind == DatabaseKind::Workspace).then_some("head-workspace");
            let path = root.join(format!("{}.sqlite", kind.as_str()));
            let first = SqliteDatabase::open(
                &path,
                kind,
                "head-owner".into(),
                workspace,
                OwnerSchema::Framework(SchemaScope::Core),
            )?;
            let core = SqliteDatabase::open(
                &path,
                kind,
                "head-owner".into(),
                workspace,
                OwnerSchema::Framework(SchemaScope::Core),
            )?;
            assert!(first.same_owner(&core));
            first.read_blocking(None, |connection| {
                let journal: bool = connection.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='echo_agent_journal_stream')", [], |row| row.get(0))
                    .map_err(|error| memory_io_error("inspect core-only live owner", error))?;
                assert!(!journal);
                Ok(())
            })?;
            let full = SqliteDatabase::open(
                &path,
                kind,
                "head-owner".into(),
                workspace,
                OwnerSchema::Framework(SchemaScope::Full),
            )?;
            assert!(first.same_owner(&full));
            full.read_blocking(None, |connection| {
                let journal: bool = connection.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='echo_agent_journal_stream')", [], |row| row.get(0))
                    .map_err(|error| memory_io_error("inspect explicit full live owner", error))?;
                assert!(journal);
                Ok(())
            })?;
        }
        std::fs::remove_dir_all(root)
            .map_err(|error| memory_io_error("remove live-owner positive fixture", error))?;
        Ok(())
    }

    #[test]
    fn live_owner_missing_key_head_rejects_core_and_full_without_recreating_authority() -> Result<()>
    {
        let root =
            std::env::temp_dir().join(format!("echo-missing-head-owner-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root)
            .map_err(|error| memory_io_error("prepare missing-head live owner fixture", error))?;
        for kind in [DatabaseKind::Workspace, DatabaseKind::User] {
            let workspace = (kind == DatabaseKind::Workspace).then_some("head-workspace");
            let path = root.join(format!("{}.sqlite", kind.as_str()));
            let first = SqliteDatabase::open(
                &path,
                kind,
                "head-owner".into(),
                workspace,
                OwnerSchema::Framework(SchemaScope::Core),
            )?;
            first.transaction_blocking(None, |transaction| {
                super::super::put_text(transaction, "body")?;
                transaction
                    .execute_batch("DROP TABLE echo_agent_memory_kv_head")
                    .map_err(|error| memory_io_error("remove live-owner current head", error))?;
                Ok(())
            })?;
            first.read_blocking(None, |connection| {
                connection
                    .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                    .map_err(|error| {
                        memory_io_error("flush missing-head fixture before fingerprint", error)
                    })?;
                Ok(())
            })?;
            let before = std::fs::read(&path)
                .map_err(|error| memory_io_error("read original missing-head database", error))?;
            let wal = path.with_extension("sqlite-wal");
            let before_wal = std::fs::read(&wal)
                .map_err(|error| memory_io_error("read original missing-head WAL", error))?;
            for scope in [SchemaScope::Core, SchemaScope::Full] {
                let error = SqliteDatabase::open(
                    &path,
                    kind,
                    "head-owner".into(),
                    workspace,
                    OwnerSchema::Framework(scope),
                )
                .err()
                .ok_or_else(|| {
                    MemoryError::SerializationError(
                        "live owner accepted a missing current head".into(),
                    )
                })?;
                assert!(
                    error
                        .to_string()
                        .contains("missing echo_agent_memory_kv_head"),
                    "kind={kind:?}, scope={scope:?}: {error}"
                );
                assert_eq!(
                    std::fs::read(&path)
                        .map_err(|error| memory_io_error("reread rejected live database", error))?,
                    before
                );
                assert_eq!(
                    std::fs::read(&wal)
                        .map_err(|error| memory_io_error("reread rejected live WAL", error))?,
                    before_wal
                );
            }
            first.read_blocking(None, |connection| {
                let created: i64 = connection.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('echo_agent_memory_kv_head','echo_agent_journal_stream')", [], |row| row.get(0))
                    .map_err(|error| memory_io_error("check rejected owner did not repair or opt in", error))?;
                assert_eq!(created, 0);
                Ok(())
            })?;
        }
        std::fs::remove_dir_all(root)
            .map_err(|error| memory_io_error("remove missing-head live fixture", error))?;
        Ok(())
    }

    #[test]
    fn rejected_legacy_file_keeps_its_original_bytes() -> Result<()> {
        let directory =
            std::env::temp_dir().join(format!("echo-sqlite-legacy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory)
            .map_err(|e| memory_io_error("test directory failed", e))?;
        let path = directory.join("legacy.sqlite");
        let connection =
            Connection::open(&path).map_err(|e| memory_io_error("legacy open failed", e))?;
        connection.execute_batch("CREATE TABLE agent_checkpoints(conversation_id TEXT PRIMARY KEY,messages_json TEXT NOT NULL); INSERT INTO agent_checkpoints VALUES('original','[]');").map_err(|e|memory_io_error("legacy setup failed",e))?;
        drop(connection);
        let original =
            std::fs::read(&path).map_err(|e| memory_io_error("legacy bytes failed", e))?;
        assert!(SqliteDatabase::open_workspace(&path, "generation-1", "workspace-a").is_err());
        let after = std::fs::read(&path).map_err(|e| memory_io_error("legacy bytes failed", e))?;
        assert!(
            original == after,
            "rejected legacy roots must be inspected before any WAL/header configuration"
        );
        Ok(())
    }

    #[test]
    fn deadline_bounds_connection_mutex_wait() -> Result<()> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "generation-1",
            Some("workspace-a"),
        )?;
        let context = PersistenceCallContext::with_timeout(Duration::from_millis(25))?;
        let locked = database
            .inner
            .connection
            .lock()
            .map_err(|_| MemoryError::IoError("test mutex poisoned".into()))?;
        let other = database.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let _ = started_tx.send(());
            let outcome = other.read_blocking(Some(context), |_| Ok(()));
            let _ = result_tx.send(outcome);
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|e| MemoryError::IoError(e.to_string()))?;
        let bounded = result_rx.recv_timeout(Duration::from_millis(200));
        drop(locked);
        thread
            .join()
            .map_err(|_| MemoryError::IoError("test thread ended".into()))?;
        assert!(
            bounded.is_ok(),
            "deadline must settle before the contended owner is released"
        );
        assert!(bounded.ok().is_some_and(|outcome| outcome.is_err()));
        Ok(())
    }

    #[test]
    fn deadline_interrupts_running_sql() -> Result<()> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "generation-1",
            Some("workspace-a"),
        )?;
        let context = PersistenceCallContext::with_timeout(Duration::from_millis(5))?;
        let outcome=database.read_blocking(Some(context),|connection| {
            Ok(connection.query_row("WITH RECURSIVE counter(value) AS (SELECT 1 UNION ALL SELECT value+1 FROM counter WHERE value<1000000) SELECT SUM(value) FROM counter",[],|row|row.get::<_,i64>(0)).map_err(|e|memory_io_error("running SQL failed",e))?)
        });
        assert!(
            outcome.is_err(),
            "an expired deadline must interrupt running SQL"
        );
        let ready = database.read_blocking(None, |connection| {
            Ok(connection
                .query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                .map_err(|e| memory_io_error("next query failed", e))?)
        })?;
        assert_eq!(ready, 1, "deadline handlers must not poison the next call");
        Ok(())
    }

    #[test]
    fn workspace_database_records_identity_and_pragmas() -> Result<()> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "generation-1",
            Some("workspace-a"),
        )?;
        assert_eq!(database.kind(), DatabaseKind::Workspace);
        assert!(!database.database_id().is_empty());

        database.read_blocking(None, |connection| {
            let foreign_keys: i64 = connection
                .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
                .map_err(|error| memory_io_error("failed to read foreign_keys", error))?;
            assert_eq!(foreign_keys, 1, "foreign_keys must be enabled");

            let synchronous: i64 = connection
                .query_row("PRAGMA synchronous", [], |row| row.get(0))
                .map_err(|error| memory_io_error("failed to read synchronous", error))?;
            assert_eq!(synchronous, 2, "synchronous=FULL is required");

            let metadata: (String, String, i64) = connection
                .query_row(
                    "SELECT database_id, database_kind, format_version FROM echo_agent_database_metadata",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .map_err(|error| memory_io_error("failed to read metadata", error))?;
            assert_eq!(metadata.0, database.database_id());
            assert_eq!(metadata.1, "workspace");
            assert_eq!(metadata.2, super::super::schema::FORMAT_VERSION);
            Ok(())
        })
    }

    #[test]
    fn reopening_a_database_reuses_its_identity() -> Result<()> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "generation-1",
            Some("workspace-a"),
        )?;
        let identity = database.database_id().to_string();
        let reopened = database.inner.run(None, |connection| {
            super::super::schema::ensure_schema(
                connection,
                DatabaseKind::Workspace,
                "generation-1",
                Some("workspace-a"),
            )
        })?;
        assert_eq!(identity, reopened);
        Ok(())
    }

    #[test]
    fn expired_deadline_is_rejected_before_durable_work() -> Result<()> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "generation-1",
            Some("workspace-a"),
        )?;
        let expired = PersistenceCallContext {
            absolute_deadline_unix_ms: 1,
        };
        let error = database
            .read_blocking(Some(expired), |connection| {
                connection
                    .execute(
                        "INSERT INTO echo_agent_content_blob VALUES ('x','t',x'00',1,x'00')",
                        [],
                    )
                    .map_err(|error| memory_io_error("unexpected insert", error))?;
                Ok(())
            })
            .err();
        assert!(error.is_some(), "expired deadline must reject the call");
        Ok(())
    }

    #[test]
    fn transaction_rolls_back_when_the_operation_fails() -> Result<()> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "generation-1",
            Some("workspace-a"),
        )?;
        let outcome = database.transaction_blocking(None, |transaction| {
            transaction
                .execute(
                    "INSERT INTO echo_agent_journal_stream (stream_id, namespace, journal_identity,
                        binding_content_id, last_sequence, retained_floor, created_at)
                     VALUES ('s1','task','identity-1','missing-content',x'0000000000000000',
                        x'0000000000000000','t')",
                    [],
                )
                .map_err(|error| memory_io_error("unexpected insert", error))?;
            Ok(())
        });
        assert!(
            outcome.is_err(),
            "foreign key violation must fail the write"
        );

        let count: i64 = database.read_blocking(None, |connection| {
            let count = connection
                .query_row(
                    "SELECT COUNT(*) FROM echo_agent_journal_stream",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| memory_io_error("count failed", error))?;
            Ok(count)
        })?;
        assert_eq!(count, 0, "failed transaction must not leave rows behind");
        Ok(())
    }
}

#[cfg(test)]
mod application_schema_tests {
    use super::*;
    use crate::sqlite::SqliteBackupReceipt;

    fn scratch_directory() -> Result<PathBuf> {
        let directory =
            std::env::temp_dir().join(format!("echo-app-schema-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory)
            .map_err(|error| memory_io_error("create test directory", error))?;
        Ok(directory)
    }

    fn create(transaction: &Transaction<'_>, _: DatabaseKind) -> Result<()> {
        transaction
            .execute_batch(
                "CREATE TABLE echo_agent_test_item(id INTEGER PRIMARY KEY, label TEXT NOT NULL);",
            )
            .map_err(|error| memory_io_error("create test application schema", error))?;
        Ok(())
    }

    fn validate(connection: &Connection, _: DatabaseKind) -> Result<()> {
        connection
            .prepare("SELECT id,label FROM echo_agent_test_item LIMIT 0")
            .map_err(|error| memory_io_error("validate test application schema", error))?;
        Ok(())
    }

    fn validate_snapshot(connection: &Connection, _: DatabaseKind) -> Result<()> {
        let bad = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM echo_agent_test_item WHERE label='invalid')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| memory_io_error("validate test application snapshot", error))?;
        if bad {
            return Err(MemoryError::Unsupported("invalid test application item".into()).into());
        }
        Ok(())
    }

    static APPLICATION: SqliteApplicationSchema =
        SqliteApplicationSchema::new(11, create, validate, validate_snapshot);

    #[test]
    fn application_format_uses_one_owner_and_validates_its_snapshot() -> Result<()> {
        let directory = scratch_directory()?;
        let path = directory.join("app.sqlite");
        let snapshot = directory.join("snapshot.sqlite");
        let database = SqliteDatabase::open_application(
            &path,
            DatabaseKind::Workspace,
            "test-generation",
            Some("test-workspace"),
            &APPLICATION,
        )?;
        let owner = SqliteDatabase::open_existing_application_workspace(
            &path,
            "test-generation",
            "test-workspace",
            &APPLICATION,
        )?
        .ok_or_else(|| MemoryError::IoError("application owner missing".into()))?;
        assert!(owner.same_owner(&database));
        assert!(
            SqliteDatabase::open_workspace_core(&path, "test-generation", "test-workspace")
                .is_err()
        );
        database.read_blocking(None, |connection| {
            let framework_table: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='echo_agent_message_version')",
                [],
                |row| row.get(0),
            ).map_err(|error| memory_io_error("inspect application table set", error))?;
            assert!(!framework_table);
            Ok(())
        })?;
        assert_eq!(database.backup_to(&snapshot)?.format_version, 11);
        assert!(SqliteBackupReceipt::inspect(&snapshot).is_err());
        assert_eq!(
            SqliteBackupReceipt::inspect_application(&snapshot, &APPLICATION)?.database_id,
            database.database_id()
        );
        drop(owner);
        drop(database);
        assert!(SqliteDatabase::remove_closed_application_workspace(
            &path,
            "test-generation",
            "test-workspace",
            &APPLICATION,
        )?);
        Ok(())
    }

    #[test]
    fn application_format_rejects_framework_files_and_partial_schemas() -> Result<()> {
        let directory = scratch_directory()?;
        let framework = directory.join("framework.sqlite");
        drop(SqliteDatabase::open_workspace_core(
            &framework,
            "generation",
            "workspace",
        )?);
        let app = directory.join("application.sqlite");
        let database = SqliteDatabase::open_application(
            &app,
            DatabaseKind::Workspace,
            "generation",
            Some("workspace"),
            &APPLICATION,
        )?;
        database.transaction_blocking(None, |connection| {
            connection
                .execute_batch("INSERT INTO echo_agent_test_item VALUES (1, 'invalid')")
                .map_err(|error| memory_io_error("insert bad item", error))?;
            Ok(())
        })?;
        assert!(
            database
                .backup_to(directory.join("invalid.sqlite"))
                .is_err()
        );
        drop(database);
        let connection =
            Connection::open(&app).map_err(|error| memory_io_error("open test database", error))?;
        connection
            .execute_batch("DROP TABLE echo_agent_test_item")
            .map_err(|error| memory_io_error("make test database incomplete", error))?;
        drop(connection);
        for path in [&framework, &app] {
            let before = std::fs::read(path)
                .map_err(|error| memory_io_error("read test database", error))?;
            assert!(
                SqliteDatabase::open_application(
                    path,
                    DatabaseKind::Workspace,
                    "generation",
                    Some("workspace"),
                    &APPLICATION,
                )
                .is_err()
            );
            assert_eq!(
                std::fs::read(path)
                    .map_err(|error| memory_io_error("read test database", error))?,
                before
            );
        }
        Ok(())
    }
}
