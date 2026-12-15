//! Task-owned handles reuse artifact scope retention and physical file guards.
//! This is an in-process resource map, never a second durable database registry.

use echo_core::error::Result;
use echo_core::tools::artifact::{ToolOutputArtifactIdentity, ToolOutputScopeLease};
use echo_core::tools::permission::ToolPermission;
use echo_core::tools::{Tool, ToolContext, ToolParameters, ToolResult, ToolRiskLevel};
use echo_core::utils::{
    blocking::{BlockingFileOperationKey, BlockingFileOperationScope, run_keyed_file_operation},
    fs::{self, ExistingDirectoryGuard, ExistingRegularFileGuard},
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, LazyLock, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

static RESOURCES: LazyLock<Mutex<HashMap<String, Arc<Sandbox>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct Sandbox {
    owner: (String, Option<String>, PathBuf),
    path: PathBuf,
    directory: ExistingDirectoryGuard,
    file: ExistingRegularFileGuard,
    sidecars: Mutex<HashMap<PathBuf, ExistingRegularFileGuard>>,
    scope: ToolOutputScopeLease,
    operations: Arc<RwLock<()>>,
    closed: AtomicBool,
}

impl Sandbox {
    fn verify(&self) -> Result<()> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| super::parameters::invalid("Missing sandbox parent"))?;
        let scope = self.scope.directory()?;
        if !parent.starts_with(scope) {
            return Err(super::parameters::invalid("Sandbox scope changed"));
        }
        fs::verify_existing_directory(parent, &self.directory)?;
        fs::matching_existing_regular_len(&self.path, &self.file)?;
        Ok(())
    }
}

fn owner(ctx: &ToolContext) -> Result<(String, Option<String>, PathBuf)> {
    let conversation = ctx
        .conversation_id
        .clone()
        .ok_or_else(|| super::parameters::invalid("Sandbox requires a conversation owner"))?;
    let root = ctx
        .output_artifacts
        .as_ref()
        .ok_or_else(|| super::parameters::invalid("Sandbox requires a host output root"))?
        .root_dir
        .clone();
    Ok((
        conversation,
        ctx.run_id.clone(),
        std::fs::canonicalize(root)?,
    ))
}

pub(super) struct TargetLease {
    resource: Arc<Sandbox>,
    _operation: OwnedRwLockReadGuard<()>,
}

impl Drop for TargetLease {
    fn drop(&mut self) {
        // Physical SQLite operations hold this lease through connection close.
        // Remember only sidecars actually observed while holding this owner.
        if let Ok(mut known) = self.resource.sidecars.lock() {
            for suffix in ["-wal", "-shm"] {
                let path = PathBuf::from(format!("{}{suffix}", self.resource.path.display()));
                if let Ok(guard) = fs::open_existing_regular_guard(&path) {
                    known.insert(path, guard);
                }
            }
        }
    }
}

pub(super) async fn lease_target(path: &Path, ctx: &ToolContext) -> Result<Option<TargetLease>> {
    let resource = RESOURCES
        .lock()
        .map_err(|_| super::parameters::invalid("Sandbox resource map unavailable"))?
        .values()
        .find(|r| r.path == path)
        .cloned();
    let Some(resource) = resource else {
        return Ok(None);
    };
    if resource.owner != owner(ctx)? {
        return Err(super::parameters::invalid(
            "Sandbox belongs to a different task",
        ));
    }
    let operation = resource.operations.clone().read_owned().await;
    if resource.closed.load(Ordering::Acquire) {
        return Err(super::parameters::invalid("Sandbox is closed"));
    }
    resource.verify()?;
    Ok(Some(TargetLease {
        resource,
        _operation: operation,
    }))
}

pub struct DatabaseSandboxTool;
impl Tool for DatabaseSandboxTool {
    fn name(&self) -> &str {
        "database_sandbox"
    }
    fn description(&self) -> &str {
        "Create or clean up a task-owned SQLite test database. Reuse its URL across calls; cleanup accepts only its sandbox_id."
    }
    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::Standard
    }
    fn permissions(&self) -> Vec<ToolPermission> {
        vec![ToolPermission::Write]
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"action":{"type":"string","enum":["create","cleanup"]},"sandbox_id":{"type":"string"}},"required":["action"]})
    }
    fn execute_with_context<'a>(
        &'a self,
        parameters: ToolParameters,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        Box::pin(async move {
            let outcome = match parameters.get("action").and_then(Value::as_str) {
                Some("create") => create(ctx).await,
                Some("cleanup") => match parameters.get("sandbox_id").and_then(Value::as_str) {
                    Some(id) => cleanup(id, ctx).await,
                    None => Err(super::parameters::invalid("cleanup requires sandbox_id")),
                },
                _ => Err(super::parameters::invalid(
                    "action must be create or cleanup",
                )),
            };
            Ok(match outcome {
                Ok(data) => ToolResult::success_json(data),
                Err(error) => ToolResult::error(error.to_string())
                    .with_failure(echo_core::tools::ToolFailure::from_error(&error, true)),
            })
        })
    }
}

async fn create(ctx: &ToolContext) -> Result<Value> {
    let config = ctx
        .output_artifacts
        .clone()
        .ok_or_else(|| super::parameters::invalid("Sandbox requires a host output root"))?;
    let scope = ToolOutputScopeLease::acquire(
        config,
        ToolOutputArtifactIdentity::from_context(ctx, "database_sandbox"),
    )?;
    let owner = owner(ctx)?;
    let guards = ctx.resource_guards.clone();
    let root = scope.directory()?;
    if root.to_str().is_none() {
        return Err(super::parameters::invalid(
            "Sandbox output root must have a UTF-8 path",
        ));
    }
    run_keyed_file_operation(BlockingFileOperationKey::new("database-sandbox",root.clone(),BlockingFileOperationScope::Collection("create".into())),move || {
        let _guards = guards;
        let id = uuid::Uuid::new_v4().to_string();
        let directory = root.join(format!("database-{id}"));
        std::fs::create_dir_all(&root)?;
        std::fs::create_dir(&directory)?;
        let path = directory.join("sandbox.sqlite");
        let _created = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
        let connection = rusqlite::Connection::open_with_flags(&path,rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW).map_err(super::drivers::sqlite_error)?;
        connection.pragma_update(None,"user_version",0).map_err(super::drivers::sqlite_error)?;
        drop(connection);
        let path = std::fs::canonicalize(path)?;
        let resource = Arc::new(Sandbox { owner, directory:fs::open_existing_directory_guard(&directory)?, file:fs::open_existing_regular_guard(&path)?,
            sidecars:Mutex::new(HashMap::new()),scope,operations:Arc::new(RwLock::new(())),closed:AtomicBool::new(false),path:path.clone() });
        resource.verify()?;
        RESOURCES.lock().map_err(|_| super::parameters::invalid("Sandbox resource map unavailable"))?.insert(id.clone(),resource);
        Ok(json!({"sandbox_id":id,"connection_url":format!("sqlite://{}",urlencoding::encode(&path.to_string_lossy())),"status":"created"}))
    }).await.map_err(|error| super::parameters::invalid(&error.to_string()))?
}

async fn cleanup(id: &str, ctx: &ToolContext) -> Result<Value> {
    let resource = RESOURCES
        .lock()
        .map_err(|_| super::parameters::invalid("Sandbox resource map unavailable"))?
        .get(id)
        .cloned()
        .ok_or_else(|| {
            super::parameters::invalid("Unknown sandbox_id; user databases cannot be cleaned up")
        })?;
    if resource.owner != owner(ctx)? {
        return Err(super::parameters::invalid(
            "Sandbox belongs to a different task",
        ));
    }
    let operation = resource.operations.clone().write_owned().await;
    let id = id.to_string();
    let guards = ctx.resource_guards.clone();
    run_keyed_file_operation(
        BlockingFileOperationKey::new(
            "database-sandbox",
            resource.path.clone(),
            BlockingFileOperationScope::Entity("cleanup".into()),
        ),
        move || {
            let _operation = operation;
            let _guards = guards;
            if resource.closed.load(Ordering::Acquire) {
                return Err(super::parameters::invalid("Sandbox is already closed"));
            }
            resource.verify()?;
            let known = resource
                .sidecars
                .lock()
                .map_err(|_| super::parameters::invalid("Sandbox sidecar identity unavailable"))?;
            let mut deletions = Vec::new();
            for suffix in ["-wal", "-shm"] {
                let path = PathBuf::from(format!("{}{suffix}", resource.path.display()));
                match std::fs::symlink_metadata(&path) {
                    Ok(_) => {
                        let guard = known.get(&path).ok_or_else(|| {
                            super::parameters::invalid("Unverified SQLite sidecar preserved")
                        })?;
                        fs::matching_existing_regular_len(&path, guard)?;
                        deletions.push(path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            // Refuse an unexpected file before deleting anything. A local bug or
            // another operation must not make cleanup remove an unrelated resource.
            if let Some(parent) = resource.path.parent() {
                for entry in std::fs::read_dir(parent)? {
                    let path = entry?.path();
                    if path != resource.path && !deletions.contains(&path) {
                        return Err(super::parameters::invalid(
                            "Unexpected sandbox directory entry preserved",
                        ));
                    }
                }
            }
            for path in deletions {
                std::fs::remove_file(path)?;
            }
            std::fs::remove_file(&resource.path)?;
            resource.closed.store(true, Ordering::Release);
            RESOURCES
                .lock()
                .map_err(|_| super::parameters::invalid("Sandbox resource map unavailable"))?
                .remove(&id);
            // Removing the database ends this handle. Keep any unexpected new
            // directory content instead of retaining a stale live resource.
            let directory_removed = resource
                .path
                .parent()
                .is_none_or(|parent| std::fs::remove_dir(parent).is_ok());
            Ok(json!({"sandbox_id":id,"status":"cleaned","directory_removed":directory_removed}))
        },
    )
    .await
    .map_err(|error| super::parameters::invalid(&error.to_string()))?
}
