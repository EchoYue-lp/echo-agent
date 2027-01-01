//! 使用公开 ACP v1 接口操作一个隔离的 Echo 会话，无外部凭据。
use agent_client_protocol::{
    Client, ConnectionTo,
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
use std::sync::Arc;

struct Demo;
#[async_trait]
impl AcpHostFactory for Demo {
    async fn create(
        &self,
        session: &AcpSessionContext,
        settings: &AcpSessionSettings,
        _: ConnectionTo<Client>,
    ) -> echo_agent::error::Result<ReactAgent> {
        let config = AgentConfig::minimal(&settings.model, "给出简短答复。")
            .session_id(&session.session_id.0)
            .conversation_id(&session.session_id.0)
            .working_dir(Some(session.cwd.clone()));
        let model = MockLlmClient::new().with_response("会话已建立");
        Ok(ReactAgent::new(config).with_llm_client(Arc::new(model)))
    }
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let cwd = root.join("workspace");
    std::fs::create_dir(&cwd)?;
    let host = AcpManagedHost::new(
        AcpHostOptions {
            state_root: root.join("sessions"),
            roots: vec![cwd.clone()],
            namespace: "demo".into(),
            models: vec!["mock-model".into()],
            read_only: true,
            prompt: Default::default(),
            mcp: Default::default(),
            additional_directories: false,
        },
        Demo,
    )?;
    let adapter = AcpAgentAdapter::managed(host, AcpAdapterConfig::default())?;
    let owner = adapter.close_owner();
    let result = Client
        .builder()
        .on_receive_notification(
            async move |n: v::SessionNotification, _| {
                if let v::SessionUpdate::AgentMessageChunk(chunk) = n.update
                    && let v::ContentBlock::Text(text) = chunk.content
                {
                    println!("{}", text.text);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(adapter, async move |peer| {
            let init = peer
                .send_request(v::InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            assert!(
                init.agent_capabilities
                    .session_capabilities
                    .resume
                    .is_some()
            );
            let id = peer
                .send_request(v::NewSessionRequest::new(cwd.clone()))
                .block_task()
                .await?
                .session_id;
            let reply = peer
                .send_request(v::PromptRequest::new(
                    id.clone(),
                    vec![v::ContentBlock::Text(v::TextContent::new("你好"))],
                ))
                .block_task()
                .await?;
            assert_eq!(reply.stop_reason, v::StopReason::EndTurn);
            peer.send_request(v::CloseSessionRequest::new(id.clone()))
                .block_task()
                .await?;
            peer.send_request(v::ResumeSessionRequest::new(id.clone(), cwd))
                .block_task()
                .await?;
            peer.send_request(v::CloseSessionRequest::new(id.clone()))
                .block_task()
                .await?;
            peer.send_request(v::DeleteSessionRequest::new(id))
                .block_task()
                .await?;
            Ok(())
        })
        .await;
    owner.close().await?;
    result?;
    Ok(())
}
