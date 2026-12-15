//! AgentHandle — scoped access wrapper around a shared ReactAgent.
//!
//! Replaces raw `Arc<RwLock<ReactAgent>>` so that callers never lock
//! or import `ReactAgent` directly. The handle provides:
//!
//! | Method | Lock | Closure |
//! |--------|------|---------|
//! | [`read`](AgentHandle::read) | read (async) | sync |
//! | [`read_async`](AgentHandle::read_async) | read (async) | async (boxed) |
//! | [`write`](AgentHandle::write) | write (async) | sync |
//! | [`write_async`](AgentHandle::write_async) | write (async) | async (boxed) |
//! | [`try_write`](AgentHandle::try_write) | write (try) | sync |
//! | [`inner`](AgentHandle::inner) | none | escape hatch |
//!
//! `read_async` and `write_async` hold the lock across `.await`; do not use them
//! for long-running streams or request/response loops.
//!
//! Execution serialization is handled internally by `ReactAgent.execution_mutex`
//! — callers do NOT need to acquire any additional lock before calling
//! `execute()`, `chat()`, or streaming methods.

use crate::agent::{Agent, AgentEvent, AgentInvocationContext, CancellationToken};
use crate::error::Result;
use crate::llm::types::Message;
use crate::workflow::SharedAgent;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::stream::StreamExt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::RwLock;

use super::ReactAgent;

// ── RwLockAgentWrapper ─────────────────────────────────────────────────────────

/// Wrapper that implements [`Agent`] by delegating through a `RwLock<ReactAgent>`.
///
/// This enables `AgentHandle -> SharedAgent` conversion for use with
/// Graph workflow methods. Each `Agent` trait method acquires a read lock,
/// calls the corresponding `ReactAgent` method, and awaits the result
/// within the lock scope.
///
/// Immutable fields (`name`, `model_name`, `system_prompt`) are cached at
/// construction time to avoid holding the lock for sync trait methods that
/// return `&str`.
struct RwLockAgentWrapper {
    inner: Arc<RwLock<ReactAgent>>,
    name: String,
    model_name: String,
    system_prompt: String,
}

enum LockedStreamCall {
    Execute(String),
    ExecuteWithCancel(String, CancellationToken),
    ExecuteWithInvocation(String, CancellationToken, AgentInvocationContext),
    ExecuteMessageWithCancel(Message, CancellationToken),
    ExecuteMessageWithInvocation(Message, CancellationToken, AgentInvocationContext),
    ExecuteMessageWithPreview(
        Message,
        CancellationToken,
        AgentInvocationContext,
        Option<echo_core::agent::AssistantPreviewSink>,
    ),
    Chat(String),
    ChatWithCancel(String, CancellationToken),
    ChatMessageWithCancel(Message, CancellationToken),
    ChatMessageWithInvocation(Message, CancellationToken, AgentInvocationContext),
    ChatMessageWithPreview(
        Message,
        CancellationToken,
        AgentInvocationContext,
        Option<echo_core::agent::AssistantPreviewSink>,
    ),
}

/// Observation belongs to the returned reader, independently of the original
/// relay/producer lifetime. It never owns or cancels an Agent execution.
struct PreviewObservationDropFence {
    state: Arc<PreviewObservationState>,
}

struct PreviewObservationState {
    active: std::sync::atomic::AtomicBool,
    observed: std::sync::atomic::AtomicBool,
    sink: echo_core::agent::AssistantPreviewSink,
}

impl PreviewObservationState {
    fn deliver(&self, event: echo_core::agent::AssistantPreviewEvent) {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.sink)(event))).is_err() {
            self.active
                .store(false, std::sync::atomic::Ordering::Release);
        }
    }

    fn forward(&self, event: echo_core::agent::AssistantPreviewEvent) {
        use echo_core::agent::AssistantPreviewEvent;
        use std::sync::atomic::Ordering;
        if matches!(&event, AssistantPreviewEvent::Reset { request: None, .. }) {
            if self.active.swap(false, Ordering::AcqRel) {
                self.deliver(event);
            }
        } else if self.active.load(Ordering::Acquire) {
            self.observed.store(true, Ordering::Release);
            if self.active.load(Ordering::Acquire) {
                self.deliver(event);
            }
        }
    }
}

impl Drop for PreviewObservationDropFence {
    fn drop(&mut self) {
        use echo_core::agent::{AssistantPreviewEvent, AssistantPreviewResetReason};
        use std::sync::atomic::Ordering;
        if self.state.active.swap(false, Ordering::AcqRel)
            && self.state.observed.load(Ordering::Acquire)
        {
            self.state.deliver(AssistantPreviewEvent::Reset {
                request: None,
                reason: AssistantPreviewResetReason::ConsumerClosed,
            });
        }
    }
}

impl LockedStreamCall {
    fn fence_preview(&mut self) -> Option<PreviewObservationDropFence> {
        let preview = match self {
            Self::ExecuteMessageWithPreview(_, _, _, preview)
            | Self::ChatMessageWithPreview(_, _, _, preview) => preview,
            _ => return None,
        };
        let state = Arc::new(PreviewObservationState {
            active: std::sync::atomic::AtomicBool::new(true),
            observed: std::sync::atomic::AtomicBool::new(false),
            sink: preview.take()?,
        });
        let owned = state.clone();
        *preview = Some(Arc::new(move |event| owned.forward(event)));
        Some(PreviewObservationDropFence { state })
    }
}

async fn relay_agent_stream(
    result: Result<BoxStream<'_, Result<AgentEvent>>>,
    tx: &tokio::sync::mpsc::Sender<Result<AgentEvent>>,
) {
    match result {
        Ok(mut stream) => {
            while let Some(event) = stream.next().await {
                if tx.send(event).await.is_err() {
                    break;
                }
            }
        }
        Err(error) => {
            let _ = tx.send(Err(error)).await;
        }
    }
}

impl RwLockAgentWrapper {
    async fn from_handle(handle: &AgentHandle) -> Self {
        let guard = handle.agent.read().await;
        Self {
            inner: handle.agent.clone(),
            name: guard.name().to_string(),
            model_name: guard.model_name().to_string(),
            system_prompt: guard.system_prompt().to_string(),
        }
    }

    fn forward_stream<'a>(
        &'a self,
        mut call: LockedStreamCall,
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<AgentEvent>>>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let observation = call.fence_preview();
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<AgentEvent>>(64);

            #[cfg(feature = "human-loop")]
            let approval_provider = crate::human_loop::invocation_provider();
            let relay = async move {
                let guard = inner.read().await;
                match call {
                    LockedStreamCall::Execute(task) => {
                        relay_agent_stream(guard.execute_stream(&task).await, &tx).await;
                    }
                    LockedStreamCall::ExecuteWithCancel(task, cancel) => {
                        relay_agent_stream(
                            guard.execute_stream_with_cancel(&task, cancel).await,
                            &tx,
                        )
                        .await;
                    }
                    LockedStreamCall::ExecuteWithInvocation(task, cancel, invocation) => {
                        relay_agent_stream(
                            guard
                                .execute_stream_with_invocation_context(&task, cancel, invocation)
                                .await,
                            &tx,
                        )
                        .await;
                    }
                    LockedStreamCall::ExecuteMessageWithCancel(message, cancel) => {
                        relay_agent_stream(
                            guard
                                .execute_stream_message_with_cancel(message, cancel)
                                .await,
                            &tx,
                        )
                        .await;
                    }
                    LockedStreamCall::ExecuteMessageWithInvocation(message, cancel, invocation) => {
                        relay_agent_stream(
                            guard
                                .execute_stream_message_with_invocation_context(
                                    message, cancel, invocation,
                                )
                                .await,
                            &tx,
                        )
                        .await;
                    }
                    LockedStreamCall::ExecuteMessageWithPreview(
                        message,
                        cancel,
                        invocation,
                        preview,
                    ) => {
                        relay_agent_stream(
                            guard
                                .execute_stream_message_with_preview(
                                    message, cancel, invocation, preview,
                                )
                                .await,
                            &tx,
                        )
                        .await;
                    }
                    LockedStreamCall::Chat(message) => {
                        relay_agent_stream(guard.chat_stream(&message).await, &tx).await;
                    }
                    LockedStreamCall::ChatWithCancel(message, cancel) => {
                        relay_agent_stream(
                            guard.chat_stream_with_cancel(&message, cancel).await,
                            &tx,
                        )
                        .await;
                    }
                    LockedStreamCall::ChatMessageWithCancel(message, cancel) => {
                        relay_agent_stream(
                            guard.chat_stream_message_with_cancel(message, cancel).await,
                            &tx,
                        )
                        .await;
                    }
                    LockedStreamCall::ChatMessageWithInvocation(message, cancel, invocation) => {
                        relay_agent_stream(
                            guard
                                .chat_stream_message_with_invocation_context(
                                    message, cancel, invocation,
                                )
                                .await,
                            &tx,
                        )
                        .await;
                    }
                    LockedStreamCall::ChatMessageWithPreview(
                        message,
                        cancel,
                        invocation,
                        preview,
                    ) => {
                        relay_agent_stream(
                            guard
                                .chat_stream_message_with_preview(
                                    message, cancel, invocation, preview,
                                )
                                .await,
                            &tx,
                        )
                        .await;
                    }
                }
            };
            // Hosted subagents reach this relay inside their own approval
            // scope. Preserve it until the ReactAgent takes its snapshot.
            #[cfg(feature = "human-loop")]
            let relay =
                crate::human_loop::with_optional_invocation_provider(approval_provider, relay);
            tokio::spawn(relay);

            let stream = futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|event| (event, rx))
            })
            .boxed();
            if let Some(observation) = observation {
                let observed = futures::stream::unfold(
                    (stream, observation),
                    |(mut stream, observation)| async move {
                        stream
                            .next()
                            .await
                            .map(|event| (event, (stream, observation)))
                    },
                );
                Ok(observed.boxed())
            } else {
                Ok(stream)
            }
        })
    }
}

impl Agent for RwLockAgentWrapper {
    fn fork_task_execution<'a>(
        &'a self,
        runtime_state_id: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn Agent>>> {
        Box::pin(async move {
            let agent = self.inner.read().await;
            Ok(Arc::new(agent.fork_task_execution(runtime_state_id).await?) as Arc<dyn Agent>)
        })
    }

    fn name(&self) -> &str {
        &self.name
    }
    fn model_name(&self) -> &str {
        &self.model_name
    }
    fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    fn tool_names(&self) -> Vec<String> {
        self.inner
            .try_read()
            .ok()
            .map(|agent| agent.tool_names())
            .unwrap_or_default()
    }

    fn tool_definitions(&self) -> Vec<crate::llm::ToolDefinition> {
        self.inner
            .try_read()
            .ok()
            .map(|agent| agent.tool_definitions())
            .unwrap_or_default()
    }

    fn disabled_tool_names(&self) -> std::collections::HashSet<String> {
        self.inner
            .try_read()
            .ok()
            .map(|agent| agent.disabled_tool_names())
            .unwrap_or_default()
    }

    fn tool_visibility_policy(&self) -> crate::agent::ToolVisibilityPolicy {
        self.inner
            .try_read()
            .ok()
            .map(|agent| agent.tool_visibility_policy())
            .unwrap_or_default()
    }

    fn working_dir(&self) -> Option<std::path::PathBuf> {
        self.inner
            .try_read()
            .ok()
            .and_then(|agent| agent.working_dir())
    }

    fn skill_names(&self) -> Vec<String> {
        self.inner
            .try_read()
            .ok()
            .map(|agent| agent.skill_names())
            .unwrap_or_default()
    }

    fn mcp_server_names(&self) -> Vec<String> {
        self.inner
            .try_read()
            .ok()
            .map(|agent| agent.mcp_server_names())
            .unwrap_or_default()
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let guard = inner.read().await;
            guard.close().await
        })
    }

    fn steer_input(
        &self,
        expected_turn_id: Option<&str>,
        message: crate::llm::types::Message,
    ) -> std::result::Result<String, echo_core::agent::AgentSteerError> {
        let guard = self
            .inner
            .try_read()
            .map_err(|_| echo_core::agent::AgentSteerError::StateUnavailable)?;
        guard.steer_input(expected_turn_id, message)
    }

    fn steer_input_tracked(
        &self,
        expected_turn_id: Option<&str>,
        message: crate::llm::types::Message,
    ) -> std::result::Result<echo_core::agent::AgentSteerReceipt, echo_core::agent::AgentSteerError>
    {
        let guard = self
            .inner
            .try_read()
            .map_err(|_| echo_core::agent::AgentSteerError::StateUnavailable)?;
        guard.steer_input_tracked(expected_turn_id, message)
    }

    fn execute<'a>(&'a self, task: &'a str) -> BoxFuture<'a, Result<String>> {
        let inner = self.inner.clone();
        let task = task.to_string();
        Box::pin(async move {
            let guard = inner.read().await;
            guard.execute(&task).await
        })
    }

    fn chat<'a>(&'a self, message: &'a str) -> BoxFuture<'a, Result<String>> {
        let inner = self.inner.clone();
        let message = message.to_string();
        Box::pin(async move {
            let guard = inner.read().await;
            guard.chat(&message).await
        })
    }

    fn execute_stream<'a>(
        &'a self,
        task: &'a str,
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<AgentEvent>>>> {
        self.forward_stream(LockedStreamCall::Execute(task.to_string()))
    }

    fn execute_stream_with_cancel<'a>(
        &'a self,
        task: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<AgentEvent>>>> {
        self.forward_stream(LockedStreamCall::ExecuteWithCancel(
            task.to_string(),
            cancel,
        ))
    }

    fn execute_stream_with_invocation_context<'a>(
        &'a self,
        task: &'a str,
        cancel: CancellationToken,
        invocation: AgentInvocationContext,
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<AgentEvent>>>> {
        self.forward_stream(LockedStreamCall::ExecuteWithInvocation(
            task.to_string(),
            cancel,
            invocation,
        ))
    }

    fn execute_stream_message_with_cancel<'a>(
        &'a self,
        message: Message,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<AgentEvent>>>> {
        self.forward_stream(LockedStreamCall::ExecuteMessageWithCancel(message, cancel))
    }

    fn execute_stream_message_with_invocation_context<'a>(
        &'a self,
        message: Message,
        cancel: CancellationToken,
        invocation: AgentInvocationContext,
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<AgentEvent>>>> {
        self.forward_stream(LockedStreamCall::ExecuteMessageWithInvocation(
            message, cancel, invocation,
        ))
    }

    fn chat_stream<'a>(
        &'a self,
        message: &'a str,
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<AgentEvent>>>> {
        self.forward_stream(LockedStreamCall::Chat(message.to_string()))
    }

    fn chat_stream_with_cancel<'a>(
        &'a self,
        message: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<AgentEvent>>>> {
        self.forward_stream(LockedStreamCall::ChatWithCancel(
            message.to_string(),
            cancel,
        ))
    }

    fn chat_stream_message_with_cancel<'a>(
        &'a self,
        message: Message,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<AgentEvent>>>> {
        self.forward_stream(LockedStreamCall::ChatMessageWithCancel(message, cancel))
    }

    fn chat_stream_message_with_invocation_context<'a>(
        &'a self,
        message: Message,
        cancel: CancellationToken,
        invocation: AgentInvocationContext,
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<AgentEvent>>>> {
        self.forward_stream(LockedStreamCall::ChatMessageWithInvocation(
            message, cancel, invocation,
        ))
    }

    fn chat_stream_message_with_preview<'a>(
        &'a self,
        message: Message,
        cancel: CancellationToken,
        invocation: AgentInvocationContext,
        preview: Option<echo_core::agent::AssistantPreviewSink>,
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<AgentEvent>>>> {
        self.forward_stream(LockedStreamCall::ChatMessageWithPreview(
            message, cancel, invocation, preview,
        ))
    }

    fn execute_stream_message_with_preview<'a>(
        &'a self,
        message: Message,
        cancel: CancellationToken,
        invocation: AgentInvocationContext,
        preview: Option<echo_core::agent::AssistantPreviewSink>,
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<AgentEvent>>>> {
        self.forward_stream(LockedStreamCall::ExecuteMessageWithPreview(
            message, cancel, invocation, preview,
        ))
    }

    fn reset(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let guard = inner.read().await;
            guard.reset().await;
        })
    }

    fn current_run_id(&self) -> Option<String> {
        self.inner
            .try_read()
            .ok()
            .and_then(|agent| agent.current_run_id())
    }

    fn token_usage_summary(&self) -> crate::tokenizer::UsageSummary {
        self.inner
            .try_read()
            .ok()
            .map(|agent| agent.token_usage_summary())
            .unwrap_or_default()
    }

    fn set_working_dir(&self, path: Option<std::path::PathBuf>) {
        if let Ok(agent) = self.inner.try_read() {
            agent.set_working_dir(path);
        }
    }

    fn clear_working_dir(&self) {
        if let Ok(agent) = self.inner.try_read() {
            agent.clear_working_dir();
        }
    }

    fn register_tool(&self, tool: Box<dyn crate::tools::Tool>) {
        if let Ok(agent) = self.inner.try_read() {
            agent.register_tool(tool);
        }
    }

    fn remove_tool(&self, name: &str) -> bool {
        self.inner
            .try_read()
            .ok()
            .map(|agent| agent.remove_tool(name))
            .unwrap_or(false)
    }

    fn messages(&self) -> Vec<Message> {
        self.inner
            .try_read()
            .ok()
            .map(|agent| agent.messages())
            .unwrap_or_default()
    }

    fn set_system_prompt(&self, prompt: &str) {
        if let Ok(agent) = self.inner.try_read() {
            agent.set_system_prompt(prompt);
        }
    }

    fn delegate_to<'a>(&'a self, target: &'a str, task: &'a str) -> BoxFuture<'a, Result<String>> {
        let inner = self.inner.clone();
        let target = target.to_string();
        let task = task.to_string();
        Box::pin(async move {
            let guard = inner.read().await;
            guard.delegate_to(&target, &task).await
        })
    }
}

// ── AgentHandle ────────────────────────────────────────────────────────────────

/// Scoped-access handle for a shared [`ReactAgent`].
///
/// Provides safe, ergonomic access to the agent without requiring callers
/// to manage locks directly. Execution serialization (preventing concurrent
/// `execute`/`chat`/stream calls) is handled internally by `ReactAgent`'s
/// `execution_mutex`.
///
/// Clone is cheap (Arc clone).
#[derive(Clone)]
pub struct AgentHandle {
    agent: Arc<RwLock<ReactAgent>>,
}

impl AgentHandle {
    pub async fn fork_task_execution(&self, runtime_state_id: &str) -> Result<Self> {
        let agent = self.agent.read().await;
        Ok(Self::new(
            agent.fork_task_execution(runtime_state_id).await?,
        ))
    }

    /// Inject user input into the active turn without waiting for its stream.
    pub async fn steer_input(
        &self,
        expected_turn_id: Option<&str>,
        message: crate::llm::types::Message,
    ) -> std::result::Result<String, crate::agent::TurnSteerError> {
        let guard = self.agent.read().await;
        guard.steer_input(expected_turn_id, message)
    }

    /// Inject input and retain a receipt driven by the active turn's real
    /// mailbox-drain and terminal boundaries.
    pub async fn steer_input_tracked(
        &self,
        expected_turn_id: Option<&str>,
        message: crate::llm::types::Message,
    ) -> std::result::Result<crate::agent::AgentSteerReceipt, crate::agent::TurnSteerError> {
        let guard = self.agent.read().await;
        guard.steer_input_tracked(expected_turn_id, message)
    }

    /// Wrap an existing `Arc<RwLock<ReactAgent>>`.
    pub fn from_arc(agent: Arc<RwLock<ReactAgent>>) -> Self {
        Self { agent }
    }

    /// Build from an owned `ReactAgent`.
    pub fn new(agent: ReactAgent) -> Self {
        Self {
            agent: Arc::new(RwLock::new(agent)),
        }
    }

    /// Escape hatch — return the inner `Arc<RwLock<ReactAgent>>`.
    pub fn inner(&self) -> &Arc<RwLock<ReactAgent>> {
        &self.agent
    }

    /// Produce a [`SharedAgent`] view of the same underlying `ReactAgent`.
    ///
    /// The returned `SharedAgent` delegates all [`Agent`] trait calls through
    /// the `RwLock`. Immutable fields are cached at conversion time.
    pub async fn as_shared_agent(&self) -> SharedAgent {
        Arc::new(RwLockAgentWrapper::from_handle(self).await) as SharedAgent
    }

    /// Acquire read lock, run a **sync** closure, return its result.
    pub async fn read<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&ReactAgent) -> R,
    {
        let guard = self.agent.read().await;
        f(&guard)
    }

    /// Acquire read lock, run a closure that returns a boxed future,
    /// and `.await` that future while still holding the lock.
    ///
    /// Do not use this for streams or other long-running operations.
    pub async fn read_async<F, R>(&self, f: F) -> R
    where
        F: for<'a> FnOnce(&'a ReactAgent) -> Pin<Box<dyn Future<Output = R> + Send + 'a>>,
    {
        let guard = self.agent.read().await;
        f(&guard).await
    }

    /// Acquire write lock, run a **sync** closure, return its result.
    pub async fn write<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut ReactAgent) -> R,
    {
        let mut guard = self.agent.write().await;
        f(&mut guard)
    }

    /// Acquire write lock, run a closure that returns a boxed future,
    /// and `.await` that future while still holding the lock.
    ///
    /// Do not use this for streams or other long-running operations; it blocks
    /// all readers and writers until the awaited future completes.
    pub async fn write_async<F, R>(&self, f: F) -> R
    where
        F: for<'a> FnOnce(&'a mut ReactAgent) -> Pin<Box<dyn Future<Output = R> + Send + 'a>>,
    {
        let mut guard = self.agent.write().await;
        f(&mut guard).await
    }

    /// Non-blocking write attempt — returns `None` if the lock is
    /// already held by another caller.
    pub fn try_write<F, R>(&self, f: F) -> Option<R>
    where
        F: FnOnce(&mut ReactAgent) -> R,
    {
        let mut guard = self.agent.try_write().ok()?;
        Some(f(&mut guard))
    }

    /// Convert this handle into a `Box<dyn Agent>` that delegates through the
    /// `RwLock` at runtime. Immutable fields (name, model_name, system_prompt)
    /// are cached at conversion time; all other [`Agent`] trait methods acquire
    /// a read lock for each call.
    ///
    /// This is useful when an agent must be both:
    /// - accessible through an `AgentHandle` (for tool registration / lifecycle),
    /// - passable as `Box<dyn Agent>` (e.g. to a subagent registry).
    pub async fn to_boxed_agent(&self) -> Box<dyn Agent> {
        Box::new(RwLockAgentWrapper::from_handle(self).await)
    }
}
