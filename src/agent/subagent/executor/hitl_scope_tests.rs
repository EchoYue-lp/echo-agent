use super::*;
use crate::agent::ReactAgentBuilder;
use crate::agent::subagent::SubagentDefinition;
use crate::human_loop::{
    HumanLoopProvider, HumanLoopRequest, HumanLoopResponse, with_invocation_provider,
};
use crate::testing::{MockAgent, MockLlmClient};
use futures::future::BoxFuture;

struct InteractionProvider {
    name: &'static str,
    calls: Arc<Mutex<Vec<&'static str>>>,
    reject: bool,
}

impl HumanLoopProvider for InteractionProvider {
    fn request(&self, _: HumanLoopRequest) -> BoxFuture<'_, Result<HumanLoopResponse>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(self.name);
            tokio::task::yield_now().await;
            Ok(if self.reject {
                HumanLoopResponse::Rejected {
                    reason: Some("unattended".into()),
                }
            } else {
                HumanLoopResponse::Text(self.name.into())
            })
        })
    }
}

fn request(mode: ExecutionMode) -> DispatchRequest {
    DispatchRequest {
        agent_name: "interaction-child".into(),
        task: "Ask for the missing input, then finish".into(),
        mode_override: Some(mode),
        cancel: CancellationToken::new(),
        parent_agent: "interaction-parent".into(),
        parent_context: None,
        delegation_policy: DispatchRequest::policy_from_depth(0),
        runtime_context: None,
        message: None,
        prompt_payload: None,
        prompt_context: None,
        constraints: Vec::new(),
        background: false,
    }
}

async fn assert_child_provider(
    mode: ExecutionMode,
    background: bool,
    explicit_child: bool,
    controlled_attempt: bool,
) -> Result<()> {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let parent: Arc<dyn HumanLoopProvider> = Arc::new(InteractionProvider {
        name: "parent",
        calls: calls.clone(),
        reject: false,
    });
    let fallback: Arc<dyn HumanLoopProvider> = Arc::new(InteractionProvider {
        name: "fallback",
        calls: calls.clone(),
        reject: false,
    });
    let mut child = ReactAgentBuilder::new()
        .llm_client(Arc::new(
            MockLlmClient::new()
                .then_tool_call(
                    "child-question",
                    "human_in_loop",
                    r#"{"reasoning":"missing input","approval_type":"LLM"}"#,
                )
                .with_response("done"),
        ))
        .name("interaction-child")
        .system_prompt("Use the requested tool, then finish.")
        .build()?;
    let _ = child.tool_manager().replace(Box::new(
        crate::tools::builtin::human_in_loop::HumanInLoop::new(fallback),
    ));
    if explicit_child {
        child.set_human_loop_provider_preserving_approvals(Arc::new(InteractionProvider {
            name: "unattended-child",
            calls: calls.clone(),
            reject: true,
        }));
    }
    let registry = Arc::new(SubagentRegistry::new());
    let mut definition = SubagentDefinition::new("interaction-child", "interaction scope probe");
    definition.execution_mode = if mode == ExecutionMode::Team {
        ExecutionMode::Sync
    } else {
        mode.clone()
    };
    registry.register(definition, Box::new(child)).await;
    if mode == ExecutionMode::Team {
        let mut definition = SubagentDefinition::new("interaction-team", "interaction team probe");
        definition.execution_mode = ExecutionMode::Team;
        definition.team = Some(crate::agent::subagent::TeamSpec {
            strategy: crate::agent::subagent::TeamStrategy::Pipeline(vec![
                "interaction-child".into(),
            ]),
            manager: String::new(),
            subagents: Vec::new(),
            config: crate::agent::subagent::TeamConfig::default(),
        });
        registry
            .register(definition, Box::new(MockAgent::new("interaction-team")))
            .await;
    }
    let executor = SubagentExecutor::new(registry, SubagentExecutorConfig::default());
    let dispatched = with_invocation_provider(parent, async {
        let mut request = request(mode.clone());
        if mode == ExecutionMode::Team {
            request.agent_name = "interaction-team".into();
        }
        if controlled_attempt {
            let identity = SubagentAttemptIdentity::for_run(
                "interaction-run",
                "interaction-task",
                "interaction-execution",
                7,
            )
            .map_err(|error| ReactError::Other(error.to_string()))?;
            let handle = executor
                .dispatch_background_attempt(request, identity)
                .await?;
            assert_eq!(handle.execution_id, "interaction-execution");
            let result = handle.join().await?;
            assert!(matches!(
                executor
                    .send_message_tracked("interaction-execution", 7, "late")
                    .await,
                Err(SubagentControlError::AttemptSettled { .. })
            ));
            Ok(result)
        } else if background {
            executor.dispatch_background(request).await?.join().await
        } else {
            executor.dispatch(request).await
        }
    });
    let result = tokio::time::timeout(Duration::from_secs(5), dispatched)
        .await
        .map_err(|_| ReactError::Other("interaction child did not finish".into()))??;
    assert_eq!(result.outcome.status, SubagentStatus::Completed);
    assert_eq!(
        *calls.lock().unwrap_or_else(|error| error.into_inner()),
        vec![if explicit_child {
            "unattended-child"
        } else {
            "parent"
        }],
    );
    Ok(())
}

#[tokio::test]
async fn real_subagent_dispatch_keeps_provider_through_owned_fork_teammate_and_background_spawns()
-> Result<()> {
    for (mode, background) in [
        (ExecutionMode::Sync, false),
        (ExecutionMode::Fork, false),
        (ExecutionMode::Teammate, false),
        (ExecutionMode::Sync, true),
    ] {
        assert_child_provider(mode, background, false, false).await?;
    }
    Ok(())
}

#[tokio::test]
async fn real_subagent_explicit_unattended_provider_precedes_inherited_transport() -> Result<()> {
    assert_child_provider(ExecutionMode::Fork, true, true, false).await
}

#[tokio::test]
async fn real_team_member_dispatch_restores_provider_in_runtime_task() -> Result<()> {
    assert_child_provider(ExecutionMode::Team, false, false, false).await
}

#[tokio::test]
async fn real_controlled_background_attempt_preserves_provider_and_exact_identity() -> Result<()> {
    assert_child_provider(ExecutionMode::Fork, true, false, true).await
}
