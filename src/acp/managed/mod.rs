//! 可选的标准 ACP v1 会话宿主。活跃 Agent 归 SessionRegistry，磁盘仅保存恢复材料。
mod operations;
#[cfg(feature = "human-loop")]
mod permission;
mod store;
pub(crate) mod wire;

use super::{AcpConnectionProfile, AcpConnectionServices, AcpSessionContext};
use crate::agent::{Agent, AgentHandle, ReactAgent};
use crate::error::{ReactError, Result};
use agent_client_protocol::schema::v1 as v;
use agent_client_protocol::{Agent as Role, Client, ConnectionTo, Error, Responder};
use async_trait::async_trait;
#[cfg(feature = "human-loop")]
pub use permission::AcpPermissionProvider;
use std::path::PathBuf;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
pub(super) use store::ManagedSession;
use tokio::sync::Mutex;

/// 由宿主决定可用模型、受信目录和可选内容。首个模型为新会话默认值。
#[derive(Clone, Debug)]
pub struct AcpHostOptions {
    /// 专用的本地目录。不得指向桌面产品数据库或其他租户的目录。
    pub state_root: PathBuf,
    /// 由宿主授予的工作区根。会话只能在这些目录内创建。
    pub roots: Vec<PathBuf>,
    /// 稳定的配置来源身份，须隔离不同用户、供应商、端点与协议。
    pub namespace: String,
    pub models: Vec<String>,
    /// 为 true 时会话仅可处于只读模式。
    pub read_only: bool,
    pub prompt: v::PromptCapabilities,
    pub mcp: v::McpCapabilities,
    pub additional_directories: bool,
}

/// 每项配置在真实 Agent 上生效。切换模型仅限同一来源的已批准模型。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct AcpSessionSettings {
    pub model: String,
    pub mode: String,
    #[serde(default)]
    instructions: Option<String>,
    read_only: bool,
}

impl AcpSessionSettings {
    pub fn permission_mode(&self) -> crate::tools::permission::PermissionMode {
        use crate::tools::permission::PermissionMode;
        if self.mode == "ask" {
            PermissionMode::StrictConfirm
        } else {
            PermissionMode::Plan
        }
    }

    pub(super) fn modes(&self) -> v::SessionModeState {
        let mut modes = vec![v::SessionMode::new("read-only", "只读")];
        if !self.read_only {
            modes.push(v::SessionMode::new("ask", "修改前确认"));
        }
        v::SessionModeState::new(self.mode.clone(), modes)
    }
}

/// 生产者负责构造一个独立、未绑定其他会话存储的 Agent，验证 MCP、模型及权限策略。
/// 受管宿主只通过现有 AgentTurnDriver 运行，不向应用开放第二个执行入口。
#[async_trait]
pub trait AcpHostFactory: Send + Sync + 'static {
    /// 返回 None 表示使用宿主预先完成的认证，无需在协议中发送凭据。
    fn authentication(&self) -> Option<v::AuthMethodAgent> {
        None
    }
    /// 验证已配置的身份。不得以来自客户端的自报身份代替授权。
    async fn authenticate(&self) -> Result<()> {
        Err(ReactError::Other(
            "no interactive authentication configured".into(),
        ))
    }
    async fn logout(&self) -> Result<()> {
        Ok(())
    }
    async fn create(
        &self,
        context: &AcpSessionContext,
        settings: &AcpSessionSettings,
        client: ConnectionTo<Client>,
    ) -> Result<ReactAgent>;
}

/// 单条 ACP 连接的会话管理策略。每次建连使用新实例。
#[derive(Clone)]
pub struct AcpManagedHost {
    inner: Arc<Host>,
    pub(super) serial: Arc<Mutex<()>>,
}

struct Host {
    options: AcpHostOptions,
    factory: Arc<dyn AcpHostFactory>,
    peer: OnceLock<ConnectionTo<Client>>,
    authorized: AtomicBool,
    auth_method: Option<v::AuthMethodAgent>,
}

fn invalid(reason: &str) -> ReactError {
    ReactError::Other(reason.to_owned())
}
fn bad(reason: &str) -> Error {
    Error::invalid_params().data(reason.to_owned())
}
fn internal(reason: impl std::fmt::Display) -> Error {
    Error::internal_error().data(reason.to_string().chars().take(512).collect::<String>())
}

impl AcpManagedHost {
    pub fn new(mut options: AcpHostOptions, factory: impl AcpHostFactory) -> Result<Self> {
        if !options.state_root.is_absolute()
            || options.roots.is_empty()
            || options.namespace.trim().is_empty()
            || options.models.is_empty()
            || options
                .models
                .iter()
                .any(|m| m.trim().is_empty() || m.len() > 512)
            || options
                .models
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != options.models.len()
        {
            return Err(invalid("invalid ACP workspace, namespace or model list"));
        }
        // 先解析已存在的上级目录，再验证待创建的根。拒绝配置不在项目内留下目录。
        if options
            .state_root
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(invalid("ACP state root must not contain parent traversal"));
        }
        let ancestor = options
            .state_root
            .ancestors()
            .find(|p| p.exists())
            .ok_or_else(|| invalid("missing state parent"))?;
        let suffix = options
            .state_root
            .strip_prefix(ancestor)
            .map_err(|_| invalid("invalid state root"))?;
        let resolved = ancestor
            .canonicalize()
            .map_err(|e| invalid(&e.to_string()))?
            .join(suffix);
        options.state_root = resolved;
        for root in &mut options.roots {
            if !root.is_absolute() || !root.is_dir() {
                return Err(invalid("ACP root must be an existing absolute directory"));
            }
            *root = root.canonicalize().map_err(|e| invalid(&e.to_string()))?;
            if options.state_root.starts_with(&*root) || root.starts_with(&options.state_root) {
                return Err(invalid("ACP state and workspace roots must be disjoint"));
            }
        }
        std::fs::create_dir_all(&options.state_root).map_err(|e| invalid(&e.to_string()))?;
        if options
            .state_root
            .canonicalize()
            .map_err(|e| invalid(&e.to_string()))?
            != options.state_root
        {
            return Err(invalid("ACP state directory identity changed"));
        }
        let auth_method = factory.authentication();
        let authorized = AtomicBool::new(auth_method.is_none());
        Ok(Self {
            inner: Arc::new(Host {
                options,
                factory: Arc::new(factory),
                peer: OnceLock::new(),
                authorized,
                auth_method,
            }),
            serial: Arc::new(Mutex::new(())),
        })
    }

    pub(super) fn initialize(&self, peer: ConnectionTo<Client>) -> v::Result<()> {
        self.inner
            .peer
            .set(peer)
            .map_err(|_| Error::invalid_request().data("duplicate initialize".to_owned()))
    }

    pub(super) fn ensure_access(&self) -> v::Result<()> {
        if self.inner.peer.get().is_none() {
            return Err(Error::invalid_request().data("initialize required".to_owned()));
        }
        if !self.inner.authorized.load(Ordering::Acquire) {
            return Err(Error::auth_required());
        }
        Ok(())
    }

    pub(super) fn auth_methods(&self) -> Vec<v::AuthMethod> {
        self.inner
            .auth_method
            .clone()
            .map(v::AuthMethod::Agent)
            .into_iter()
            .collect()
    }

    pub(super) fn capabilities(&self) -> v::AgentCapabilities {
        let options = &self.inner.options;
        let mut sessions = v::SessionCapabilities::new()
            .list(v::SessionListCapabilities::new())
            .delete(v::SessionDeleteCapabilities::new())
            .close(v::SessionCloseCapabilities::new())
            .resume(v::SessionResumeCapabilities::new());
        if options.additional_directories {
            sessions =
                sessions.additional_directories(v::SessionAdditionalDirectoriesCapabilities::new());
        }
        let mut caps = v::AgentCapabilities::new()
            .session_capabilities(sessions)
            .load_session(true)
            .mcp_capabilities(options.mcp.clone())
            .prompt_capabilities(options.prompt.clone());
        if self.inner.auth_method.is_some() {
            caps = caps.auth(v::AgentAuthCapabilities::new().logout(v::LogoutCapabilities::new()));
        }
        caps
    }
    pub(super) fn defaults(&self) -> AcpSessionSettings {
        let options = &self.inner.options;
        AcpSessionSettings {
            model: options.models.first().cloned().unwrap_or_default(),
            mode: if options.read_only {
                "read-only"
            } else {
                "ask"
            }
            .into(),
            read_only: options.read_only,
            instructions: None,
        }
    }
    pub(super) fn options_for(&self, settings: &AcpSessionSettings) -> Vec<v::SessionConfigOption> {
        let modes = settings
            .modes()
            .available_modes
            .into_iter()
            .map(|m| v::SessionConfigSelectOption::new(m.id.to_string(), m.name))
            .collect::<Vec<_>>();
        let models = self
            .inner
            .options
            .models
            .iter()
            .map(|m| v::SessionConfigSelectOption::new(m.clone(), m.clone()))
            .collect::<Vec<_>>();
        vec![
            v::SessionConfigOption::select(
                "mode",
                "访问模式",
                settings.mode.clone(),
                v::SessionConfigSelectOptions::Ungrouped(modes),
            )
            .category(v::SessionConfigOptionCategory::Mode),
            v::SessionConfigOption::select(
                "model",
                "模型",
                settings.model.clone(),
                v::SessionConfigSelectOptions::Ungrouped(models),
            )
            .category(v::SessionConfigOptionCategory::Model),
        ]
    }

    fn directory(&self, path: &std::path::Path) -> Result<PathBuf> {
        if !path.is_absolute() || !path.is_dir() {
            return Err(invalid("ACP cwd must be an existing absolute directory"));
        }
        let cwd = path.canonicalize().map_err(|e| invalid(&e.to_string()))?;
        if !self
            .inner
            .options
            .roots
            .iter()
            .any(|root| cwd.starts_with(root))
        {
            return Err(invalid("ACP cwd outside configured roots"));
        }
        Ok(cwd)
    }
}

impl AcpConnectionProfile for AcpManagedHost {
    fn negotiate_hello(&self, _: &serde_json::Value) -> std::result::Result<(), String> {
        Err("standard ACP only".into())
    }

    fn attach(
        &self,
        services: Arc<AcpConnectionServices>,
    ) -> agent_client_protocol::Builder<
        Role,
        impl agent_client_protocol::HandleDispatchFrom<Client>,
        impl agent_client_protocol::RunWithConnectionTo<Client>,
        impl agent_client_protocol::HandleConnectionClose<Client>,
        agent_client_protocol::RawConnectionContext,
    > {
        let host = self.clone();
        Role.builder().on_receive_request(
            async move |request: wire::ManagedRequest,
                        responder: Responder<serde_json::Value>,
                        peer: ConnectionTo<Client>| {
                let services = services.clone();
                let host = host.clone();
                let conn = peer.clone();
                peer.spawn(async move {
                    let _guard = host.serial.lock().await;
                    if !services.admission_open() {
                        return responder.respond_with_error(Error::invalid_request());
                    }
                    let result = host.request(request, &services, &conn).await;
                    match result {
                        Ok(response) => responder.respond(response),
                        Err(error) => responder.respond_with_error(error),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
    }
}
