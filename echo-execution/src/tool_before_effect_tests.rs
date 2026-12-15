use super::*;
use echo_core::agent::ToolInvocation;
use echo_core::tools::ToolExecutionScope;
use futures::future::BoxFuture;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize};

#[derive(Default)]
struct HostAdmission {
    calls: AtomicUsize,
    observed: Mutex<Vec<(Option<String>, ToolInvocation)>>,
    block: bool,
    deny: bool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
impl ToolExecutionScope for HostAdmission {
    fn before_effect<'a>(
        &'a self,
        context: &'a ToolContext,
        invocation: &'a ToolInvocation,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.observed
                .lock()
                .unwrap()
                .push((context.call_id.clone(), invocation.clone()));
            self.entered.notify_one();
            if self.block {
                self.release.notified().await;
            }
            if self.deny {
                return Err(ReactError::Other(
                    "original host refused source admission".into(),
                ));
            }
            Ok(())
        })
    }
    fn scope<'a>(
        &'a self,
        _: &'a ToolContext,
        future: BoxFuture<'a, Result<ToolResult>>,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        future
    }
}

struct PhysicalTool {
    factories: Arc<AtomicUsize>,
    retry: AtomicBool,
    read_only: bool,
}
impl Tool for PhysicalTool {
    fn name(&self) -> &str {
        "physical_admission_probe"
    }
    fn description(&self) -> &str {
        "counts entry into the original lazy physical factory"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]})
    }
    fn risk_level(&self) -> ToolRiskLevel {
        if self.read_only {
            ToolRiskLevel::ReadOnly
        } else {
            ToolRiskLevel::Standard
        }
    }
    fn execute<'a>(&'a self, parameters: ToolParameters) -> BoxFuture<'a, Result<ToolResult>> {
        // This happens at factory entry, before the returned future is polled.
        self.factories.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if self.retry.swap(false, Ordering::SeqCst) {
                return Ok(ToolResult::error("retry before effect")
                    .with_failure(ToolFailure::new(ToolFailureCategory::Transient).retryable()));
            }
            Ok(ToolResult::success(
                parameters["value"].as_str().unwrap_or_default(),
            ))
        })
    }
}
fn parameters() -> ToolParameters {
    ToolParameters::from([("value".into(), json!("final effective value"))])
}
fn context(host: Arc<HostAdmission>) -> ToolContext {
    let args = json!({"value":"final effective value"});
    ToolContext {
        tool_execution_scope: Some(host),
        call_id: Some("original-call".into()),
        canonical_invocation: Some(Arc::new(ToolInvocation {
            requested_name: "requested_alias".into(),
            requested_args: json!({"value":"before rewrite"}),
            name: "physical_admission_probe".into(),
            args,
            rewrites: vec![echo_core::agent::ToolInvocationRewrite::Approval],
        })),
        ..Default::default()
    }
}
fn manager(factories: Arc<AtomicUsize>, read_only: bool, retry: bool) -> Result<ToolManager> {
    let manager = ToolManager::new_with_config(ToolExecutionConfig {
        retry_on_fail: retry,
        max_retries: 1,
        retry_delay_ms: 0,
        ..Default::default()
    });
    manager.try_register(Box::new(PhysicalTool {
        factories,
        retry: AtomicBool::new(retry),
        read_only,
    }))?;
    Ok(manager)
}
async fn execute(manager: &ToolManager, ctx: &ToolContext, stream: bool) -> Result<ToolResult> {
    if stream {
        manager
            .execute_tool_stream_with_context_draining_started(
                "physical_admission_probe",
                parameters(),
                ctx,
                None,
            )
            .await
    } else {
        manager
            .execute_tool_with_context_draining_started(
                "physical_admission_probe",
                parameters(),
                ctx,
            )
            .await
    }
}

#[tokio::test]
async fn async_host_admission_finishes_before_any_original_tool_factory() -> Result<()> {
    for stream in [false, true] {
        let factories = Arc::new(AtomicUsize::new(0));
        let manager = Arc::new(manager(factories.clone(), false, false)?);
        let host = Arc::new(HostAdmission {
            block: true,
            ..Default::default()
        });
        let ctx = context(host.clone());
        let running = tokio::spawn(async move { execute(&manager, &ctx, stream).await });
        tokio::time::timeout(Duration::from_secs(2), host.entered.notified())
            .await
            .map_err(|error| ReactError::Other(error.to_string()))?;
        let early = factories.load(Ordering::SeqCst);
        host.release.notify_one();
        let result = running
            .await
            .map_err(|error| ReactError::Other(error.to_string()))??;
        assert_eq!(
            early, 0,
            "host admission must precede even eager tool factory code"
        );
        assert!(result.success);
        assert_eq!(factories.load(Ordering::SeqCst), 1);
        let observed = host.observed.lock().unwrap();
        assert_eq!(observed[0].0.as_deref(), Some("original-call"));
        assert_eq!(observed[0].1.requested_name, "requested_alias");
        assert_eq!(observed[0].1.args, json!({"value":"final effective value"}));
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_or_denied_host_admission_never_enters_tool_factory() -> Result<()> {
    for stream in [false, true] {
        for cancel_during in [false, true] {
            let factories = Arc::new(AtomicUsize::new(0));
            let manager = Arc::new(manager(factories.clone(), false, false)?);
            let host = Arc::new(HostAdmission {
                block: true,
                deny: !cancel_during,
                ..Default::default()
            });
            let token = Arc::new(tokio_util::sync::CancellationToken::new());
            let ctx = ToolContext {
                cancel: Some(token.clone()),
                ..context(host.clone())
            };
            let running = tokio::spawn(async move { execute(&manager, &ctx, stream).await });
            tokio::time::timeout(Duration::from_secs(2), host.entered.notified())
                .await
                .map_err(|error| ReactError::Other(error.to_string()))?;
            if cancel_during {
                token.cancel();
            }
            host.release.notify_one();
            assert!(
                running
                    .await
                    .map_err(|error| ReactError::Other(error.to_string()))?
                    .is_err()
            );
            assert_eq!(factories.load(Ordering::SeqCst), 0);
        }
    }
    Ok(())
}

#[tokio::test]
async fn physical_retry_keeps_original_call_and_reenters_host_admission() -> Result<()> {
    for stream in [false, true] {
        let factories = Arc::new(AtomicUsize::new(0));
        let manager = manager(factories.clone(), false, true)?;
        let host = Arc::new(HostAdmission::default());
        assert!(
            execute(&manager, &context(host.clone()), stream)
                .await?
                .success
        );
        assert_eq!(factories.load(Ordering::SeqCst), 2);
        let observed = host.observed.lock().unwrap();
        assert_eq!(observed.len(), 2);
        assert_eq!(
            observed[0], observed[1],
            "retry is the same original logical call and canonical invocation"
        );
    }
    Ok(())
}

#[tokio::test]
async fn cached_result_is_marked_without_new_host_effect_or_mutating_original_cache() -> Result<()>
{
    for stream in [false, true] {
        let factories = Arc::new(AtomicUsize::new(0));
        let manager = manager(factories.clone(), true, false)?;
        let host = Arc::new(HostAdmission::default());
        let first = context(host.clone());
        let physical = execute(&manager, &first, stream).await?;
        assert!(!physical.metadata.contains_key("framework_result_source"));
        let next = ToolContext {
            call_id: Some("another-read-call".into()),
            ..first.clone()
        };
        let cached = execute(&manager, &next, stream).await?;
        assert_eq!(
            cached
                .metadata
                .get("framework_result_source")
                .map(String::as_str),
            Some("read_cache")
        );
        assert_eq!(cached.output, physical.output);
        assert_eq!(cached.data, physical.data);
        assert_eq!(cached.kind, physical.kind);
        assert_eq!(factories.load(Ordering::SeqCst), 1);
        assert_eq!(
            host.calls.load(Ordering::SeqCst),
            1,
            "a cache hit never mints physical admission"
        );
        let cache = manager.result_cache.read();
        assert_eq!(cache.len(), 1);
        assert!(
            cache
                .values()
                .all(|(original, _)| !original.metadata.contains_key("framework_result_source")),
            "cache marker belongs only to the returned copy"
        );
    }
    Ok(())
}

#[tokio::test]
async fn final_argument_mismatch_or_sync_policy_denial_prevents_host_and_tool() -> Result<()> {
    for stream in [false, true] {
        let factories = Arc::new(AtomicUsize::new(0));
        let manager = manager(factories.clone(), false, false)?;
        let host = Arc::new(HostAdmission::default());
        let mut ctx = context(host.clone());
        Arc::make_mut(ctx.canonical_invocation.as_mut().unwrap()).args =
            json!({"value":"stale approval"});
        assert!(execute(&manager, &ctx, stream).await.is_err());
        assert_eq!(host.calls.load(Ordering::SeqCst), 0);
        let ctx = context(host.clone());
        let expected = manager
            .get_tool("physical_admission_probe")
            .ok_or_else(|| ReactError::Other("selected tool missing".into()))?;
        let deny = |_: &dyn Tool| Err(ReactError::Other("original sync permission revoked".into()));
        let result = if stream {
            manager
                .execute_tool_stream_with_context_draining_started_checked(
                    "physical_admission_probe",
                    parameters(),
                    &ctx,
                    None,
                    &expected,
                    &deny,
                )
                .await
        } else {
            manager
                .execute_tool_with_context_draining_started_checked(
                    "physical_admission_probe",
                    parameters(),
                    &ctx,
                    &expected,
                    &deny,
                )
                .await
        };
        assert!(result.is_err());
        assert_eq!(host.calls.load(Ordering::SeqCst), 0);
        assert_eq!(factories.load(Ordering::SeqCst), 0);
    }
    Ok(())
}
