#![cfg(all(feature = "acp", feature = "testing"))]

use agent_client_protocol::{
    Agent, Client, ConnectionTo, Error,
    schema::{ProtocolVersion, v1 as v},
};
use async_trait::async_trait;
use echo_agent::{
    acp::{
        AcpAdapterConfig, AcpAgentAdapter, AcpHostFactory, AcpHostOptions, AcpManagedHost,
        AcpSessionContext, AcpSessionSettings,
    },
    agent::{AgentConfig, ReactAgent},
    testing::MockLlmClient,
};
use std::{path::PathBuf, sync::Arc};

struct Fixture(Arc<MockLlmClient>);
#[async_trait]
impl AcpHostFactory for Fixture {
    fn authentication(&self) -> Option<v::AuthMethodAgent> {
        Some(v::AuthMethodAgent::new("local", "本地"))
    }
    async fn authenticate(&self) -> echo_agent::error::Result<()> {
        Ok(())
    }
    async fn create(
        &self,
        c: &AcpSessionContext,
        s: &AcpSessionSettings,
        _: ConnectionTo<Client>,
    ) -> echo_agent::error::Result<ReactAgent> {
        let config = AgentConfig::minimal(&s.model, "Keep it short.")
            .session_id(&c.session_id.0)
            .conversation_id(&c.session_id.0)
            .working_dir(Some(c.cwd.clone()));
        Ok(ReactAgent::new(config).with_llm_client(self.0.clone()))
    }
}

fn options(root: PathBuf, workspace: PathBuf) -> AcpHostOptions {
    AcpHostOptions {
        state_root: root,
        roots: vec![workspace],
        namespace: "fixture".into(),
        models: vec!["mock-model".into()],
        read_only: false,
        prompt: v::PromptCapabilities::new()
            .image(true)
            .embedded_context(true),
        mcp: v::McpCapabilities::new(),
        additional_directories: false,
    }
}
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_standard_roundtrip_across_connections() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let cwd = root.join("work");
    std::fs::create_dir(&cwd)?;
    let llm = Arc::new(MockLlmClient::new().with_responses(["first answer", "second answer"]));
    let config = options(root.join("state"), cwd.clone());
    let mut old = None;
    for cycle in 0..2 {
        let host = AcpManagedHost::new(config.clone(), Fixture(llm.clone()))?;
        let adapter = AcpAgentAdapter::managed(host, AcpAdapterConfig::default())?;
        let owner = adapter.close_owner();
        let work = cwd.clone();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let capture = events.clone();
        let id = Client
            .builder()
            .on_receive_notification(
                async move |n: v::SessionNotification, _: ConnectionTo<Agent>| {
                    capture
                        .lock()
                        .map_err(|_| Error::internal_error())?
                        .push(n.update);
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(adapter, async move |c| {
                let init = c
                    .send_request(v::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                assert!(init.agent_capabilities.load_session);
                assert!(
                    init.agent_capabilities
                        .session_capabilities
                        .resume
                        .is_some()
                );
                assert_eq!(init.auth_methods.len(), 1);
                assert!(
                    c.send_request(v::NewSessionRequest::new(work.clone()))
                        .block_task()
                        .await
                        .is_err()
                );
                assert!(
                    c.send_request(v::AuthenticateRequest::new("unknown"))
                        .block_task()
                        .await
                        .is_err()
                );
                c.send_request(v::AuthenticateRequest::new("local"))
                    .block_task()
                    .await?;
                assert!(
                    c.send_request(v::NewSessionRequest::new(root_for_test(&work)))
                        .block_task()
                        .await
                        .is_err()
                );
                let id = if let Some(id) = old {
                    let list = c
                        .send_request(v::ListSessionsRequest::new().cwd(work.clone()))
                        .block_task()
                        .await?;
                    assert_eq!(list.sessions.len(), 1);
                    assert_eq!(list.sessions.first().map(|s| &s.session_id), Some(&id));
                    let loaded = c
                        .send_request(v::LoadSessionRequest::new(id.clone(), work.clone()))
                        .block_task()
                        .await?;
                    assert_eq!(
                        loaded
                            .modes
                            .map(|m| m.current_mode_id.to_string())
                            .as_deref(),
                        Some("read-only")
                    );
                    let past = events.lock().map_err(|_| Error::internal_error())?.clone();
                    assert!(matches!(
                        past.first(),
                        Some(v::SessionUpdate::UserMessageChunk(_))
                    ));
                    assert!(
                        past.iter()
                            .any(|u| matches!(u, v::SessionUpdate::AgentMessageChunk(_)))
                    );
                    assert!(
                        c.send_request(v::ResumeSessionRequest::new(id.clone(), work.clone()))
                            .block_task()
                            .await
                            .is_err()
                    );
                    id
                } else {
                    let session = c
                        .send_request(v::NewSessionRequest::new(work.clone()))
                        .block_task()
                        .await?;
                    assert_eq!(session.config_options.unwrap_or_default().len(), 2);
                    session.session_id
                };
                assert!(
                    c.send_request(v::SetSessionModeRequest::new(id.clone(), "anything"))
                        .block_task()
                        .await
                        .is_err()
                );
                c.send_request(v::SetSessionModeRequest::new(id.clone(), "read-only"))
                    .block_task()
                    .await?;
                c.send_request(v::SetSessionConfigOptionRequest::new(
                    id.clone(),
                    "model",
                    v::SessionConfigOptionValue::value_id("mock-model"),
                ))
                .block_task()
                .await?;
                assert!(
                    c.send_request(v::SetSessionConfigOptionRequest::new(
                        id.clone(),
                        "model",
                        v::SessionConfigOptionValue::value_id("unknown")
                    ))
                    .block_task()
                    .await
                    .is_err()
                );
                let block = v::ContentBlock::Text(v::TextContent::new(if cycle == 0 {
                    "first prompt"
                } else {
                    "second prompt"
                }));
                let response = c
                    .send_request(v::PromptRequest::new(id.clone(), vec![block]))
                    .block_task()
                    .await?;
                assert_eq!(response.stop_reason, v::StopReason::EndTurn);
                assert!(
                    c.send_request(v::DeleteSessionRequest::new(id.clone()))
                        .block_task()
                        .await
                        .is_err()
                );
                c.send_request(v::CloseSessionRequest::new(id.clone()))
                    .block_task()
                    .await?;
                if cycle == 1 {
                    events.lock().map_err(|_| Error::internal_error())?.clear();
                    c.send_request(v::ResumeSessionRequest::new(id.clone(), work.clone()))
                        .block_task()
                        .await?;
                    assert!(
                        events
                            .lock()
                            .map_err(|_| Error::internal_error())?
                            .is_empty()
                    );
                    c.send_request(v::LogoutRequest::new()).block_task().await?;
                    assert!(
                        c.send_request(v::ListSessionsRequest::new())
                            .block_task()
                            .await
                            .is_err()
                    );
                    c.send_request(v::AuthenticateRequest::new("local"))
                        .block_task()
                        .await?;
                    c.send_request(v::DeleteSessionRequest::new(id.clone()))
                        .block_task()
                        .await?;
                    c.send_request(v::DeleteSessionRequest::new(id.clone()))
                        .block_task()
                        .await?;
                    assert!(
                        c.send_request(v::ListSessionsRequest::new())
                            .block_task()
                            .await?
                            .sessions
                            .is_empty()
                    );
                    assert!(
                        c.send_request(v::LoadSessionRequest::new(id.clone(), work.clone()))
                            .block_task()
                            .await
                            .is_err()
                    );
                    c.send_request(v::NewSessionRequest::new(work))
                        .block_task()
                        .await?;
                }
                Ok(id)
            })
            .await?;
        owner.close().await?;
        old = Some(id);
    }
    assert_eq!(llm.call_count(), 2);
    let messages = serde_json::to_string(&llm.last_messages())?;
    for expected in ["first prompt", "first answer", "second prompt"] {
        assert!(
            messages.contains(expected),
            "{expected} missing from restored context"
        );
    }
    Ok(())
}

fn root_for_test(work: &std::path::Path) -> PathBuf {
    work.parent().unwrap_or(work).to_path_buf()
}

#[test]
fn managed_rejects_private_state_inside_workspace() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    assert!(
        AcpManagedHost::new(
            options(root.join("state"), root.clone()),
            Fixture(Arc::new(MockLlmClient::new()))
        )
        .is_err()
    );
    assert!(!root.join("state").exists());
    Ok(())
}
