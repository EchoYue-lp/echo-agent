use super::*;

struct FixtureRoot(PathBuf);

impl FixtureRoot {
    fn new() -> Result<Self> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.echo-semantic/local/sqlite-existing-owner-tests")
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&root)
            .map_err(|error| memory_io_error("prepare existing-owner fixture", error))?;
        Ok(Self(root))
    }
}

impl Drop for FixtureRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn bytes(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path)
        .map_err(|error| memory_io_error("read existing-owner fixture bytes", error).into())
}

fn current(path: &Path) -> Result<SqliteDatabase> {
    SqliteDatabase::open_workspace_core(path, "generation-1", "workspace-a")
}

fn existing(path: &Path) -> Result<Option<SqliteDatabase>> {
    SqliteDatabase::open_existing_workspace_core(path, "generation-1", "workspace-a")
}

fn required_existing(path: &Path) -> Result<SqliteDatabase> {
    existing(path)?.ok_or_else(|| {
        MemoryError::SerializationError("expected the current workspace database".into()).into()
    })
}

fn checkpoint(database: &SqliteDatabase) -> Result<()> {
    database.read_blocking(None, |connection| {
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .map_err(|error| memory_io_error("flush existing-owner fixture", error))?;
        Ok(())
    })
}

fn schema_and_identity(database: &SqliteDatabase) -> Result<Vec<(String, String)>> {
    database.read_blocking(None, |connection| {
        let mut statement = connection.prepare(
            "SELECT name,COALESCE(sql,'') FROM sqlite_schema ORDER BY type,name",
        ).map_err(|error| memory_io_error("inspect existing-owner schema", error))?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|error| memory_io_error("query existing-owner schema", error))?;
        let mut values = rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|error| memory_io_error("read existing-owner schema", error))?;
        let identity = connection.query_row(
            "SELECT database_id || ':' || database_kind || ':' || format_version || ':' || product_data_generation || ':' || workspace_id || ':' || created_at FROM echo_agent_database_metadata WHERE singleton=1",
            [], |row| row.get::<_, String>(0),
        ).map_err(|error| memory_io_error("inspect existing-owner metadata", error))?;
        values.push(("metadata".into(), identity));
        Ok(values)
    })
}

#[test]
fn existing_workspace_absence_creates_no_database_directory_or_sidecar() -> Result<()> {
    let root = FixtureRoot::new()?;
    let missing = root.0.join("absent.sqlite");
    assert!(existing(&missing)?.is_none());
    assert_eq!(
        std::fs::read_dir(&root.0)
            .map_err(|error| memory_io_error("inspect absent fixture namespace", error))?
            .count(),
        0,
    );
    let nested = root.0.join("missing-parent/nested/state.sqlite");
    assert!(existing(&nested)?.is_none());
    assert!(!root.0.join("missing-parent").exists());
    Ok(())
}

#[test]
fn existing_workspace_live_and_cold_admission_preserves_identity_and_core_shape() -> Result<()> {
    let root = FixtureRoot::new()?;
    let path = root.0.join("state.sqlite");
    let first = current(&path)?;
    let identity = first.database_id().to_owned();
    let before = schema_and_identity(&first)?;
    let same = required_existing(&root.0.join("./state.sqlite"))?;
    assert!(first.same_owner(&same));
    assert_eq!(schema_and_identity(&same)?, before);
    assert!(
        !before
            .iter()
            .any(|(name, _)| name.starts_with("echo_agent_journal_"))
    );
    same.read_blocking(None, |connection| {
        let synchronous: i64 = connection
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .map_err(|error| memory_io_error("inspect existing synchronous", error))?;
        let foreign_keys: i64 = connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .map_err(|error| memory_io_error("inspect existing foreign keys", error))?;
        let journal: String = connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .map_err(|error| memory_io_error("inspect existing journal mode", error))?;
        assert_eq!((synchronous, foreign_keys, journal.as_str()), (2, 1, "wal"));
        Ok(())
    })?;
    drop(same);
    drop(first);
    let cold = required_existing(&path)?;
    assert_eq!(cold.database_id(), identity);
    assert_eq!(schema_and_identity(&cold)?, before);
    let ordinary = current(&path)?;
    assert!(cold.same_owner(&ordinary));
    Ok(())
}

#[test]
fn existing_workspace_rejects_empty_corrupt_and_legacy_files_without_modifying_bytes() -> Result<()>
{
    let root = FixtureRoot::new()?;
    for (name, content) in [
        ("empty", b"".as_slice()),
        ("corrupt", b"not a SQLite database".as_slice()),
    ] {
        let path = root.0.join(format!("{name}.sqlite"));
        std::fs::write(&path, content)
            .map_err(|error| memory_io_error("write invalid existing fixture", error))?;
        let before = bytes(&path)?;
        assert!(existing(&path).is_err(), "accepted {name}");
        assert_eq!(bytes(&path)?, before);
    }
    let legacy = root.0.join("legacy.sqlite");
    let connection = Connection::open(&legacy)
        .map_err(|error| memory_io_error("create legacy fixture", error))?;
    connection.execute_batch("CREATE TABLE legacy_payload(value TEXT); INSERT INTO legacy_payload VALUES('保留原文')")
        .map_err(|error| memory_io_error("write legacy fixture", error))?;
    drop(connection);
    let before = bytes(&legacy)?;
    assert!(existing(&legacy).is_err());
    assert_eq!(bytes(&legacy)?, before);
    Ok(())
}

#[test]
fn existing_workspace_rejects_foreign_identity_and_old_or_incomplete_schema() -> Result<()> {
    let root = FixtureRoot::new()?;
    for defect in [
        "user",
        "generation",
        "workspace",
        "format",
        "head",
        "head-shape",
        "identity",
        "blank-id",
    ] {
        let path = root.0.join(format!("{defect}.sqlite"));
        let database = match defect {
            "user" => SqliteDatabase::open_user_core(&path, "generation-1")?,
            "generation" => {
                SqliteDatabase::open_workspace_core(&path, "other-generation", "workspace-a")?
            }
            "workspace" => {
                SqliteDatabase::open_workspace_core(&path, "generation-1", "other-workspace")?
            }
            _ => current(&path)?,
        };
        let mutation = match defect {
            "format" => Some("UPDATE echo_agent_database_metadata SET format_version=7"),
            "head" => Some("DROP TABLE echo_agent_memory_kv_head"),
            "head-shape" => Some(
                "ALTER TABLE echo_agent_memory_kv_head RENAME COLUMN semantic_revision TO obsolete_revision",
            ),
            "identity" => Some("DELETE FROM echo_agent_database_metadata"),
            "blank-id" => Some("UPDATE echo_agent_database_metadata SET database_id=' '"),
            _ => None,
        };
        if let Some(sql) = mutation {
            database.transaction_blocking(None, |transaction| {
                transaction
                    .execute_batch(sql)
                    .map_err(|error| memory_io_error("prepare rejected existing schema", error))?;
                Ok(())
            })?;
        }
        checkpoint(&database)?;
        let before = bytes(&path)?;
        assert!(existing(&path).is_err(), "live owner accepted {defect}");
        assert_eq!(bytes(&path)?, before, "live rejection changed {defect}");
        drop(database);
        assert!(existing(&path).is_err(), "cold owner accepted {defect}");
        assert_eq!(bytes(&path)?, before, "cold rejection changed {defect}");
    }
    Ok(())
}

#[test]
fn existing_workspace_live_owner_cannot_turn_missing_file_into_absence_or_replacement() -> Result<()>
{
    let root = FixtureRoot::new()?;
    let path = root.0.join("state.sqlite");
    let database = current(&path)?;
    checkpoint(&database)?;
    let saved = root.0.join("original.sqlite");
    std::fs::rename(&path, &saved)
        .map_err(|error| memory_io_error("remove live owner's original path", error))?;
    assert!(existing(&path).is_err());
    assert!(!path.exists());
    let replacement = current(&root.0.join("replacement.sqlite"))?;
    checkpoint(&replacement)?;
    let replacement_path = replacement.path().to_path_buf();
    drop(replacement);
    std::fs::copy(&replacement_path, &path)
        .map_err(|error| memory_io_error("replace live owner's physical file", error))?;
    let before = bytes(&path)?;
    assert!(existing(&path).is_err());
    assert_eq!(bytes(&path)?, before);
    drop(database);
    Ok(())
}

#[test]
fn existing_workspace_respects_shared_cleanup_lease_without_initializing_schema() -> Result<()> {
    let root = FixtureRoot::new()?;
    let path = root.0.join("state.sqlite");
    drop(current(&path)?);
    let before = bytes(&path)?;
    let lease = try_exclusive_file_lease(&path)
        .map_err(|error| memory_io_error("hold exclusive existing cleanup lease", error))?;
    assert!(existing(&path).is_err());
    assert_eq!(bytes(&path)?, before);
    drop(lease);
    assert!(existing(&path)?.is_some());
    Ok(())
}

#[cfg(unix)]
#[test]
fn existing_workspace_rejects_symlinks_and_directories_without_touching_target() -> Result<()> {
    let root = FixtureRoot::new()?;
    let path = root.0.join("state.sqlite");
    drop(current(&path)?);
    let before = bytes(&path)?;
    let alias = root.0.join("alias.sqlite");
    std::os::unix::fs::symlink(&path, &alias)
        .map_err(|error| memory_io_error("prepare existing symlink fixture", error))?;
    assert!(existing(&alias).is_err());
    assert_eq!(bytes(&path)?, before);
    let broken = root.0.join("broken.sqlite");
    std::os::unix::fs::symlink(root.0.join("absent.sqlite"), &broken)
        .map_err(|error| memory_io_error("prepare dangling existing alias", error))?;
    assert!(existing(&broken).is_err());
    assert!(!root.0.join("absent.sqlite").exists());
    assert!(existing(&root.0).is_err());
    Ok(())
}

#[test]
fn existing_parent_lease_never_recreates_removed_parent() -> Result<()> {
    let root = FixtureRoot::new()?;
    let parent = root.0.join("retired-parent");
    std::fs::create_dir(&parent)
        .map_err(|error| memory_io_error("prepare removed lease parent", error))?;
    std::fs::remove_dir(&parent).map_err(|error| memory_io_error("remove lease parent", error))?;
    assert!(try_shared_file_lease_existing_parent(&parent.join("state.sqlite")).is_err());
    assert!(!parent.exists());
    Ok(())
}

#[test]
fn existing_workspace_sqlite_open_does_not_recreate_file_removed_after_guard_binding() -> Result<()>
{
    let root = FixtureRoot::new()?;
    let path = root.0.join("state.sqlite");
    drop(current(&path)?);
    let guard = open_existing_regular_guard(&path)
        .map_err(|error| memory_io_error("bind existing race fixture", error))?;
    let lease = try_shared_file_lease_existing_parent(&path)
        .map_err(|error| memory_io_error("hold existing race fixture lease", error))?;
    std::fs::remove_file(&path)
        .map_err(|error| memory_io_error("remove bound file before SQLite open", error))?;
    assert!(open_existing_connection(&path, &path, &guard).is_err());
    assert!(
        !path.exists(),
        "the actual SQLite open must not create a replacement"
    );
    drop(lease);
    Ok(())
}

#[cfg(unix)]
#[test]
fn existing_workspace_missing_parent_with_live_owner_remains_an_error() -> Result<()> {
    let root = FixtureRoot::new()?;
    let parent = root.0.join("current");
    let path = parent.join("state.sqlite");
    let database = current(&path)?;
    checkpoint(&database)?;
    std::fs::rename(&parent, root.0.join("retired"))
        .map_err(|error| memory_io_error("remove live owner's parent namespace", error))?;
    assert!(existing(&path).is_err());
    assert!(!parent.exists());
    drop(database);
    Ok(())
}

#[test]
fn existing_workspace_sqlite_open_rejects_same_bytes_in_a_replaced_physical_file() -> Result<()> {
    let root = FixtureRoot::new()?;
    let path = root.0.join("state.sqlite");
    drop(current(&path)?);
    let guard = open_existing_regular_guard(&path)
        .map_err(|error| memory_io_error("bind replaced-file race fixture", error))?;
    let original = root.0.join("original.sqlite");
    std::fs::rename(&path, &original)
        .map_err(|error| memory_io_error("retain original guarded SQLite file", error))?;
    std::fs::copy(&original, &path)
        .map_err(|error| memory_io_error("replace SQLite file with equal bytes", error))?;
    let before = bytes(&path)?;
    assert!(open_existing_connection(&path, &path, &guard).is_err());
    assert_eq!(bytes(&path)?, before);
    assert_eq!(bytes(&original)?, before);
    Ok(())
}

#[test]
fn existing_workspace_admission_does_not_read_business_content_payloads() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let root = FixtureRoot::new()?;
    let path = root.0.join("state.sqlite");
    let database = current(&path)?;
    let payload_reads = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&payload_reads);
    {
        let mut connection = database.inner.connection.lock().map_err(|_| {
            MemoryError::IoError("existing authorizer fixture lock poisoned".into())
        })?;
        connection
            .authorizer(Some(move |context: AuthContext<'_>| {
                if matches!(
                    context.action,
                    AuthAction::Read {
                        table_name: "echo_agent_content_blob",
                        ..
                    }
                ) {
                    observed.fetch_add(1, Ordering::Relaxed);
                    Authorization::Deny
                } else {
                    Authorization::Allow
                }
            }))
            .map_err(|error| memory_io_error("install existing payload read witness", error))?;
        assert!(
            connection
                .prepare("SELECT payload FROM echo_agent_content_blob LIMIT 0")
                .is_err()
        );
    }
    let before = payload_reads.load(Ordering::Relaxed);
    assert!(
        before > 0,
        "the read-denial control must reach the payload boundary"
    );
    let admitted = required_existing(&path)?;
    assert!(database.same_owner(&admitted));
    assert_eq!(payload_reads.load(Ordering::Relaxed), before);
    Ok(())
}
