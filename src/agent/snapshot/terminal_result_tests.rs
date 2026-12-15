use super::AgentRunSnapshot;
use crate::error::Result;
use crate::tools::{Tool, ToolExecutionConfig, ToolParameters, ToolResult, ToolRiskLevel};
use echo_core::tools::{ToolContext, ToolExecutionScope};
use futures::future::BoxFuture;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct RecordingScope {
    before_effects: AtomicUsize,
    results: Mutex<Vec<ToolResult>>,
    fail_save: std::sync::atomic::AtomicBool,
    fail_stream: std::sync::atomic::AtomicBool,
    chunks: Mutex<Vec<(crate::tools::ToolOutputChannel, String)>>,
    invocations: Mutex<Vec<(String, crate::agent::ToolInvocation)>>,
    persisted_ids: Mutex<Vec<String>>,
    fail_call: Mutex<Option<String>>,
}

impl ToolExecutionScope for RecordingScope {
    fn before_effect<'a>(
        &'a self,
        _: &'a ToolContext,
        _: &'a crate::agent::ToolInvocation,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.before_effects.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    fn stream_output<'a>(
        &'a self,
        _: &'a ToolContext,
        channel: crate::tools::ToolOutputChannel,
        chunk: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.chunks
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((channel, chunk.to_owned()));
            if self.fail_stream.load(Ordering::SeqCst) {
                Err(crate::error::ReactError::Other(
                    "injected stream save failure".into(),
                ))
            } else {
                Ok(())
            }
        })
    }

    fn terminal_result<'a>(
        &'a self,
        context: &'a ToolContext,
        result: &'a ToolResult,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.results.lock().unwrap().push(result.clone());
            if let (Some(call), Some(invocation)) = (
                context.call_id.as_ref(),
                context.canonical_invocation.as_deref(),
            ) {
                self.invocations
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push((call.clone(), invocation.clone()));
            }
            if self.fail_save.load(Ordering::SeqCst)
                || self
                    .fail_call
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_ref()
                    .is_some_and(|call| Some(call.as_str()) == context.call_id.as_deref())
            {
                Err(crate::error::ReactError::Other("test save failure".into()))
            } else {
                if let Some(call) = context.call_id.as_ref() {
                    self.persisted_ids
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push(call.clone());
                }
                Ok(())
            }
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

struct TerminalProbe {
    executions: Arc<AtomicUsize>,
    read_only: bool,
    requires_input: bool,
}

struct UnknownProbe;

impl Tool for UnknownProbe {
    fn name(&self) -> &str {
        "unknown_probe"
    }

    fn description(&self) -> &str {
        "keeps an unsettled physical attempt owned by its original supervisor"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object"})
    }

    fn execute_with_context<'a>(
        &'a self,
        _: ToolParameters,
        _: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        Box::pin(async {
            Err(crate::error::ReactError::ExecutionNotSettled {
                run_id: "original-tool-run".into(),
                execution_id: Some("original-tool-execution".into()),
            })
        })
    }
}

impl Tool for TerminalProbe {
    fn name(&self) -> &str {
        "terminal_probe"
    }

    fn description(&self) -> &str {
        "returns a value for terminal-result ownership tests"
    }

    fn parameters(&self) -> serde_json::Value {
        if self.requires_input {
            serde_json::json!({"type":"object","required":["value"]})
        } else {
            serde_json::json!({"type":"object"})
        }
    }

    fn risk_level(&self) -> ToolRiskLevel {
        if self.read_only {
            ToolRiskLevel::ReadOnly
        } else {
            ToolRiskLevel::Standard
        }
    }

    fn execute<'a>(&'a self, _: ToolParameters) -> BoxFuture<'a, Result<ToolResult>> {
        Box::pin(async move {
            self.executions.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult::success("raw output")
                .with_data(serde_json::json!({"large":u64::MAX,"opaque":"signed🙂"})))
        })
    }
}

struct ApproveOutput;

impl crate::guard::Guard for ApproveOutput {
    fn name(&self) -> &str {
        "approve_output"
    }

    fn check<'a>(
        &'a self,
        _: &'a str,
        direction: crate::guard::GuardDirection,
    ) -> BoxFuture<'a, Result<crate::guard::GuardResult>> {
        Box::pin(async move {
            if direction == crate::guard::GuardDirection::ToolOutput {
                Ok(crate::guard::GuardResult::Transform {
                    content: "approved output".into(),
                    reasons: vec!["test approval".into()],
                })
            } else {
                Ok(crate::guard::GuardResult::Pass)
            }
        })
    }
}

fn snapshot(
    scope: &Arc<RecordingScope>,
    executions: Arc<AtomicUsize>,
    read_only: bool,
    guard: bool,
    requires_input: bool,
) -> Result<AgentRunSnapshot> {
    let mut builder = crate::agent::ReactAgentBuilder::new()
        .model("test-model")
        .conversation_id("terminal-result-conversation")
        .tool(Box::new(TerminalProbe {
            executions,
            read_only,
            requires_input,
        }))
        .tool_execution(ToolExecutionConfig {
            timeout_ms: 5_000,
            retry_on_fail: false,
            max_retries: 0,
            retry_delay_ms: 0,
            max_concurrency: None,
            max_read_concurrency: None,
        });
    if guard {
        builder = builder.guard(Arc::new(ApproveOutput));
    }
    let agent = builder.build()?;
    let mut snapshot = AgentRunSnapshot::from_agent(&agent);
    snapshot.tool_execution_scope = Some(scope.clone());
    Ok(snapshot)
}

#[tokio::test]
async fn terminal_result_observes_guarded_value_and_preserves_typed_fields() -> Result<()> {
    let scope = Arc::new(RecordingScope::default());
    let executions = Arc::new(AtomicUsize::new(0));
    let snapshot = snapshot(&scope, executions.clone(), false, true, false)?;
    let params = ToolParameters::new();
    let outcome = snapshot
        .execute_tool_with_policy(
            "guarded-terminal".into(),
            "terminal_probe",
            &params,
            &serde_json::json!({}),
            None,
        )
        .await
        .map_err(|failure| crate::error::ReactError::Other(failure.error.to_string()))?;

    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert_eq!(scope.before_effects.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.result.output, "approved output");
    let saved = scope.results.lock().unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].output, "approved output");
    assert!(
        saved[0].data.is_none(),
        "guarded output cannot retain raw structured data"
    );
    Ok(())
}

#[tokio::test]
async fn cache_hit_saves_a_result_for_each_logical_call_without_a_new_effect() -> Result<()> {
    let scope = Arc::new(RecordingScope::default());
    let executions = Arc::new(AtomicUsize::new(0));
    let snapshot = snapshot(&scope, executions.clone(), true, false, false)?;
    let params = ToolParameters::new();
    for call_id in ["cache-origin", "cache-hit"] {
        snapshot
            .execute_tool_with_policy(
                call_id.into(),
                "terminal_probe",
                &params,
                &serde_json::json!({}),
                None,
            )
            .await
            .map_err(|failure| crate::error::ReactError::Other(failure.error.to_string()))?;
    }

    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert_eq!(scope.before_effects.load(Ordering::SeqCst), 1);
    let saved = scope.results.lock().unwrap();
    assert_eq!(saved.len(), 2);
    assert_eq!(
        saved[1]
            .metadata
            .get("framework_result_source")
            .map(String::as_str),
        Some("read_cache")
    );
    assert_eq!(
        saved[1].data,
        Some(serde_json::json!({"large":u64::MAX,"opaque":"signed🙂"}))
    );
    Ok(())
}

#[tokio::test]
async fn result_save_failure_stops_delivery_without_replaying_the_effect() -> Result<()> {
    let scope = Arc::new(RecordingScope::default());
    scope.fail_save.store(true, Ordering::SeqCst);
    let executions = Arc::new(AtomicUsize::new(0));
    let snapshot = snapshot(&scope, executions.clone(), false, false, false)?;
    let params = ToolParameters::new();
    let failure = snapshot
        .execute_tool_with_policy(
            "save-failure".into(),
            "terminal_probe",
            &params,
            &serde_json::json!({}),
            None,
        )
        .await
        .err()
        .ok_or_else(|| crate::error::ReactError::Other("save failure was ignored".into()))?;

    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert!(failure.result.is_none());
    assert!(failure.error.to_string().contains("must not be retried"));
    Ok(())
}

#[tokio::test]
async fn early_schema_rejection_is_a_saved_logical_result_without_physical_admission() -> Result<()>
{
    let scope = Arc::new(RecordingScope::default());
    let executions = Arc::new(AtomicUsize::new(0));
    let snapshot = snapshot(&scope, executions.clone(), false, false, true)?;
    let params = ToolParameters::new();
    let failure = snapshot
        .execute_tool_with_policy(
            "schema-rejection".into(),
            "terminal_probe",
            &params,
            &serde_json::json!({}),
            None,
        )
        .await
        .err()
        .ok_or_else(|| crate::error::ReactError::Other("invalid input was accepted".into()))?;

    assert_eq!(executions.load(Ordering::SeqCst), 0);
    assert_eq!(scope.before_effects.load(Ordering::SeqCst), 0);
    assert_eq!(scope.results.lock().unwrap().len(), 1);
    assert_eq!(
        failure.result.as_ref().map(|result| result.success),
        Some(false)
    );
    Ok(())
}

#[tokio::test]
async fn physical_unknown_does_not_create_a_terminal_result() -> Result<()> {
    let scope = Arc::new(RecordingScope::default());
    let agent = crate::agent::ReactAgentBuilder::new()
        .model("test-model")
        .tool(Box::new(UnknownProbe))
        .tool_execution(ToolExecutionConfig {
            timeout_ms: 5_000,
            retry_on_fail: false,
            max_retries: 0,
            retry_delay_ms: 0,
            max_concurrency: None,
            max_read_concurrency: None,
        })
        .build()?;
    let mut snapshot = AgentRunSnapshot::from_agent(&agent);
    snapshot.tool_execution_scope = Some(scope.clone());
    let failure = snapshot
        .execute_tool_with_policy(
            "physical-unknown".into(),
            "unknown_probe",
            &ToolParameters::new(),
            &serde_json::json!({}),
            None,
        )
        .await
        .err()
        .ok_or_else(|| crate::error::ReactError::Other("unknown attempt was accepted".into()))?;

    assert!(matches!(
        failure.error,
        crate::error::ReactError::ExecutionNotSettled { .. }
    ));
    assert!(scope.results.lock().unwrap().is_empty());
    Ok(())
}

struct StreamProbe {
    executions: Arc<AtomicUsize>,
    physical_eofs: Arc<AtomicUsize>,
}
impl Tool for StreamProbe {
    fn name(&self) -> &str {
        "terminal_stream_probe"
    }
    fn description(&self) -> &str {
        "emits all channels and reaches physical EOF after Complete"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object"})
    }
    fn supports_streaming(&self) -> bool {
        true
    }
    fn execute_stream_with_context<'a>(
        &'a self,
        _: ToolParameters,
        context: &ToolContext,
    ) -> BoxFuture<'a, Result<futures::stream::BoxStream<'a, crate::tools::ToolStreamEvent>>> {
        let context = context.clone();
        Box::pin(async move {
            self.executions.fetch_add(1, Ordering::SeqCst);
            let context = context.clone();
            let eof = self.physical_eofs.clone();
            Ok(Box::pin(futures::stream::unfold(0_u8, move |phase| {
                let eof = eof.clone();
                let context = context.clone();
                async move {
                    use crate::tools::{ToolOutputChannel as Channel, ToolStreamEvent as Event};
                    assert!(
                        !context
                            .cancel
                            .as_ref()
                            .is_some_and(|cancel| cancel.is_cancelled())
                    );
                    let event = match phase {
                        0 => Event::Output {
                            channel: Channel::Stdout,
                            chunk: "sample unapproved stdout".into(),
                        },
                        1 => Event::Output {
                            channel: Channel::Stderr,
                            chunk: "sample unapproved stderr".into(),
                        },
                        2 => Event::Output {
                            channel: Channel::Log,
                            chunk: "sample unapproved log".into(),
                        },
                        3 => Event::Complete(ToolResult::success("sample unapproved terminal")),
                        _ => {
                            eof.fetch_add(1, Ordering::SeqCst);
                            return None;
                        }
                    };
                    Some((event, phase + 1))
                }
            }))
                as futures::stream::BoxStream<
                    'a,
                    crate::tools::ToolStreamEvent,
                >)
        })
    }
}

#[tokio::test]
async fn guarded_stream_suppresses_host_chunks_and_only_saves_approved_terminal() -> Result<()> {
    for guarded in [false, true] {
        let scope = Arc::new(RecordingScope::default());
        let executions = Arc::new(AtomicUsize::new(0));
        let eofs = Arc::new(AtomicUsize::new(0));
        let mut builder = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .tool(Box::new(StreamProbe {
                executions: executions.clone(),
                physical_eofs: eofs.clone(),
            }));
        if guarded {
            builder = builder.guard(Arc::new(ApproveOutput));
        }
        let agent = builder.build()?;
        let mut snapshot = AgentRunSnapshot::from_agent(&agent);
        snapshot.tool_execution_scope = Some(scope.clone());
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let outcome = snapshot
            .execute_tool_with_policy(
                "stream-guard".into(),
                "terminal_stream_probe",
                &ToolParameters::new(),
                &serde_json::json!({}),
                Some(tx),
            )
            .await
            .map_err(|failure| crate::error::ReactError::Other(failure.error.to_string()))?;
        let chunks = scope
            .chunks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let saved = scope
            .results
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        assert_eq!(eofs.load(Ordering::SeqCst), 1);
        assert_eq!(scope.before_effects.load(Ordering::SeqCst), 1);
        assert_eq!(saved.len(), 1);
        if guarded {
            assert!(
                chunks.is_empty(),
                "raw guarded chunks must not reach the host repository"
            );
            assert_eq!(saved[0].output, "approved output");
            assert_eq!(outcome.result.output, "approved output");
            while let Ok(event) = rx.try_recv() {
                assert!(!matches!(
                    event,
                    crate::agent::react::run::pipeline::ToolPipelineEvent::Stream { .. }
                ));
            }
        } else {
            assert_eq!(chunks.len(), 3);
            assert_eq!(chunks[1].0, crate::tools::ToolOutputChannel::Stderr);
            assert_eq!(chunks[1].1, "sample unapproved stderr");
            assert_eq!(saved[0].output, "sample unapproved terminal");
        }
    }
    Ok(())
}

#[tokio::test]
async fn stream_save_failures_drain_the_physical_tool_without_retry_or_result_rewrite() -> Result<()>
{
    let scope = Arc::new(RecordingScope::default());
    scope.fail_stream.store(true, Ordering::SeqCst);
    let executions = Arc::new(AtomicUsize::new(0));
    let eofs = Arc::new(AtomicUsize::new(0));
    let agent = crate::agent::ReactAgentBuilder::new()
        .model("test-model")
        .tool(Box::new(StreamProbe {
            executions: executions.clone(),
            physical_eofs: eofs.clone(),
        }))
        .tool_execution(ToolExecutionConfig {
            retry_on_fail: true,
            max_retries: 2,
            retry_delay_ms: 0,
            ..Default::default()
        })
        .build()?;
    let mut snapshot = AgentRunSnapshot::from_agent(&agent);
    snapshot.tool_execution_scope = Some(scope.clone());
    let outcome = snapshot
        .execute_tool_with_policy(
            "stream-failed-save".into(),
            "terminal_stream_probe",
            &ToolParameters::new(),
            &serde_json::json!({}),
            None,
        )
        .await
        .map_err(|failure| crate::error::ReactError::Other(failure.error.to_string()))?;
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert_eq!(eofs.load(Ordering::SeqCst), 1);
    assert_eq!(scope.before_effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        scope
            .chunks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len(),
        3
    );
    assert!(outcome.result.success);
    assert!(
        !outcome
            .result
            .metadata
            .contains_key("stream_capture_complete")
    );
    assert_eq!(
        scope
            .results
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn scopeless_stream_keeps_all_channels_and_its_original_result() -> Result<()> {
    let executions = Arc::new(AtomicUsize::new(0));
    let eofs = Arc::new(AtomicUsize::new(0));
    let agent = crate::agent::ReactAgentBuilder::new()
        .model("test-model")
        .tool(Box::new(StreamProbe {
            executions: executions.clone(),
            physical_eofs: eofs.clone(),
        }))
        .build()?;
    let snapshot = AgentRunSnapshot::from_agent(&agent);
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let outcome = snapshot
        .execute_tool_with_policy(
            "standalone-stream".into(),
            "terminal_stream_probe",
            &ToolParameters::new(),
            &serde_json::json!({}),
            Some(tx),
        )
        .await
        .map_err(|failure| crate::error::ReactError::Other(failure.error.to_string()))?;
    let mut channels = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let crate::agent::react::run::pipeline::ToolPipelineEvent::Stream {
            event: crate::tools::ToolStreamEvent::Output { channel, .. },
            ..
        } = event
        {
            channels.push(channel);
        }
    }
    assert_eq!(
        channels,
        vec![
            crate::tools::ToolOutputChannel::Stdout,
            crate::tools::ToolOutputChannel::Stderr,
            crate::tools::ToolOutputChannel::Log
        ]
    );
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert_eq!(eofs.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.result.output, "sample unapproved terminal");
    Ok(())
}

struct WaveTerminalProbe {
    name: &'static str,
    effects: Arc<AtomicUsize>,
    gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    unknown: bool,
}
impl Tool for WaveTerminalProbe {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "controlled original sequential tool wave"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object"})
    }
    fn allows_parallel_batch_execution(&self) -> bool {
        false
    }
    fn execute<'a>(&'a self, _: ToolParameters) -> BoxFuture<'a, Result<ToolResult>> {
        Box::pin(async move {
            if let Some((entered, release)) = self.gate.as_ref() {
                entered.notify_one();
                release.notified().await;
            }
            self.effects.fetch_add(1, Ordering::SeqCst);
            if self.unknown {
                return Err(crate::error::ReactError::ExecutionNotSettled {
                    run_id: "original-wave-run".into(),
                    execution_id: Some("original-wave-execution".into()),
                });
            }
            Ok(ToolResult::success("original wave physically returned"))
        })
    }
}

#[tokio::test]
async fn real_unadmitted_waves_save_once_before_results_and_never_run_effects() -> Result<()> {
    use crate::agent::{Agent, AgentEvent, AgentInvocationContext};
    use crate::llm::types::{FunctionCall, Message, ToolCall};
    use echo_core::tools::{ToolFailureCategory, ToolSideEffect};
    use futures::StreamExt;
    for mode in ["steer", "cancel", "save_failure", "unknown"] {
        let scope = Arc::new(RecordingScope::default());
        if mode == "save_failure" {
            *scope
                .fail_call
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some("later".into());
        }
        let first_effects = Arc::new(AtomicUsize::new(0));
        let later_effects = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let calls = [("first", "first_wave"), ("later", "later_wave")]
            .into_iter()
            .map(|(id, name)| ToolCall {
                provider_source: None,
                id: id.into(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: name.into(),
                    arguments: "{\"integer\":18446744073709551615,\"opaque\":\"original🙂\"}"
                        .into(),
                },
            })
            .collect();
        let agent = crate::agent::ReactAgentBuilder::new()
            .model("test-model")
            .llm_client(Arc::new(
                crate::testing::MockLlmClient::new()
                    .then_tool_calls(calls)
                    .with_response("reconsidered"),
            ))
            .tool(Box::new(WaveTerminalProbe {
                name: "first_wave",
                effects: first_effects.clone(),
                gate: Some((entered.clone(), release.clone())),
                unknown: mode == "unknown",
            }))
            .tool(Box::new(WaveTerminalProbe {
                name: "later_wave",
                effects: later_effects.clone(),
                gate: None,
                unknown: false,
            }))
            .max_iterations(4)
            .build()?;
        let cancel = crate::agent::CancellationToken::new();
        let stream = agent
            .execute_stream_with_invocation_context(
                "run original waves",
                cancel.clone(),
                AgentInvocationContext {
                    tool_execution_scope: Some(scope.clone()),
                    ..Default::default()
                },
            )
            .await?;
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .map_err(|error| {
                crate::error::ReactError::Other(format!("first wave admission: {error}"))
            })?;
        let _steer = if mode != "unknown" {
            Some(
                agent
                    .steer_input_tracked(None, Message::user("reconsider before later wave".into()))
                    .map_err(|error| crate::error::ReactError::Other(error.to_string()))?,
            )
        } else {
            None
        };
        if mode == "cancel" {
            cancel.cancel();
        }
        release.notify_one();
        let observed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut stream = stream;
            let mut observed = Vec::new();
            while let Some(event) = stream.next().await {
                if let Ok(AgentEvent::ToolResult { call_id, .. }) = &event {
                    assert_eq!(
                        scope
                            .persisted_ids
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .iter()
                            .filter(|saved| *saved == call_id)
                            .count(),
                        1,
                        "the original host save must complete before each ToolResult event"
                    );
                }
                observed.push(event);
            }
            observed
        })
        .await
        .map_err(|error| {
            crate::error::ReactError::Other(format!("wave physical settlement: {error}"))
        })?;
        assert_eq!(first_effects.load(Ordering::SeqCst), 1);
        assert_eq!(later_effects.load(Ordering::SeqCst), 0);
        assert_eq!(scope.before_effects.load(Ordering::SeqCst), 1);
        let attempts = scope
            .invocations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let later_results = observed
            .iter()
            .filter_map(|event| match event {
                Ok(AgentEvent::ToolResult {
                    call_id, result, ..
                }) if call_id == "later" => Some(result),
                _ => None,
            })
            .collect::<Vec<_>>();
        if mode == "unknown" {
            assert!(
                attempts.is_empty(),
                "unknown physical closure cannot become a terminal save"
            );
            assert!(
                observed
                    .iter()
                    .all(|event| !matches!(event, Ok(AgentEvent::ToolResult { .. })))
            );
            assert!(
                observed
                    .iter()
                    .any(|event| event.is_err() || matches!(event, Ok(AgentEvent::Error { .. })))
            );
            continue;
        }
        for id in ["first", "later"] {
            assert_eq!(attempts.iter().filter(|(call, _)| call == id).count(), 1);
        }
        let (_, later_invocation) = attempts
            .iter()
            .find(|(call, _)| call == "later")
            .ok_or_else(|| {
                crate::error::ReactError::Other(
                    "unadmitted original invocation was not saved".into(),
                )
            })?;
        assert_eq!(later_invocation.requested_name, "later_wave");
        assert_eq!(later_invocation.name, "later_wave");
        assert_eq!(
            later_invocation.requested_args,
            serde_json::json!({"integer":u64::MAX,"opaque":"original🙂"})
        );
        assert_eq!(later_invocation.args, later_invocation.requested_args);
        assert!(later_invocation.rewrites.is_empty());
        if mode == "save_failure" {
            assert!(
                later_results.is_empty(),
                "failed save cannot publish a saved ToolResult"
            );
            assert!(
                observed
                    .iter()
                    .any(|event| event.is_err() || matches!(event, Ok(AgentEvent::Error { .. })))
            );
        } else {
            assert_eq!(later_results.len(), 1);
            let later = later_results
                .first()
                .ok_or_else(|| crate::error::ReactError::Other("later result missing".into()))?;
            assert!(!later.success);
            let failure = later.failure.as_ref().ok_or_else(|| {
                crate::error::ReactError::Other("later failure facts missing".into())
            })?;
            assert_eq!(failure.side_effect, ToolSideEffect::None);
            assert_eq!(
                failure.category,
                if mode == "cancel" {
                    ToolFailureCategory::Cancelled
                } else {
                    ToolFailureCategory::Permanent
                }
            );
        }
    }
    Ok(())
}
