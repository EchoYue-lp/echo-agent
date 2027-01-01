//! 保留原 Rust 连接 API，补充 v1 新增的方法和会话初始选项。
//! 仍由官方运行库解析 JSON-RPC 信封、匹配请求、处理取消及发送通知。
use super::*;
use agent_client_protocol::{JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, UntypedMessage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Initial {
    #[serde(default)]
    pub config_options: Vec<Choice>,
    pub system_prompt: Option<Value>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Choice {
    config_id: String,
    value: String,
}

impl Initial {
    pub(crate) fn apply(
        &self,
        host: &AcpManagedHost,
        settings: &mut AcpSessionSettings,
    ) -> v::Result<()> {
        if let Some(prompt) = self.system_prompt.as_ref() {
            if prompt.get("mode").is_none_or(|mode| mode != "append") {
                return Err(bad("only systemPrompt append mode is supported"));
            }
            let blocks = prompt
                .get("content")
                .and_then(Value::as_array)
                .ok_or_else(|| bad("systemPrompt content required"))?;
            let mut text = Vec::new();
            for block in blocks {
                if block.get("type").is_none_or(|kind| kind != "text") {
                    return Err(bad("systemPrompt requires text blocks"));
                }
                text.push(
                    block
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| bad("systemPrompt text missing"))?,
                );
            }
            let content = text.join("\n");
            if content.trim().is_empty() || content.len() > 65536 {
                return Err(bad("invalid systemPrompt length"));
            }
            settings.instructions = Some(content);
        }
        let mut seen = std::collections::HashSet::new();
        for choice in &self.config_options {
            if !seen.insert(&choice.config_id) {
                return Err(bad("duplicate session option"));
            }
            let value = &choice.value;
            match choice.config_id.as_str() {
                "mode"
                    if value == "read-only"
                        || (value == "ask" && !host.inner.options.read_only) =>
                {
                    settings.mode.clone_from(value)
                }
                "model" if host.inner.options.models.contains(value) => {
                    settings.model.clone_from(value)
                }
                _ => return Err(bad("unsupported initial session option")),
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method="initialize", response=Value)]
#[serde(transparent)]
pub(crate) struct Initialize(pub v::InitializeRequest);

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method="session/new", response=v::NewSessionResponse)]
pub(crate) struct NewRequest {
    #[serde(flatten)]
    pub base: v::NewSessionRequest,
    #[serde(flatten)]
    pub initial: Initial,
}

#[derive(Debug, Clone)]
pub(super) struct ManagedRequest {
    method: String,
    params: Value,
}
impl JsonRpcMessage for ManagedRequest {
    fn matches_method(method: &str) -> bool {
        matches!(
            method,
            "session/options" | "session/set_title" | "auth/status"
        ) || v::ClientRequest::matches_method(method)
    }
    fn method(&self) -> &str {
        &self.method
    }
    fn to_untyped_message(&self) -> v::Result<UntypedMessage> {
        UntypedMessage::new(&self.method, &self.params)
    }
    fn parse_message(method: &str, params: &impl Serialize) -> v::Result<Self> {
        if !Self::matches_method(method) {
            return Err(Error::method_not_found());
        }
        Ok(Self {
            method: method.to_owned(),
            params: serde_json::to_value(params).map_err(internal)?,
        })
    }
}
impl JsonRpcRequest for ManagedRequest {
    type Response = Value;
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "auth/status_update")]
pub(super) struct AuthUpdate {
    state: String,
    accounts: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Options {
    cwd: PathBuf,
    #[serde(default)]
    additional_directories: Vec<PathBuf>,
    session_id: Option<v::SessionId>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Title {
    session_id: v::SessionId,
    title: String,
}

impl AcpManagedHost {
    pub(super) fn auth_update(&self) -> AuthUpdate {
        let state = if self.inner.auth_method.is_none() {
            "not_required"
        } else if self.ensure_access().is_ok() {
            "authenticated"
        } else {
            "unauthenticated"
        };
        AuthUpdate {
            state: state.into(),
            accounts: vec![],
        }
    }

    pub(super) async fn request(
        &self,
        request: ManagedRequest,
        services: &AcpConnectionServices,
        peer: &ConnectionTo<Client>,
    ) -> v::Result<Value> {
        let registry = services.sessions();
        registry
            .capabilities()
            .await
            .map_err(|_| Error::invalid_request())?;
        match request.method.as_str() {
            "auth/status" => serde_json::to_value(self.auth_update()).map_err(internal),
            "session/options" => {
                self.ensure_access()?;
                let query: Options = serde_json::from_value(request.params)
                    .map_err(|_| bad("invalid session/options"))?;
                let cwd = self.directory(&query.cwd).map_err(|_| bad("invalid cwd"))?;
                if !self.inner.options.additional_directories
                    && !query.additional_directories.is_empty()
                {
                    return Err(bad("additional directories not negotiated"));
                }
                for dir in &query.additional_directories {
                    self.directory(dir)
                        .map_err(|_| bad("invalid additional directory"))?;
                }
                let settings = match query.session_id {
                    Some(id) => {
                        self.preview(&id, &cwd, &query.additional_directories)
                            .await?
                    }
                    None => self.defaults(),
                };
                Ok(json!({"modes":settings.modes(),"configOptions":self.options_for(&settings)}))
            }
            "session/set_title" => {
                self.ensure_access()?;
                let req: Title = serde_json::from_value(request.params)
                    .map_err(|_| bad("invalid session/set_title"))?;
                let title = req.title.trim().to_owned();
                if title.is_empty()
                    || title.chars().any(char::is_control)
                    || title.chars().count() > 160
                {
                    return Err(bad("title must contain 1 to 160 printable characters"));
                }
                if let Some(session) = registry.get(&req.session_id).await {
                    session
                        .managed
                        .as_ref()
                        .ok_or_else(Error::internal_error)?
                        .rename(&title)
                        .await?;
                    peer.send_notification(v::SessionNotification::new(
                        req.session_id,
                        v::SessionUpdate::SessionInfoUpdate(
                            v::SessionInfoUpdate::new().title(title.clone()),
                        ),
                    ))?;
                } else {
                    self.rename_closed(&req.session_id, title.clone()).await?;
                }
                Ok(json!({"title":title}))
            }
            method => {
                let initial = if matches!(method, "session/load" | "session/resume") {
                    serde_json::from_value(request.params.clone())
                        .map_err(|_| bad("invalid initial options"))?
                } else {
                    Initial::default()
                };
                let typed = v::ClientRequest::parse_message(method, &request.params)?;
                let result = self.dispatch(typed, initial, services, peer).await?;
                serde_json::to_value(result).map_err(internal)
            }
        }
    }

    pub(crate) fn advertise(response: v::InitializeResponse) -> v::Result<Value> {
        let mut value = serde_json::to_value(response).map_err(internal)?;
        let caps = value
            .get_mut("agentCapabilities")
            .and_then(Value::as_object_mut)
            .ok_or_else(Error::internal_error)?;
        let sessions = caps
            .get_mut("sessionCapabilities")
            .and_then(Value::as_object_mut)
            .ok_or_else(Error::internal_error)?;
        sessions.insert("options".into(), json!({}));
        sessions.insert("systemPrompt".into(), json!({}));
        sessions.insert("title".into(), json!({}));
        let auth = caps
            .entry("auth")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(Error::internal_error)?;
        auth.insert("status".into(), json!({}));
        Ok(value)
    }
}
