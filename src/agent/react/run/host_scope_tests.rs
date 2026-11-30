//! Actual spawned model requests consume the captured neutral host binding.
use super::*;
use crate::agent::{Agent, AgentInvocationContext, CancellationToken, ExecutionStatusKind};
use crate::compression::{ContextProjection, PreModelContextProjector, ProjectionContext};
use crate::error::ReactError;
use crate::testing::MockLlmClient;
use echo_core::tools::{
    DelegationScope, ExternalRunContext, Tool, ToolContext, ToolParameters, ToolResult,
};
use futures::future::BoxFuture;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

const MARKER: &str = "host-scope-original-project";
tokio::task_local! { static MODEL_HOST_BINDING: String; }

struct CapturedScope {
    label: String,
    execution: String,
    entries: AtomicUsize,
    child_lifecycle: AtomicUsize,
    overlap: Option<Arc<tokio::sync::Barrier>>,
    reject: bool,
}
impl CapturedScope {
    fn new(label: &str, overlap: Option<Arc<tokio::sync::Barrier>>, reject: bool) -> Self {
        Self {
            label: label.into(),
            execution: format!("original-execution-{label}"),
            entries: AtomicUsize::new(0),
            child_lifecycle: AtomicUsize::new(0),
            overlap,
            reject,
        }
    }
}
impl DelegationScope for CapturedScope {
    fn admit<'a>(
        &'a self,
        _: &'a serde_json::Value,
        _: &'a ExternalRunContext,
    ) -> BoxFuture<'a, Result<Arc<dyn DelegationScope>>> {
        Box::pin(async move {
            self.child_lifecycle.fetch_add(1, Ordering::SeqCst);
            Err(ReactError::Other(
                "a root producer must not admit itself as a child".into(),
            ))
        })
    }
    fn started<'a>(
        &'a self,
        _: &'a ExternalRunContext,
        _: &'a serde_json::Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.child_lifecycle.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
    fn settled<'a>(
        &'a self,
        _: &'a ExternalRunContext,
        _: &'a serde_json::Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.child_lifecycle.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
    fn scope_execution<'a>(
        &'a self,
        original: &'a ExternalRunContext,
        future: BoxFuture<'a, Result<()>>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            assert_eq!(
                original.execution_id.as_deref(),
                Some(self.execution.as_str())
            );
            assert_eq!(original.turn_id.as_deref(), Some("same-root-turn"));
            assert!(
                original.subagent_lineage.is_none(),
                "root acquired invented child lineage"
            );
            let first = self.entries.fetch_add(1, Ordering::SeqCst) == 0;
            if self.reject {
                return Err(ReactError::Other("original host rejected producer".into()));
            }
            if first && let Some(overlap) = self.overlap.as_ref() {
                overlap.wait().await;
            }
            MODEL_HOST_BINDING.scope(self.label.clone(), future).await
        })
    }
}

struct CapturedProjector {
    expected: Option<String>,
    observed: Arc<Mutex<Vec<Option<String>>>>,
}
impl PreModelContextProjector for CapturedProjector {
    fn is_required(&self) -> bool {
        true
    }
    fn project<'a>(
        &'a self,
        context: &'a ProjectionContext,
    ) -> BoxFuture<'a, Result<Vec<ContextProjection>>> {
        Box::pin(async move {
            let actual = MODEL_HOST_BINDING.try_with(Clone::clone).ok();
            assert_eq!(
                actual, self.expected,
                "actual producer lost or borrowed another host binding"
            );
            self.observed
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(actual.clone());
            if actual.is_some() {
                assert_eq!(context.turn_id.as_deref(), Some("same-root-turn"));
            }
            Ok(vec![ContextProjection::replacing(
                MARKER,
                Some(Message::user(format!(
                    "original-project:{}",
                    actual.as_deref().unwrap_or("standalone")
                ))),
            )])
        })
    }
}

struct OriginalTool {
    label: String,
    effects: Arc<AtomicUsize>,
}
impl Tool for OriginalTool {
    fn name(&self) -> &str {
        "original_host_tool"
    }
    fn description(&self) -> &str {
        "Observe a bound original invocation"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{}})
    }
    fn execute_with_context<'a>(
        &'a self,
        _: ToolParameters,
        context: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        Box::pin(async move {
            assert_eq!(
                MODEL_HOST_BINDING.try_with(Clone::clone).ok().as_deref(),
                Some(self.label.as_str())
            );
            assert!(context.subagent_lineage.is_none());
            self.effects.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult::success("original physical effect"))
        })
    }
    fn risk_level(&self) -> crate::tools::ToolRiskLevel {
        crate::tools::ToolRiskLevel::ReadOnly
    }
}

fn invocation(scope: Arc<CapturedScope>) -> AgentInvocationContext {
    AgentInvocationContext {
        runtime: Some(ExternalRunContext {
            delegation_scope: Some(scope.clone()),
            conversation_id: Some("same-conversation".into()),
            turn_id: Some("same-root-turn".into()),
            message_id: Some("same-message".into()),
            execution_id: Some(scope.execution.clone()),
            ..Default::default()
        }),
        ..Default::default()
    }
}
async fn collect_original(
    agent: &ReactAgent,
    invocation: AgentInvocationContext,
) -> Result<Vec<AgentEvent>> {
    let stream = agent
        .execute_stream_message_with_invocation_context(
            Message::user("execute original work".into()),
            CancellationToken::new(),
            invocation,
        )
        .await?;
    stream.collect::<Vec<_>>().await.into_iter().collect()
}
fn assert_terminal(events: &[AgentEvent], expected: ExecutionStatusKind) {
    assert_eq!(
        events
            .iter()
            .filter(|event| event.is_execution_terminal())
            .count(),
        1,
        "{events:?}"
    );
    assert!(
        matches!(events.last(), Some(AgentEvent::ExecutionStatus(status)) if status.status==expected),
        "{events:?}"
    );
}
fn messages_text(messages: &[Message]) -> String {
    messages
        .iter()
        .filter_map(|message| message.content.as_text())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn spawned_root_requests_keep_captured_project_context_at_every_model_boundary() -> Result<()>
{
    let overlap = Arc::new(tokio::sync::Barrier::new(2));
    let first_scope = Arc::new(CapturedScope::new("first", Some(overlap.clone()), false));
    let second_scope = Arc::new(CapturedScope::new("second", Some(overlap), false));
    let first_llm = Arc::new(
        MockLlmClient::new()
            .then_tool_call("first-call", "original_host_tool", "{}")
            .with_response("first completed"),
    );
    let second_llm = Arc::new(
        MockLlmClient::new()
            .then_tool_call("second-call", "original_host_tool", "{}")
            .with_response("second completed"),
    );
    let first_effects = Arc::new(AtomicUsize::new(0));
    let second_effects = Arc::new(AtomicUsize::new(0));
    let first_projection = Arc::new(Mutex::new(Vec::new()));
    let second_projection = Arc::new(Mutex::new(Vec::new()));
    let first = crate::agent::ReactAgentBuilder::new()
        .llm_client(first_llm.clone())
        .tool(Box::new(OriginalTool {
            label: "first".into(),
            effects: first_effects.clone(),
        }))
        .auto_project_rules(false)
        .max_iterations(3)
        .build()?;
    first.set_pre_model_context_projector(Some(Arc::new(CapturedProjector {
        expected: Some("first".into()),
        observed: first_projection.clone(),
    })));
    let second = crate::agent::ReactAgentBuilder::new()
        .llm_client(second_llm.clone())
        .tool(Box::new(OriginalTool {
            label: "second".into(),
            effects: second_effects.clone(),
        }))
        .auto_project_rules(false)
        .max_iterations(3)
        .build()?;
    second.set_pre_model_context_projector(Some(Arc::new(CapturedProjector {
        expected: Some("second".into()),
        observed: second_projection.clone(),
    })));
    let (first_result, second_result) =
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                collect_original(&first, invocation(first_scope.clone())),
                collect_original(&second, invocation(second_scope.clone()))
            )
        })
        .await
        .map_err(|_| {
            ReactError::Other("overlapping original model producers did not settle".into())
        })?;
    assert_terminal(&first_result?, ExecutionStatusKind::Settled);
    assert_terminal(&second_result?, ExecutionStatusKind::Settled);
    for (scope, llm, effects, projected, foreign) in [
        (
            &first_scope,
            &first_llm,
            &first_effects,
            &first_projection,
            "second",
        ),
        (
            &second_scope,
            &second_llm,
            &second_effects,
            &second_projection,
            "first",
        ),
    ] {
        assert_eq!(
            llm.call_count(),
            2,
            "the actual tool request and final request must both execute"
        );
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        assert_eq!(
            scope.child_lifecycle.load(Ordering::SeqCst),
            0,
            "root must not register or settle as a child"
        );
        assert!(scope.entries.load(Ordering::SeqCst) >= 1);
        assert!(
            projected
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .len()
                >= 2
        );
        for request in llm.all_calls() {
            let text = messages_text(&request);
            assert!(
                text.contains(&format!("original-project:{}", scope.label)),
                "{text}"
            );
            assert!(
                !text.contains(&format!("original-project:{foreign}")),
                "{text}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn rejected_producer_scope_keeps_original_failure_without_model_or_tool_effects() -> Result<()>
{
    let scope = Arc::new(CapturedScope::new("rejected", None, true));
    let llm =
        Arc::new(MockLlmClient::new().then_tool_call("must-not-run", "original_host_tool", "{}"));
    let effects = Arc::new(AtomicUsize::new(0));
    let agent = crate::agent::ReactAgentBuilder::new()
        .llm_client(llm.clone())
        .tool(Box::new(OriginalTool {
            label: "rejected".into(),
            effects: effects.clone(),
        }))
        .auto_project_rules(false)
        .build()?;
    let events = collect_original(&agent, invocation(scope.clone())).await?;
    assert_terminal(&events, ExecutionStatusKind::Failed);
    assert!(format!("{events:?}").contains("original host rejected producer"));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::FinalAnswer(_)))
    );
    assert_eq!(llm.call_count(), 0);
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    assert_eq!(scope.entries.load(Ordering::SeqCst), 1);
    assert_eq!(scope.child_lifecycle.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn standalone_model_does_not_borrow_callers_ambient_host_scope() -> Result<()> {
    let llm = Arc::new(MockLlmClient::new().with_response("standalone completed"));
    let projected = Arc::new(Mutex::new(Vec::new()));
    let agent = crate::agent::ReactAgentBuilder::new()
        .llm_client(llm.clone())
        .auto_project_rules(false)
        .build()?;
    agent.set_pre_model_context_projector(Some(Arc::new(CapturedProjector {
        expected: None,
        observed: projected.clone(),
    })));
    let events = MODEL_HOST_BINDING
        .scope(
            "unrelated-caller".into(),
            collect_original(&agent, AgentInvocationContext::default()),
        )
        .await?;
    assert_terminal(&events, ExecutionStatusKind::Settled);
    assert_eq!(llm.call_count(), 1);
    assert_eq!(
        *projected.lock().unwrap_or_else(|error| error.into_inner()),
        vec![None]
    );
    assert!(messages_text(&llm.all_calls()[0]).contains("original-project:standalone"));
    assert!(MODEL_HOST_BINDING.try_with(Clone::clone).is_err());
    Ok(())
}
