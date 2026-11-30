use super::AgentRunSnapshot;
use crate::agent::{AgentConfig, ReactAgent};
use crate::error::{ReactError, Result};
use crate::human_loop::{
    ApprovalScope, HumanLoopKind, HumanLoopProvider, HumanLoopRequest, HumanLoopResponse,
    PermissionService, with_invocation_provider,
};
use crate::tools::builtin::human_in_loop::HumanInLoop;
use crate::tools::{Tool, ToolManager, ToolParameters, ToolResult};
use echo_core::tools::permission::{PermissionMode, ToolPermission};
use futures::future::BoxFuture;
use std::sync::{Arc, Mutex, Weak};

type Requests = Arc<Mutex<Vec<(&'static str, HumanLoopRequest)>>>;

struct RecordingProvider {
    name: &'static str,
    requests: Requests,
    owner: Option<Weak<()>>,
}

impl HumanLoopProvider for RecordingProvider {
    fn request(&self, request: HumanLoopRequest) -> BoxFuture<'_, Result<HumanLoopResponse>> {
        Box::pin(async move {
            if self
                .owner
                .as_ref()
                .is_some_and(|owner| owner.upgrade().is_none())
            {
                return Err(ReactError::Other(
                    "original interaction owner retired".into(),
                ));
            }
            let input = matches!(request.kind, HumanLoopKind::Input);
            self.requests
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((self.name, request));
            tokio::task::yield_now().await;
            Ok(if input {
                HumanLoopResponse::Text(self.name.into())
            } else {
                HumanLoopResponse::ApprovedWithScope {
                    scope: ApprovalScope::SessionTool,
                }
            })
        })
    }
}

struct ApprovalTool;

impl Tool for ApprovalTool {
    fn name(&self) -> &str {
        "invocation_approval_probe"
    }
    fn description(&self) -> &str {
        "requires the invocation's write approval"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object"})
    }
    fn permissions(&self) -> Vec<ToolPermission> {
        vec![ToolPermission::Write]
    }
    fn execute(&self, _: ToolParameters) -> BoxFuture<'_, Result<ToolResult>> {
        Box::pin(async { Ok(ToolResult::success("approved effect")) })
    }
}

fn provider(name: &'static str, requests: &Requests) -> Arc<dyn HumanLoopProvider> {
    Arc::new(RecordingProvider {
        name,
        requests: requests.clone(),
        owner: None,
    })
}

fn shared_agent(
    name: &str,
    manager: &Arc<ToolManager>,
    service: &Arc<PermissionService>,
) -> ReactAgent {
    let mut agent = ReactAgent::new(
        AgentConfig::new("scope-test-model", name, "scope test").conversation_id(name),
    );
    agent.set_tool_manager(manager.clone());
    agent.set_permission_service(service.clone());
    agent
}

async fn ask(snapshot: &AgentRunSnapshot) -> Result<String> {
    let input = serde_json::json!({"reasoning":"original request", "approval_type":"LLM"});
    let params: ToolParameters = serde_json::from_value(input.clone())
        .map_err(|error| ReactError::Other(error.to_string()))?;
    snapshot
        .execute_tool_with_policy("input-call".into(), "human_in_loop", &params, &input, None)
        .await
        .map(|success| success.result.output)
        .map_err(|failure| failure.error)
}

async fn exercise(snapshot: AgentRunSnapshot, request_id: &'static str) -> Result<String> {
    let answer = ask(&snapshot).await?;
    let input = serde_json::json!({"path":"scope-test.txt"});
    let params: ToolParameters = serde_json::from_value(input.clone())
        .map_err(|error| ReactError::Other(error.to_string()))?;
    for call_id in [request_id, "cached-call"] {
        snapshot
            .execute_tool_with_policy(
                call_id.into(),
                "invocation_approval_probe",
                &params,
                &input,
                None,
            )
            .await
            .map_err(|failure| failure.error)?;
    }
    Ok(answer)
}

#[tokio::test]
async fn shared_tool_and_permission_owners_keep_interleaved_snapshot_providers() -> Result<()> {
    let requests: Requests = Arc::new(Mutex::new(Vec::new()));
    let manager = Arc::new(ToolManager::new());
    manager.register(Box::new(HumanInLoop::new(provider("fallback", &requests))));
    manager.register(Box::new(ApprovalTool));
    let service = Arc::new(
        PermissionService::from_provider(provider("fallback", &requests))
            .with_mode(PermissionMode::StrictConfirm),
    );
    let mut a = shared_agent("conversation-a", &manager, &service);
    a.set_human_loop_provider_preserving_approvals(provider("a", &requests));
    let snapshot_a = AgentRunSnapshot::from_agent(&a);
    let b_owner = Arc::new(());
    let mut b = shared_agent("conversation-b", &manager, &service);
    b.set_human_loop_provider_preserving_approvals(Arc::new(RecordingProvider {
        name: "b",
        requests: requests.clone(),
        owner: Some(Arc::downgrade(&b_owner)),
    }));
    let snapshot_b = AgentRunSnapshot::from_agent(&b);
    assert!(Arc::ptr_eq(a.tool_manager(), b.tool_manager()));
    assert!(Arc::ptr_eq(
        snapshot_a
            .permission_service
            .as_ref()
            .ok_or_else(|| ReactError::Other("missing a service".into()))?,
        snapshot_b
            .permission_service
            .as_ref()
            .ok_or_else(|| ReactError::Other("missing b service".into()))?,
    ));
    let (a_result, b_result) = tokio::join!(
        tokio::spawn(exercise(snapshot_a.clone(), "permission-a")),
        tokio::spawn(exercise(snapshot_b, "permission-b")),
    );
    assert!(
        a_result
            .map_err(|error| ReactError::Other(error.to_string()))??
            .ends_with(": a")
    );
    assert!(
        b_result
            .map_err(|error| ReactError::Other(error.to_string()))??
            .ends_with(": b")
    );
    drop(b);
    drop(b_owner);
    assert!(ask(&snapshot_a).await?.ends_with(": a"));
    assert_eq!(service.current_mode(), PermissionMode::StrictConfirm);
    let captured = requests.lock().unwrap_or_else(|error| error.into_inner());
    assert_eq!(captured.iter().filter(|(name, _)| *name == "a").count(), 3);
    assert_eq!(captured.iter().filter(|(name, _)| *name == "b").count(), 2);
    for (name, request) in captured
        .iter()
        .filter(|(_, request)| matches!(request.kind, HumanLoopKind::Approval))
    {
        assert_eq!(
            request.request_id.as_deref(),
            Some(if *name == "a" {
                "permission-a"
            } else {
                "permission-b"
            })
        );
        assert_eq!(
            request.session_id.as_deref(),
            Some(if *name == "a" {
                "conversation-a"
            } else {
                "conversation-b"
            })
        );
    }
    Ok(())
}

#[tokio::test]
async fn no_explicit_provider_preserves_custom_service_and_tool_fallbacks() -> Result<()> {
    let requests: Requests = Arc::new(Mutex::new(Vec::new()));
    let manager = Arc::new(ToolManager::new());
    manager.register(Box::new(HumanInLoop::new(provider(
        "tool-fallback",
        &requests,
    ))));
    manager.register(Box::new(ApprovalTool));
    let service = Arc::new(
        PermissionService::from_provider(provider("service-fallback", &requests))
            .with_mode(PermissionMode::StrictConfirm),
    );
    let agent = shared_agent("embedding", &manager, &service);
    let snapshot = AgentRunSnapshot::from_agent(&agent);
    let unrelated = provider("unrelated", &requests);
    let answer =
        with_invocation_provider(unrelated, exercise(snapshot, "embedding-request")).await?;
    assert!(answer.ends_with(": tool-fallback"));
    let captured = requests.lock().unwrap_or_else(|error| error.into_inner());
    assert_eq!(
        captured.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        vec!["tool-fallback", "service-fallback"]
    );
    Ok(())
}

#[tokio::test]
async fn child_snapshot_carries_inherited_provider_across_spawn_and_explicit_child_wins()
-> Result<()> {
    let requests: Requests = Arc::new(Mutex::new(Vec::new()));
    let manager = Arc::new(ToolManager::new());
    manager.register(Box::new(HumanInLoop::new(provider("fallback", &requests))));
    let service = Arc::new(PermissionService::new());
    let mut child = shared_agent("child", &manager, &service);
    let inherited = with_invocation_provider(provider("parent", &requests), async {
        AgentRunSnapshot::from_agent(&child)
    })
    .await;
    child.set_human_loop_provider_preserving_approvals(provider("child", &requests));
    let explicit = with_invocation_provider(provider("parent", &requests), async {
        AgentRunSnapshot::from_agent(&child)
    })
    .await;
    let inherited_answer = tokio::spawn(async move { ask(&inherited).await })
        .await
        .map_err(|error| ReactError::Other(error.to_string()))??;
    let explicit_answer = tokio::spawn(async move { ask(&explicit).await })
        .await
        .map_err(|error| ReactError::Other(error.to_string()))??;
    assert!(inherited_answer.ends_with(": parent"));
    assert!(explicit_answer.ends_with(": child"));
    Ok(())
}

#[tokio::test]
async fn started_permission_request_retains_original_provider_during_transport_swap() -> Result<()>
{
    struct HeldProvider {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    impl HumanLoopProvider for HeldProvider {
        fn request(&self, request: HumanLoopRequest) -> BoxFuture<'_, Result<HumanLoopResponse>> {
            Box::pin(async move {
                assert_eq!(request.request_id.as_deref(), Some("held-a"));
                assert_eq!(request.session_id.as_deref(), Some("held-conversation-a"));
                self.started.notify_one();
                self.release.notified().await;
                Ok(HumanLoopResponse::Approved)
            })
        }
    }
    let requests: Requests = Arc::new(Mutex::new(Vec::new()));
    let manager = Arc::new(ToolManager::new());
    manager.register(Box::new(HumanInLoop::new(provider("fallback", &requests))));
    manager.register(Box::new(ApprovalTool));
    let service = Arc::new(
        PermissionService::from_provider(provider("fallback", &requests))
            .with_mode(PermissionMode::StrictConfirm),
    );
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut a = shared_agent("held-conversation-a", &manager, &service);
    a.set_human_loop_provider_preserving_approvals(Arc::new(HeldProvider {
        started: started.clone(),
        release: release.clone(),
    }));
    let snapshot_a = AgentRunSnapshot::from_agent(&a);
    let a_waiter = tokio::spawn(async move {
        snapshot_a
            .check_tool_approval(
                "held-a",
                "invocation_approval_probe",
                &serde_json::json!({}),
                None,
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .map_err(|_| ReactError::Other("original permission request did not start".into()))?;
    let mut b = shared_agent("held-conversation-b", &manager, &service);
    b.set_human_loop_provider_preserving_approvals(provider("b", &requests));
    assert!(
        ask(&AgentRunSnapshot::from_agent(&b))
            .await?
            .ends_with(": b")
    );
    release.notify_one();
    a_waiter
        .await
        .map_err(|error| ReactError::Other(error.to_string()))??;
    assert_eq!(
        requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len(),
        1
    );
    Ok(())
}
