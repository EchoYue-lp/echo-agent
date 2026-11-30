//! Host identity is consumed at the original permission boundary. Managed
//! authority comes from real SQLite projection producers, never seeded pins.

use super::{AgentPersistenceCoordinator, AgentRunSnapshot};
use crate::agent::{Agent, AgentConfig, ReactAgent};
use crate::error::{ReactError, Result};
use crate::human_loop::{
    ApprovalScope, HumanLoopProvider, HumanLoopRequest, HumanLoopResponse, PermissionService,
};
use crate::memory::{
    ConversationProjectionAuthority, ConversationProjectionLifecycle, ConversationStore,
    EnsureConversationProjectionRequest, ManagedConversationDelete, NewConversation,
    SqliteConversationStore,
};
use crate::state::SqliteRuntimeStateStore;
use crate::testing::MockLlmClient;
use crate::tools::{Tool, ToolContext, ToolExecutionScope, ToolParameters, ToolResult};
use echo_core::agent::AgentInvocationContext;
use echo_core::llm::types::Message;
use echo_core::tools::permission::{PermissionMode, ToolPermission};
use echo_state::sqlite::{DatabaseKind, SqliteDatabase};
use futures::StreamExt;
use futures::future::BoxFuture;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const TOOL: &str = "permission_identity_effect";

#[derive(Default)]
struct Decisions {
    requests: AtomicUsize,
    deny: AtomicBool,
}

impl HumanLoopProvider for Decisions {
    fn request(&self, _: HumanLoopRequest) -> BoxFuture<'_, Result<HumanLoopResponse>> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let deny = self.deny.load(Ordering::SeqCst);
        Box::pin(async move {
            Ok(if deny {
                HumanLoopResponse::Rejected {
                    reason: Some("original requested refusal".into()),
                }
            } else {
                HumanLoopResponse::ApprovedWithScope {
                    scope: ApprovalScope::SessionTool,
                }
            })
        })
    }
}

struct Effect(Arc<AtomicUsize>);

impl Tool for Effect {
    fn name(&self) -> &str {
        TOOL
    }
    fn description(&self) -> &str {
        "Count a real permission-protected tool execution"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object"})
    }
    fn permissions(&self) -> Vec<ToolPermission> {
        vec![ToolPermission::Write]
    }
    fn execute(&self, _: ToolParameters) -> BoxFuture<'_, Result<ToolResult>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(ToolResult::success("original protected effect")) })
    }
}

// Deliberately does not implement permission_scope_id: existing implementors
// must keep their original standalone policy and session cache behavior.
struct LegacyScope;

impl ToolExecutionScope for LegacyScope {
    fn scope<'a>(
        &'a self,
        _: &'a ToolContext,
        future: BoxFuture<'a, Result<ToolResult>>,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        future
    }
}

#[derive(Clone)]
enum Answer {
    Opaque(String),
    Empty,
    Error,
}

#[derive(Clone, Debug)]
struct Observation {
    conversation: Option<String>,
    call: Option<String>,
    authority: Option<ConversationProjectionAuthority>,
}

struct HostScope {
    answer: Mutex<Answer>,
    require_authority: bool,
    seen: Mutex<Vec<Observation>>,
}

impl HostScope {
    fn new(identity: &str, require_authority: bool) -> Arc<Self> {
        Arc::new(Self {
            answer: Mutex::new(Answer::Opaque(identity.into())),
            require_authority,
            seen: Mutex::new(Vec::new()),
        })
    }

    fn observations(&self) -> Vec<Observation> {
        self.seen.lock().unwrap().clone()
    }
}

impl ToolExecutionScope for HostScope {
    fn permission_scope_id(
        &self,
        context: &ToolContext,
        authority: Option<&ConversationProjectionAuthority>,
    ) -> Result<Option<String>> {
        self.seen.lock().unwrap().push(Observation {
            conversation: context.conversation_id.clone(),
            call: context.call_id.clone(),
            authority: authority.cloned(),
        });
        if self.require_authority
            && !authority.is_some_and(|value| {
                value.lifecycle == ConversationProjectionLifecycle::Live
                    && context.conversation_id.as_deref() == Some(value.conversation_id.as_str())
            })
        {
            return Err(ReactError::Other(
                "original managed producer has not pinned this session".into(),
            ));
        }
        match &*self.answer.lock().unwrap() {
            Answer::Opaque(value) => Ok(Some(value.clone())),
            Answer::Empty => Ok(Some(" \t".into())),
            Answer::Error => Err(ReactError::Other(
                "original host refused this invocation".into(),
            )),
        }
    }

    fn scope<'a>(
        &'a self,
        _: &'a ToolContext,
        future: BoxFuture<'a, Result<ToolResult>>,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        future
    }
}

fn agent(
    conversation: &str,
    service: Arc<PermissionService>,
    effects: Arc<AtomicUsize>,
) -> ReactAgent {
    let mut agent = ReactAgent::new(
        AgentConfig::new("permission-model", "original-role", "original instructions")
            .conversation_id(conversation)
            .enable_tool(true),
    );
    agent.set_permission_service(service);
    agent.add_tool(Box::new(Effect(effects)));
    agent
}

fn snapshot(agent: &ReactAgent, scope: Arc<dyn ToolExecutionScope>) -> AgentRunSnapshot {
    AgentRunSnapshot::from_agent_with_invocation(
        agent,
        &AgentInvocationContext {
            tool_execution_scope: Some(scope),
            ..Default::default()
        },
    )
}

async fn execute(snapshot: &AgentRunSnapshot, call: &str) -> Result<()> {
    snapshot
        .execute_tool_with_policy(
            call.into(),
            TOOL,
            &ToolParameters::new(),
            &serde_json::json!({}),
            None,
        )
        .await
        .map(|_| ())
        .map_err(|failure| failure.error)
}

struct Managed {
    conversations: Arc<SqliteConversationStore>,
    agent: ReactAgent,
}

fn managed(
    conversation: &str,
    service: Arc<PermissionService>,
    effects: Arc<AtomicUsize>,
) -> Result<Managed> {
    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "original-generation",
        Some("original-workspace"),
    )?;
    let conversations = Arc::new(SqliteConversationStore::from_database(database.clone())?);
    let runtime = Arc::new(SqliteRuntimeStateStore::from_database(database)?);
    let mut agent = agent(conversation, service, effects);
    agent.set_conversation_store(conversations.clone());
    agent.set_state_store(runtime);
    Ok(Managed {
        conversations,
        agent,
    })
}

async fn persist(snapshot: &AgentRunSnapshot) -> Result<()> {
    let settled = snapshot
        .save_transcript_projection(&snapshot.context, None)
        .await?;
    assert_eq!(
        settled.status,
        crate::memory::TranscriptProjectionSettlementStatus::Settled
    );
    Ok(())
}

#[tokio::test]
async fn default_scope_keeps_standalone_legacy_session_approval() -> Result<()> {
    let decisions = Arc::new(Decisions::default());
    let service = Arc::new(PermissionService::from_provider(decisions.clone()));
    let effects = Arc::new(AtomicUsize::new(0));
    let agent = agent("legacy-session", service.clone(), effects.clone());
    let snapshot = snapshot(&agent, Arc::new(LegacyScope));
    assert!(snapshot.conversation_store.is_none());
    execute(&snapshot, "first").await?;
    execute(&snapshot, "second").await?;
    assert_eq!(decisions.requests.load(Ordering::SeqCst), 1);
    assert_eq!(effects.load(Ordering::SeqCst), 2);
    assert!(service.is_approved("original-role:legacy-session", TOOL, &serde_json::json!({})));
    Ok(())
}

#[tokio::test]
async fn opaque_host_identity_drives_both_cache_and_denial_history_for_normal_and_ask() -> Result<()>
{
    let decisions = Arc::new(Decisions::default());
    decisions.deny.store(true, Ordering::SeqCst);
    let service = Arc::new(PermissionService::from_provider(decisions.clone()));
    let effects = Arc::new(AtomicUsize::new(0));
    let agent = agent("same-db-local-name", service.clone(), effects);
    let a = snapshot(&agent, HostScope::new("original-host-A", false));
    let b = snapshot(&agent, HostScope::new("original-host-B", false));
    let expected_refusal =
        format!("Permission denied for tool '{TOOL}': original requested refusal");
    for expected_requests in 1..=3 {
        let denied = a
            .check_tool_approval_with_intent(
                "explicit-a",
                TOOL,
                &serde_json::json!({}),
                None,
                Some(&[]),
                &[ToolPermission::Write],
            )
            .await;
        assert!(
            matches!(denied, Err(ReactError::Other(ref reason)) if reason == &expected_refusal)
        );
        assert_eq!(decisions.requests.load(Ordering::SeqCst), expected_requests);
    }
    let other = b
        .check_tool_approval_with_intent(
            "read-b",
            TOOL,
            &serde_json::json!({}),
            None,
            None,
            &[ToolPermission::Read],
        )
        .await?
        .unwrap();
    assert!(other.decision.is_allowed());
    assert_eq!(decisions.requests.load(Ordering::SeqCst), 3);
    let original = a
        .check_tool_approval_with_intent(
            "read-a",
            TOOL,
            &serde_json::json!({}),
            None,
            None,
            &[ToolPermission::Read],
        )
        .await;
    assert!(matches!(original, Err(ReactError::Other(ref reason)) if reason == &expected_refusal));
    assert_eq!(decisions.requests.load(Ordering::SeqCst), 4);

    decisions.deny.store(false, Ordering::SeqCst);
    let grant = a
        .check_tool_approval_with_intent(
            "grant-a",
            TOOL,
            &serde_json::json!({}),
            None,
            Some(&[]),
            &[ToolPermission::Write],
        )
        .await?
        .unwrap();
    assert!(grant.decision.is_allowed());
    let cached = a
        .clone()
        .check_tool_approval_with_receipt("next-run-a", TOOL, &serde_json::json!({}), None)
        .await?
        .unwrap();
    assert!(cached.decision.is_allowed());
    assert_eq!(decisions.requests.load(Ordering::SeqCst), 5);
    let other = b
        .check_tool_approval_with_receipt("write-b", TOOL, &serde_json::json!({}), None)
        .await?
        .unwrap();
    assert!(other.decision.is_allowed());
    assert_eq!(decisions.requests.load(Ordering::SeqCst), 6);
    assert!(service.is_approved(
        r#"["original-role","original-host-A"]"#,
        TOOL,
        &serde_json::json!({})
    ));
    assert!(service.is_approved(
        r#"["original-role","original-host-B"]"#,
        TOOL,
        &serde_json::json!({})
    ));
    assert!(!service.is_approved(
        "original-role:same-db-local-name",
        TOOL,
        &serde_json::json!({})
    ));
    Ok(())
}

#[tokio::test]
async fn invalid_host_identity_precedes_cached_grants_handler_and_effects() -> Result<()> {
    let decisions = Arc::new(Decisions::default());
    let service = Arc::new(PermissionService::from_provider(decisions.clone()));
    let effects = Arc::new(AtomicUsize::new(0));
    let agent = agent("original-session", service, effects.clone());
    let scope = HostScope::new("original-host", false);
    let snapshot = snapshot(&agent, scope.clone());
    execute(&snapshot, "grant-first").await?;
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(decisions.requests.load(Ordering::SeqCst), 1);
    for answer in [Answer::Empty, Answer::Error] {
        *scope.answer.lock().unwrap() = answer;
        assert!(execute(&snapshot, "forbidden-effect").await.is_err());
        assert!(
            snapshot
                .check_tool_approval_with_intent(
                    "forbidden-ask",
                    TOOL,
                    &serde_json::json!({}),
                    None,
                    Some(&[]),
                    &[ToolPermission::Write]
                )
                .await
                .is_err()
        );
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        assert_eq!(decisions.requests.load(Ordering::SeqCst), 1);
    }
    let observed = scope.observations();
    assert!(
        observed
            .iter()
            .all(|value| value.conversation.as_deref() == Some("original-session"))
    );
    assert_eq!(observed[0].call.as_deref(), Some("grant-first"));
    Ok(())
}

#[tokio::test]
async fn real_managed_producer_pin_is_clone_shared_and_ignores_revision_changes() -> Result<()> {
    let decisions = Arc::new(Decisions::default());
    let service = Arc::new(PermissionService::from_provider(decisions));
    let managed = managed("original-session", service, Arc::new(AtomicUsize::new(0)))?;
    let scope = HostScope::new("managed-original", true);
    let original = snapshot(&managed.agent, scope.clone());
    let cloned_before_producer = original.clone();
    assert!(
        managed
            .conversations
            .get_projection_authority("original-session")
            .await?
            .is_none()
    );
    assert!(
        cloned_before_producer
            .check_tool_approval_with_receipt("before-save", TOOL, &serde_json::json!({}), None)
            .await
            .is_err()
    );
    original
        .context
        .lock()
        .await
        .push(Message::user("first original input".into()));
    persist(&original).await?;
    let first = managed
        .conversations
        .get_projection_authority("original-session")
        .await?
        .unwrap();
    execute(&cloned_before_producer, "after-save").await?;
    let producer_pin = scope
        .observations()
        .last()
        .unwrap()
        .authority
        .clone()
        .unwrap();
    original
        .context
        .lock()
        .await
        .push(Message::user("same session next input".into()));
    persist(&original).await?;
    let later = managed
        .conversations
        .get_projection_authority("original-session")
        .await?
        .unwrap();
    assert_eq!(later.epoch, first.epoch);
    assert_ne!(later.revision, first.revision);
    execute(&original.clone(), "after-revision").await?;
    let observed = scope.observations();
    assert!(observed[0].authority.is_none());
    for value in &observed[1..] {
        let pinned = value.authority.as_ref().unwrap();
        assert_eq!(pinned.conversation_id, first.conversation_id);
        assert_eq!(pinned.epoch, first.epoch);
        assert_eq!(pinned.revision, producer_pin.revision);
        assert_eq!(pinned.lifecycle, ConversationProjectionLifecycle::Live);
    }
    let new_snapshot = snapshot(&managed.agent, scope.clone());
    assert!(
        new_snapshot
            .check_tool_approval_with_receipt(
                "new-snapshot-before-save",
                TOOL,
                &serde_json::json!({}),
                None
            )
            .await
            .is_err()
    );
    persist(&new_snapshot).await?;
    execute(&new_snapshot, "new-snapshot-after-save").await?;
    Ok(())
}

#[tokio::test]
async fn old_execution_refuses_changed_conversation_epoch_and_deleted_authority() -> Result<()> {
    let service = Arc::new(PermissionService::from_provider(Arc::new(
        Decisions::default(),
    )));
    let managed = managed("original-session", service, Arc::new(AtomicUsize::new(0)))?;
    let original = AgentRunSnapshot::from_agent(&managed.agent);
    let cloned = original.clone();
    persist(&original).await?;
    let first = managed
        .conversations
        .get_projection_authority("original-session")
        .await?
        .unwrap();
    let other = managed
        .conversations
        .ensure_projection_epoch(EnsureConversationProjectionRequest {
            conversation: NewConversation {
                conversation_id: "another-session".into(),
                user_id: "default".into(),
                agent_type: None,
                title: None,
            },
            expected_tombstone_epoch: None,
        })
        .await?
        .authority;
    assert!(
        cloned
            .pin_permission_conversation_authority(&other)
            .is_err()
    );
    managed
        .conversations
        .delete_managed_conversation(ManagedConversationDelete::prepare(
            "original-session",
            first.epoch,
        )?)
        .await?;
    let deleted = managed
        .conversations
        .get_projection_authority("original-session")
        .await?
        .unwrap();
    assert_eq!(deleted.lifecycle, ConversationProjectionLifecycle::Deleted);
    assert!(
        original
            .pin_permission_conversation_authority(&deleted)
            .is_err()
    );
    let recreated = managed
        .conversations
        .ensure_projection_epoch(EnsureConversationProjectionRequest {
            conversation: NewConversation {
                conversation_id: "original-session".into(),
                user_id: "default".into(),
                agent_type: None,
                title: None,
            },
            expected_tombstone_epoch: Some(deleted.epoch),
        })
        .await?
        .authority;
    assert_ne!(recreated.epoch, first.epoch);
    assert!(
        AgentPersistenceCoordinator::new(&cloned)?
            .ensure_epoch(managed.conversations.as_ref(), "original-session")
            .await
            .is_err()
    );
    let new_snapshot = AgentRunSnapshot::from_agent(&managed.agent);
    let current = AgentPersistenceCoordinator::new(&new_snapshot)?
        .ensure_epoch(managed.conversations.as_ref(), "original-session")
        .await?;
    assert_eq!(current.authority.epoch, recreated.epoch);
    Ok(())
}

#[tokio::test]
async fn actual_root_stream_pins_its_producer_authority_before_first_tool() -> Result<()> {
    let decisions = Arc::new(Decisions::default());
    let service = Arc::new(
        PermissionService::from_provider(decisions.clone()).with_mode(PermissionMode::Default),
    );
    let effects = Arc::new(AtomicUsize::new(0));
    let mut managed = managed("first-root-session", service, effects.clone())?;
    let model = Arc::new(
        MockLlmClient::new()
            .then_tool_call("original-tool-call", TOOL, "{}")
            .with_response("original work complete"),
    );
    managed.agent.set_llm_client(model.clone());
    let scope = HostScope::new("actual-root-host", true);
    assert!(
        managed
            .conversations
            .get_projection_authority("first-root-session")
            .await?
            .is_none()
    );
    let mut stream = managed
        .agent
        .chat_stream_message_with_invocation_context(
            Message::user("perform the original protected work".into()),
            crate::agent::CancellationToken::new(),
            AgentInvocationContext {
                tool_execution_scope: Some(scope.clone()),
                ..Default::default()
            },
        )
        .await?;
    let mut settled = false;
    while let Some(event) = stream.next().await {
        if let crate::agent::AgentEvent::ExecutionStatus(status) = event? {
            settled |= status.status == echo_core::agent::ExecutionStatusKind::Settled;
        }
    }
    assert!(settled);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(decisions.requests.load(Ordering::SeqCst), 1);
    assert_eq!(model.call_count(), 2);
    let observed = scope.observations();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].call.as_deref(), Some("original-tool-call"));
    let pinned = observed[0].authority.as_ref().unwrap();
    assert_eq!(pinned.conversation_id, "first-root-session");
    assert_eq!(pinned.lifecycle, ConversationProjectionLifecycle::Live);
    let current = managed
        .conversations
        .get_projection_authority("first-root-session")
        .await?
        .unwrap();
    assert_eq!(pinned.epoch, current.epoch);
    Ok(())
}
