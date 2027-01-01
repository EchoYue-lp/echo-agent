use super::*;
use crate::runtime::TurnReceipt;
use crate::state::AgentCheckpoint;
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

const MAX_RECORD: u64 = 64 * 1024 * 1024;
const PAGE: usize = 50;

fn io(error: std::io::Error) -> ReactError {
    invalid(&format!("ACP session storage: {error}"))
}
fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// 私有模型窗口和可回放的公开 ACP 投影分别保存，二者不能反向替代。
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Record {
    version: u32,
    session_id: v::SessionId,
    namespace: String,
    cwd: PathBuf,
    additional_directories: Vec<PathBuf>,
    settings: AcpSessionSettings,
    title: Option<String>,
    updated_at: String,
    last_turn: Option<String>,
    pending: bool,
    outcome: Option<String>,
    checkpoint: AgentCheckpoint,
    transcript: Vec<v::SessionUpdate>,
}

impl Record {
    fn info(&self) -> v::SessionInfo {
        v::SessionInfo::new(self.session_id.clone(), self.cwd.clone())
            .additional_directories(self.additional_directories.clone())
            .title(self.title.clone())
            .updated_at(self.updated_at.clone())
    }
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("sess_")
        .is_some_and(|suffix| uuid::Uuid::parse_str(suffix).is_ok_and(|u| u.to_string() == suffix))
}

fn read_record(path: &Path) -> Result<Record> {
    let info = path.symlink_metadata().map_err(io)?;
    if !info.is_file() || info.len() > MAX_RECORD {
        return Err(invalid("invalid ACP session file"));
    }
    let reader = std::io::BufReader::new(File::open(path).map_err(io)?.take(MAX_RECORD));
    let record: Record = serde_json::from_reader(reader)?;
    if record.version != 1
        || !valid_id(&record.session_id.0)
        || path.file_stem() != Some(std::ffi::OsStr::new(&*record.session_id.0))
        || record.checkpoint.conversation_id != record.session_id.to_string()
        || record.checkpoint.working_dir.as_ref() != Some(&record.cwd)
    {
        return Err(invalid("ACP session identity mismatch"));
    }
    Ok(record)
}

fn write_record(path: &Path, record: &Record) -> Result<()> {
    let root = path
        .parent()
        .ok_or_else(|| invalid("missing ACP session root"))?;
    let bytes = serde_json::to_vec(record)?;
    if bytes.len() as u64 > MAX_RECORD {
        return Err(invalid("ACP session snapshot limit exceeded"));
    }
    let mut temp = tempfile::NamedTempFile::new_in(root).map_err(io)?;
    temp.write_all(&bytes).map_err(io)?;
    temp.as_file().sync_all().map_err(io)?;
    temp.persist(path).map_err(|e| io(e.error))?;
    #[cfg(unix)]
    File::open(root).and_then(|f| f.sync_all()).map_err(io)?;
    Ok(())
}

fn lock(path: &Path) -> Result<File> {
    let sidecar = path.with_extension("lock");
    if sidecar.is_symlink() {
        return Err(invalid("invalid ACP lock file"));
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(sidecar)
        .map_err(io)?;
    fs2::FileExt::try_lock_exclusive(&file).map_err(|_| invalid("ACP session already in use"))?;
    Ok(file)
}

pub(crate) struct ManagedSession {
    pub(crate) handle: AgentHandle,
    path: PathBuf,
    _lease: Arc<File>,
    record: Mutex<Record>,
    failed: AtomicBool,
}

impl ManagedSession {
    pub(crate) async fn last_turn(&self) -> Option<String> {
        self.record.lock().await.last_turn.clone()
    }
    pub(super) async fn settings(&self) -> AcpSessionSettings {
        self.record.lock().await.settings.clone()
    }
    pub(super) async fn rename(&self, title: &str) -> v::Result<()> {
        let mut record = self.record.lock().await;
        if self.failed.load(Ordering::Acquire) {
            return Err(Error::invalid_request());
        }
        record.title = Some(title.into());
        record.updated_at = now();
        self.persist(&record).await.map_err(internal)
    }
    pub(super) async fn replay(&self, client: &ConnectionTo<Client>) -> v::Result<()> {
        let data = self.record.lock().await;
        for update in &data.transcript {
            client.send_notification(v::SessionNotification::new(
                data.session_id.clone(),
                update.clone(),
            ))?;
        }
        Ok(())
    }
    async fn persist(&self, data: &Record) -> Result<()> {
        let lease = self._lease.clone();
        let path = self.path.clone();
        let record = data.clone();
        // 取消等待者不能释放仍在写盘的跨进程锁。
        self.failed.store(true, Ordering::Release);
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            write_record(&path, &record)
        })
        .await
        .map_err(|_| invalid("ACP session writer stopped"))??;
        self.failed.store(false, Ordering::Release);
        Ok(())
    }
    pub(crate) async fn begin(&self, turn: &str, prompt: Vec<v::ContentBlock>) -> Result<()> {
        let mut record = self.record.lock().await;
        if self.failed.load(Ordering::Acquire) || record.pending {
            return Err(invalid("ACP session requires reconciliation"));
        }
        if record.title.is_none() {
            record.title = prompt.iter().find_map(|block| match block {
                v::ContentBlock::Text(t) if !t.text.trim().is_empty() => {
                    Some(t.text.trim().chars().take(72).collect())
                }
                _ => None,
            });
        }
        record.transcript.extend(
            prompt
                .into_iter()
                .map(|b| v::SessionUpdate::UserMessageChunk(v::ContentChunk::new(b))),
        );
        record.pending = true;
        record.last_turn = Some(turn.to_owned());
        record.updated_at = now();
        self.persist(&record).await
    }
    pub(crate) async fn record(&self, update: &v::SessionUpdate) {
        // 推理态只留在模型自己的 checkpoint 内。
        if !matches!(update, v::SessionUpdate::AgentThoughtChunk(_)) {
            self.record.lock().await.transcript.push(update.clone());
        }
    }
    pub(crate) async fn finish(&self, receipt: &TurnReceipt) -> Result<()> {
        let mut record = self.record.lock().await;
        if record.last_turn.as_deref() != Some(receipt.turn_id.as_str()) || !record.pending {
            return Err(invalid("ACP turn receipt identity mismatch"));
        }
        let messages = self.handle.inner().read().await.get_messages().await;
        record.checkpoint.payload = AgentCheckpoint::prepare_payload(messages, None)?;
        record.checkpoint.timestamp = Utc::now();
        record.updated_at = now();
        record.outcome = Some(receipt.outcome.status().into());
        record.pending = false;
        self.persist(&record).await
    }
    pub(super) async fn change(
        &self,
        key: &str,
        value: &str,
        options: &AcpHostOptions,
    ) -> v::Result<AcpSessionSettings> {
        let mut record = self.record.lock().await;
        if self.failed.load(Ordering::Acquire) || record.pending {
            return Err(Error::invalid_request());
        }
        let mut next = record.settings.clone();
        match key {
            "mode" if value == "read-only" || (value == "ask" && !options.read_only) => {
                next.mode = value.into()
            }
            "model" if options.models.iter().any(|m| m == value) => next.model = value.into(),
            _ => return Err(bad("unknown or forbidden session option")),
        }
        if next.model != record.settings.model {
            self.handle
                .write(|a| a.set_model(&next.model))
                .await
                .map_err(internal)?;
        }
        if next.mode != record.settings.mode {
            self.handle
                .write(|a| a.set_permission_mode(next.permission_mode()))
                .await;
        }
        record.settings = next.clone();
        record.updated_at = now();
        self.persist(&record).await.map_err(internal)?;
        Ok(next)
    }
}

impl AcpManagedHost {
    fn folder(&self) -> Result<PathBuf> {
        let options = &self.inner.options;
        let dir = options.state_root.join(format!(
            "v1-{:x}",
            Sha256::digest(options.namespace.as_bytes())
        ));
        if dir.is_symlink() {
            return Err(invalid("invalid ACP archive directory"));
        }
        std::fs::create_dir_all(&dir).map_err(io)?;
        Ok(dir)
    }
    fn path(&self, id: &v::SessionId) -> Result<PathBuf> {
        if !valid_id(&id.0) {
            return Err(invalid("invalid ACP session id"));
        }
        Ok(self.folder()?.join(format!("{id}.json")))
    }
    pub(crate) async fn open(
        &self,
        context: &AcpSessionContext,
        restoring: bool,
        initial: wire::Initial,
    ) -> Result<Arc<ManagedSession>> {
        self.ensure_access()
            .map_err(|_| invalid("ACP authorization required"))?;
        let options = &self.inner.options;
        let cwd = self.directory(&context.cwd)?;
        if cwd != context.cwd {
            return Err(invalid("ACP cwd must be canonical"));
        }
        if !context.additional_directories.is_empty() && !options.additional_directories {
            return Err(invalid("additional directories not negotiated"));
        }
        let mut unique = std::collections::HashSet::from([cwd.clone()]);
        for d in &context.additional_directories {
            if self.directory(d)? != *d || !unique.insert(d.clone()) {
                return Err(invalid("duplicate or non-canonical ACP workspace root"));
            }
        }
        for server in &context.mcp_servers {
            match server {
                v::McpServer::Stdio(_) => (),
                v::McpServer::Http(_) if options.mcp.http => (),
                v::McpServer::Sse(_) if options.mcp.sse => (),
                _ => return Err(invalid("MCP transport not negotiated")),
            }
        }
        let path = self.path(&context.session_id)?;
        let lease = Arc::new(lock(&path)?);
        let mut record = if restoring {
            let input = path.clone();
            let mut r = tokio::task::spawn_blocking(move || read_record(&input))
                .await
                .map_err(|_| invalid("ACP reader stopped"))??;
            if r.namespace != options.namespace
                || r.cwd != cwd
                || !options.models.contains(&r.settings.model)
                || !matches!(r.settings.mode.as_str(), "ask" | "read-only")
            {
                return Err(invalid("ACP session binding changed"));
            }
            if r.pending {
                return Err(invalid(
                    "previous turn outcome unknown; do not replay its input",
                ));
            }
            // 恢复只采用本次经授权的完整根列表，遗漏表示移除附加根。
            r.additional_directories
                .clone_from(&context.additional_directories);
            r.settings.read_only = options.read_only;
            if options.read_only {
                r.settings.mode = "read-only".into();
            }
            r
        } else {
            if path.try_exists().map_err(io)? {
                return Err(invalid("ACP session id collision"));
            }
            let mut checkpoint = AgentCheckpoint::new(context.session_id.to_string());
            checkpoint.working_dir = Some(cwd.clone());
            Record {
                version: 1,
                session_id: context.session_id.clone(),
                namespace: options.namespace.clone(),
                cwd,
                additional_directories: context.additional_directories.clone(),
                settings: self.defaults(),
                title: None,
                updated_at: now(),
                last_turn: None,
                pending: false,
                outcome: None,
                checkpoint,
                transcript: Vec::new(),
            }
        };
        initial
            .apply(self, &mut record.settings)
            .map_err(|e| invalid(&e.to_string()))?;
        let messages = record.checkpoint.restore_messages()?;
        let peer = self
            .inner
            .peer
            .get()
            .ok_or_else(|| invalid("initialize required"))?
            .clone();
        let mut agent = self
            .inner
            .factory
            .create(context, &record.settings, peer)
            .await?;
        agent.set_permission_mode(record.settings.permission_mode());
        let ready = async {
            if agent.model_name() != record.settings.model {
                return Err(invalid("ACP factory returned a different model"));
            }
            if restoring && !messages.is_empty() {
                agent.load_messages(messages).await?;
            }
            if let Some(extra) = record.settings.instructions.as_deref() {
                // 始终从新 Agent 的固定人设合成，恢复会话不会重复追加，也不改变授权。
                let system = format!("{}\n\n{}", agent.system_prompt(), extra);
                agent.set_system_prompt(&system);
            }
            let path = path.clone();
            let record = record.clone();
            let lease = lease.clone();
            tokio::task::spawn_blocking(move || {
                let _lease = lease;
                write_record(&path, &record)
            })
            .await
            .map_err(|_| invalid("ACP session writer stopped"))?
        }
        .await;
        if let Err(e) = ready {
            agent.close().await?;
            return Err(e);
        }
        Ok(Arc::new(ManagedSession {
            handle: AgentHandle::new(agent),
            path,
            _lease: lease,
            record: Mutex::new(record),
            failed: AtomicBool::new(false),
        }))
    }

    pub(super) async fn preview(
        &self,
        id: &v::SessionId,
        cwd: &Path,
        dirs: &[PathBuf],
    ) -> v::Result<AcpSessionSettings> {
        if !self.exists(id)? {
            return Err(Error::resource_not_found(None));
        }
        let path = self.path(id).map_err(internal)?;
        let record = tokio::task::spawn_blocking(move || read_record(&path))
            .await
            .map_err(internal)?
            .map_err(internal)?;
        if record.cwd != cwd
            || dirs.iter().any(|p| self.directory(p).is_err())
            || record.namespace != self.inner.options.namespace
            || !self.inner.options.models.contains(&record.settings.model)
        {
            return Err(bad("session configuration source changed"));
        }
        let mut settings = record.settings;
        settings.read_only = self.inner.options.read_only;
        if settings.read_only {
            settings.mode = "read-only".into();
        }
        Ok(settings)
    }
    pub(super) async fn rename_closed(&self, id: &v::SessionId, title: String) -> v::Result<()> {
        if !self.exists(id)? {
            return Err(Error::resource_not_found(None));
        }
        let path = self.path(id).map_err(internal)?;
        let host = self.clone();
        tokio::task::spawn_blocking(move || {
            let _lease = lock(&path).map_err(internal)?;
            let mut record = read_record(&path).map_err(internal)?;
            if record.namespace != host.inner.options.namespace
                || host.directory(&record.cwd).is_err()
                || record
                    .additional_directories
                    .iter()
                    .any(|d| host.directory(d).is_err())
            {
                return Err(bad("unavailable session"));
            }
            record.title = Some(title);
            record.updated_at = now();
            write_record(&path, &record).map_err(internal)
        })
        .await
        .map_err(internal)?
    }
    pub(super) async fn list(
        &self,
        request: v::ListSessionsRequest,
    ) -> v::Result<v::ListSessionsResponse> {
        let dir = self.folder().map_err(internal)?;
        let filter = request
            .cwd
            .as_ref()
            .map(|cwd| self.directory(cwd))
            .transpose()
            .map_err(|_| bad("invalid session list root"))?;
        let host = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut items = Vec::new();
            for item in std::fs::read_dir(dir).map_err(internal)? {
                let path = item.map_err(internal)?.path();
                if !path.extension().is_some_and(|ext| ext == "json") {
                    continue;
                }
                let record = read_record(&path).map_err(internal)?;
                if record.namespace == host.inner.options.namespace
                    && host.directory(&record.cwd).is_ok()
                    && record
                        .additional_directories
                        .iter()
                        .all(|p| host.directory(p).is_ok())
                    && filter.as_ref().is_none_or(|p| *p == record.cwd)
                {
                    items.push(record.info());
                }
            }
            items.sort_by(|a, b| {
                b.updated_at
                    .cmp(&a.updated_at)
                    .then_with(|| a.session_id.0.cmp(&b.session_id.0))
            });
            let start = match request.cursor {
                Some(cursor) => items
                    .iter()
                    .position(|i| i.session_id.0.as_ref() == cursor)
                    .ok_or_else(|| bad("stale list cursor"))?
                    .saturating_add(1),
                None => 0,
            };
            let more = items.len() > start.saturating_add(PAGE);
            let page: Vec<_> = items.into_iter().skip(start).take(PAGE).collect();
            let next = if more {
                page.last().map(|i| i.session_id.to_string())
            } else {
                None
            };
            Ok(v::ListSessionsResponse::new(page).next_cursor(next))
        })
        .await
        .map_err(internal)?
    }
    pub(super) fn exists(&self, id: &v::SessionId) -> v::Result<bool> {
        self.path(id)
            .map_err(|_| bad("invalid session id"))?
            .try_exists()
            .map_err(internal)
    }
    pub(super) fn delete(&self, id: &v::SessionId) -> v::Result<()> {
        let path = self.path(id).map_err(|_| bad("invalid session id"))?;
        if !path.try_exists().map_err(internal)? {
            return Ok(());
        }
        let _lock = lock(&path).map_err(internal)?;
        let record = read_record(&path).map_err(internal)?;
        if self.directory(&record.cwd).is_err()
            || record.namespace != self.inner.options.namespace
            || record
                .additional_directories
                .iter()
                .any(|d| self.directory(d).is_err())
        {
            return Err(bad("unavailable session"));
        }
        std::fs::remove_file(path).map_err(internal)
    }
}
