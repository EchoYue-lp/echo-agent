//! 原协调 Agent 的 TaskExecution 投影：复用执行机制，隔离可变窗口。

use super::*;

impl ReactAgent {
    /// 创建本次正式执行的独立窗口。调用方继续传入原 owner、claim、权限和
    /// HITL 上下文；本方法不接纳任务、不创建 DAG，也不选择其它 Agent。
    pub async fn fork_task_execution(&self, runtime_state_id: &str) -> Result<Self> {
        if runtime_state_id.trim().is_empty() {
            return Err(ReactError::Other(
                "task execution projection requires runtime_state_id".into(),
            ));
        }
        let config = self.config.capture_task_execution(runtime_state_id)?;
        let context = Arc::new(tokio::sync::Mutex::new(
            self.memory.context.lock().await.fork_empty_window(),
        ));
        let tool_manager = Arc::new(self.tools.tool_manager.fork_execution_view());
        #[cfg(feature = "subagent")]
        let rebind_dispatch = self
            .tools
            .agent_dispatch_registration
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .zip(tool_manager.get_tool("agent_tool"))
            .is_some_and(|(original, actual)| Arc::ptr_eq(&original, &actual));
        #[cfg(feature = "subagent")]
        if config.register_agent_dispatch_tool && rebind_dispatch {
            // Only this view is rebound; the original foreground registry and
            // its context remain untouched while it waits for this result.
            let factory = Arc::new(
                crate::tools::builtin::agent_dispatch::ParentContextFactory {
                    tool_manager: Arc::clone(&tool_manager),
                    context: Arc::clone(&context),
                    store: self.memory.store.clone(),
                },
            );
            let dispatch = if config.readonly_tools {
                AgentDispatchTool::read_only(
                    Arc::clone(&self.tools.subagent_executor),
                    config.agent_name.clone(),
                    CancellationToken::new(),
                )
            } else {
                AgentDispatchTool::new(
                    Arc::clone(&self.tools.subagent_executor),
                    config.agent_name.clone(),
                    CancellationToken::new(),
                )
            }
            .with_parent_context(factory);
            tool_manager.replace(Box::new(dispatch));
        }
        #[cfg(feature = "subagent")]
        let agent_dispatch_registration = if rebind_dispatch {
            tool_manager
                .get_tool("agent_tool")
                .map(|tool| Arc::downgrade(&tool))
        } else {
            self.tools.agent_dispatch_registration.clone()
        };
        let snapshots = self
            .memory
            .snapshot_manager
            .read()
            .map_err(|_| ReactError::Other("task execution snapshot policy unavailable".into()))?
            .as_ref()
            .map(SnapshotManager::fork_empty);
        Ok(Self {
            owns_shared_services: false,
            config,
            mutable_system_prompt: std::sync::RwLock::new(
                self.mutable_system_prompt
                    .read()
                    .map_err(|_| {
                        ReactError::Other("task execution system prompt unavailable".into())
                    })?
                    .clone(),
            ),
            tools: ToolExecutionSubsystem {
                tool_manager,
                task_revision_service: Arc::clone(&self.tools.task_revision_service),
                #[cfg(feature = "subagent")]
                subagent_registry: Arc::clone(&self.tools.subagent_registry),
                #[cfg(feature = "subagent")]
                subagent_executor: Arc::clone(&self.tools.subagent_executor),
                #[cfg(feature = "subagent")]
                agent_dispatch_registration,
                #[cfg(feature = "subagent")]
                dispatch_hook_registry: Arc::clone(&self.tools.dispatch_hook_registry),
                skill_registry: self.tools.skill_registry.execution_view(),
                default_skill_source: self.tools.default_skill_source.clone(),
                progressive_skill_registry: self.tools.progressive_skill_registry.clone(),
                hook_registry: Arc::clone(&self.tools.hook_registry),
                #[cfg(feature = "mcp")]
                mcp_manager: self.tools.mcp_manager.clone(),
                sandbox_manager: self.tools.sandbox_manager.clone(),
                intervention_callbacks: self.tools.intervention_callbacks.clone(),
                tool_visibility: self.tools.tool_visibility.clone(),
            },
            guard: GuardSubsystem {
                guard_manager: self.guard.guard_manager.clone(),
                audit_logger: self.guard.audit_logger.clone(),
                circuit_breaker: self.guard.circuit_breaker.clone(),
            },
            memory: MemorySubsystem {
                context,
                store: self.memory.store.clone(),
                snapshot_manager: Arc::new(std::sync::RwLock::new(snapshots)),
                conversation_store: self.memory.conversation_store.clone(),
                state_store: self.memory.state_store.clone(),
                runtime_state_hydration: Arc::new(tokio::sync::Mutex::new(
                    subsystems::memory::RuntimeStateHydration::Uninitialized,
                )),
                runtime_state_version: Arc::new(tokio::sync::Mutex::new(None)),
                configured_working_dir: self.memory.configured_working_dir.clone(),
                transcript_projection_cursor: Arc::new(tokio::sync::Mutex::new(
                    crate::agent::snapshot::TranscriptProjectionCursor::default(),
                )),
            },
            pre_model_context_projector: std::sync::RwLock::new(
                self.pre_model_context_projector
                    .read()
                    .map_err(|_| {
                        ReactError::Other("task execution context projector unavailable".into())
                    })?
                    .clone(),
            ),
            #[cfg(feature = "human-loop")]
            approval: ApprovalSubsystem {
                approval_provider: Arc::clone(&self.approval.approval_provider),
                // A foreground responder is never a projection service. The
                // caller supplies this execution's original HITL transport.
                invocation_provider: None,
                permission_service: self.approval.permission_service.clone(),
                pending_permission_rules: std::sync::Mutex::new(
                    self.approval
                        .pending_permission_rules
                        .lock()
                        .map_err(|_| {
                            ReactError::Other("task execution permission policy unavailable".into())
                        })?
                        .clone(),
                ),
            },
            client: Arc::clone(&self.client),
            llm_client: self.llm_client.clone(),
            llm_config: self.llm_config.clone(),
            thinking: self.thinking.clone(),
            turn_steer_mailbox: Arc::new(crate::agent::steer::TurnSteerMailbox::default()),
            run_store: self.run_store.clone(),
            diagnostic_delivery_observer: self.diagnostic_delivery_observer.clone(),
            tool_execution_pipeline: self.tool_execution_pipeline.clone(),
            recently_read_files: Arc::new(std::sync::Mutex::new(HashMap::new())),
            execution_mutex: Arc::new(tokio::sync::Mutex::new(())),
            close_authority: Arc::new(lifecycle::ReactAgentCloseAuthority::projection_of(
                Arc::clone(&self.close_authority),
            )),
            plugin_publication: Arc::clone(&self.plugin_publication),
            token_tracker: Arc::new(echo_core::tokenizer::TokenUsageTracker::new(
                self.config.model_name.clone(),
            )),
            calibrated_tokenizer: Arc::clone(&self.calibrated_tokenizer),
            intent_router: self.intent_router.clone(),
            critic: self.critic.clone(),
            critic_owner: self.critic_owner.clone(),
            memory_layer_manager: self.memory_layer_manager.clone(),
            memory_trigger_state: Arc::new(std::sync::Mutex::new(
                MemoryTriggerRuntimeState::default(),
            )),
            memory_trigger_sink: self.memory_trigger_sink.clone(),
            skill_load_policy: self.skill_load_policy.clone(),
            skill_mutation_authority: self.skill_mutation_authority.clone(),
            hook_activation_cache: Arc::new(std::sync::Mutex::new(None)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::MockLlmClient;
    use crate::tools::{Tool, ToolContext, ToolParameters, ToolResult};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, Weak};
    use std::time::Duration;

    struct ActualWrite {
        path: std::path::PathBuf,
        writes: Arc<AtomicUsize>,
    }
    impl Tool for ActualWrite {
        fn name(&self) -> &str {
            "actual_projection_write"
        }
        fn description(&self) -> &str {
            "Write one owned fixture artifact"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        fn execute(&self, _: ToolParameters) -> BoxFuture<'_, Result<ToolResult>> {
            Box::pin(async move {
                std::fs::write(&self.path, "one projected effect")?;
                self.writes.fetch_add(1, Ordering::SeqCst);
                Ok(ToolResult::success("write settled"))
            })
        }
    }
    struct CurrentCoordinator {
        parent: Weak<ReactAgent>,
        observed: Arc<Mutex<Vec<crate::llm::types::Message>>>,
    }
    impl Tool for CurrentCoordinator {
        fn name(&self) -> &str {
            "execute_current_coordinator"
        }
        fn description(&self) -> &str {
            "Drive the original coordinator through an independent task window"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        fn is_execution_supervisor(&self) -> bool {
            true
        }
        fn execute(&self, _: ToolParameters) -> BoxFuture<'_, Result<ToolResult>> {
            Box::pin(async {
                Err(ReactError::Other(
                    "coordinator invocation context required".into(),
                ))
            })
        }
        fn execute_with_context<'a>(
            &'a self,
            _: ToolParameters,
            _: &'a ToolContext,
        ) -> BoxFuture<'a, Result<ToolResult>> {
            Box::pin(async move {
                let parent = self
                    .parent
                    .upgrade()
                    .ok_or_else(|| ReactError::Other("original coordinator retired".into()))?;
                assert!(
                    parent.execution_mutex.try_lock().is_err(),
                    "fixture must enter through the real locked parent loop"
                );
                let projection = parent.fork_task_execution("current-node-window").await?;
                assert!(!Arc::ptr_eq(
                    &parent.execution_mutex,
                    &projection.execution_mutex
                ));
                assert!(!Arc::ptr_eq(
                    &parent.memory.context,
                    &projection.memory.context
                ));
                assert!(!Arc::ptr_eq(
                    &parent.turn_steer_mailbox,
                    &projection.turn_steer_mailbox
                ));
                assert!(Arc::ptr_eq(
                    &parent.plugin_publication,
                    &projection.plugin_publication
                ));
                assert_eq!(projection.tool_manager().max_concurrency(), Some(1));
                let output = projection
                    .execute("perform the node's actual write")
                    .await?;
                *self.observed.lock().map_err(|_| {
                    ReactError::Other("projection observations unavailable".into())
                })? = projection.memory.context.lock().await.messages().to_vec();
                projection.close().await?;
                Ok(ToolResult::success(output))
            })
        }
    }

    #[cfg(feature = "subagent")]
    #[tokio::test]
    async fn projection_preserves_actual_custom_dispatch_registration_and_parent_catalog()
    -> Result<()> {
        let parent = crate::agent::ReactAgentBuilder::new()
            .model("mock-model")
            .llm_client(Arc::new(MockLlmClient::new().with_response("unused")))
            .register_agent_dispatch_tool()
            .build()?;
        let installed = parent
            .tool_manager()
            .get_tool("agent_tool")
            .ok_or_else(|| ReactError::Other("framework dispatch missing".into()))?;
        let projected = parent.fork_task_execution("first-node").await?;
        let rebound = projected
            .tool_manager()
            .get_tool("agent_tool")
            .ok_or_else(|| ReactError::Other("projection dispatch missing".into()))?;
        assert!(!Arc::ptr_eq(&installed, &rebound));
        assert!(
            parent
                .tool_manager()
                .get_tool("agent_tool")
                .is_some_and(|actual| Arc::ptr_eq(&installed, &actual))
        );
        parent.tool_manager().replace(Box::new(
            crate::testing::MockTool::new("agent_tool").with_response("custom control"),
        ));
        let actual = parent
            .tool_manager()
            .get_tool("agent_tool")
            .ok_or_else(|| ReactError::Other("custom dispatch missing".into()))?;
        let projected = parent.fork_task_execution("second-node").await?;
        assert!(
            projected
                .tool_manager()
                .get_tool("agent_tool")
                .is_some_and(|projected| Arc::ptr_eq(&actual, &projected))
        );
        Ok(())
    }

    #[tokio::test]
    async fn parent_tool_drives_current_projection_and_real_write_with_original_capacity_one()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("effect.txt");
        let writes = Arc::new(AtomicUsize::new(0));
        let observed = Arc::new(Mutex::new(Vec::new()));
        let llm = Arc::new(
            MockLlmClient::new()
                .then_tool_call(
                    "parent-supervisor-call",
                    "execute_current_coordinator",
                    "{}",
                )
                .then_tool_call("child-write-call", "actual_projection_write", "{}")
                .with_response("projected node completed")
                .with_response("parent completed after node result"),
        );
        let parent = Arc::new(
            crate::agent::ReactAgentBuilder::new()
                .model("mock-model")
                .name("coordinator")
                .system_prompt("use the original coordinator and preserve result facts")
                .llm_client(llm.clone())
                .enable_tools()
                .tool_execution(crate::tools::ToolExecutionConfig {
                    max_concurrency: Some(1),
                    ..Default::default()
                })
                .tool(Box::new(ActualWrite {
                    path: path.clone(),
                    writes: Arc::clone(&writes),
                }))
                .build()?,
        );
        parent.tool_manager().register(Box::new(CurrentCoordinator {
            parent: Arc::downgrade(&parent),
            observed: Arc::clone(&observed),
        }));
        let output = tokio::time::timeout(
            Duration::from_secs(3),
            parent.execute("execute current node"),
        )
        .await
        .map_err(|_| {
            ReactError::Other("parent or physical tool permit was reused by the projection".into())
        })??;
        assert_eq!(output, "parent completed after node result");
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read_to_string(path)?, "one projected effect");
        assert_eq!(llm.call_count(), 4);
        {
            let child = observed
                .lock()
                .map_err(|_| ReactError::Other("projection observations unavailable".into()))?;
            assert!(
                child.iter().any(
                    |message| message.tool_calls.as_ref().is_some_and(|calls| calls
                        .iter()
                        .any(|call| call.function.name == "actual_projection_write"))
                )
            );
        }
        let parent_context = parent.memory.context.lock().await;
        assert!(!parent_context.messages().iter().any(|message| {
            message.tool_calls.as_ref().is_some_and(|calls| {
                calls
                    .iter()
                    .any(|call| call.function.name == "actual_projection_write")
            })
        }));
        drop(parent_context);
        parent.close().await?;
        Ok(())
    }
}
