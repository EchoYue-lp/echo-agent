//! Deterministic checks at the actual dispatch/factory boundary, without a model service.

use super::{
    AgentFactory, DispatchRequest, ExecutionMode, FnAgentFactory, SubagentBuilder,
    SubagentDefinition, SubagentExecutor, SubagentExecutorConfig, SubagentHookContext,
    SubagentHookRegistry, SubagentHooks, SubagentRegistration, SubagentRegistrationAdmission,
    SubagentRegistry, SubagentResult, SubagentRetryDecision, SubagentStatus, TeamConfig, TeamSpec,
    TeamStrategy,
};
use crate::error::{ReactError, Result};
use crate::testing::MockAgent;
use echo_core::agent::{Agent, CancellationToken};
use echo_core::tools::{ExternalRunContext, InvocationResourceGuard};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;

fn failed(message: impl Into<String>) -> ReactError {
    ReactError::Other(message.into())
}

fn request(mode: ExecutionMode) -> DispatchRequest {
    DispatchRequest {
        agent_name: "role".to_string(),
        task: "observe the selected executable".to_string(),
        mode_override: Some(mode),
        cancel: CancellationToken::new(),
        parent_agent: "parent".to_string(),
        parent_context: None,
        delegation_policy: DispatchRequest::policy_from_depth(0),
        runtime_context: Some(ExternalRunContext {
            run_id: Some("bound-run".to_string()),
            resource_guards: vec![InvocationResourceGuard::new_identified((), "actual-lease")],
            ..ExternalRunContext::default()
        }),
        message: None,
        prompt_payload: None,
        prompt_context: None,
        constraints: Vec::new(),
        background: false,
    }
}

fn counting_factory(count: Arc<AtomicUsize>, response: &'static str) -> Arc<dyn AgentFactory> {
    Arc::new(FnAgentFactory::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            Ok(Box::new(MockAgent::new("role").with_response(response)) as Box<dyn Agent>)
        })
    }))
}

async fn acquire(signal: &Semaphore) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(3), signal.acquire())
        .await
        .map_err(|error| failed(error.to_string()))?
        .map_err(|error| failed(error.to_string()))?
        .forget();
    Ok(())
}

struct HeldAdmission {
    reached: Semaphore,
    resume: Semaphore,
    descriptions: Mutex<Vec<String>>,
}

impl HeldAdmission {
    fn new() -> Self {
        Self {
            reached: Semaphore::new(0),
            resume: Semaphore::new(0),
            descriptions: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl SubagentRegistrationAdmission for HeldAdmission {
    async fn admit(
        &self,
        registration: &SubagentRegistration,
        request: &DispatchRequest,
    ) -> Result<()> {
        let runtime = request
            .runtime_context
            .as_ref()
            .ok_or_else(|| failed("missing runtime"))?;
        if runtime.run_id.as_deref() != Some("bound-run")
            || !runtime
                .resource_guards
                .iter()
                .any(|guard| guard.matches_identity(&"actual-lease"))
        {
            return Err(failed(
                "policy lost actual invocation identity/resource guard",
            ));
        }
        self.descriptions
            .lock()
            .map_err(|error| failed(error.to_string()))?
            .push(registration.definition().description.clone());
        self.reached.add_permits(1);
        acquire(&self.resume).await
    }
}

#[derive(Clone, Copy)]
enum Entry {
    Normal,
    Background,
    TeammateHandle,
}

async fn execute(
    executor: &SubagentExecutor,
    request: DispatchRequest,
    entry: Entry,
) -> Result<SubagentResult> {
    match entry {
        Entry::Normal => executor.dispatch(request).await,
        Entry::Background => executor.dispatch_background(request).await?.join().await,
        Entry::TeammateHandle => executor.dispatch_teammate(request).await?.join().await,
    }
}

#[tokio::test]
async fn policy_wait_keeps_definition_factory_and_record_together_across_replace_or_remove()
-> Result<()> {
    for entry in [Entry::Normal, Entry::Background, Entry::TeammateHandle] {
        for mode in [
            ExecutionMode::Sync,
            ExecutionMode::Fork,
            ExecutionMode::Teammate,
        ] {
            for replace in [false, true] {
                let registry = Arc::new(SubagentRegistry::new());
                let old_count = Arc::new(AtomicUsize::new(0));
                let new_count = Arc::new(AtomicUsize::new(0));
                registry
                    .register_factory(
                        SubagentDefinition::new("role", "original definition"),
                        counting_factory(old_count.clone(), "original executable"),
                    )
                    .await;
                let selected = registry
                    .resolve_registration("role")
                    .await
                    .ok_or_else(|| failed("missing original record"))?;
                let policy = Arc::new(HeldAdmission::new());
                registry
                    .set_registration_admission(Some(policy.clone()))
                    .await;
                let executor = Arc::new(SubagentExecutor::new(
                    registry.clone(),
                    SubagentExecutorConfig::default(),
                ));
                let running = tokio::spawn({
                    let executor = executor.clone();
                    let mode = mode.clone();
                    async move { execute(&executor, request(mode), entry).await }
                });
                acquire(&policy.reached).await?;
                assert_eq!(
                    old_count.load(Ordering::SeqCst),
                    0,
                    "factory ran before policy"
                );
                // Finishing this mutation while the callback is blocked also
                // proves that dispatch holds no global registry lock over await.
                tokio::time::timeout(Duration::from_secs(3), async {
                    registry.remove("role").await;
                    if replace {
                        registry
                            .register_factory(
                                SubagentDefinition::new("role", "replacement definition"),
                                counting_factory(new_count.clone(), "replacement executable"),
                            )
                            .await;
                    }
                })
                .await
                .map_err(|error| failed(error.to_string()))?;
                if let Some(current) = registry.resolve_registration("role").await {
                    assert!(!selected.is_same_registration(&current));
                }
                policy.resume.add_permits(1);
                let result = running.await.map_err(|error| failed(error.to_string()))??;
                assert_eq!(result.output, "original executable");
                assert_eq!(old_count.load(Ordering::SeqCst), 1);
                assert_eq!(new_count.load(Ordering::SeqCst), 0);
                assert_eq!(
                    *policy
                        .descriptions
                        .lock()
                        .map_err(|error| failed(error.to_string()))?,
                    vec!["original definition"]
                );
                if replace {
                    // A fresh old result must not become the new lazy cache.
                    assert!(
                        !registry
                            .get("role")
                            .await
                            .ok_or_else(|| failed("missing replacement"))?
                            .has_instance
                    );
                    let _ = registry
                        .get_agent("role")
                        .await
                        .ok_or_else(|| failed("replacement cache failed"))?;
                    assert_eq!(new_count.load(Ordering::SeqCst), 1);
                } else {
                    assert!(!registry.contains("role").await);
                }
            }
        }
    }
    Ok(())
}

struct RejectAdmission(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl SubagentRegistrationAdmission for RejectAdmission {
    async fn admit(&self, registration: &SubagentRegistration, _: &DispatchRequest) -> Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(failed(format!(
            "host refused actual {}",
            registration.definition().description
        )))
    }
}

#[tokio::test]
async fn refusal_is_returned_before_lazy_fresh_or_background_factory_side_effects() -> Result<()> {
    for entry in [Entry::Normal, Entry::Background, Entry::TeammateHandle] {
        for mode in [
            ExecutionMode::Sync,
            ExecutionMode::Fork,
            ExecutionMode::Teammate,
        ] {
            let registry = Arc::new(SubagentRegistry::new());
            let count = Arc::new(AtomicUsize::new(0));
            let admitted = Arc::new(AtomicUsize::new(0));
            registry
                .register_factory(
                    SubagentDefinition::new("role", "blocked record"),
                    counting_factory(count.clone(), "must not run"),
                )
                .await;
            registry
                .set_registration_admission(Some(Arc::new(RejectAdmission(admitted.clone()))))
                .await;
            let executor =
                SubagentExecutor::new(registry.clone(), SubagentExecutorConfig::default());
            let error = execute(&executor, request(mode), entry)
                .await
                .err()
                .ok_or_else(|| failed("refused dispatch succeeded"))?;
            assert!(
                error
                    .to_string()
                    .contains("host refused actual blocked record")
            );
            assert_eq!(admitted.load(Ordering::SeqCst), 1);
            assert_eq!(count.load(Ordering::SeqCst), 0);
            assert!(
                !registry
                    .get("role")
                    .await
                    .ok_or_else(|| failed("lost blocked record"))?
                    .has_instance
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn registered_entry_rejects_foreign_registry_even_with_same_name_and_revision() -> Result<()>
{
    let first = SubagentRegistry::new();
    let second = Arc::new(SubagentRegistry::new());
    let count = Arc::new(AtomicUsize::new(0));
    first
        .register_factory(
            SubagentDefinition::new("role", "foreign"),
            counting_factory(count.clone(), "must not run"),
        )
        .await;
    second
        .register(
            SubagentDefinition::new("role", "local"),
            Box::new(MockAgent::new("role")),
        )
        .await;
    let selected = first
        .resolve_registration("role")
        .await
        .ok_or_else(|| failed("missing foreign"))?;
    let local = second
        .resolve_registration("role")
        .await
        .ok_or_else(|| failed("missing local"))?;
    assert_eq!(selected.revision(), local.revision());
    assert!(!selected.is_same_registration(&local));
    let executor = SubagentExecutor::new(second, SubagentExecutorConfig::default());
    for background in [false, true] {
        let error = if background {
            executor
                .dispatch_background_registered(request(ExecutionMode::Sync), selected.clone())
                .await
                .err()
        } else {
            executor
                .dispatch_registered(request(ExecutionMode::Sync), selected.clone())
                .await
                .err()
        }
        .ok_or_else(|| failed("foreign record was accepted"))?;
        assert!(error.to_string().contains("registration does not belong"));
    }
    assert_eq!(count.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn cancellation_during_policy_wait_never_constructs_the_selected_agent() -> Result<()> {
    for entry in [Entry::Normal, Entry::Background, Entry::TeammateHandle] {
        let registry = Arc::new(SubagentRegistry::new());
        let count = Arc::new(AtomicUsize::new(0));
        registry
            .register_factory(
                SubagentDefinition::new("role", "original"),
                counting_factory(count.clone(), "must not run"),
            )
            .await;
        let policy = Arc::new(HeldAdmission::new());
        registry
            .set_registration_admission(Some(policy.clone()))
            .await;
        let executor = Arc::new(SubagentExecutor::new(
            registry,
            SubagentExecutorConfig::default(),
        ));
        let req = request(ExecutionMode::Sync);
        let cancel = req.cancel.clone();
        let running = tokio::spawn(async move { execute(&executor, req, entry).await });
        acquire(&policy.reached).await?;
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(3), running)
            .await
            .map_err(|error| failed(error.to_string()))?
            .map_err(|error| failed(error.to_string()))?;
        assert!(result.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

#[tokio::test]
async fn replacement_while_original_factory_awaits_does_not_publish_into_new_record() -> Result<()>
{
    let registry = Arc::new(SubagentRegistry::new());
    let reached = Arc::new(Semaphore::new(0));
    let resume = Arc::new(Semaphore::new(0));
    let old = Arc::new(FnAgentFactory::new({
        let reached = reached.clone();
        let resume = resume.clone();
        move || {
            let reached = reached.clone();
            let resume = resume.clone();
            Box::pin(async move {
                reached.add_permits(1);
                acquire(&resume).await?;
                Ok(Box::new(MockAgent::new("role").with_response("old factory")) as Box<dyn Agent>)
            })
        }
    }));
    registry
        .register_factory(SubagentDefinition::new("role", "old definition"), old)
        .await;
    let executor = SubagentExecutor::new(registry.clone(), SubagentExecutorConfig::default());
    let running =
        tokio::spawn(async move { executor.dispatch(request(ExecutionMode::Sync)).await });
    acquire(&reached).await?;
    let new_count = Arc::new(AtomicUsize::new(0));
    registry
        .register_factory(
            SubagentDefinition::new("role", "new definition"),
            counting_factory(new_count.clone(), "new factory"),
        )
        .await;
    resume.add_permits(1);
    assert_eq!(
        running
            .await
            .map_err(|error| failed(error.to_string()))??
            .output,
        "old factory"
    );
    assert!(
        !registry
            .get("role")
            .await
            .ok_or_else(|| failed("missing new registration"))?
            .has_instance
    );
    let _ = registry
        .get_agent("role")
        .await
        .ok_or_else(|| failed("new cache failed"))?;
    assert_eq!(new_count.load(Ordering::SeqCst), 1);
    Ok(())
}

struct RetargetAfterFailure {
    registry: Arc<SubagentRegistry>,
    next_count: Arc<AtomicUsize>,
    delegate: bool,
}

#[async_trait::async_trait]
impl SubagentHooks for RetargetAfterFailure {
    async fn on_failure(&self, _: &SubagentHookContext, _: &str) -> SubagentRetryDecision {
        let target = if self.delegate { "alternative" } else { "role" };
        self.registry
            .register_factory(
                SubagentDefinition::new(target, "replacement must be checked"),
                counting_factory(self.next_count.clone(), "must not run"),
            )
            .await;
        if self.delegate {
            SubagentRetryDecision::Delegate {
                alternative_agent: target.to_string(),
            }
        } else {
            SubagentRetryDecision::Retry { delay_secs: 0 }
        }
    }
}

struct FirstRecordOnly(Mutex<Vec<String>>);

#[async_trait::async_trait]
impl SubagentRegistrationAdmission for FirstRecordOnly {
    async fn admit(&self, registration: &SubagentRegistration, _: &DispatchRequest) -> Result<()> {
        let description = registration.definition().description.clone();
        self.0
            .lock()
            .map_err(|error| failed(error.to_string()))?
            .push(description.clone());
        if description == "first allowed" {
            Ok(())
        } else {
            Err(failed("replacement not admitted"))
        }
    }
}

#[tokio::test]
async fn retry_and_retarget_admit_the_new_actual_record_before_its_factory() -> Result<()> {
    for delegate in [false, true] {
        let registry = Arc::new(SubagentRegistry::new());
        registry
            .register_factory(
                SubagentDefinition::new("role", "first allowed"),
                Arc::new(FnAgentFactory::new(|| {
                    Box::pin(async { Err(failed("first factory failed")) })
                })),
            )
            .await;
        let policy = Arc::new(FirstRecordOnly(Mutex::new(Vec::new())));
        registry
            .set_registration_admission(Some(policy.clone()))
            .await;
        let next_count = Arc::new(AtomicUsize::new(0));
        let mut hooks = SubagentHookRegistry::new();
        hooks.register(Arc::new(RetargetAfterFailure {
            registry: registry.clone(),
            next_count: next_count.clone(),
            delegate,
        }));
        let executor =
            SubagentExecutor::with_hooks(registry, SubagentExecutorConfig::default(), hooks);
        let error = executor
            .dispatch(request(ExecutionMode::Sync))
            .await
            .err()
            .ok_or_else(|| failed("new record escaped admission"))?;
        assert!(error.to_string().contains("replacement not admitted"));
        assert_eq!(next_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            *policy.0.lock().map_err(|error| failed(error.to_string()))?,
            vec!["first allowed", "replacement must be checked"]
        );
    }
    Ok(())
}

#[tokio::test]
async fn team_member_is_checked_by_the_same_policy_without_constructing_a_refused_member()
-> Result<()> {
    let registry = Arc::new(SubagentRegistry::new());
    let count = Arc::new(AtomicUsize::new(0));
    registry
        .register_factory(
            SubagentDefinition::new("role", "blocked member"),
            counting_factory(count.clone(), "must not run"),
        )
        .await;
    let team = SubagentBuilder::new("team")
        .description("first allowed")
        .team(TeamSpec {
            strategy: TeamStrategy::Pipeline(vec!["role".to_string()]),
            manager: String::new(),
            subagents: Vec::new(),
            config: TeamConfig::default(),
        })
        .build();
    registry
        .register(team, Box::new(MockAgent::new("team")))
        .await;
    let policy = Arc::new(FirstRecordOnly(Mutex::new(Vec::new())));
    registry
        .set_registration_admission(Some(policy.clone()))
        .await;
    let executor = SubagentExecutor::new(registry, SubagentExecutorConfig::default());
    let mut req = request(ExecutionMode::Team);
    req.agent_name = "team".to_string();
    let result = executor.dispatch(req).await;
    assert!(match result {
        Ok(result) => result.outcome.status != SubagentStatus::Completed,
        Err(_) => true,
    });
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(
        *policy.0.lock().map_err(|error| failed(error.to_string()))?,
        vec!["first allowed", "blocked member"]
    );
    Ok(())
}

#[tokio::test]
async fn no_policy_preserves_general_dynamic_registration_and_fresh_dispatch() -> Result<()> {
    let registry = Arc::new(SubagentRegistry::new());
    let executor = SubagentExecutor::new(registry.clone(), SubagentExecutorConfig::default());
    for response in ["first", "replacement"] {
        let count = Arc::new(AtomicUsize::new(0));
        registry
            .register_factory(
                SubagentDefinition::new("role", "dynamic General role"),
                counting_factory(count.clone(), response),
            )
            .await;
        for _ in 0..2 {
            assert_eq!(
                executor
                    .dispatch(request(ExecutionMode::Sync))
                    .await?
                    .output,
                response
            );
        }
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }
    Ok(())
}

#[tokio::test]
async fn refused_controlled_background_settles_the_original_reservation_without_a_factory()
-> Result<()> {
    let registry = Arc::new(SubagentRegistry::new());
    let count = Arc::new(AtomicUsize::new(0));
    let admitted = Arc::new(AtomicUsize::new(0));
    registry
        .register_factory(
            SubagentDefinition::new("role", "blocked exact attempt"),
            counting_factory(count.clone(), "must not run"),
        )
        .await;
    registry
        .set_registration_admission(Some(Arc::new(RejectAdmission(admitted.clone()))))
        .await;
    let executor = SubagentExecutor::new(registry.clone(), SubagentExecutorConfig::default());
    let identity =
        super::SubagentAttemptIdentity::for_run("bound-run", "task", "exact-execution", 1)
            .map_err(|error| failed(error.to_string()))?;
    let error = executor
        .dispatch_background_attempt(request(ExecutionMode::Sync), identity)
        .await
        .err()
        .ok_or_else(|| failed("refused controlled background returned a handle"))?;
    assert!(error.to_string().contains("host refused actual"));
    assert_eq!(admitted.load(Ordering::SeqCst), 1);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(registry.control_registry().active_snapshot(16).is_empty());
    Ok(())
}

#[tokio::test]
async fn actual_agent_tool_keeps_the_admitted_record_for_foreground_and_background() -> Result<()> {
    use crate::tools::Tool;
    use crate::tools::builtin::agent_dispatch::AgentDispatchTool;

    for background in [false, true] {
        let registry = Arc::new(SubagentRegistry::new());
        let old_count = Arc::new(AtomicUsize::new(0));
        let new_count = Arc::new(AtomicUsize::new(0));
        registry
            .register_factory(
                SubagentDefinition::new("role", "tool original"),
                counting_factory(old_count.clone(), "original executable"),
            )
            .await;
        let policy = Arc::new(HeldAdmission::new());
        registry
            .set_registration_admission(Some(policy.clone()))
            .await;
        let executor = Arc::new(SubagentExecutor::new(
            registry.clone(),
            SubagentExecutorConfig::default(),
        ));
        let tool = AgentDispatchTool::new(executor, "parent", CancellationToken::new());
        let mut events = registry.event_bus().subscribe();
        let running = tokio::spawn(async move {
            let parameters = [
                ("agent_name".to_string(), serde_json::json!("role")),
                (
                    "task".to_string(),
                    serde_json::json!("use the admitted role"),
                ),
                ("background".to_string(), serde_json::json!(background)),
            ]
            .into_iter()
            .collect();
            tool.execute_with_context(
                parameters,
                &echo_core::tools::ToolContext {
                    run_id: Some("bound-run".to_string()),
                    resource_guards: vec![InvocationResourceGuard::new_identified(
                        (),
                        "actual-lease",
                    )],
                    ..echo_core::tools::ToolContext::default()
                },
            )
            .await
        });
        acquire(&policy.reached).await?;
        registry
            .register_factory(
                SubagentDefinition::new("role", "tool replacement"),
                counting_factory(new_count.clone(), "must not run"),
            )
            .await;
        policy.resume.add_permits(1);
        let result = running.await.map_err(|error| failed(error.to_string()))??;
        assert!(
            result.success,
            "actual agent_tool rejected its original record: {}",
            result.output
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = events.recv().await.map_err(|error| failed(error.to_string()))?;
                if matches!(event.as_ref(), super::SubagentEvent::DispatchCompleted { agent, .. } if agent == "role") {
                    return Ok::<(), ReactError>(());
                }
            }
        }).await.map_err(|error| failed(error.to_string()))??;
        assert_eq!(old_count.load(Ordering::SeqCst), 1);
        assert_eq!(new_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            *policy
                .descriptions
                .lock()
                .map_err(|error| failed(error.to_string()))?,
            vec!["tool original"]
        );
    }
    Ok(())
}

tokio::task_local! { static RELATIONSHIP_EXECUTION_SCOPE: (); }

#[derive(Clone)]
struct InvocationScopeProbe {
    observations: Arc<Mutex<Vec<serde_json::Value>>>,
    settled: Arc<Semaphore>,
    reject: bool,
    child: bool,
    cancel_on_started: bool,
}

impl echo_core::tools::DelegationScope for InvocationScopeProbe {
    fn admit<'a>(
        &'a self,
        definition: &'a serde_json::Value,
        context: &'a ExternalRunContext,
    ) -> futures::future::BoxFuture<'a, Result<Arc<dyn echo_core::tools::DelegationScope>>> {
        Box::pin(async move {
            let actual: SubagentDefinition = serde_json::from_value(definition.clone())?;
            if self.reject {
                return Err(failed(
                    "original invocation owner rejected the selected record",
                ));
            }
            if context.agent_session_resume {
                let known = self
                    .observations
                    .lock()
                    .map_err(|_| failed("probe unavailable"))?
                    .iter()
                    .any(|row| {
                        row.get("event").and_then(serde_json::Value::as_str) == Some("admit")
                            && row.get("session_id").and_then(serde_json::Value::as_str)
                                == context.agent_session_id.as_deref()
                    });
                if !known {
                    return Err(failed(
                        "explicit existing session is absent from original owner",
                    ));
                }
            }
            let session = context
                .agent_session_id
                .as_deref()
                .ok_or_else(|| failed("child session missing"))?;
            let lineage = context
                .subagent_lineage
                .as_ref()
                .ok_or_else(|| failed("child lineage missing"))?;
            if context.conversation_id.as_deref() != Some(session)
                || (!self.child
                    && context.parent_conversation_id.as_deref() != Some("original-parent"))
                || (!self.child && context.parent_turn_id.as_deref() != Some("original-turn"))
                || context.turn_id != context.execution_id
                || lineage.task_id.is_some()
                || lineage.plan_revision.is_some()
            {
                return Err(failed(
                    "ordinary child identities were merged with parent or DAG",
                ));
            }
            self.observations
                .lock()
                .map_err(|_| failed("probe unavailable"))?
                .push(serde_json::json!({
                    "event":"admit", "role":actual.name, "session_id":session,
                    "execution_id":context.execution_id,
                }));
            Ok(Arc::new(Self {
                child: true,
                ..self.clone()
            }) as Arc<dyn echo_core::tools::DelegationScope>)
        })
    }

    fn scope_execution<'a>(
        &'a self,
        _child: &'a ExternalRunContext,
        future: futures::future::BoxFuture<'a, Result<()>>,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if !self.child {
                return Err(failed("execution borrowed the root scope"));
            }
            self.observations
                .lock()
                .map_err(|_| failed("probe unavailable"))?
                .push(serde_json::json!({"event":"execution_scope"}));
            RELATIONSHIP_EXECUTION_SCOPE.scope((), future).await
        })
    }

    fn started<'a>(
        &'a self,
        _context: &'a ExternalRunContext,
        input: &'a serde_json::Value,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if !self.child {
                return Err(failed("child borrowed the root scope"));
            }
            if self.cancel_on_started
                && let Some(cancel) = _context.cancel.as_ref()
            {
                cancel.cancel();
            }
            self.observations
                .lock()
                .map_err(|_| failed("probe unavailable"))?
                .push(serde_json::json!({"event":"started","input":input}));
            Ok(())
        })
    }

    fn agent_ready<'a>(
        &'a self,
        _context: &'a ExternalRunContext,
        _agent: &'a Arc<dyn Agent>,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if !self.child {
                return Err(failed("actual child Agent attached to root scope"));
            }
            self.observations
                .lock()
                .map_err(|_| failed("probe unavailable"))?
                .push(serde_json::json!({"event":"agent_ready"}));
            Ok(())
        })
    }

    fn settled<'a>(
        &'a self,
        context: &'a ExternalRunContext,
        outcome: &'a serde_json::Value,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if !self.child {
                return Err(failed("root scope fabricated a child settlement"));
            }
            self.observations
                .lock()
                .map_err(|_| failed("probe unavailable"))?
                .push(serde_json::json!({
                    "event":"settled", "session_id":context.agent_session_id,
                    "execution_id":context.execution_id, "outcome":outcome,
                }));
            self.settled.add_permits(1);
            Ok(())
        })
    }
}

fn invocation_probe_context(probe: InvocationScopeProbe) -> echo_core::tools::ToolContext {
    echo_core::tools::ToolContext {
        conversation_id: Some("original-parent".into()),
        turn_id: Some("original-turn".into()),
        execution_id: Some("original-execution".into()),
        delegation_scope: Some(Arc::new(probe)),
        ..echo_core::tools::ToolContext::default()
    }
}

fn ordinary_tool(
    executor: Arc<SubagentExecutor>,
) -> crate::tools::builtin::agent_dispatch::AgentDispatchTool {
    crate::tools::builtin::agent_dispatch::AgentDispatchTool::new(
        executor,
        "coordinator",
        CancellationToken::new(),
    )
}

fn ordinary_parameters() -> echo_core::tools::ToolParameters {
    [
        ("agent_name".into(), serde_json::json!("role")),
        ("task".into(), serde_json::json!("related child work")),
    ]
    .into_iter()
    .collect()
}

#[tokio::test]
async fn ordinary_session_continues_with_distinct_invocations_and_explicit_host_binding()
-> Result<()> {
    use echo_core::tools::Tool;
    let registry = Arc::new(SubagentRegistry::new());
    let factories = Arc::new(AtomicUsize::new(0));
    let child = MockAgent::new("role").with_default_success("## Summary\nchild complete");
    let agent_for_factory = child.clone();
    let factory_count = Arc::clone(&factories);
    registry
        .register_factory(
            SubagentDefinition::new("role", "session role"),
            Arc::new(FnAgentFactory::new(move || {
                if RELATIONSHIP_EXECUTION_SCOPE.try_with(|_| ()).is_err() {
                    return Box::pin(async {
                        Err(failed(
                            "factory was created outside its original child execution scope",
                        ))
                    });
                }
                factory_count.fetch_add(1, Ordering::SeqCst);
                let agent = agent_for_factory.clone();
                Box::pin(async move { Ok(Box::new(agent) as Box<dyn Agent>) })
            })),
        )
        .await;
    let probe = InvocationScopeProbe {
        observations: Arc::new(Mutex::new(Vec::new())),
        settled: Arc::new(Semaphore::new(0)),
        reject: false,
        child: false,
        cancel_on_started: false,
    };
    let context = invocation_probe_context(probe.clone());
    let mut envelopes = registry.event_bus().subscribe_envelopes();
    let tool = ordinary_tool(Arc::new(SubagentExecutor::new(
        registry,
        SubagentExecutorConfig::default(),
    )));
    let first = tool
        .execute_with_context(ordinary_parameters(), &context)
        .await?;
    assert!(first.success, "{}", first.output);
    let first: serde_json::Value = serde_json::from_str(&first.output)?;
    let mut follow_up = ordinary_parameters();
    follow_up.insert(
        "session_id".into(),
        first
            .get("session_id")
            .cloned()
            .ok_or_else(|| failed("session not returned"))?,
    );
    let second = tool.execute_with_context(follow_up, &context).await?;
    assert!(second.success, "{}", second.output);
    let second: serde_json::Value = serde_json::from_str(&second.output)?;
    assert_eq!(first.get("session_id"), second.get("session_id"));
    assert_ne!(first.get("execution_id"), second.get("execution_id"));
    assert_eq!(factories.load(Ordering::SeqCst), 1);
    let third = tool
        .execute_with_context(ordinary_parameters(), &context)
        .await?;
    assert!(third.success, "{}", third.output);
    assert_eq!(factories.load(Ordering::SeqCst), 2);
    assert_eq!(child.invocation_contexts().len(), 3);
    for invocation in child.invocation_contexts() {
        let runtime = invocation
            .runtime
            .ok_or_else(|| failed("runtime missing"))?;
        assert_eq!(invocation.runtime_state_id, runtime.agent_session_id);
        assert_eq!(
            invocation.transcript_generation_id,
            runtime.agent_session_id
        );
        assert!(
            runtime.run_id.is_none(),
            "ordinary delegation manufactured a TaskRun graph"
        );
    }
    let mut starts = 0usize;
    let mut terminals = 0usize;
    while let Ok(envelope) = envelopes.try_recv() {
        assert_eq!(
            envelope.conversation_id.as_ref().map(|id| id.as_str()),
            Some("original-parent")
        );
        assert_eq!(envelope.turn_id.as_str(), "original-turn");
        assert_eq!(
            envelope.payload.invocation.agent_session_id,
            envelope.payload.invocation.child_conversation_id
        );
        assert_eq!(
            envelope.payload.invocation.child_turn_id.as_deref(),
            envelope.execution_id.as_ref().map(|id| id.as_str())
        );
        match &envelope.payload.event {
            super::SubagentEvent::DispatchStarted { .. } => starts += 1,
            super::SubagentEvent::DispatchCompleted { .. } => terminals += 1,
            _ => {}
        }
    }
    assert_eq!(starts, 3);
    assert_eq!(terminals, 3);
    let observations = probe
        .observations
        .lock()
        .map_err(|_| failed("probe unavailable"))?;
    assert_eq!(
        observations
            .iter()
            .filter(|row| row.get("event").and_then(serde_json::Value::as_str) == Some("settled"))
            .count(),
        3
    );
    Ok(())
}

#[tokio::test]
async fn invocation_owner_rejects_before_factory_and_no_child_settlement_is_fabricated()
-> Result<()> {
    use echo_core::tools::Tool;
    let registry = Arc::new(SubagentRegistry::new());
    let factories = Arc::new(AtomicUsize::new(0));
    registry
        .register_factory(
            SubagentDefinition::new("role", "reject before factory"),
            counting_factory(Arc::clone(&factories), "must not execute"),
        )
        .await;
    let probe = InvocationScopeProbe {
        observations: Arc::new(Mutex::new(Vec::new())),
        settled: Arc::new(Semaphore::new(0)),
        reject: true,
        child: false,
        cancel_on_started: false,
    };
    let tool = ordinary_tool(Arc::new(SubagentExecutor::new(
        registry,
        SubagentExecutorConfig::default(),
    )));
    let result = tool
        .execute_with_context(
            ordinary_parameters(),
            &invocation_probe_context(probe.clone()),
        )
        .await?;
    assert!(!result.success);
    assert_eq!(factories.load(Ordering::SeqCst), 0);
    assert!(
        probe
            .observations
            .lock()
            .map_err(|_| failed("probe unavailable"))?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn accepted_background_factory_failure_settles_the_original_invocation_as_failed()
-> Result<()> {
    use echo_core::tools::Tool;
    let registry = Arc::new(SubagentRegistry::new());
    registry
        .register_factory(
            SubagentDefinition::new("role", "factory failure"),
            Arc::new(FnAgentFactory::new(|| {
                Box::pin(async { Err(failed("factory refused before model start")) })
            })),
        )
        .await;
    let probe = InvocationScopeProbe {
        observations: Arc::new(Mutex::new(Vec::new())),
        settled: Arc::new(Semaphore::new(0)),
        reject: false,
        child: false,
        cancel_on_started: false,
    };
    let tool = ordinary_tool(Arc::new(SubagentExecutor::new(
        registry,
        SubagentExecutorConfig::default(),
    )));
    let mut params = ordinary_parameters();
    params.insert("background".into(), serde_json::Value::Bool(true));
    let result = tool
        .execute_with_context(params, &invocation_probe_context(probe.clone()))
        .await?;
    assert!(result.success, "{}", result.output);
    let accepted: serde_json::Value = serde_json::from_str(&result.output)?;
    assert_eq!(
        accepted.get("status").and_then(serde_json::Value::as_str),
        Some("accepted")
    );
    acquire(&probe.settled).await?;
    let observations = probe
        .observations
        .lock()
        .map_err(|_| failed("probe unavailable"))?;
    let settled = observations
        .iter()
        .find(|row| row.get("event").and_then(serde_json::Value::as_str) == Some("settled"))
        .ok_or_else(|| failed("accepted failure left invocation unsettled"))?;
    assert_eq!(
        settled
            .pointer("/outcome/status")
            .and_then(serde_json::Value::as_str),
        Some("failed")
    );
    assert!(
        !observations
            .iter()
            .any(|row| row.get("event").and_then(serde_json::Value::as_str) == Some("agent_ready"))
    );
    Ok(())
}

struct DelegateOrdinaryFailure;
#[async_trait::async_trait]
impl SubagentHooks for DelegateOrdinaryFailure {
    async fn on_failure(&self, context: &SubagentHookContext, _: &str) -> SubagentRetryDecision {
        if context.subagent_name == "role" {
            SubagentRetryDecision::Delegate {
                alternative_agent: "alternative".into(),
            }
        } else {
            SubagentRetryDecision::Fail
        }
    }
}

#[tokio::test]
async fn ordinary_failure_delegate_preserves_failed_source_and_distinct_followup_outcome()
-> Result<()> {
    use echo_core::tools::Tool;
    let registry = Arc::new(SubagentRegistry::new());
    registry
        .register_factory(
            SubagentDefinition::new("role", "source failure"),
            Arc::new(FnAgentFactory::new(|| {
                Box::pin(async { Err(failed("source factory failed")) })
            })),
        )
        .await;
    registry
        .register_factory(
            SubagentDefinition::new("alternative", "alternative success"),
            counting_factory(
                Arc::new(AtomicUsize::new(0)),
                "## Summary\nactual alternative answer",
            ),
        )
        .await;
    let mut hooks = SubagentHookRegistry::new();
    hooks.register(Arc::new(DelegateOrdinaryFailure));
    let tool = ordinary_tool(Arc::new(SubagentExecutor::with_hooks(
        registry,
        SubagentExecutorConfig::default(),
        hooks,
    )));
    let probe = InvocationScopeProbe {
        observations: Arc::new(Mutex::new(Vec::new())),
        settled: Arc::new(Semaphore::new(0)),
        reject: false,
        child: false,
        cancel_on_started: false,
    };
    let result = tool
        .execute_with_context(
            ordinary_parameters(),
            &invocation_probe_context(probe.clone()),
        )
        .await?;
    assert!(result.success, "{}", result.output);
    let result: serde_json::Value = serde_json::from_str(&result.output)?;
    assert_eq!(
        result.get("status").and_then(serde_json::Value::as_str),
        Some("failed")
    );
    assert_eq!(
        result
            .pointer("/delegated_invocations/0/outcome/status")
            .and_then(serde_json::Value::as_str),
        Some("completed")
    );
    assert_eq!(
        result
            .pointer("/delegated_invocations/0/settled")
            .and_then(serde_json::Value::as_bool),
        Some(true)
    );
    assert_ne!(
        result.get("session_id"),
        result.pointer("/delegated_invocations/0/session_id")
    );
    assert_ne!(
        result.get("execution_id"),
        result.pointer("/delegated_invocations/0/execution_id")
    );
    let observations = probe
        .observations
        .lock()
        .map_err(|_| failed("probe unavailable"))?;
    let settlements = observations
        .iter()
        .filter(|row| row.get("event").and_then(serde_json::Value::as_str) == Some("settled"))
        .collect::<Vec<_>>();
    assert_eq!(settlements.len(), 2);
    assert_eq!(
        settlements
            .first()
            .and_then(|row| row.pointer("/outcome/status"))
            .and_then(serde_json::Value::as_str),
        Some("failed")
    );
    assert_eq!(
        settlements
            .get(1)
            .and_then(|row| row.pointer("/outcome/status"))
            .and_then(serde_json::Value::as_str),
        Some("completed")
    );
    Ok(())
}

#[cfg(feature = "sqlite")]
#[derive(Clone)]
struct SqliteWindowScope(Arc<crate::state::SqliteRuntimeStateStore>);

#[cfg(feature = "sqlite")]
impl echo_core::tools::DelegationScope for SqliteWindowScope {
    fn admit<'a>(
        &'a self,
        _: &'a serde_json::Value,
        child: &'a ExternalRunContext,
    ) -> futures::future::BoxFuture<'a, Result<Arc<dyn echo_core::tools::DelegationScope>>> {
        Box::pin(async move {
            use crate::state::RuntimeStateStore;
            let session = child
                .agent_session_id
                .as_deref()
                .ok_or_else(|| failed("session missing"))?;
            if child.agent_session_resume
                && self.0.load_runtime_state(session, session).await?.is_none()
            {
                return Err(failed("original SQLite session checkpoint does not exist"));
            }
            Ok(Arc::new(self.clone()) as Arc<dyn echo_core::tools::DelegationScope>)
        })
    }
}

#[cfg(feature = "sqlite")]
async fn sqlite_session_test_registry(
    database: echo_state::sqlite::SqliteDatabase,
    llm: Arc<crate::testing::MockLlmClient>,
) -> Result<Arc<SubagentRegistry>> {
    let conversations = Arc::new(crate::memory::SqliteConversationStore::from_database(
        database.clone(),
    )?);
    let runtime = Arc::new(crate::state::SqliteRuntimeStateStore::from_database(
        database,
    )?);
    let registry = Arc::new(SubagentRegistry::new());
    registry
        .register_factory(
            SubagentDefinition::new("role", "SQLite owned child"),
            Arc::new(FnAgentFactory::new(move || {
                let conversations = Arc::clone(&conversations);
                let runtime = Arc::clone(&runtime);
                let llm = Arc::clone(&llm);
                Box::pin(async move {
                    let mut agent = crate::agent::ReactAgentBuilder::new()
                        .model("mock-model")
                        .name("role")
                        .system_prompt("preserve the child context")
                        .llm_client(llm)
                        .build()?;
                    agent.set_conversation_store(conversations);
                    agent.set_state_store(runtime);
                    Ok(Box::new(agent) as Box<dyn Agent>)
                })
            })),
        )
        .await;
    Ok(registry)
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn ordinary_child_recreated_factory_restores_same_sqlite_window_without_parent_replay()
-> Result<()> {
    use crate::state::RuntimeStateStore;
    use echo_core::tools::Tool;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("child.sqlite");
    let llm = Arc::new(crate::testing::MockLlmClient::new().with_responses([
        "first durable child answer",
        "continued durable child answer",
    ]));
    let context = echo_core::tools::ToolContext {
        conversation_id: Some("parent-not-child".into()),
        turn_id: Some("parent-turn".into()),
        ..Default::default()
    };
    let first = {
        let database = echo_state::sqlite::SqliteDatabase::open_workspace(
            &path,
            "child-cold-test",
            "workspace",
        )?;
        let mut first_context = context.clone();
        first_context.delegation_scope = Some(Arc::new(SqliteWindowScope(Arc::new(
            crate::state::SqliteRuntimeStateStore::from_database(database.clone())?,
        ))));
        let registry = sqlite_session_test_registry(database, Arc::clone(&llm)).await?;
        let tool = ordinary_tool(Arc::new(SubagentExecutor::new(
            registry,
            SubagentExecutorConfig::default(),
        )));
        let result = tool
            .execute_with_context(ordinary_parameters(), &first_context)
            .await?;
        assert!(result.success, "{}", result.output);
        serde_json::from_str::<serde_json::Value>(&result.output)?
    };
    let session = first
        .get("session_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| failed("child session missing"))?;
    // Recreate registry, concrete Agent and both adapters. The original database
    // checkpoint, rather than any retained Agent context, restores the window.
    let database =
        echo_state::sqlite::SqliteDatabase::open_workspace(&path, "child-cold-test", "workspace")?;
    let mut resumed_context = context.clone();
    resumed_context.delegation_scope = Some(Arc::new(SqliteWindowScope(Arc::new(
        crate::state::SqliteRuntimeStateStore::from_database(database.clone())?,
    ))));
    let registry = sqlite_session_test_registry(database.clone(), Arc::clone(&llm)).await?;
    let tool = ordinary_tool(Arc::new(SubagentExecutor::new(
        registry,
        SubagentExecutorConfig::default(),
    )));
    let mut parameters = ordinary_parameters();
    parameters.insert("session_id".into(), serde_json::json!(session));
    parameters.insert(
        "task".into(),
        serde_json::json!("continue this existing child context"),
    );
    let result = tool
        .execute_with_context(parameters, &resumed_context)
        .await?;
    assert!(result.success, "{}", result.output);
    let second: serde_json::Value = serde_json::from_str(&result.output)?;
    assert_eq!(first.get("session_id"), second.get("session_id"));
    assert_ne!(first.get("execution_id"), second.get("execution_id"));
    assert_eq!(llm.call_count(), 2);
    let calls = llm.all_calls();
    assert!(
        calls
            .get(1)
            .is_some_and(|messages| messages.iter().any(|message| message
                .content
                .as_text()
                .is_some_and(|text| text.contains("first durable child answer"))))
    );
    let runtime = crate::state::SqliteRuntimeStateStore::from_database(database)?;
    let state = runtime
        .load_runtime_state(session, session)
        .await?
        .ok_or_else(|| failed("child SQLite runtime missing"))?;
    let checkpoint = state
        .checkpoint
        .ok_or_else(|| failed("child SQLite checkpoint missing"))?;
    assert!(checkpoint.restore_messages()?.iter().any(|message| {
        message
            .content
            .as_text()
            .is_some_and(|text| text.contains("continued durable child answer"))
    }));
    assert!(
        runtime
            .load_runtime_state("parent-not-child", "parent-not-child")
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_after_host_started_settles_without_starting_factory() -> Result<()> {
    use echo_core::tools::Tool;
    let registry = Arc::new(SubagentRegistry::new());
    let factories = Arc::new(AtomicUsize::new(0));
    registry
        .register_factory(
            SubagentDefinition::new("role", "cancelled after accepted"),
            counting_factory(Arc::clone(&factories), "must not start"),
        )
        .await;
    let probe = InvocationScopeProbe {
        observations: Arc::new(Mutex::new(Vec::new())),
        settled: Arc::new(Semaphore::new(0)),
        reject: false,
        child: false,
        cancel_on_started: true,
    };
    let mut context = invocation_probe_context(probe.clone());
    context.cancel = Some(Arc::new(CancellationToken::new()));
    let tool = ordinary_tool(Arc::new(SubagentExecutor::new(
        registry,
        SubagentExecutorConfig::default(),
    )));
    let result = tool
        .execute_with_context(ordinary_parameters(), &context)
        .await?;
    assert!(!result.success);
    assert_eq!(factories.load(Ordering::SeqCst), 0);
    let observations = probe
        .observations
        .lock()
        .map_err(|_| failed("probe unavailable"))?;
    let settlements = observations
        .iter()
        .filter(|row| row.get("event").and_then(serde_json::Value::as_str) == Some("settled"))
        .collect::<Vec<_>>();
    assert_eq!(settlements.len(), 1);
    assert_eq!(
        settlements
            .first()
            .and_then(|row| row.pointer("/outcome/status"))
            .and_then(serde_json::Value::as_str),
        Some("cancelled")
    );
    Ok(())
}

#[tokio::test]
async fn explicit_unknown_session_cannot_be_created_as_a_new_host_owned_session() -> Result<()> {
    use echo_core::tools::Tool;
    let registry = Arc::new(SubagentRegistry::new());
    let factories = Arc::new(AtomicUsize::new(0));
    registry
        .register_factory(
            SubagentDefinition::new("role", "no session resurrection"),
            counting_factory(Arc::clone(&factories), "must not start"),
        )
        .await;
    let probe = InvocationScopeProbe {
        observations: Arc::new(Mutex::new(Vec::new())),
        settled: Arc::new(Semaphore::new(0)),
        reject: false,
        child: false,
        cancel_on_started: false,
    };
    let tool = ordinary_tool(Arc::new(SubagentExecutor::new(
        registry,
        SubagentExecutorConfig::default(),
    )));
    let mut parameters = ordinary_parameters();
    parameters.insert(
        "session_id".into(),
        serde_json::json!(format!("agent_session-{}", uuid::Uuid::new_v4())),
    );
    let result = tool
        .execute_with_context(parameters, &invocation_probe_context(probe.clone()))
        .await?;
    assert!(!result.success);
    assert_eq!(factories.load(Ordering::SeqCst), 0);
    assert!(
        probe
            .observations
            .lock()
            .map_err(|_| failed("probe unavailable"))?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn accepted_ordinary_background_has_a_live_control_address_before_factory_runs() -> Result<()>
{
    let registry = Arc::new(SubagentRegistry::new());
    let release = Arc::new(Semaphore::new(0));
    let factory_release = Arc::clone(&release);
    registry
        .register_factory(
            SubagentDefinition::new("role", "held factory"),
            Arc::new(FnAgentFactory::new(move || {
                let release = Arc::clone(&factory_release);
                Box::pin(async move {
                    release
                        .acquire()
                        .await
                        .map_err(|error| failed(error.to_string()))?
                        .forget();
                    Ok(
                        Box::new(MockAgent::new("role").with_response("must be cancelled"))
                            as Box<dyn Agent>,
                    )
                })
            })),
        )
        .await;
    let executor = SubagentExecutor::new(Arc::clone(&registry), SubagentExecutorConfig::default());
    let mut request = request(ExecutionMode::Sync);
    let runtime = request
        .runtime_context
        .as_mut()
        .ok_or_else(|| failed("runtime missing"))?;
    runtime.agent_session_id = Some(format!("agent_session-{}", uuid::Uuid::new_v4()));
    runtime.execution_id = Some(format!("agent_tool-{}", uuid::Uuid::new_v4()));
    runtime.turn_id = runtime.execution_id.clone();
    runtime.conversation_id = runtime.agent_session_id.clone();
    let handle = executor.dispatch_background(request).await?;
    let controllable = registry
        .control_registry()
        .active_snapshot(10)
        .iter()
        .any(|row| row.execution_id == handle.execution_id && row.attempt == 1);
    handle.cancel();
    release.add_permits(1);
    let result = handle.join().await;
    assert!(
        controllable,
        "accepted returned before the original control registry admitted its address"
    );
    let status = match result {
        Ok(result) => result.outcome.status,
        Err(error) => super::subagent_status_from_error(&error)?,
    };
    assert_eq!(status, SubagentStatus::Cancelled);
    Ok(())
}
