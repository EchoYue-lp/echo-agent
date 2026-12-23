//! Consistent, new-format database snapshots through the shared owner.
//!
//! `VACUUM INTO` copies one SQLite read snapshot, including committed WAL pages.
//! A private directory owns the temporary snapshot. Publishing with a hard link
//! never overwrites an existing backup or user file, including concurrent retries. External attachments and skill sources remain
//! the caller's separately recorded resources; this API backs up the database.

use std::path::{Path, PathBuf};

use echo_core::error::{MemoryError, Result};
use echo_core::utils::fs::{
    create_private_directory, matching_existing_regular_len, open_existing_directory_guard,
    open_existing_regular_guard, remove_file_durable, sync_existing_directory_matching,
    verify_existing_directory,
};
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};

use super::schema::{OwnerSchema, SchemaScope, SqliteApplicationSchema};
use super::{DatabaseKind, SqliteDatabase};
use crate::util::memory_io_error;

/// Identity and verified physical size of a standalone SQLite snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteBackupReceipt {
    pub path: PathBuf,
    pub database_id: String,
    pub database_kind: DatabaseKind,
    pub product_data_generation: String,
    pub workspace_id: Option<String>,
    pub format_version: i64,
    pub bytes: u64,
}

impl SqliteDatabase {
    /// Write and validate a consistent snapshot without closing this owner.
    ///
    /// The parent directory must exist and the destination must not exist.
    /// This is blocking I/O, matching `read_blocking`; async hosts dispatch it
    /// through their existing blocking operation owner. Failure preserves the
    /// source and any destination bytes for diagnosis, never overwriting them.
    pub fn backup_to(&self, destination: impl AsRef<Path>) -> Result<SqliteBackupReceipt> {
        let requested = destination.as_ref();
        let name = requested.file_name().ok_or_else(|| {
            MemoryError::Unsupported("backup destination must name a new file".into())
        })?;
        let parent = requested
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent = std::fs::canonicalize(parent)
            .map_err(|error| memory_io_error("resolve backup parent", error))?;
        let parent_guard = open_existing_directory_guard(&parent)
            .map_err(|error| memory_io_error("bind backup parent", error))?;
        let destination = parent.join(name);
        // Local data protection: publication must never replace an earlier
        // backup, user file or symlink, including a concurrent caller's result.
        match std::fs::symlink_metadata(&destination) {
            Ok(_) => {
                return Err(
                    MemoryError::Unsupported("backup destination already exists".into()).into(),
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(memory_io_error("inspect backup destination", error).into()),
        }
        let temporary_dir = parent.join(format!(".echo-sqlite-backup-{}", uuid::Uuid::new_v4()));
        create_private_directory(&temporary_dir)
            .map_err(|error| memory_io_error("create private backup directory", error))?;
        let temporary_guard = open_existing_directory_guard(&temporary_dir)
            .map_err(|error| memory_io_error("bind private backup directory", error))?;
        let snapshot = temporary_dir.join("snapshot.sqlite");
        let snapshot_text = snapshot.to_str().ok_or_else(|| {
            MemoryError::Unsupported("SQLite backup destination is not UTF-8".into())
        })?;
        self.read_blocking(None, |connection| {
            verify_existing_directory(&temporary_dir, &temporary_guard)
                .map_err(|error| memory_io_error("verify private backup directory", error))?;
            // The file does not exist: recent SQLite versions reject even an
            // empty reserved file as a VACUUM INTO destination.
            connection
                .execute("VACUUM main INTO ?1", [snapshot_text])
                .map_err(|error| memory_io_error("copy SQLite snapshot including WAL", error))?;
            Ok(())
        })?;
        let guard = open_existing_regular_guard(&snapshot)
            .map_err(|error| memory_io_error("bind temporary SQLite backup", error))?;
        let file = std::fs::File::open(&snapshot)
            .map_err(|error| memory_io_error("open SQLite backup for sync", error))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|error| memory_io_error("restrict SQLite backup access", error))?;
        }
        file.sync_all()
            .map_err(|error| memory_io_error("sync SQLite backup", error))?;
        drop(file);
        let mut receipt = SqliteBackupReceipt::inspect_schema(&snapshot, self.schema())?;
        if receipt.database_id != self.database_id()
            || receipt.database_kind != self.kind()
            || receipt.product_data_generation != self.product_data_generation()
            || receipt.workspace_id.as_deref() != self.workspace_id()
        {
            return Err(MemoryError::SerializationError(
                "backup identity does not match the source database".into(),
            )
            .into());
        }
        matching_existing_regular_len(&snapshot, &guard)
            .map_err(|error| memory_io_error("verify SQLite snapshot file identity", error))?;
        // Both names have the same parent filesystem. hard_link is an atomic,
        // no-clobber publication primitive; an unsupported filesystem fails
        // explicitly while retaining its private snapshot for diagnosis.
        std::fs::hard_link(&snapshot, &destination).map_err(|error| {
            memory_io_error("publish SQLite backup without replacing a file", error)
        })?;
        matching_existing_regular_len(&destination, &guard)
            .map_err(|error| memory_io_error("verify published backup file identity", error))?;
        sync_existing_directory_matching(&parent, &parent_guard)
            .map_err(|error| memory_io_error("sync backup directory entry", error))?;
        verify_existing_directory(&temporary_dir, &temporary_guard)
            .map_err(|error| memory_io_error("verify backup cleanup directory", error))?;
        remove_file_durable(&snapshot)
            .map_err(|error| memory_io_error("retire temporary backup file", error))?;
        std::fs::remove_dir(&temporary_dir)
            .map_err(|error| memory_io_error("retire temporary backup directory", error))?;
        sync_existing_directory_matching(&parent, &parent_guard)
            .map_err(|error| memory_io_error("sync backup cleanup", error))?;
        receipt.path = destination;
        Ok(receipt)
    }
}

impl SqliteBackupReceipt {
    /// Inspect a standalone backup read-only. Old schemas, corrupt content and
    /// broken foreign keys fail without modifying the supplied file.
    pub fn inspect(path: impl AsRef<Path>) -> Result<Self> {
        Self::inspect_schema(path.as_ref(), OwnerSchema::Framework(SchemaScope::Core))
    }

    /// Inspect an application backup through its own format contract.
    pub fn inspect_application(
        path: impl AsRef<Path>,
        schema: &'static SqliteApplicationSchema,
    ) -> Result<Self> {
        Self::inspect_schema(path.as_ref(), OwnerSchema::Application(schema))
    }

    fn inspect_schema(path: &Path, schema: OwnerSchema) -> Result<Self> {
        let guard = open_existing_regular_guard(path)
            .map_err(|error| memory_io_error("bind backup for validation", error))?;
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| memory_io_error("open backup read-only", error))?;
        // 形状、原始内容和宿主投影必须来自同一个读取快照。
        let connection = connection
            .unchecked_transaction()
            .map_err(|error| memory_io_error("freeze backup validation snapshot", error))?;
        let (database_id, kind, generation, workspace_id, format_version): (
            String,
            String,
            String,
            Option<String>,
            i64,
        ) = connection
            .query_row(
                "SELECT database_id,database_kind,product_data_generation,workspace_id,format_version
                 FROM echo_agent_database_metadata WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .map_err(|error| memory_io_error("read backup format identity", error))?;
        let database_kind = DatabaseKind::parse(&kind)?;
        let inspected = schema.core().inspect(
            &connection,
            database_kind,
            &generation,
            workspace_id.as_deref(),
        )?;
        if database_id.trim().is_empty() || inspected.as_deref() != Some(database_id.as_str()) {
            return Err(MemoryError::SerializationError(
                "backup has no valid current-format database identity".into(),
            )
            .into());
        }
        let integrity: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(|error| memory_io_error("validate backup integrity", error))?;
        if integrity != "ok" {
            return Err(MemoryError::SerializationError(format!(
                "backup integrity check failed: {integrity}"
            ))
            .into());
        }
        let foreign_key_failure: bool = connection
            .prepare("PRAGMA foreign_key_check")
            .and_then(|mut statement| statement.exists([]))
            .map_err(|error| memory_io_error("validate backup foreign keys", error))?;
        if foreign_key_failure {
            return Err(MemoryError::SerializationError(
                "backup contains broken foreign-key references".into(),
            )
            .into());
        }
        if database_kind == DatabaseKind::Workspace && matches!(schema, OwnerSchema::Framework(_)) {
            let ordinal_gap = connection
                .prepare(
                    "SELECT 1 FROM echo_agent_transcript_projection_ordinal
                     GROUP BY conversation_id, generation_id
                     HAVING MIN(ordinal) != 0 OR MAX(ordinal) != COUNT(*) - 1
                     LIMIT 1",
                )
                .and_then(|mut statement| statement.exists([]))
                .map_err(|error| {
                    memory_io_error("verify backup transcript projection ordinals", error)
                })?;
            if ordinal_gap {
                return Err(MemoryError::SerializationError(
                    "backup transcript projection ordinals are not contiguous".into(),
                )
                .into());
            }
        }
        schema.validate_snapshot(&connection, database_kind)?;
        verify_content_hashes(&connection)?;
        connection
            .commit()
            .map_err(|error| memory_io_error("close backup validation snapshot", error))?;
        let bytes = matching_existing_regular_len(path, &guard)
            .map_err(|error| memory_io_error("verify validated backup identity", error))?;
        Ok(Self {
            path: path.to_path_buf(),
            database_id,
            database_kind,
            product_data_generation: generation,
            workspace_id,
            format_version,
            bytes,
        })
    }
}

fn verify_content_hashes(connection: &Connection) -> Result<()> {
    let mut statement = connection
        .prepare("SELECT content_id,payload,byte_length,sha256 FROM echo_agent_content_blob")
        .map_err(|error| memory_io_error("prepare backup content verification", error))?;
    let mut rows = statement
        .query([])
        .map_err(|error| memory_io_error("query backup content verification", error))?;
    while let Some(row) = rows
        .next()
        .map_err(|error| memory_io_error("read backup content verification", error))?
    {
        let content_id: String = row
            .get(0)
            .map_err(|error| memory_io_error("read backup content id", error))?;
        let payload: Vec<u8> = row
            .get(1)
            .map_err(|error| memory_io_error("read backup content payload", error))?;
        let byte_length: i64 = row
            .get(2)
            .map_err(|error| memory_io_error("read backup content length", error))?;
        let digest: Vec<u8> = row
            .get(3)
            .map_err(|error| memory_io_error("read backup content digest", error))?;
        let actual: [u8; 32] = Sha256::digest(&payload).into();
        if i64::try_from(payload.len()).ok() != Some(byte_length) || digest.as_slice() != actual {
            return Err(MemoryError::SerializationError(format!(
                "backup content {content_id} has an invalid length or digest"
            ))
            .into());
        }
        super::content::verify_content_hash_windows(connection, &content_id, &payload)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new() -> Result<Self> {
            let path =
                std::env::temp_dir().join(format!("echo-state-backup-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path)
                .map_err(|error| memory_io_error("create backup test root", error))?;
            Ok(Self(path))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                eprintln!(
                    "failed to remove backup test root {}: {error}",
                    self.0.display()
                );
            }
        }
    }

    #[test]
    fn backup_includes_committed_wal_and_preserves_identity() -> Result<()> {
        let root = TestRoot::new()?;
        let source = root.path().join("source.sqlite");
        let database = SqliteDatabase::open_workspace_core(&source, "backup-test", "workspace")?;
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute_batch("PRAGMA wal_autocheckpoint=0; CREATE TABLE echo_agent_backup_probe (id INTEGER PRIMARY KEY, value TEXT NOT NULL);")
                .map_err(|error| memory_io_error("prepare backup probe", error))?;
            transaction
                .execute("INSERT INTO echo_agent_backup_probe VALUES(1,?1)", ["已提交 WAL"])
                .map_err(|error| memory_io_error("write backup probe", error))?;
            Ok(())
        })?;
        let wal = root.path().join("source.sqlite-wal");
        assert!(
            wal.metadata()
                .map_err(|error| memory_io_error("inspect WAL", error))?
                .len()
                > 0
        );
        let backup = root.path().join("backup.sqlite");
        #[cfg(target_os = "macos")]
        {
            let status = std::process::Command::new("/bin/chmod")
                .args([
                    "+a",
                    "everyone allow list,search,readattr,file_inherit,directory_inherit",
                ])
                .arg(root.path())
                .status()
                .map_err(|error| memory_io_error("configure backup test ACL", error))?;
            assert!(status.success(), "failed to configure inherited ACL");
        }
        let receipt = database.backup_to(&backup)?;
        assert_eq!(receipt.database_id, database.database_id());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = backup
                .metadata()
                .map_err(|error| memory_io_error("inspect backup permissions", error))?
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }
        #[cfg(target_os = "macos")]
        {
            let output = std::process::Command::new("/bin/ls")
                .arg("-led")
                .arg(&backup)
                .output()
                .map_err(|error| memory_io_error("inspect backup ACL", error))?;
            assert!(output.status.success());
            assert_eq!(String::from_utf8_lossy(&output.stdout).lines().count(), 1);
        }
        let reopened = SqliteDatabase::open_workspace_core(&backup, "backup-test", "workspace")?;
        let value: String = reopened.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT value FROM echo_agent_backup_probe WHERE id=1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| memory_io_error("read backup probe", error).into())
        })?;
        assert_eq!(value, "已提交 WAL");
        assert!(
            database.backup_to(&backup).is_err(),
            "existing backup must never be overwritten"
        );
        Ok(())
    }

    #[test]
    fn invalid_backup_inspection_is_read_only() -> Result<()> {
        let root = TestRoot::new()?;
        let path = root.path().join("invalid.sqlite");
        let original = b"not a SQLite backup";
        std::fs::write(&path, original)
            .map_err(|error| memory_io_error("write invalid backup", error))?;
        assert!(SqliteBackupReceipt::inspect(&path).is_err());
        assert_eq!(
            std::fs::read(&path).map_err(|error| memory_io_error("read invalid backup", error))?,
            original
        );
        Ok(())
    }

    #[test]
    fn structurally_valid_backup_with_bad_content_digest_is_rejected() -> Result<()> {
        let root = TestRoot::new()?;
        let source =
            SqliteDatabase::open_user_core(root.path().join("source.sqlite"), "backup-test")?;
        source.transaction_blocking(None, |transaction| {
            super::super::put_text(transaction, "original")?;
            Ok(())
        })?;
        let path = root.path().join("corrupt-content.sqlite");
        source.backup_to(&path)?;
        let connection =
            Connection::open(&path).map_err(|error| memory_io_error("open test backup", error))?;
        connection
            .execute(
                "UPDATE echo_agent_content_blob SET payload=?1",
                [b"modified".as_slice()],
            )
            .map_err(|error| memory_io_error("inject same-length content corruption", error))?;
        drop(connection);
        let before =
            std::fs::read(&path).map_err(|error| memory_io_error("read corrupt backup", error))?;
        assert!(SqliteBackupReceipt::inspect(&path).is_err());
        assert_eq!(
            std::fs::read(&path)
                .map_err(|error| memory_io_error("reread corrupt backup", error))?,
            before
        );
        Ok(())
    }
    #[test]
    fn prior_format_is_rejected_before_reading_any_payload_or_integrity_windows() -> Result<()> {
        let root = TestRoot::new()?;
        let source =
            SqliteDatabase::open_user_core(root.path().join("source.sqlite"), "backup-test")?;
        source.transaction_blocking(None, |transaction| {
            super::super::put_text(transaction, "original").map(|_| ())
        })?;
        let path = root.path().join("prior.sqlite");
        source.backup_to(&path)?;
        let prior = crate::sqlite::FORMAT_VERSION
            .checked_sub(1)
            .ok_or_else(|| MemoryError::Unsupported("test format underflow".into()))?;
        let connection = Connection::open(&path)
            .map_err(|error| memory_io_error("open prior-format backup fixture", error))?;
        connection
            .execute(
                "UPDATE echo_agent_database_metadata SET format_version=?1",
                [prior],
            )
            .map_err(|error| memory_io_error("set prior backup format", error))?;
        connection
            .execute_batch("DROP TABLE echo_agent_content_hash_window")
            .map_err(|error| memory_io_error("remove current-only integrity windows", error))?;
        drop(connection);
        let before = std::fs::read(&path)
            .map_err(|error| memory_io_error("fingerprint prior backup", error))?;
        let error = SqliteBackupReceipt::inspect(&path)
            .err()
            .ok_or_else(|| MemoryError::SerializationError("prior backup was accepted".into()))?;
        assert!(
            error
                .to_string()
                .contains("unsupported SQLite format version"),
            "old format must fail before content/window lookup: {error}"
        );
        assert_eq!(
            std::fs::read(&path)
                .map_err(|error| memory_io_error("reread rejected prior backup", error))?,
            before
        );
        Ok(())
    }

    #[test]
    fn missing_key_head_backup_is_rejected_before_content_without_rewriting_the_file() -> Result<()>
    {
        let root = TestRoot::new()?;
        let source =
            SqliteDatabase::open_user_core(root.path().join("source.sqlite"), "head-backup")?;
        source.transaction_blocking(None, |transaction| {
            super::super::put_text(transaction, "body").map(|_| ())
        })?;
        let path = root.path().join("missing-key-head.sqlite");
        source.backup_to(&path)?;
        let connection = Connection::open(&path)
            .map_err(|error| memory_io_error("open missing-head backup fixture", error))?;
        connection
            .execute_batch("DROP TABLE echo_agent_memory_kv_head")
            .map_err(|error| memory_io_error("remove current head from backup fixture", error))?;
        connection
            .execute(
                "UPDATE echo_agent_content_blob SET payload=?1",
                [b"bad!".as_slice()],
            )
            .map_err(|error| {
                memory_io_error("damage irrelevant missing-head backup payload", error)
            })?;
        drop(connection);
        let before = std::fs::read(&path)
            .map_err(|error| memory_io_error("read missing-head backup", error))?;
        let error = SqliteBackupReceipt::inspect(&path).err().ok_or_else(|| {
            MemoryError::SerializationError("missing-head backup was accepted".into())
        })?;
        assert!(
            error
                .to_string()
                .contains("missing echo_agent_memory_kv_head"),
            "head must be rejected before payload checks: {error}"
        );
        assert_eq!(
            std::fs::read(&path)
                .map_err(|error| memory_io_error("reread missing-head backup", error))?,
            before
        );
        Ok(())
    }

    #[test]
    fn backup_rejects_bad_integrity_windows_without_modifying_the_supplied_file() -> Result<()> {
        let root = TestRoot::new()?;
        let source =
            SqliteDatabase::open_user_core(root.path().join("source.sqlite"), "backup-test")?;
        source.transaction_blocking(None, |transaction| {
            super::super::put_text(
                transaction,
                &"a".repeat(super::super::CONTENT_HASH_WINDOW_BYTES + 1),
            )
            .map(|_| ())
        })?;
        let path = root.path().join("bad-window.sqlite");
        source.backup_to(&path)?;
        let connection = Connection::open(&path)
            .map_err(|error| memory_io_error("open bad-window backup fixture", error))?;
        connection
            .execute(
                "UPDATE echo_agent_content_hash_window SET sha256=zeroblob(32)",
                [],
            )
            .map_err(|error| memory_io_error("damage backup integrity-window metadata", error))?;
        drop(connection);
        let before = std::fs::read(&path)
            .map_err(|error| memory_io_error("fingerprint bad-window backup", error))?;
        let error = SqliteBackupReceipt::inspect(&path).err().ok_or_else(|| {
            MemoryError::SerializationError("bad-window backup was accepted".into())
        })?;
        assert!(error.to_string().contains("hash-window metadata"));
        assert_eq!(
            std::fs::read(&path)
                .map_err(|error| memory_io_error("reread rejected bad-window backup", error))?,
            before
        );
        Ok(())
    }
}
