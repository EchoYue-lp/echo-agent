//! Session Manager — IM channel session management
//!
//! Provides framework-level session lifecycle management:
//! - Maintains independent sessions per user and conversation
//!   (isolated by channel_id + chat_id + sender_id)
//! - Auto-reset on timeout (after idle period, next message starts a new session)
//! - Keyword/command reset (user can reset by sending a specific command)
//!
//! ## Usage
//!
//! ```rust,no_run
//! use async_trait::async_trait;
//! use echo_integration::channels::prelude::*;
//! use echo_integration::channels::session::{SessionConfig, SessionHandler};
//! use echo_core::error::Result;
//!
//! struct DummyHandler;
//!
//! #[async_trait]
//! impl MessageHandler for DummyHandler {
//!     async fn handle(&self, msg: InboundMessage) -> Result<OutboundMessage> {
//!         Ok(OutboundMessage::new(
//!             msg.channel_id,
//!             msg.chat_id,
//!             msg.chat_type,
//!             "ok",
//!         ))
//!     }
//!
//!     async fn reply(&self, _msg: OutboundMessage) -> Result<()> {
//!         Ok(())
//!     }
//! }
//!
//! let config = SessionConfig::default()
//!     .with_timeout_minutes(30)
//!     .with_reset_keywords(vec!["reset chat".into(), "new chat".into()])
//!     .with_reset_reply("Conversation has been reset.");
//!
//! fn make_handler(_instance: &ChannelSessionInstance) -> Box<dyn MessageHandler> {
//!     Box::new(DummyHandler)
//! }
//!
//! let handler = SessionHandler::new(config, make_handler);
//! ```

use super::types::*;
use async_trait::async_trait;
use dashmap::DashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;

// ── SessionConfig ────────────────────────────────────────────────────────────

/// Session configuration
#[derive(Clone)]
pub struct SessionConfig {
    /// Session timeout duration (default: 60 minutes)
    pub timeout: Duration,
    /// Reset keyword list (exact match, case-insensitive, Unicode-aware)
    pub reset_keywords: Vec<String>,
    /// Reset command prefix (messages starting with this are treated as commands, e.g. "/")
    pub command_prefix: Option<String>,
    /// Command name list (used with command_prefix, e.g. ["reset", "clear", "new"])
    pub reset_commands: Vec<String>,
    /// Reply text after reset
    pub reset_reply: String,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(60 * 60), // 1 hour
            reset_keywords: vec![
                "reset chat".into(),
                "new chat".into(),
                "clear memory".into(),
                "start over".into(),
            ],
            command_prefix: Some("/".into()),
            reset_commands: vec!["reset".into(), "clear".into(), "new".into()],
            reset_reply: "Conversation has been reset. You may start a new conversation.".into(),
        }
    }
}

impl SessionConfig {
    /// Set timeout in minutes
    pub fn with_timeout_minutes(mut self, minutes: u64) -> Self {
        self.timeout = Duration::from_secs(minutes.saturating_mul(60));
        self
    }

    /// Set timeout duration
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set reset keywords (replaces defaults)
    pub fn with_reset_keywords(mut self, keywords: Vec<String>) -> Self {
        self.reset_keywords = keywords;
        self
    }

    /// Add a reset keyword
    pub fn add_reset_keyword(mut self, keyword: impl Into<String>) -> Self {
        self.reset_keywords.push(keyword.into());
        self
    }

    /// Set the command prefix (None disables command mode)
    pub fn with_command_prefix(mut self, prefix: Option<String>) -> Self {
        self.command_prefix = prefix;
        self
    }

    /// Set reset command list (replaces defaults)
    pub fn with_reset_commands(mut self, commands: Vec<String>) -> Self {
        self.reset_commands = commands;
        self
    }

    /// Set the reply text after reset
    pub fn with_reset_reply(mut self, reply: impl Into<String>) -> Self {
        self.reset_reply = reply.into();
        self
    }

    /// Check if the text is a reset command.
    ///
    /// Uses `to_lowercase()` for Unicode-safe case-insensitive comparison,
    /// correctly supporting non-ASCII keywords (`eq_ignore_ascii_case` does not apply to non-ASCII characters).
    pub fn is_reset(&self, text: &str) -> bool {
        let trimmed = text.trim();
        let lower = trimmed.to_lowercase();

        // Keyword match (Unicode-safe)
        if self
            .reset_keywords
            .iter()
            .any(|kw| lower == kw.to_lowercase())
        {
            return true;
        }

        // Command prefix match
        if let Some(ref prefix) = self.command_prefix
            && let Some(cmd) = trimmed.strip_prefix(prefix.as_str())
        {
            let cmd = cmd.trim();
            let cmd_lower = cmd.to_lowercase();
            if self
                .reset_commands
                .iter()
                .any(|c| cmd_lower == c.to_lowercase())
            {
                return true;
            }
        }

        false
    }
}

// ── Session ──────────────────────────────────────────────────────────────────

/// Stable identity for one user's session within one channel conversation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SessionKey {
    channel_id: String,
    conversation_id: String,
    sender_id: String,
}

/// One concrete incarnation of a sender-scoped channel session.
///
/// The channel coordinates remain stable while `incarnation_id` changes every
/// time [`SessionHandler`] creates or replaces the inner message handler. The
/// opaque identifier lets consumers isolate ephemeral model/runtime state from
/// product conversation history without reimplementing session lifecycle.
#[derive(Clone, Debug)]
pub struct ChannelSessionInstance {
    channel_id: String,
    conversation_id: String,
    sender_id: String,
    delivery_fence: Arc<StdMutex<ChannelDeliveryFence>>,
    previous_incarnation_id: Option<String>,
}

/// Atomic result of rotating one channel session to a new incarnation.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct ChannelSessionRotation {
    previous_incarnation_id: String,
    incarnation_id: String,
}

impl ChannelSessionRotation {
    /// Incarnation that must be settled and retired before new admission.
    pub fn previous_incarnation_id(&self) -> &str {
        &self.previous_incarnation_id
    }

    /// Newly-authoritative incarnation for subsequent runtime state.
    pub fn incarnation_id(&self) -> &str {
        &self.incarnation_id
    }
}

impl ChannelSessionInstance {
    fn from_key(key: &SessionKey, previous_incarnation_id: Option<String>) -> Self {
        let incarnation_id = uuid::Uuid::new_v4().to_string();
        Self {
            channel_id: key.channel_id.clone(),
            conversation_id: key.conversation_id.clone(),
            sender_id: key.sender_id.clone(),
            delivery_fence: Arc::new(StdMutex::new(ChannelDeliveryFence::new(incarnation_id))),
            previous_incarnation_id,
        }
    }

    fn lock_delivery_fence(&self) -> StdMutexGuard<'_, ChannelDeliveryFence> {
        match self.delivery_fence.lock() {
            Ok(delivery_fence) => delivery_fence,
            Err(poisoned) => {
                tracing::error!("channel session delivery fence mutex was poisoned");
                poisoned.into_inner()
            }
        }
    }

    /// Stable channel identifier for this session scope.
    pub fn channel_id(&self) -> &str {
        &self.channel_id
    }

    /// Stable channel conversation identifier for this session scope.
    pub fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    /// Stable sender identifier for this session scope.
    pub fn sender_id(&self) -> &str {
        &self.sender_id
    }

    /// Opaque identity for this concrete handler incarnation.
    pub fn incarnation_id(&self) -> String {
        self.lock_delivery_fence().incarnation_id().to_string()
    }

    /// Incarnation replaced directly by this factory-created instance.
    ///
    /// A pruned session has no immediate replacement; consumers should use
    /// [`SessionEndInfo`] to retain any cleanup obligation until the sender
    /// returns.
    pub fn previous_incarnation_id(&self) -> Option<&str> {
        self.previous_incarnation_id.as_deref()
    }

    /// Atomically rotate this validated sender scope to a new incarnation.
    ///
    /// This is intended for application-owned reset commands that must settle
    /// product work before rotating model/runtime state themselves. All clones
    /// of this instance and the framework end callback observe the new value.
    pub fn rotate(&self) -> ChannelSessionRotation {
        let incarnation_id = uuid::Uuid::new_v4().to_string();
        let mut current = self.lock_delivery_fence();
        let previous_incarnation_id = current.incarnation_id().to_string();
        *current = current.rotate(incarnation_id.clone());
        ChannelSessionRotation {
            previous_incarnation_id,
            incarnation_id,
        }
    }

    fn current_delivery_fence(&self) -> ChannelDeliveryFence {
        self.lock_delivery_fence().clone()
    }

    /// Bind a response template to this exact session incarnation before
    /// queueing it at the existing consumer. Cloning/updating the template
    /// later preserves the fence; no delivery permit is held while queued.
    pub fn bind_outbound(&self, message: OutboundMessage) -> OutboundMessage {
        message.with_delivery_fence(self.current_delivery_fence())
    }
}

impl SessionKey {
    fn from_message(msg: &InboundMessage) -> echo_core::error::Result<Self> {
        let channel_id = require_channel_id(Some(&msg.channel_id))?;
        let conversation_id = require_conversation_id(Some(msg.conversation_id()))?;
        let sender_id = require_sender_id(Some(&msg.sender_id))?;
        Ok(Self {
            channel_id: channel_id.to_string(),
            conversation_id: conversation_id.to_string(),
            sender_id: sender_id.to_string(),
        })
    }
}

/// Single user session
struct Session {
    handler: Arc<dyn MessageHandler>,
    instance: ChannelSessionInstance,
    generation: Arc<SessionGeneration>,
    // Retain the factory-created owner even if its opt-in bind fails; close still owns it.
    durable_binding_error: Option<&'static str>,
}

struct PreparedSession {
    guard: OwnedMutexGuard<Session>,
    reset: bool,
    ended: Option<(
        Arc<SessionGeneration>,
        ChannelSessionInstance,
        SessionEndReason,
    )>,
}

struct SessionGeneration {
    state: StdMutex<SessionGenerationState>,
    instance: ChannelSessionInstance,
    cancellation: CancellationToken,
    streams_settled: Notify,
}

struct SessionGenerationState {
    active_streams: usize,
    active_driven_streams: usize,
    last_active: Instant,
    deferred_end: Option<DeferredSessionEnd>,
}

struct DeferredSessionEnd {
    callback: Arc<dyn Fn(SessionEndInfo) + Send + Sync>,
    info: SessionEndInfo,
}

impl DeferredSessionEnd {
    fn settle(self) {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (self.callback)(self.info);
        }));
        if outcome.is_err() {
            tracing::error!("session end callback panicked; lifecycle settlement was contained");
        }
    }
}

impl SessionGeneration {
    fn new(instance: ChannelSessionInstance, cancellation: CancellationToken) -> Self {
        Self {
            state: StdMutex::new(SessionGenerationState {
                active_streams: 0,
                active_driven_streams: 0,
                last_active: Instant::now(),
                deferred_end: None,
            }),
            instance,
            cancellation,
            streams_settled: Notify::new(),
        }
    }

    fn lock_state(&self) -> StdMutexGuard<'_, SessionGenerationState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => {
                tracing::error!("session generation lifecycle mutex was poisoned");
                poisoned.into_inner()
            }
        }
    }

    fn begin(self: &Arc<Self>) -> Option<SessionStreamReceipt> {
        let mut state = self.lock_state();
        if self.cancellation.is_cancelled() {
            return None;
        }
        state.active_streams = state.active_streams.checked_add(1)?;
        state.last_active = Instant::now();
        drop(state);
        Some(SessionStreamReceipt {
            generation: Arc::clone(self),
            driving: false,
        })
    }

    fn is_idle_and_expired(&self, timeout: Duration) -> bool {
        let state = self.lock_state();
        state.active_streams == 0
            && !self
                .instance
                .current_delivery_fence()
                .has_active_deliveries()
            && state.last_active.elapsed() >= timeout
    }

    fn touch(&self) {
        self.lock_state().last_active = Instant::now();
    }

    fn defer_end(&self, callback: Arc<dyn Fn(SessionEndInfo) + Send + Sync>, info: SessionEndInfo) {
        let deferred = {
            let mut state = self.lock_state();
            if state.active_streams == 0 {
                Some(DeferredSessionEnd { callback, info })
            } else if state.deferred_end.is_none() {
                state.deferred_end = Some(DeferredSessionEnd { callback, info });
                None
            } else {
                tracing::error!("session generation already has a deferred end settlement");
                None
            }
        };
        if let Some(deferred) = deferred {
            deferred.settle();
        }
    }

    async fn retire(&self, settle_driven_streams: bool) {
        self.cancellation.cancel();
        self.instance
            .current_delivery_fence()
            .retire_and_wait()
            .await;
        if settle_driven_streams {
            self.wait_for_streams(false).await;
        }
    }

    /// Shutdown settlement waits for every accepted stream receipt, including
    /// legacy/custom handlers that do not publish a driven Turn terminal.
    async fn retire_all_streams(&self) {
        self.cancellation.cancel();
        self.instance
            .current_delivery_fence()
            .retire_and_wait()
            .await;
        self.wait_for_streams(true).await;
    }

    async fn wait_for_streams(&self, all_streams: bool) {
        loop {
            let settled = self.streams_settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            let is_settled = {
                let state = self.lock_state();
                if all_streams {
                    state.active_streams == 0
                } else {
                    state.active_driven_streams == 0
                }
            };
            if is_settled {
                return;
            }
            settled.await;
        }
    }
}

/// Exact ownership for one inner stream setup/consumption lifetime.
///
/// The counter is independent of the async session mutex so dropping an
/// unconsumed or partially-consumed stream releases admission synchronously.
struct SessionStreamReceipt {
    generation: Arc<SessionGeneration>,
    driving: bool,
}

impl SessionStreamReceipt {
    fn begin_driving(&mut self) -> bool {
        let mut state = self.generation.lock_state();
        if self.generation.cancellation.is_cancelled() {
            return false;
        }
        let Some(active) = state.active_driven_streams.checked_add(1) else {
            return false;
        };
        state.active_driven_streams = active;
        self.driving = true;
        true
    }
}

impl Drop for SessionStreamReceipt {
    fn drop(&mut self) {
        let (deferred, streams_settled) = {
            let mut state = self.generation.lock_state();
            state.last_active = Instant::now();
            let driven_settled = if self.driving {
                match state.active_driven_streams.checked_sub(1) {
                    Some(active) => {
                        state.active_driven_streams = active;
                        active == 0
                    }
                    None => {
                        tracing::error!("session driven-stream receipt underflow");
                        false
                    }
                }
            } else {
                false
            };
            match state.active_streams.checked_sub(1) {
                Some(active_streams) => {
                    state.active_streams = active_streams;
                    (
                        (active_streams == 0)
                            .then(|| state.deferred_end.take())
                            .flatten(),
                        driven_settled || active_streams == 0,
                    )
                }
                None => {
                    tracing::error!("session stream activity receipt underflow");
                    (None, driven_settled)
                }
            }
        };
        if streams_settled {
            self.generation.streams_settled.notify_waiters();
        }
        if let Some(deferred) = deferred {
            deferred.settle();
        }
    }
}

// ── SessionFactory ───────────────────────────────────────────────────────────

/// Session factory — creates new MessageHandler instances.
///
/// Called whenever a new session is needed, returning a brand new MessageHandler.
/// Users typically create an Agent inside a closure and wrap it as a MessageHandler.
pub trait SessionFactory: Send + Sync {
    /// Create a new message handler for one concrete session incarnation.
    fn create(&self, instance: &ChannelSessionInstance) -> Box<dyn MessageHandler>;
}

/// Closure-based SessionFactory implementation
impl<F> SessionFactory for F
where
    F: Fn(&ChannelSessionInstance) -> Box<dyn MessageHandler> + Send + Sync,
{
    fn create(&self, instance: &ChannelSessionInstance) -> Box<dyn MessageHandler> {
        self(instance)
    }
}

// ── SessionHandler ───────────────────────────────────────────────────────────

/// Session end callback parameters
pub struct SessionEndInfo {
    pub channel_id: String,
    pub chat_id: String,
    pub sender_id: String,
    /// Opaque identity of the handler incarnation that ended.
    pub incarnation_id: String,
    pub reason: SessionEndReason,
}

/// Reason for session ending
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEndReason {
    /// Reset by user command
    CommandReset,
    /// Replaced after timeout
    TimeoutReplaced,
    /// The channel closed this retained session successfully
    Shutdown,
}

/// Session management handler.
///
/// Wraps a SessionFactory, maintaining independent MessageHandler instances per user.
/// Automatically handles timeout resets and keyword-based resets.
pub struct SessionHandler {
    config: SessionConfig,
    factory: Arc<dyn SessionFactory>,
    sessions: DashMap<SessionKey, Arc<Mutex<Session>>>,
    on_session_end: Option<Arc<dyn Fn(SessionEndInfo) + Send + Sync>>,
    admission_gate: StdMutex<()>,
    admission_open: AtomicBool,
    shutdown: CancellationToken,
    durable_ingress: bool,
    durable_service: StdMutex<Option<CancellationToken>>,
}

impl SessionHandler {
    /// Create a SessionHandler.
    ///
    /// - `config`: Session configuration
    /// - `factory`: Factory function for creating new sessions
    pub fn new(config: SessionConfig, factory: impl SessionFactory + 'static) -> Self {
        Self {
            config,
            factory: Arc::new(factory),
            sessions: DashMap::new(),
            on_session_end: None,
            admission_gate: StdMutex::new(()),
            admission_open: AtomicBool::new(true),
            shutdown: CancellationToken::new(),
            durable_ingress: false,
            durable_service: StdMutex::new(None),
        }
    }

    /// Create with default configuration
    pub fn with_defaults(factory: impl SessionFactory + 'static) -> Self {
        Self::new(SessionConfig::default(), factory)
    }

    /// Declare that this factory creates durable hosts. Each original inner
    /// owner is bound once to its session child before business admission.
    pub fn with_durable_ingress(mut self) -> Self {
        self.durable_ingress = true;
        self
    }

    fn durable_service_token(&self) -> echo_core::error::Result<CancellationToken> {
        let service = self
            .durable_service
            .lock()
            .map_err(|_| ReactError::Other("channel durable service lock poisoned".into()))?;
        let token = service.as_ref().ok_or_else(|| {
            ReactError::Other("channel durable service has not been bound".into())
        })?;
        if token.is_cancelled() || !self.admission_open.load(Ordering::Acquire) {
            return Err(ReactError::Other(
                "channel durable service is closed".into(),
            ));
        }
        Ok(token.clone())
    }

    fn check_inner_binding(&self, session: &Session) -> echo_core::error::Result<()> {
        if let Some(error) = session.durable_binding_error {
            return Err(ReactError::Other(error.into()));
        }
        Ok(())
    }

    /// Set the session-end callback used for exact resource cleanup.
    ///
    /// Reset retires old delivery, cancels its stream, and waits for already
    /// admitted transport leases before publishing the replacement reply. The
    /// callback for a still-unpolled stream remains deferred until its receipt
    /// is dropped. Timeout replacement is restricted to idle generations.
    /// Callback panics are contained at the framework boundary and never
    /// propagate through stream teardown.
    pub fn with_on_session_end<F>(mut self, callback: F) -> Self
    where
        F: Fn(SessionEndInfo) + Send + Sync + 'static,
    {
        self.on_session_end = Some(Arc::new(callback));
        self
    }

    /// Get the number of currently retained sender-scoped sessions.
    ///
    /// Each distinct `(channel_id, conversation_id, sender_id)` identity counts
    /// separately, including different participants in the same group chat.
    pub fn active_sessions(&self) -> usize {
        self.sessions.len()
    }

    fn create_session(&self, key: &SessionKey, previous_incarnation_id: Option<String>) -> Session {
        let instance = ChannelSessionInstance::from_key(key, previous_incarnation_id);
        let handler: Arc<dyn MessageHandler> = Arc::from(self.factory.create(&instance));
        let service = if self.durable_ingress {
            self.durable_service_token()
        } else {
            Ok(self.shutdown.clone())
        };
        let cancellation = service
            .as_ref()
            .map(CancellationToken::child_token)
            .unwrap_or_else(|_| self.shutdown.child_token());
        let durable_binding_error = if self.durable_ingress {
            match service {
                Ok(_) => handler
                    .bind_durable_ingress(cancellation.clone())
                    .err()
                    .map(|_| "inner handler does not support durable channel ingress ownership"),
                Err(_) => Some("channel durable service is unavailable"),
            }
        } else {
            None
        };
        Session {
            handler,
            instance: instance.clone(),
            generation: Arc::new(SessionGeneration::new(instance, cancellation)),
            durable_binding_error,
        }
    }

    fn replace_closed_session(
        &self,
        key: &SessionKey,
        current: &mut Session,
        previous_incarnation_id: Option<String>,
    ) -> echo_core::error::Result<()> {
        let _gate = self.admission_gate.lock().map_err(|_| {
            ReactError::Other("channel session admission lock poisoned".to_string())
        })?;
        if !self.admission_open.load(Ordering::Acquire) {
            // The prior handler already closed. The shutdown snapshot may
            // still contain this map entry; removing it makes that snapshot
            // skip a duplicate close without publishing a new Agent.
            self.sessions.remove(key);
            return Err(ReactError::Other(
                "channel session handler is closed".to_string(),
            ));
        }
        *current = self.create_session(key, previous_incarnation_id);
        Ok(())
    }

    /// Get or create a session (atomic operation, uses DashMap entry API to prevent race conditions)
    fn get_or_create(&self, key: &SessionKey) -> echo_core::error::Result<Arc<Mutex<Session>>> {
        let _gate = self.admission_gate.lock().map_err(|_| {
            ReactError::Other("channel session admission lock poisoned".to_string())
        })?;
        if !self.admission_open.load(Ordering::Acquire) {
            return Err(ReactError::Other(
                "channel session handler is closed".to_string(),
            ));
        }
        Ok(self
            .sessions
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(self.create_session(key, None))))
            .clone())
    }

    /// Lock the authoritative map entry. A timeout prune can remove a session
    /// after `get_or_create` returns but before its async mutex is acquired, so
    /// identity must be rechecked under the same lock used by pruning.
    async fn lock_current_session(
        &self,
        key: &SessionKey,
        caller: &CancellationToken,
    ) -> echo_core::error::Result<OwnedMutexGuard<Session>> {
        loop {
            if caller.is_cancelled() {
                return Err(ReactError::Other("channel invocation cancelled".into()));
            }
            let session = self.get_or_create(key)?;
            let guard = tokio::select! {
                biased;
                () = caller.cancelled() => return Err(ReactError::Other("channel invocation cancelled".into())),
                guard = Arc::clone(&session).lock_owned() => guard,
            };
            if caller.is_cancelled() {
                return Err(ReactError::Other("channel invocation cancelled".into()));
            }
            if !self.admission_open.load(Ordering::Acquire) {
                return Err(ReactError::Other(
                    "channel session handler is closed".to_string(),
                ));
            }
            let is_current = self
                .sessions
                .get(key)
                .map(|current| Arc::ptr_eq(current.value(), &session))
                .unwrap_or(false);
            if is_current {
                return Ok(guard);
            }
        }
    }

    fn settle_session_end(
        &self,
        generation: &SessionGeneration,
        instance: ChannelSessionInstance,
        reason: SessionEndReason,
    ) {
        if let Some(ref callback) = self.on_session_end {
            let incarnation_id = instance.incarnation_id();
            generation.defer_end(
                Arc::clone(callback),
                SessionEndInfo {
                    channel_id: instance.channel_id,
                    chat_id: instance.conversation_id,
                    sender_id: instance.sender_id,
                    incarnation_id,
                    reason,
                },
            );
        }
    }

    async fn prune_expired_except(
        &self,
        requested_key: &SessionKey,
        caller: &CancellationToken,
    ) -> echo_core::error::Result<()> {
        let sessions = self
            .sessions
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect::<Vec<_>>();
        for (key, session) in sessions {
            if caller.is_cancelled() {
                return Err(ReactError::Other("channel invocation cancelled".into()));
            }
            // The requested key must be replaced under its own session mutex so
            // the new factory call receives the exact previous incarnation.
            if &key == requested_key {
                continue;
            }
            let Some(guard) = session.try_lock().ok() else {
                continue;
            };
            if guard.handler.has_pending_work()
                || !guard.generation.is_idle_and_expired(self.config.timeout)
            {
                continue;
            }
            let ended_instance = guard.instance.clone();
            let ended_generation = Arc::clone(&guard.generation);
            ended_generation.retire(false).await;
            guard.handler.close().await?;
            let removed = self
                .sessions
                .remove_if(&key, |_, current| Arc::ptr_eq(current, &session))
                .is_some();
            drop(guard);
            if removed {
                self.settle_session_end(
                    &ended_generation,
                    ended_instance,
                    SessionEndReason::TimeoutReplaced,
                );
            }
        }
        Ok(())
    }
}

impl SessionHandler {
    /// One setup/reset/expiry authority for scalar, streamed and durable calls.
    async fn prepare_session(
        &self,
        msg: &InboundMessage,
        caller: &CancellationToken,
    ) -> echo_core::error::Result<PreparedSession> {
        if caller.is_cancelled() {
            return Err(ReactError::Other("channel invocation cancelled".into()));
        }
        if self.durable_ingress {
            self.durable_service_token()?;
        }
        let key = SessionKey::from_message(msg)?;
        self.prune_expired_except(&key, caller).await?;
        let mut guard = self.lock_current_session(&key, caller).await?;
        if caller.is_cancelled() {
            return Err(ReactError::Other("channel invocation cancelled".into()));
        }
        self.check_inner_binding(&guard)?;
        let reset = self.config.is_reset(&msg.text);
        let expired = !guard.handler.has_pending_work()
            && guard.generation.is_idle_and_expired(self.config.timeout);
        let ended = if reset || expired {
            let instance = guard.instance.clone();
            let generation = Arc::clone(&guard.generation);
            generation
                .retire(reset && (self.durable_ingress || guard.handler.settles_on_cancel()))
                .await;
            guard.handler.close().await?;
            let reason = if reset {
                SessionEndReason::CommandReset
            } else {
                SessionEndReason::TimeoutReplaced
            };
            if let Err(error) =
                self.replace_closed_session(&key, &mut guard, Some(instance.incarnation_id()))
            {
                drop(guard);
                self.settle_session_end(&generation, instance, reason);
                return Err(error);
            }
            Some((generation, instance, reason))
        } else {
            None
        };
        if let Err(error) = self.check_inner_binding(&guard) {
            drop(guard);
            self.settle_prepared_end(ended);
            return Err(error);
        }
        if guard.generation.cancellation.is_cancelled() {
            drop(guard);
            self.settle_prepared_end(ended);
            return Err(ReactError::Other("channel session is closing".into()));
        }
        Ok(PreparedSession {
            guard,
            reset,
            ended,
        })
    }

    fn settle_prepared_end(
        &self,
        ended: Option<(
            Arc<SessionGeneration>,
            ChannelSessionInstance,
            SessionEndReason,
        )>,
    ) {
        if let Some((generation, instance, reason)) = ended {
            self.settle_session_end(&generation, instance, reason);
        }
    }

    fn reset_message(&self, msg: &InboundMessage, guard: &Session) -> OutboundMessage {
        OutboundMessage::new(
            &msg.channel_id,
            msg.reply_target(),
            msg.chat_type,
            &self.config.reset_reply,
        )
        .with_delivery_fence(guard.instance.current_delivery_fence())
    }

    async fn stream_invocation<'a>(
        &'a self,
        msg: InboundMessage,
        caller: CancellationToken,
        mut admitted: Option<tokio::sync::oneshot::Sender<echo_core::error::Result<()>>>,
    ) -> echo_core::error::Result<
        futures::stream::BoxStream<'a, echo_core::error::Result<OutboundMessage>>,
    > {
        use futures::stream::StreamExt;
        let PreparedSession {
            guard,
            reset,
            ended,
        } = match self.prepare_session(&msg, &caller).await {
            Ok(prepared) => prepared,
            Err(error) => {
                if let Some(admitted) = admitted.take() {
                    if let Err(result) = admitted.send(Err(error)) {
                        result?;
                    }
                    return Ok(futures::stream::empty().boxed());
                }
                return Err(error);
            }
        };
        if reset {
            let reply = self.reset_message(&msg, &guard);
            drop(guard);
            self.settle_prepared_end(ended);
            if let Some(admitted) = admitted.take() {
                let _ = admitted.send(Ok(()));
            }
            return Ok(futures::stream::once(async move { Ok(reply) }).boxed());
        }
        let handler = guard.handler.clone();
        let settles_on_cancel = handler.settles_on_cancel();
        let generation = Arc::clone(&guard.generation);
        let delivery_fence = guard.instance.current_delivery_fence();
        let cancellation = generation.cancellation.child_token();
        let Some(stream_receipt) = generation.begin() else {
            drop(guard);
            self.settle_prepared_end(ended);
            let error = ReactError::Other("session active stream capacity exhausted".into());
            if let Some(admitted) = admitted.take() {
                if let Err(result) = admitted.send(Err(error)) {
                    result?;
                }
                return Ok(futures::stream::empty().boxed());
            }
            return Err(error);
        };
        drop(guard);
        self.settle_prepared_end(ended);
        let stream = async_stream::stream! {
            let mut stream_receipt = Some(stream_receipt);
            if settles_on_cancel && !stream_receipt.as_mut().is_some_and(SessionStreamReceipt::begin_driving) {
                drop(stream_receipt.take());
                if let Some(admitted) = admitted.take()
                    && let Err(Err(error)) = admitted.send(Err(ReactError::Other("session stream retired before setup".into()))) { yield Err(error); }
                return;
            }
            let setup = super::manager::drive_call(
                handler.handle_stream_with_cancel(msg, cancellation.clone()),
                &cancellation, &caller, settles_on_cancel,
            ).await;
            let mut inner = match setup {
                Ok(stream) => {
                    if let Some(admitted) = admitted.take() { let _ = admitted.send(Ok(())); }
                    stream
                },
                Err(error) => {
                    drop(stream_receipt.take());
                    if let Some(admitted) = admitted.take() {
                        if let Err(Err(error)) = admitted.send(Err(error)) { yield Err(error); }
                        return;
                    }
                    if cancellation.is_cancelled() { return; }
                    yield Err(error);
                    return;
                }
            };
            loop {
                let item = super::manager::drive_call(
                    async { Ok(inner.next().await) }, &cancellation, &caller, settles_on_cancel,
                ).await.unwrap_or(None);
                let Some(item) = item else { break; };
                match item {
                    Ok(message) => {
                        if cancellation.is_cancelled() { continue; }
                        yield Ok(message.with_delivery_fence(delivery_fence.clone()));
                    }
                    Err(error) => {
                        drop(inner);
                        drop(stream_receipt.take());
                        yield Err(error);
                        return;
                    }
                }
            }
            drop(inner);
            drop(stream_receipt.take());
        };
        Ok(stream.boxed())
    }
}

#[async_trait]
impl MessageHandler for SessionHandler {
    fn has_pending_work(&self) -> bool {
        self.sessions.iter().any(|entry| {
            entry
                .value()
                .try_lock()
                .map_or(true, |session| session.handler.has_pending_work())
        })
    }

    async fn handle(&self, msg: InboundMessage) -> echo_core::error::Result<OutboundMessage> {
        self.handle_with_cancel(msg, CancellationToken::new()).await
    }

    // The wrapper performs legacy-drop or driven-drain itself for each original
    // inner handler. An outer Channel driver must not prematurely drop it.
    fn settles_on_cancel(&self) -> bool {
        true
    }

    async fn handle_with_cancel(
        &self,
        msg: InboundMessage,
        caller: CancellationToken,
    ) -> echo_core::error::Result<OutboundMessage> {
        let PreparedSession {
            guard,
            reset,
            ended,
        } = self.prepare_session(&msg, &caller).await?;
        if reset {
            let reply = self.reset_message(&msg, &guard);
            drop(guard);
            self.settle_prepared_end(ended);
            return Ok(reply);
        }
        self.settle_prepared_end(ended);
        // Scalar legacy calls retain the original sender mutex through the call.
        guard.generation.touch();
        let cancellation = guard.generation.cancellation.child_token();
        let result = super::manager::drive_call(
            guard.handler.handle_with_cancel(msg, cancellation.clone()),
            &cancellation,
            &caller,
            guard.handler.settles_on_cancel(),
        )
        .await;
        guard.generation.touch();
        result.map(|message| message.with_delivery_fence(guard.instance.current_delivery_fence()))
    }

    async fn handle_stream<'a>(
        &'a self,
        msg: InboundMessage,
    ) -> echo_core::error::Result<
        futures::stream::BoxStream<'a, echo_core::error::Result<OutboundMessage>>,
    > {
        self.handle_stream_with_cancel(msg, CancellationToken::new())
            .await
    }

    async fn handle_stream_with_cancel<'a>(
        &'a self,
        msg: InboundMessage,
        caller: CancellationToken,
    ) -> echo_core::error::Result<
        futures::stream::BoxStream<'a, echo_core::error::Result<OutboundMessage>>,
    > {
        self.stream_invocation(msg, caller, None).await
    }

    async fn handle_stream_with_admission<'a>(
        &'a self,
        msg: InboundMessage,
        caller: CancellationToken,
        admitted: tokio::sync::oneshot::Sender<echo_core::error::Result<()>>,
    ) -> echo_core::error::Result<
        futures::stream::BoxStream<'a, echo_core::error::Result<OutboundMessage>>,
    > {
        self.stream_invocation(msg, caller, Some(admitted)).await
    }

    fn bind_durable_ingress(
        &self,
        service_cancel: CancellationToken,
    ) -> echo_core::error::Result<()> {
        let _gate = self
            .admission_gate
            .lock()
            .map_err(|_| ReactError::Other("channel session admission lock poisoned".into()))?;
        if !self.durable_ingress {
            return Err(ReactError::Other(
                "session factory has not opted into durable ingress".into(),
            ));
        }
        if !self.admission_open.load(Ordering::Acquire)
            || self.shutdown.is_cancelled()
            || service_cancel.is_cancelled()
            || !self.sessions.is_empty()
        {
            return Err(ReactError::Other(
                "channel durable service cannot be rebound or revived".into(),
            ));
        }
        let mut service = self
            .durable_service
            .lock()
            .map_err(|_| ReactError::Other("channel durable service lock poisoned".into()))?;
        if service.is_some() {
            return Err(ReactError::Other(
                "channel durable service is already bound".into(),
            ));
        }
        *service = Some(service_cancel);
        Ok(())
    }

    async fn admit_with_ingress(
        &self,
        msg: InboundMessage,
        caller: CancellationToken,
        receipt: super::types::ChannelIngressReceipt,
    ) -> echo_core::error::Result<()> {
        if !self.durable_ingress {
            return Err(ReactError::Other(
                "session factory has not opted into durable ingress".into(),
            ));
        }
        let PreparedSession {
            guard,
            reset,
            ended,
        } = self.prepare_session(&msg, &caller).await?;
        let handler = Arc::clone(&guard.handler);
        let cancellation = guard.generation.cancellation.child_token();
        let Some(mut invocation) = guard.generation.begin() else {
            drop(guard);
            self.settle_prepared_end(ended);
            return Err(ReactError::Other(
                "session active admission capacity exhausted".into(),
            ));
        };
        if !invocation.begin_driving() {
            drop(guard);
            self.settle_prepared_end(ended);
            return Err(ReactError::Other(
                "channel durable admission is closing".into(),
            ));
        }
        let reset_reply = reset.then(|| {
            self.reset_message(&msg, &guard)
                .with_reply_to(msg.message_id.clone())
        });
        drop(guard);
        self.settle_prepared_end(ended);
        if let Some(reply) = reset_reply {
            // Reset already settled its original owner. Delivery remains a
            // separate real receipt through this same inner host's sender.
            receipt.publish(super::types::ChannelIngressDisposition::ControlHandled);
            return super::manager::drive_call(
                handler.reply_with_cancel(reply, cancellation.clone()),
                &cancellation,
                &caller,
                true,
            )
            .await;
        }
        // Opt-in admission is physically settled, independent of the legacy
        // stream cancellation declaration. The original receipt retains it.
        super::manager::drive_call(
            handler.admit_with_ingress(msg, cancellation.clone(), receipt),
            &cancellation,
            &caller,
            true,
        )
        .await
    }

    async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
        // reply is handled by the channel wrapper; passthrough here
        // No additional operations needed at the SessionHandler level
        Ok(())
    }

    async fn close(&self) -> echo_core::error::Result<()> {
        let sessions = {
            let _gate = self.admission_gate.lock().map_err(|_| {
                ReactError::Other("channel session admission lock poisoned".to_string())
            })?;
            self.admission_open.store(false, Ordering::Release);
            self.shutdown.cancel();
            if let Some(service) = self
                .durable_service
                .lock()
                .map_err(|_| ReactError::Other("channel durable service lock poisoned".into()))?
                .as_ref()
            {
                service.cancel();
            }
            self.sessions
                .iter()
                .map(|entry| (entry.key().clone(), entry.value().clone()))
                .collect::<Vec<_>>()
        };
        let mut failures = Vec::new();
        for (key, session) in sessions {
            let guard = session.lock().await;
            if !self
                .sessions
                .get(&key)
                .is_some_and(|entry| Arc::ptr_eq(entry.value(), &session))
            {
                continue;
            }
            guard.generation.retire_all_streams().await;
            match guard.handler.close().await {
                Ok(()) => {
                    // A successful close physically releases this incarnation.
                    // Only the owner that removed its own map entry may publish
                    // the end, so a concurrent replacement never loses its new
                    // current incarnation or receives a duplicate settlement.
                    let removed = self
                        .sessions
                        .remove_if(&key, |_, current| Arc::ptr_eq(current, &session))
                        .is_some();
                    if removed {
                        let instance = guard.instance.clone();
                        let generation = Arc::clone(&guard.generation);
                        // Drop the session mutex and map reference before the
                        // synchronous callback; no await separates removal from
                        // the single end notification.
                        drop(guard);
                        self.settle_session_end(&generation, instance, SessionEndReason::Shutdown);
                    }
                }
                Err(error) => failures.push(error.to_string()),
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(ReactError::Other(format!(
                "channel session Agent close failed: {}",
                failures.join("; ")
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use echo_core::error::ReactError;
    use futures::stream::{BoxStream, StreamExt};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tokio::sync::Notify;
    use tokio::time::timeout;

    const TEST_TIMEOUT: Duration = Duration::from_secs(2);

    /// 测试用 inner handler:override handle_stream 产 2 条分段,记录调用次数。
    struct TwoChunkHandler {
        call_count: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl MessageHandler for TwoChunkHandler {
        async fn handle(&self, msg: InboundMessage) -> echo_core::error::Result<OutboundMessage> {
            Ok(OutboundMessage::new(
                &msg.channel_id,
                msg.reply_target(),
                msg.chat_type,
                "fallback",
            ))
        }
        async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
            Ok(())
        }
        async fn handle_stream<'a>(
            &'a self,
            msg: InboundMessage,
        ) -> echo_core::error::Result<BoxStream<'a, echo_core::error::Result<OutboundMessage>>>
        {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            let (ch, to, ct) = (msg.channel_id, msg.chat_id, msg.chat_type);
            let s = futures::stream::iter(vec![
                Ok(OutboundMessage::new(&ch, &to, ct, "chunk1")),
                Ok(OutboundMessage::new(&ch, &to, ct, "chunk2")),
            ]);
            Ok(s.boxed())
        }
    }

    struct TwoChunkFactory {
        counter: Arc<AtomicUsize>,
    }
    impl SessionFactory for TwoChunkFactory {
        fn create(&self, _instance: &ChannelSessionInstance) -> Box<dyn MessageHandler> {
            Box::new(TwoChunkHandler {
                call_count: self.counter.clone(),
            })
        }
    }

    struct ConcurrentStreamHandler {
        parked_started: Arc<Notify>,
        release_parked: Arc<Notify>,
    }

    #[async_trait]
    impl MessageHandler for ConcurrentStreamHandler {
        async fn handle(&self, msg: InboundMessage) -> echo_core::error::Result<OutboundMessage> {
            Ok(OutboundMessage::new(
                &msg.channel_id,
                msg.reply_target(),
                msg.chat_type,
                &msg.text,
            ))
        }

        async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
            Ok(())
        }

        async fn handle_stream<'a>(
            &'a self,
            msg: InboundMessage,
        ) -> echo_core::error::Result<BoxStream<'a, echo_core::error::Result<OutboundMessage>>>
        {
            let channel_id = msg.channel_id;
            let chat_id = msg.chat_id;
            let chat_type = msg.chat_type;
            let text = msg.text;
            if text == "park" {
                let parked_started = self.parked_started.clone();
                let release_parked = self.release_parked.clone();
                return Ok(async_stream::stream! {
                    parked_started.notify_one();
                    release_parked.notified().await;
                    yield Ok(OutboundMessage::new(
                        &channel_id,
                        &chat_id,
                        chat_type,
                        "parked-complete",
                    ));
                }
                .boxed());
            }
            if text == "fail" {
                return Err(ReactError::Other("stream setup failed".to_string()));
            }
            if text == "empty" {
                return Ok(futures::stream::empty().boxed());
            }
            Ok(futures::stream::once(async move {
                Ok(OutboundMessage::new(
                    &channel_id,
                    &chat_id,
                    chat_type,
                    &text,
                ))
            })
            .boxed())
        }
    }

    struct ConcurrentStreamFactory {
        parked_started: Arc<Notify>,
        release_parked: Arc<Notify>,
    }

    impl SessionFactory for ConcurrentStreamFactory {
        fn create(&self, _instance: &ChannelSessionInstance) -> Box<dyn MessageHandler> {
            Box::new(ConcurrentStreamHandler {
                parked_started: self.parked_started.clone(),
                release_parked: self.release_parked.clone(),
            })
        }
    }

    struct SetupBlockingHandler {
        setup_started: Arc<Notify>,
        release_setup: Arc<Notify>,
    }

    #[async_trait]
    impl MessageHandler for SetupBlockingHandler {
        async fn handle(&self, msg: InboundMessage) -> echo_core::error::Result<OutboundMessage> {
            Ok(OutboundMessage::new(
                &msg.channel_id,
                msg.reply_target(),
                msg.chat_type,
                "fallback",
            ))
        }

        async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
            Ok(())
        }

        async fn handle_stream<'a>(
            &'a self,
            _msg: InboundMessage,
        ) -> echo_core::error::Result<BoxStream<'a, echo_core::error::Result<OutboundMessage>>>
        {
            self.setup_started.notify_one();
            self.release_setup.notified().await;
            Ok(futures::stream::empty().boxed())
        }
    }

    struct SetupBlockingFactory {
        setup_started: Arc<Notify>,
        release_setup: Arc<Notify>,
    }

    impl SessionFactory for SetupBlockingFactory {
        fn create(&self, _instance: &ChannelSessionInstance) -> Box<dyn MessageHandler> {
            Box::new(SetupBlockingHandler {
                setup_started: Arc::clone(&self.setup_started),
                release_setup: Arc::clone(&self.release_setup),
            })
        }
    }

    struct GenerationalStreamHandler {
        generation: usize,
        hitl_pending: AtomicBool,
        parked_started: Arc<Notify>,
        release_parked: Arc<Notify>,
    }

    struct PanicStream;

    impl futures::Stream for PanicStream {
        type Item = echo_core::error::Result<OutboundMessage>;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            // Deliberate test-only unwind validates receipt cleanup during panic propagation.
            std::panic::resume_unwind(Box::new("session stream panic fixture"))
        }
    }

    #[async_trait]
    impl MessageHandler for GenerationalStreamHandler {
        async fn handle(&self, msg: InboundMessage) -> echo_core::error::Result<OutboundMessage> {
            Ok(OutboundMessage::new(
                &msg.channel_id,
                msg.reply_target(),
                msg.chat_type,
                format!("generation-{}:{}", self.generation, msg.text),
            ))
        }

        async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
            Ok(())
        }

        async fn handle_stream<'a>(
            &'a self,
            msg: InboundMessage,
        ) -> echo_core::error::Result<BoxStream<'a, echo_core::error::Result<OutboundMessage>>>
        {
            if msg.text == "fail" {
                return Err(ReactError::Other("stream setup failed".to_string()));
            }
            if msg.text == "panic" {
                return Ok(PanicStream.boxed());
            }

            let generation = self.generation;
            let channel_id = msg.channel_id;
            let chat_id = msg.chat_id;
            let chat_type = msg.chat_type;
            let text = msg.text;
            if text == "park" {
                self.hitl_pending.store(true, Ordering::Release);
                let hitl_pending = &self.hitl_pending;
                let parked_started = self.parked_started.clone();
                let release_parked = self.release_parked.clone();
                return Ok(async_stream::stream! {
                    parked_started.notify_one();
                    release_parked.notified().await;
                    hitl_pending.store(false, Ordering::Release);
                    yield Ok(OutboundMessage::new(
                        &channel_id,
                        &chat_id,
                        chat_type,
                        format!("generation-{generation}:parked-complete"),
                    ));
                }
                .boxed());
            }
            if text == "item-fail" {
                return Ok(futures::stream::once(async {
                    Err(ReactError::Other("stream item failed".to_string()))
                })
                .boxed());
            }

            let output = if text == "state" && self.hitl_pending.load(Ordering::Acquire) {
                format!("generation-{generation}:hitl-pending")
            } else {
                format!("generation-{generation}:{text}")
            };

            Ok(futures::stream::once(async move {
                Ok(OutboundMessage::new(
                    &channel_id,
                    &chat_id,
                    chat_type,
                    output,
                ))
            })
            .boxed())
        }
    }

    struct GenerationalStreamFactory {
        created: Arc<AtomicUsize>,
        parked_started: Arc<Notify>,
        release_parked: Arc<Notify>,
    }

    impl SessionFactory for GenerationalStreamFactory {
        fn create(&self, _instance: &ChannelSessionInstance) -> Box<dyn MessageHandler> {
            let generation = self
                .created
                .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                    current.checked_add(1)
                })
                .map(|previous| previous.saturating_add(1))
                .unwrap_or(usize::MAX);
            Box::new(GenerationalStreamHandler {
                generation,
                hitl_pending: AtomicBool::new(false),
                parked_started: self.parked_started.clone(),
                release_parked: self.release_parked.clone(),
            })
        }
    }

    struct SenderScopedHandler {
        instance_id: usize,
        mode: StdMutex<&'static str>,
        hitl_pending: AtomicBool,
        parked_started: Arc<Notify>,
        release_parked: Arc<Notify>,
    }

    impl SenderScopedHandler {
        fn lock_mode(&self) -> StdMutexGuard<'_, &'static str> {
            match self.mode.lock() {
                Ok(mode) => mode,
                Err(poisoned) => poisoned.into_inner(),
            }
        }

        fn state_text(&self) -> String {
            format!(
                "handler={};mode={};hitl={}",
                self.instance_id,
                *self.lock_mode(),
                self.hitl_pending.load(Ordering::Acquire)
            )
        }
    }

    #[async_trait]
    impl MessageHandler for SenderScopedHandler {
        async fn handle(&self, msg: InboundMessage) -> echo_core::error::Result<OutboundMessage> {
            match msg.text.as_str() {
                "park-handle" => {
                    self.parked_started.notify_one();
                    self.release_parked.notified().await;
                }
                "task-hitl" => {
                    *self.lock_mode() = "task";
                    self.hitl_pending.store(true, Ordering::Release);
                }
                "review" => {
                    *self.lock_mode() = "review";
                    self.hitl_pending.store(false, Ordering::Release);
                }
                _ => {}
            }
            Ok(OutboundMessage::new(
                &msg.channel_id,
                msg.reply_target(),
                msg.chat_type,
                self.state_text(),
            ))
        }

        async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
            Ok(())
        }
    }

    struct SenderScopedFactory {
        created: Arc<AtomicUsize>,
        parked_started: Arc<Notify>,
        release_parked: Arc<Notify>,
    }

    impl SessionFactory for SenderScopedFactory {
        fn create(&self, _instance: &ChannelSessionInstance) -> Box<dyn MessageHandler> {
            let instance_id = self
                .created
                .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                    current.checked_add(1)
                })
                .map(|previous| previous.saturating_add(1))
                .unwrap_or(usize::MAX);
            Box::new(SenderScopedHandler {
                instance_id,
                mode: StdMutex::new("chat"),
                hitl_pending: AtomicBool::new(false),
                parked_started: self.parked_started.clone(),
                release_parked: self.release_parked.clone(),
            })
        }
    }

    fn group_message(sender_id: &str, text: &str, message_id: &str) -> InboundMessage {
        scoped_group_message("qq", sender_id, "shared-group", text, message_id)
    }

    fn scoped_group_message(
        channel_id: &str,
        sender_id: &str,
        conversation_id: &str,
        text: &str,
        message_id: &str,
    ) -> InboundMessage {
        InboundMessage::new(
            channel_id,
            sender_id,
            conversation_id,
            ChatType::Group,
            text,
            message_id,
        )
    }

    async fn group_handle_text(
        handler: &SessionHandler,
        sender_id: &str,
        text: &str,
        message_id: &str,
    ) -> Result<String, String> {
        handler
            .handle(group_message(sender_id, text, message_id))
            .await
            .map(|message| message.text)
            .map_err(|error| error.to_string())
    }

    async fn group_stream_text(
        handler: &SessionHandler,
        sender_id: &str,
        text: &str,
        message_id: &str,
    ) -> Result<String, String> {
        stream_message_text(handler, group_message(sender_id, text, message_id)).await
    }

    async fn stream_message_text(
        handler: &SessionHandler,
        message: InboundMessage,
    ) -> Result<String, String> {
        let sender_id = message.sender_id.clone();
        let mut stream = handler
            .handle_stream(message)
            .await
            .map_err(|error| error.to_string())?;
        let message = timeout(TEST_TIMEOUT, stream.next())
            .await
            .map_err(|_| format!("group stream timed out for {sender_id}"))?
            .ok_or_else(|| format!("group stream closed without output for {sender_id}"))?
            .map_err(|error| error.to_string())?;
        if timeout(TEST_TIMEOUT, stream.next())
            .await
            .map_err(|_| format!("group stream did not close for {sender_id}"))?
            .is_some()
        {
            return Err(format!(
                "group stream returned extra output for {sender_id}"
            ));
        }
        Ok(message.text)
    }

    async fn generation_for_message(
        handler: &SessionHandler,
        message: &InboundMessage,
    ) -> Result<Arc<SessionGeneration>, String> {
        let key = SessionKey::from_message(message).map_err(|error| error.to_string())?;
        let session = handler
            .sessions
            .get(&key)
            .map(|entry| entry.value().clone())
            .ok_or_else(|| "scoped test session was not registered".to_string())?;
        let guard = session.lock().await;
        Ok(Arc::clone(&guard.generation))
    }

    fn sender_scoped_handler() -> (
        Arc<SessionHandler>,
        Arc<AtomicUsize>,
        Arc<Notify>,
        Arc<Notify>,
    ) {
        let created = Arc::new(AtomicUsize::new(0));
        let parked_started = Arc::new(Notify::new());
        let release_parked = Arc::new(Notify::new());
        let handler = Arc::new(SessionHandler::new(
            SessionConfig::default(),
            SenderScopedFactory {
                created: created.clone(),
                parked_started: parked_started.clone(),
                release_parked: release_parked.clone(),
            },
        ));
        (handler, created, parked_started, release_parked)
    }

    fn test_message(text: &str, message_id: &str) -> InboundMessage {
        InboundMessage::new("qq", "u1", "c1", ChatType::Direct, text, message_id)
    }

    async fn single_stream_text(
        handler: &SessionHandler,
        text: &str,
        message_id: &str,
    ) -> Result<String, String> {
        let mut stream = handler
            .handle_stream(test_message(text, message_id))
            .await
            .map_err(|error| error.to_string())?;
        let first = timeout(TEST_TIMEOUT, stream.next())
            .await
            .map_err(|_| format!("stream timed out for {text}"))?
            .ok_or_else(|| format!("stream closed without an item for {text}"))?
            .map_err(|error| error.to_string())?;
        let trailing = timeout(TEST_TIMEOUT, stream.next())
            .await
            .map_err(|_| format!("stream did not close for {text}"))?;
        if trailing.is_some() {
            return Err(format!("stream returned more than one item for {text}"));
        }
        Ok(first.text)
    }

    async fn parked_stream_text(handler: Arc<SessionHandler>) -> Result<String, String> {
        let mut stream = handler
            .handle_stream(test_message("park", "parked"))
            .await
            .map_err(|error| error.to_string())?;
        let first = stream
            .next()
            .await
            .ok_or_else(|| "parked stream closed without an item".to_string())?
            .map_err(|error| error.to_string())?;
        if stream.next().await.is_some() {
            return Err("parked stream returned more than one item".to_string());
        }
        Ok(first.text)
    }

    async fn current_test_generation(
        handler: &SessionHandler,
    ) -> Result<Arc<SessionGeneration>, String> {
        let key = SessionKey {
            channel_id: "qq".to_string(),
            conversation_id: "c1".to_string(),
            sender_id: "u1".to_string(),
        };
        let session = handler
            .sessions
            .get(&key)
            .map(|entry| entry.value().clone())
            .ok_or_else(|| "test session was not registered".to_string())?;
        let guard = session.lock().await;
        Ok(Arc::clone(&guard.generation))
    }

    fn mark_generation_expired(
        generation: &SessionGeneration,
        timeout: Duration,
    ) -> Result<Instant, String> {
        let expired_at = Instant::now()
            .checked_sub(timeout.saturating_add(Duration::from_secs(1)))
            .ok_or_else(|| "test clock could not represent an expired session".to_string())?;
        generation.lock_state().last_active = expired_at;
        Ok(expired_at)
    }

    fn generation_snapshot(generation: &SessionGeneration) -> (usize, Instant) {
        let state = generation.lock_state();
        (state.active_streams, state.last_active)
    }

    async fn mark_test_session_expired(handler: &SessionHandler) -> Result<Instant, String> {
        let generation = current_test_generation(handler).await?;
        mark_generation_expired(&generation, handler.config.timeout)
    }

    #[tokio::test]
    async fn session_handler_handle_stream_forwards_inner_chunks() -> Result<(), String> {
        let counter = Arc::new(AtomicUsize::new(0));
        let sh = SessionHandler::new(
            SessionConfig::default(),
            TwoChunkFactory {
                counter: counter.clone(),
            },
        );

        // 正常消息:应透传到 inner 的 handle_stream,产 2 条
        let msg = InboundMessage::new("qq", "u1", "c1", ChatType::Direct, "hi", "m1");
        let mut stream = sh
            .handle_stream(msg)
            .await
            .map_err(|error| error.to_string())?;
        let c1 = stream
            .next()
            .await
            .ok_or_else(|| "missing first chunk".to_string())?
            .map_err(|error| error.to_string())?;
        let c2 = stream
            .next()
            .await
            .ok_or_else(|| "missing second chunk".to_string())?
            .map_err(|error| error.to_string())?;
        if c1.text != "chunk1" || c2.text != "chunk2" {
            return Err("inner stream chunks were not forwarded in order".to_string());
        }
        if stream.next().await.is_some() {
            return Err("inner stream returned an unexpected third chunk".to_string());
        }
        if counter.load(Ordering::SeqCst) != 1 {
            return Err("inner handle_stream was not called exactly once".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn session_handler_handle_stream_reset_short_circuits() -> Result<(), String> {
        let counter = Arc::new(AtomicUsize::new(0));
        let sh = SessionHandler::new(
            SessionConfig::default(),
            TwoChunkFactory {
                counter: counter.clone(),
            },
        );

        // reset 命令(默认 reset_keywords 含 "reset chat"):短路返 reset_reply,不调 inner
        let msg = InboundMessage::new("qq", "u1", "c1", ChatType::Direct, "reset chat", "m1");
        let mut stream = sh
            .handle_stream(msg)
            .await
            .map_err(|error| error.to_string())?;
        let only = stream
            .next()
            .await
            .ok_or_else(|| "reset stream closed without a reply".to_string())?
            .map_err(|error| error.to_string())?;
        if only.text != SessionConfig::default().reset_reply {
            return Err("reset stream returned the wrong reply".to_string());
        }
        if stream.next().await.is_some() {
            return Err("reset stream returned an unexpected second item".to_string());
        }
        if counter.load(Ordering::SeqCst) != 0 {
            return Err("reset command reached the inner handler".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn same_group_conversation_uses_one_session_per_sender() -> Result<(), String> {
        let (handler, created, _, _) = sender_scoped_handler();

        let alice = group_stream_text(&handler, "alice", "task-hitl", "m1").await?;
        let bob = group_stream_text(&handler, "bob", "state", "m2").await?;
        if alice != "handler=1;mode=task;hitl=true" {
            return Err(format!(
                "alice state was not retained by her handler: {alice}"
            ));
        }
        if bob != "handler=2;mode=chat;hitl=false" {
            return Err(format!("bob inherited alice mode or HITL state: {bob}"));
        }
        if handler.active_sessions() != 2 || created.load(Ordering::Acquire) != 2 {
            return Err("same group conversation did not create two sender sessions".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn different_group_senders_do_not_share_the_session_mutex() -> Result<(), String> {
        let (handler, _, parked_started, release_parked) = sender_scoped_handler();
        let alice_handler = handler.clone();
        let alice = tokio::spawn(async move {
            alice_handler
                .handle(group_message("alice", "park-handle", "m1"))
                .await
                .map_err(|error| error.to_string())
        });
        timeout(TEST_TIMEOUT, parked_started.notified())
            .await
            .map_err(|_| "alice did not acquire and park her session mutex".to_string())?;

        let bob = timeout(
            TEST_TIMEOUT,
            group_handle_text(&handler, "bob", "state", "m2"),
        )
        .await
        .map_err(|_| "bob was blocked by alice's session mutex".to_string())??;
        if bob != "handler=2;mode=chat;hitl=false" {
            return Err(format!("bob ran against the wrong handler: {bob}"));
        }

        release_parked.notify_one();
        let alice = timeout(TEST_TIMEOUT, alice)
            .await
            .map_err(|_| "alice did not finish after release".to_string())?
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        if alice.text != "handler=1;mode=chat;hitl=false" {
            return Err(format!(
                "alice resumed with the wrong handler: {}",
                alice.text
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn sender_reset_does_not_replace_another_group_member_session() -> Result<(), String> {
        let (handler, created, _, _) = sender_scoped_handler();
        let alice_before = group_stream_text(&handler, "alice", "task-hitl", "m1").await?;
        let bob_before = group_stream_text(&handler, "bob", "review", "m2").await?;
        if alice_before != "handler=1;mode=task;hitl=true"
            || bob_before != "handler=2;mode=review;hitl=false"
        {
            return Err("test sessions were not initialized independently".to_string());
        }

        let reset = group_stream_text(&handler, "alice", "reset chat", "m3").await?;
        if reset != handler.config.reset_reply {
            return Err("alice reset did not return the configured reply".to_string());
        }
        let alice_after = group_stream_text(&handler, "alice", "state", "m4").await?;
        let bob_after = group_stream_text(&handler, "bob", "state", "m5").await?;
        if alice_after != "handler=3;mode=chat;hitl=false" {
            return Err(format!(
                "alice reset did not create a clean handler: {alice_after}"
            ));
        }
        if bob_after != "handler=2;mode=review;hitl=false" {
            return Err(format!("alice reset replaced bob's handler: {bob_after}"));
        }
        if handler.active_sessions() != 2 || created.load(Ordering::Acquire) != 3 {
            return Err("sender reset changed the group session cardinality".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn same_sender_reuses_mode_and_hitl_session_state() -> Result<(), String> {
        let (handler, created, _, _) = sender_scoped_handler();
        let initial = group_stream_text(&handler, "alice", "task-hitl", "m1").await?;
        let reused = group_stream_text(&handler, "alice", "state", "m2").await?;
        if initial != "handler=1;mode=task;hitl=true" || reused != initial {
            return Err(format!(
                "same sender did not reuse state: {initial} -> {reused}"
            ));
        }
        if handler.active_sessions() != 1 || created.load(Ordering::Acquire) != 1 {
            return Err("same sender created more than one session".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn application_rotation_remains_authoritative_through_timeout_replacement()
    -> Result<(), String> {
        let instances = Arc::new(StdMutex::new(Vec::<ChannelSessionInstance>::new()));
        let factory_instances = Arc::clone(&instances);
        let ended = Arc::new(StdMutex::new(Vec::<String>::new()));
        let callback_ended = Arc::clone(&ended);
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = SessionHandler::new(
            SessionConfig::default().with_timeout(Duration::from_secs(60)),
            move |instance: &ChannelSessionInstance| -> Box<dyn MessageHandler> {
                match factory_instances.lock() {
                    Ok(mut instances) => instances.push(instance.clone()),
                    Err(poisoned) => poisoned.into_inner().push(instance.clone()),
                }
                Box::new(TwoChunkHandler {
                    call_count: Arc::clone(&calls),
                })
            },
        )
        .with_on_session_end(move |info| match callback_ended.lock() {
            Ok(mut ended) => ended.push(info.incarnation_id),
            Err(poisoned) => poisoned.into_inner().push(info.incarnation_id),
        });

        handler
            .handle(test_message("first", "m1"))
            .await
            .map_err(|error| error.to_string())?;
        handler
            .handle(test_message("same", "m2"))
            .await
            .map_err(|error| error.to_string())?;
        let first_instance = match instances.lock() {
            Ok(instances) => instances
                .first()
                .cloned()
                .ok_or_else(|| "factory did not receive the first instance".to_string())?,
            Err(poisoned) => poisoned
                .into_inner()
                .first()
                .cloned()
                .ok_or_else(|| "factory did not receive the first instance".to_string())?,
        };
        let first_incarnation = first_instance.incarnation_id();
        let rotation = first_instance.rotate();
        if rotation.previous_incarnation_id() != first_incarnation
            || rotation.incarnation_id() == first_incarnation
            || first_instance.incarnation_id() != rotation.incarnation_id()
        {
            return Err("application rotation did not update the shared authority".to_string());
        }
        if match instances.lock() {
            Ok(instances) => instances.len(),
            Err(poisoned) => poisoned.into_inner().len(),
        } != 1
        {
            return Err("same sender did not reuse its original instance".to_string());
        }

        mark_test_session_expired(&handler).await?;
        handler
            .handle(test_message("after-timeout", "m3"))
            .await
            .map_err(|error| error.to_string())?;
        let replacement_instance = match instances.lock() {
            Ok(instances) => instances.get(1).cloned(),
            Err(poisoned) => poisoned.into_inner().get(1).cloned(),
        }
        .ok_or_else(|| "timeout did not create a replacement instance".to_string())?;
        let replacement_incarnation = replacement_instance.incarnation_id();
        if replacement_incarnation == first_incarnation
            || replacement_incarnation == rotation.incarnation_id()
        {
            return Err("timeout reused an earlier incarnation".to_string());
        }
        if replacement_instance.previous_incarnation_id() != Some(rotation.incarnation_id()) {
            return Err("replacement factory lost the exact previous incarnation".to_string());
        }
        let ended_incarnations = match ended.lock() {
            Ok(ended) => ended.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        if ended_incarnations.len() != 1
            || ended_incarnations.first().map(String::as_str) != Some(rotation.incarnation_id())
        {
            return Err(format!(
                "timeout callback reported stale incarnation: {ended_incarnations:?}"
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn framework_reset_waits_for_delivery_admitted_before_application_rotation()
    -> Result<(), String> {
        let handler = Arc::new(SessionHandler::new(
            SessionConfig::default()
                .with_reset_keywords(vec!["framework-reset".to_string()])
                .with_command_prefix(None),
            TwoChunkFactory {
                counter: Arc::new(AtomicUsize::new(0)),
            },
        ));
        let first = handler
            .handle(test_message("first", "m1"))
            .await
            .map_err(|error| error.to_string())?;
        let permit = first
            .begin_delivery()
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "session output had no delivery fence".to_string())?;

        let key = SessionKey::from_message(&test_message("probe", "probe"))
            .map_err(|error| error.to_string())?;
        let session = handler
            .sessions
            .get(&key)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| "session was not registered".to_string())?;
        let instance = session.lock().await.instance.clone();
        let _rotation = instance.rotate();

        let reset_started = Arc::new(Notify::new());
        let reset_handler = Arc::clone(&handler);
        let reset_started_task = Arc::clone(&reset_started);
        let reset = tokio::spawn(async move {
            reset_started_task.notify_one();
            single_stream_text(&reset_handler, "framework-reset", "m2").await
        });
        reset_started.notified().await;
        tokio::task::yield_now().await;
        if reset.is_finished() {
            return Err("reset ignored delivery admitted before application rotation".to_string());
        }

        drop(permit);
        let reset_reply = timeout(TEST_TIMEOUT, reset)
            .await
            .map_err(|_| "reset did not settle after old delivery".to_string())?
            .map_err(|error| format!("reset task failed: {error}"))??;
        if reset_reply != SessionConfig::default().reset_reply {
            return Err("reset returned an unexpected acknowledgement".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn missing_or_unknown_sender_identity_fails_closed() -> Result<(), String> {
        let (handler, created, _, _) = sender_scoped_handler();
        for sender_id in ["", "   ", "unknown", "UNKNOWN", " alice "] {
            let result = handler
                .handle_stream(group_message(sender_id, "state", "m1"))
                .await;
            if !matches!(result, Err(ReactError::Channel(ref error)) if matches!(error.as_ref(), echo_core::error::ChannelError::Other(message) if message.contains("sender_id")))
            {
                return Err(format!("invalid sender was not rejected: {sender_id:?}"));
            }
        }
        if handler.active_sessions() != 0 || created.load(Ordering::Acquire) != 0 {
            return Err("invalid sender created a session".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn empty_channel_or_conversation_identity_fails_closed() -> Result<(), String> {
        let (handler, created, _, _) = sender_scoped_handler();
        let messages = [
            scoped_group_message("", "alice", "shared-group", "state", "m1"),
            scoped_group_message("qq", "alice", "", "state", "m2"),
            scoped_group_message(" qq ", "alice", "shared-group", "state", "m3"),
            scoped_group_message("qq", "alice", " shared-group ", "state", "m4"),
        ];
        for message in messages {
            let result = handler.handle_stream(message).await;
            if !matches!(result, Err(ReactError::Channel(ref error)) if matches!(error.as_ref(), echo_core::error::ChannelError::Other(message) if message.contains("channel_id") || message.contains("conversation_id")))
            {
                return Err("empty channel coordinate did not fail closed".to_string());
            }
        }
        if handler.active_sessions() != 0 || created.load(Ordering::Acquire) != 0 {
            return Err("invalid channel coordinate created a session".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn same_sender_is_isolated_across_conversations_and_channels() -> Result<(), String> {
        let (handler, created, _, _) = sender_scoped_handler();
        let first = stream_message_text(
            &handler,
            scoped_group_message("qq", "alice", "group-1", "state", "m1"),
        )
        .await?;
        let conversation = stream_message_text(
            &handler,
            scoped_group_message("qq", "alice", "group-2", "state", "m2"),
        )
        .await?;
        let channel = stream_message_text(
            &handler,
            scoped_group_message("feishu", "alice", "group-1", "state", "m3"),
        )
        .await?;
        if first != "handler=1;mode=chat;hitl=false"
            || conversation != "handler=2;mode=chat;hitl=false"
            || channel != "handler=3;mode=chat;hitl=false"
        {
            return Err("channel or conversation was omitted from the session scope".to_string());
        }
        if handler.active_sessions() != 3 || created.load(Ordering::Acquire) != 3 {
            return Err("distinct channel conversations reused one sender session".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn timeout_prune_reports_each_scoped_session_original_sender() -> Result<(), String> {
        type EndRecord = (String, String, String, SessionEndReason);

        let records = Arc::new(StdMutex::new(Vec::<EndRecord>::new()));
        let callback_records = records.clone();
        let created = Arc::new(AtomicUsize::new(0));
        let handler = SessionHandler::new(
            SessionConfig::default().with_timeout(Duration::from_secs(60)),
            SenderScopedFactory {
                created: created.clone(),
                parked_started: Arc::new(Notify::new()),
                release_parked: Arc::new(Notify::new()),
            },
        )
        .with_on_session_end(move |info| {
            let mut records = match callback_records.lock() {
                Ok(records) => records,
                Err(poisoned) => poisoned.into_inner(),
            };
            records.push((info.channel_id, info.chat_id, info.sender_id, info.reason));
        });

        let alice_message = group_message("alice", "state", "m1");
        let bob_message = group_message("bob", "state", "m2");
        stream_message_text(&handler, alice_message.clone()).await?;
        stream_message_text(&handler, bob_message.clone()).await?;
        for message in [&alice_message, &bob_message] {
            let generation = generation_for_message(&handler, message).await?;
            mark_generation_expired(&generation, handler.config.timeout)?;
        }

        group_stream_text(&handler, "carol", "state", "m4").await?;
        let records = match records.lock() {
            Ok(records) => records,
            Err(poisoned) => poisoned.into_inner(),
        };
        for sender_id in ["alice", "bob"] {
            if !records.iter().any(|record| {
                record.0 == "qq"
                    && record.1 == "shared-group"
                    && record.2 == sender_id
                    && record.3 == SessionEndReason::TimeoutReplaced
            }) {
                return Err(format!(
                    "timeout callback lost sender identity: {sender_id}"
                ));
            }
        }
        if records.len() != 2 {
            return Err(format!("timeout prune emitted {} callbacks", records.len()));
        }
        if handler.active_sessions() != 1 || created.load(Ordering::Acquire) != 3 {
            return Err(
                "timeout prune did not remove only the expired sender sessions".to_string(),
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn session_handler_allows_same_session_message_while_stream_is_parked() {
        let parked_started = Arc::new(Notify::new());
        let release_parked = Arc::new(Notify::new());
        let handler = Arc::new(SessionHandler::new(
            SessionConfig::default(),
            ConcurrentStreamFactory {
                parked_started: parked_started.clone(),
                release_parked: release_parked.clone(),
            },
        ));

        let first_handler = handler.clone();
        let first = tokio::spawn(async move {
            let msg = InboundMessage::new("qq", "u1", "c1", ChatType::Direct, "park", "m1");
            match first_handler.handle_stream(msg).await {
                Ok(mut stream) => stream.next().await,
                Err(error) => Some(Err(error)),
            }
        });
        assert!(
            timeout(std::time::Duration::from_secs(2), parked_started.notified())
                .await
                .is_ok(),
            "first stream did not reach its parked state"
        );

        let second = timeout(std::time::Duration::from_secs(2), async {
            let msg = InboundMessage::new("qq", "u1", "c1", ChatType::Direct, "control", "m2");
            match handler.handle_stream(msg).await {
                Ok(mut stream) => stream.next().await,
                Err(error) => Some(Err(error)),
            }
        })
        .await;
        assert!(
            matches!(second, Ok(Some(Ok(ref output))) if output.text == "control"),
            "same-session control message was blocked by the parked stream"
        );

        release_parked.notify_one();
        let first_result = timeout(std::time::Duration::from_secs(2), first).await;
        assert!(
            matches!(first_result, Ok(Ok(Some(Ok(ref output)))) if output.text == "parked-complete"),
            "parked stream did not close cleanly after release"
        );
    }

    #[tokio::test]
    async fn session_handler_remains_usable_after_stream_error_and_close() {
        let handler = SessionHandler::new(
            SessionConfig::default(),
            ConcurrentStreamFactory {
                parked_started: Arc::new(Notify::new()),
                release_parked: Arc::new(Notify::new()),
            },
        );

        let fail = InboundMessage::new("qq", "u1", "c1", ChatType::Direct, "fail", "m1");
        let failed = match handler.handle_stream(fail).await {
            Ok(mut stream) => stream.next().await,
            Err(error) => Some(Err(error)),
        };
        assert!(matches!(failed, Some(Err(ReactError::Other(_)))));

        let empty = InboundMessage::new("qq", "u1", "c1", ChatType::Direct, "empty", "m2");
        let closed = match handler.handle_stream(empty).await {
            Ok(mut stream) => stream.next().await,
            Err(error) => Some(Err(error)),
        };
        assert!(closed.is_none(), "empty inner stream should close normally");

        let follow_up = timeout(std::time::Duration::from_secs(2), async {
            let msg = InboundMessage::new("qq", "u1", "c1", ChatType::Direct, "follow-up", "m3");
            match handler.handle_stream(msg).await {
                Ok(mut stream) => stream.next().await,
                Err(error) => Some(Err(error)),
            }
        })
        .await;
        assert!(
            matches!(follow_up, Ok(Some(Ok(ref output))) if output.text == "follow-up"),
            "session was not reusable after stream error and close"
        );
    }

    #[tokio::test]
    async fn active_stream_blocks_timeout_replacement_until_it_settles() -> Result<(), String> {
        let created = Arc::new(AtomicUsize::new(0));
        let parked_started = Arc::new(Notify::new());
        let release_parked = Arc::new(Notify::new());
        let handler = Arc::new(SessionHandler::new(
            SessionConfig::default().with_timeout(Duration::from_secs(60)),
            GenerationalStreamFactory {
                created: created.clone(),
                parked_started: parked_started.clone(),
                release_parked: release_parked.clone(),
            },
        ));

        let first = tokio::spawn(parked_stream_text(handler.clone()));
        timeout(TEST_TIMEOUT, parked_started.notified())
            .await
            .map_err(|_| "parked stream did not start".to_string())?;
        mark_test_session_expired(&handler).await?;

        let concurrent = single_stream_text(&handler, "state", "m2").await;
        release_parked.notify_one();
        let parked = timeout(TEST_TIMEOUT, first)
            .await
            .map_err(|_| "parked stream did not finish".to_string())?
            .map_err(|error| error.to_string())??;

        if concurrent? != "generation-1:hitl-pending" {
            return Err(
                "timeout replaced the handler or lost its pending HITL state while active"
                    .to_string(),
            );
        }
        if parked != "generation-1:parked-complete" {
            return Err("parked stream changed handler generation".to_string());
        }

        mark_test_session_expired(&handler).await?;
        let after = single_stream_text(&handler, "after", "m3").await?;
        if after != "generation-2:after" {
            return Err("idle session was not replaced after timeout".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn explicit_reset_cancels_old_stream_before_acknowledgement() -> Result<(), String> {
        let created = Arc::new(AtomicUsize::new(0));
        let parked_started = Arc::new(Notify::new());
        let release_parked = Arc::new(Notify::new());
        let ended = Arc::new(StdMutex::new(Vec::<SessionEndReason>::new()));
        let callback_ended = Arc::clone(&ended);
        let config = SessionConfig::default()
            .with_reset_keywords(vec!["framework-reset".to_string()])
            .with_command_prefix(None)
            .with_reset_reply("configured reset reply");
        let reset_reply = config.reset_reply.clone();
        let handler = Arc::new(
            SessionHandler::new(
                config,
                GenerationalStreamFactory {
                    created: created.clone(),
                    parked_started: parked_started.clone(),
                    release_parked: release_parked.clone(),
                },
            )
            .with_on_session_end(move |info| {
                let mut ended = match callback_ended.lock() {
                    Ok(ended) => ended,
                    Err(poisoned) => poisoned.into_inner(),
                };
                ended.push(info.reason);
            }),
        );

        let first = tokio::spawn(parked_stream_text(handler.clone()));
        timeout(TEST_TIMEOUT, parked_started.notified())
            .await
            .map_err(|_| "parked stream did not start".to_string())?;

        let reset = single_stream_text(&handler, "framework-reset", "m2").await?;
        if reset != reset_reply {
            return Err("explicit reset did not return its configured reply".to_string());
        }
        let parked = timeout(TEST_TIMEOUT, first)
            .await
            .map_err(|_| "parked stream did not stop during reset".to_string())?
            .map_err(|error| error.to_string())?;
        if !matches!(parked, Err(ref error) if error == "parked stream closed without an item") {
            return Err("explicit reset did not cancel the old stream".to_string());
        }

        let reset_generation = current_test_generation(&handler).await?;
        mark_generation_expired(&reset_generation, handler.config.timeout)?;
        let after_reset = single_stream_text(&handler, "after-reset", "m3").await?;
        if after_reset != "generation-3:after-reset" {
            return Err(
                "old stream activity prevented the reset generation from timing out".to_string(),
            );
        }
        let current_generation = current_test_generation(&handler).await?;
        let (_, current_last_active) = generation_snapshot(&current_generation);

        let reset_callbacks = match ended.lock() {
            Ok(ended) => ended
                .iter()
                .filter(|reason| reason == &&SessionEndReason::CommandReset)
                .count(),
            Err(poisoned) => poisoned
                .into_inner()
                .iter()
                .filter(|reason| reason == &&SessionEndReason::CommandReset)
                .count(),
        };
        if reset_callbacks != 1 {
            return Err(format!("reset settled with {reset_callbacks} callbacks"));
        }
        let (_, current_last_active_after_old_settlement) =
            generation_snapshot(&current_generation);
        if current_last_active_after_old_settlement != current_last_active {
            return Err("old stream settlement touched the current generation".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn reset_cancels_blocked_stream_setup_and_settles_cleanup() -> Result<(), String> {
        let setup_started = Arc::new(Notify::new());
        let release_setup = Arc::new(Notify::new());
        let ended = Arc::new(AtomicUsize::new(0));
        let callback_ended = Arc::clone(&ended);
        let handler = Arc::new(
            SessionHandler::new(
                SessionConfig::default()
                    .with_reset_keywords(vec!["framework-reset".to_string()])
                    .with_command_prefix(None),
                SetupBlockingFactory {
                    setup_started: Arc::clone(&setup_started),
                    release_setup,
                },
            )
            .with_on_session_end(move |info| {
                if info.reason == SessionEndReason::CommandReset {
                    callback_ended.fetch_add(1, Ordering::AcqRel);
                }
            }),
        );

        let old_handler = Arc::clone(&handler);
        let old_poll = tokio::spawn(async move {
            let mut old_stream = old_handler
                .handle_stream(test_message("blocked-setup", "m1"))
                .await
                .map_err(|error| error.to_string())?;
            Ok::<_, String>(old_stream.next().await)
        });
        timeout(TEST_TIMEOUT, setup_started.notified())
            .await
            .map_err(|_| "old stream setup did not start".to_string())?;

        let reset = single_stream_text(&handler, "framework-reset", "m2").await?;
        if reset != SessionConfig::default().reset_reply {
            return Err("reset did not return its acknowledgement".to_string());
        }
        let old_output = timeout(TEST_TIMEOUT, old_poll)
            .await
            .map_err(|_| "retired stream setup remained blocked".to_string())?
            .map_err(|error| format!("old setup task failed: {error}"))??;
        if old_output.is_some() {
            return Err("retired stream setup produced output".to_string());
        }
        if ended.load(Ordering::Acquire) != 1 {
            return Err("blocked setup did not settle reset cleanup exactly once".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn reset_waits_for_driven_stream_setup_to_settle() -> Result<(), String> {
        struct SettlingHandler {
            started: Arc<Notify>,
            release: Arc<Notify>,
            settled: Arc<AtomicBool>,
        }

        #[async_trait]
        impl MessageHandler for SettlingHandler {
            async fn handle(
                &self,
                msg: InboundMessage,
            ) -> echo_core::error::Result<OutboundMessage> {
                Ok(OutboundMessage::new(
                    &msg.channel_id,
                    msg.reply_target(),
                    msg.chat_type,
                    "unused",
                ))
            }

            async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
                Ok(())
            }

            async fn handle_stream<'a>(
                &'a self,
                _msg: InboundMessage,
            ) -> echo_core::error::Result<BoxStream<'a, echo_core::error::Result<OutboundMessage>>>
            {
                self.started.notify_one();
                self.release.notified().await;
                self.settled.store(true, Ordering::Release);
                Ok(futures::stream::empty().boxed())
            }

            fn settles_on_cancel(&self) -> bool {
                true
            }

            async fn handle_stream_with_cancel<'a>(
                &'a self,
                _msg: InboundMessage,
                cancel: CancellationToken,
            ) -> echo_core::error::Result<BoxStream<'a, echo_core::error::Result<OutboundMessage>>>
            {
                self.started.notify_one();
                cancel.cancelled().await;
                self.release.notified().await;
                self.settled.store(true, Ordering::Release);
                Ok(futures::stream::empty().boxed())
            }
        }

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let settled = Arc::new(AtomicBool::new(false));
        let callbacks = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(
            SessionHandler::new(
                SessionConfig::default()
                    .with_reset_keywords(vec!["framework-reset".to_string()])
                    .with_command_prefix(None),
                {
                    let (started, release, settled) = (
                        Arc::clone(&started),
                        Arc::clone(&release),
                        Arc::clone(&settled),
                    );
                    move |_instance: &ChannelSessionInstance| -> Box<dyn MessageHandler> {
                        Box::new(SettlingHandler {
                            started: Arc::clone(&started),
                            release: Arc::clone(&release),
                            settled: Arc::clone(&settled),
                        })
                    }
                },
            )
            .with_on_session_end({
                let callbacks = Arc::clone(&callbacks);
                move |_info| {
                    callbacks.fetch_add(1, Ordering::AcqRel);
                }
            }),
        );

        let old_handler = Arc::clone(&handler);
        let old = tokio::spawn(async move {
            let mut stream = old_handler.handle_stream(test_message("old", "m1")).await?;
            Ok::<_, ReactError>(stream.next().await)
        });
        timeout(TEST_TIMEOUT, started.notified())
            .await
            .map_err(|_| "old driven setup never started".to_string())?;
        let reset_handler = Arc::clone(&handler);
        let reset = tokio::spawn(async move {
            single_stream_text(&reset_handler, "framework-reset", "m2").await
        });
        tokio::task::yield_now().await;
        if reset.is_finished() || callbacks.load(Ordering::Acquire) != 0 {
            return Err("reset acknowledged before driven setup settled".to_string());
        }
        release.notify_one();
        let reply = timeout(TEST_TIMEOUT, reset)
            .await
            .map_err(|_| "reset did not wait for driven settlement".to_string())?
            .map_err(|error| error.to_string())??;
        let _ = timeout(TEST_TIMEOUT, old)
            .await
            .map_err(|_| "old stream did not settle".to_string())?
            .map_err(|error| error.to_string())?;
        if reply.is_empty()
            || !settled.load(Ordering::Acquire)
            || callbacks.load(Ordering::Acquire) != 1
        {
            return Err("reset did not observe exact driven setup settlement".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn unpolled_stream_defers_reset_cleanup_until_drop() -> Result<(), String> {
        let ended = Arc::new(AtomicUsize::new(0));
        let callback_ended = Arc::clone(&ended);
        let handler = SessionHandler::new(
            SessionConfig::default()
                .with_reset_keywords(vec!["framework-reset".to_string()])
                .with_command_prefix(None),
            GenerationalStreamFactory {
                created: Arc::new(AtomicUsize::new(0)),
                parked_started: Arc::new(Notify::new()),
                release_parked: Arc::new(Notify::new()),
            },
        )
        .with_on_session_end(move |info| {
            if info.reason == SessionEndReason::CommandReset {
                callback_ended.fetch_add(1, Ordering::AcqRel);
            }
        });

        let unpolled = handler
            .handle_stream(test_message("park", "m1"))
            .await
            .map_err(|error| error.to_string())?;
        let reply = single_stream_text(&handler, "framework-reset", "m2").await?;
        if reply != handler.config.reset_reply {
            return Err("reset did not return before the unpolled stream settled".to_string());
        }
        if ended.load(Ordering::Acquire) != 0 {
            return Err("unpolled stream cleanup was not deferred".to_string());
        }
        drop(unpolled);
        if ended.load(Ordering::Acquire) != 1 {
            return Err("unpolled stream drop did not settle reset cleanup once".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn callback_panic_is_contained_during_stream_unwind() -> Result<(), String> {
        let ended = Arc::new(AtomicUsize::new(0));
        let callback_ended = Arc::clone(&ended);
        let handler = SessionHandler::new(
            SessionConfig::default()
                .with_reset_keywords(vec!["framework-reset".to_string()])
                .with_command_prefix(None),
            GenerationalStreamFactory {
                created: Arc::new(AtomicUsize::new(0)),
                parked_started: Arc::new(Notify::new()),
                release_parked: Arc::new(Notify::new()),
            },
        )
        .with_on_session_end(move |info| {
            if info.reason == SessionEndReason::CommandReset {
                callback_ended.fetch_add(1, Ordering::AcqRel);
                std::panic::resume_unwind(Box::new("injected callback panic".to_string()));
            }
        });

        let unpolled = handler
            .handle_stream(test_message("park", "m1"))
            .await
            .map_err(|error| error.to_string())?;
        let _reply = single_stream_text(&handler, "framework-reset", "m2").await?;
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _unpolled = unpolled;
            std::panic::resume_unwind(Box::new("outer stream unwind".to_string()));
        }));
        if unwind.is_ok() {
            return Err("outer test unwind was unexpectedly swallowed".to_string());
        }
        if ended.load(Ordering::Acquire) != 1 {
            return Err("panicking callback did not settle exactly once".to_string());
        }
        let after = single_stream_text(&handler, "after-callback-panic", "m3").await?;
        if after != "generation-2:after-callback-panic" {
            return Err("callback panic poisoned the replacement session".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn stream_setup_error_releases_and_touches_activity_receipt() -> Result<(), String> {
        let created = Arc::new(AtomicUsize::new(0));
        let handler = SessionHandler::new(
            SessionConfig::default().with_timeout(Duration::from_secs(60)),
            GenerationalStreamFactory {
                created,
                parked_started: Arc::new(Notify::new()),
                release_parked: Arc::new(Notify::new()),
            },
        );
        let mut failed = handler
            .handle_stream(test_message("fail", "m1"))
            .await
            .map_err(|error| error.to_string())?;
        let generation = current_test_generation(&handler).await?;
        let expired_at = mark_generation_expired(&generation, handler.config.timeout)?;
        let failed_item = timeout(TEST_TIMEOUT, failed.next())
            .await
            .map_err(|_| "setup failure was not returned".to_string())?;
        if !matches!(failed_item, Some(Err(ReactError::Other(_)))) {
            return Err("setup failure did not reach the outer stream".to_string());
        }
        let (active_streams, last_active) = generation_snapshot(&generation);
        if active_streams != 0 || last_active <= expired_at {
            return Err("setup failure did not settle and touch its activity receipt".to_string());
        }

        mark_test_session_expired(&handler).await?;
        let after = single_stream_text(&handler, "after-error", "m2").await?;
        if after != "generation-2:after-error" {
            return Err("setup error retained active-stream admission".to_string());
        }
        drop(failed);
        Ok(())
    }

    #[tokio::test]
    async fn inner_item_error_releases_and_touches_activity_receipt() -> Result<(), String> {
        let handler = SessionHandler::new(
            SessionConfig::default().with_timeout(Duration::from_secs(60)),
            GenerationalStreamFactory {
                created: Arc::new(AtomicUsize::new(0)),
                parked_started: Arc::new(Notify::new()),
                release_parked: Arc::new(Notify::new()),
            },
        );
        let mut failed = handler
            .handle_stream(test_message("item-fail", "m1"))
            .await
            .map_err(|error| error.to_string())?;
        let generation = current_test_generation(&handler).await?;
        let expired_at = mark_generation_expired(&generation, handler.config.timeout)?;
        let failed_item = timeout(TEST_TIMEOUT, failed.next())
            .await
            .map_err(|_| "inner item failure was not returned".to_string())?;
        if !matches!(failed_item, Some(Err(ReactError::Other(_)))) {
            return Err("inner item failure did not reach the outer stream".to_string());
        }
        let (active_streams, last_active) = generation_snapshot(&generation);
        if active_streams != 0 || last_active <= expired_at {
            return Err("inner item failure did not settle and touch its receipt".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn dropping_polled_stream_releases_and_touches_activity_receipt() -> Result<(), String> {
        let created = Arc::new(AtomicUsize::new(0));
        let parked_started = Arc::new(Notify::new());
        let handler = Arc::new(SessionHandler::new(
            SessionConfig::default().with_timeout(Duration::from_secs(60)),
            GenerationalStreamFactory {
                created,
                parked_started: parked_started.clone(),
                release_parked: Arc::new(Notify::new()),
            },
        ));

        let first = tokio::spawn(parked_stream_text(handler.clone()));
        timeout(TEST_TIMEOUT, parked_started.notified())
            .await
            .map_err(|_| "parked stream did not start".to_string())?;
        let generation = current_test_generation(&handler).await?;
        let expired_at = mark_generation_expired(&generation, handler.config.timeout)?;
        first.abort();
        let aborted = timeout(TEST_TIMEOUT, first)
            .await
            .map_err(|_| "aborted stream did not settle".to_string())?;
        if !matches!(aborted, Err(ref error) if error.is_cancelled()) {
            return Err("parked stream task was not cancelled".to_string());
        }
        let (active_streams, last_active) = generation_snapshot(&generation);
        if active_streams != 0 || last_active <= expired_at {
            return Err("dropped stream did not settle and touch its receipt".to_string());
        }

        let after = single_stream_text(&handler, "after-drop", "m2").await?;
        if after != "generation-1:after-drop" {
            return Err("dropped stream did not restart the idle timeout".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn unpolled_outer_stream_holds_and_releases_activity_receipt() -> Result<(), String> {
        let created = Arc::new(AtomicUsize::new(0));
        let handler = SessionHandler::new(
            SessionConfig::default().with_timeout(Duration::from_secs(60)),
            GenerationalStreamFactory {
                created,
                parked_started: Arc::new(Notify::new()),
                release_parked: Arc::new(Notify::new()),
            },
        );

        let unpolled = handler
            .handle_stream(test_message("park", "m1"))
            .await
            .map_err(|error| error.to_string())?;
        let generation = current_test_generation(&handler).await?;
        let expired_at = mark_generation_expired(&generation, handler.config.timeout)?;
        let (active_streams, _) = generation_snapshot(&generation);
        if active_streams != 1 {
            return Err("unpolled outer stream was not admitted eagerly".to_string());
        }
        drop(unpolled);
        let (active_streams, last_active) = generation_snapshot(&generation);
        if active_streams != 0 || last_active <= expired_at {
            return Err("unpolled stream drop did not settle and touch its receipt".to_string());
        }

        let after = single_stream_text(&handler, "after-unpolled", "m2").await?;
        if after != "generation-1:after-unpolled" {
            return Err("unpolled stream drop did not restart the idle timeout".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn unpolled_admission_prevents_timeout_prune_before_later_poll() -> Result<(), String> {
        let handler = SessionHandler::new(
            SessionConfig::default().with_timeout(Duration::from_secs(60)),
            GenerationalStreamFactory {
                created: Arc::new(AtomicUsize::new(0)),
                parked_started: Arc::new(Notify::new()),
                release_parked: Arc::new(Notify::new()),
            },
        );

        let mut unpolled = handler
            .handle_stream(test_message("late", "m1"))
            .await
            .map_err(|error| error.to_string())?;
        mark_test_session_expired(&handler).await?;
        let concurrent = single_stream_text(&handler, "probe", "m2").await?;
        if concurrent != "generation-1:probe" {
            return Err("timeout pruned an eagerly admitted unpolled stream".to_string());
        }

        let late = timeout(TEST_TIMEOUT, unpolled.next())
            .await
            .map_err(|_| "later-polled stream timed out".to_string())?
            .ok_or_else(|| "later-polled stream closed without an item".to_string())?
            .map_err(|error| error.to_string())?;
        if late.text != "generation-1:late" {
            return Err("later poll ran against a replacement session".to_string());
        }
        if timeout(TEST_TIMEOUT, unpolled.next())
            .await
            .map_err(|_| "later-polled stream did not close".to_string())?
            .is_some()
        {
            return Err("later-polled stream returned an extra item".to_string());
        }

        mark_test_session_expired(&handler).await?;
        let after = single_stream_text(&handler, "after-late", "m3").await?;
        if after != "generation-2:after-late" {
            return Err("settled later-polled stream still blocked timeout pruning".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn panic_unwind_releases_and_touches_activity_receipt() -> Result<(), String> {
        let admitted = Arc::new(Notify::new());
        let release_poll = Arc::new(Notify::new());
        let handler = Arc::new(SessionHandler::new(
            SessionConfig::default().with_timeout(Duration::from_secs(60)),
            GenerationalStreamFactory {
                created: Arc::new(AtomicUsize::new(0)),
                parked_started: Arc::new(Notify::new()),
                release_parked: Arc::new(Notify::new()),
            },
        ));
        let task_handler = handler.clone();
        let task_admitted = admitted.clone();
        let task_release_poll = release_poll.clone();
        let task = tokio::spawn(async move {
            let mut stream = task_handler
                .handle_stream(test_message("panic", "m1"))
                .await
                .map_err(|error| error.to_string())?;
            task_admitted.notify_one();
            task_release_poll.notified().await;
            let _ = stream.next().await;
            Ok::<(), String>(())
        });
        timeout(TEST_TIMEOUT, admitted.notified())
            .await
            .map_err(|_| "panic stream was not admitted".to_string())?;
        let generation = current_test_generation(&handler).await?;
        let expired_at = mark_generation_expired(&generation, handler.config.timeout)?;
        release_poll.notify_one();
        let joined = timeout(TEST_TIMEOUT, task)
            .await
            .map_err(|_| "panic stream task did not settle".to_string())?;
        if !matches!(joined, Err(ref error) if error.is_panic()) {
            return Err("panic stream did not unwind its owner task".to_string());
        }
        let (active_streams, last_active) = generation_snapshot(&generation);
        if active_streams != 0 || last_active <= expired_at {
            return Err("panic unwind did not settle and touch its receipt".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn session_close_keeps_failed_agent_owner_for_retry() -> Result<(), String> {
        struct RetryCloseHandler(Arc<AtomicUsize>);

        #[async_trait]
        impl MessageHandler for RetryCloseHandler {
            async fn handle(
                &self,
                msg: InboundMessage,
            ) -> echo_core::error::Result<OutboundMessage> {
                Ok(OutboundMessage::new(
                    &msg.channel_id,
                    msg.reply_target(),
                    msg.chat_type,
                    "reply",
                ))
            }

            async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
                Ok(())
            }

            async fn close(&self) -> echo_core::error::Result<()> {
                if self.0.fetch_add(1, Ordering::AcqRel) == 0 {
                    Err(ReactError::Other("session agent close failed".to_string()))
                } else {
                    Ok(())
                }
            }
        }

        let closes = Arc::new(AtomicUsize::new(0));
        let ends = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler = SessionHandler::new(SessionConfig::default(), {
            let closes = Arc::clone(&closes);
            move |_instance: &ChannelSessionInstance| -> Box<dyn MessageHandler> {
                Box::new(RetryCloseHandler(Arc::clone(&closes)))
            }
        })
        .with_on_session_end({
            let ends = Arc::clone(&ends);
            move |info: SessionEndInfo| {
                ends.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push((info.incarnation_id, info.reason));
            }
        });
        handler
            .handle(test_message("hello", "first"))
            .await
            .map_err(|error| error.to_string())?;
        if handler.close().await.is_ok() || handler.active_sessions() != 1 {
            return Err("failed close lost the session Agent owner".to_string());
        }
        if !ends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
        {
            return Err("failed close published a session end".to_string());
        }
        if handler.handle(test_message("late", "second")).await.is_ok() {
            return Err("closed SessionHandler admitted a new message".to_string());
        }
        handler.close().await.map_err(|error| error.to_string())?;
        if handler.active_sessions() != 0 || closes.load(Ordering::Acquire) != 2 {
            return Err("retried session Agent close did not settle".to_string());
        }
        let ends = ends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if ends.len() != 1 || ends[0].1 != SessionEndReason::Shutdown || ends[0].0.is_empty() {
            return Err(format!(
                "successful close published {ends:?} instead of one shutdown end"
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn session_close_publishes_one_shutdown_end_per_retained_session() -> Result<(), String> {
        struct IdleHandler;

        #[async_trait]
        impl MessageHandler for IdleHandler {
            async fn handle(
                &self,
                msg: InboundMessage,
            ) -> echo_core::error::Result<OutboundMessage> {
                Ok(OutboundMessage::new(
                    &msg.channel_id,
                    msg.reply_target(),
                    msg.chat_type,
                    "reply",
                ))
            }

            async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
                Ok(())
            }

            async fn close(&self) -> echo_core::error::Result<()> {
                Ok(())
            }
        }

        let created = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let ends = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler = SessionHandler::new(SessionConfig::default(), {
            let created = Arc::clone(&created);
            move |instance: &ChannelSessionInstance| -> Box<dyn MessageHandler> {
                created
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push((instance.sender_id().to_string(), instance.incarnation_id()));
                Box::new(IdleHandler)
            }
        })
        .with_on_session_end({
            let ends = Arc::clone(&ends);
            move |info: SessionEndInfo| {
                ends.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push((info.sender_id, info.incarnation_id, info.reason));
            }
        });
        for sender in ["u1", "u2"] {
            handler
                .handle(InboundMessage::new(
                    "qq",
                    sender,
                    "c1",
                    ChatType::Direct,
                    "hello",
                    format!("{sender}-1"),
                ))
                .await
                .map_err(|error| error.to_string())?;
        }
        if handler.active_sessions() != 2 {
            return Err(format!(
                "expected two retained sessions, got {}",
                handler.active_sessions()
            ));
        }
        handler.close().await.map_err(|error| error.to_string())?;
        if handler.active_sessions() != 0 {
            return Err("shutdown left a retained session owner".to_string());
        }
        let created = created
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let published = ends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if created.len() != 2 || published.len() != created.len() {
            return Err(format!(
                "shutdown published {} ends for {} sessions",
                published.len(),
                created.len()
            ));
        }
        for (sender, incarnation) in created {
            if !published
                .iter()
                .any(|(ended_sender, ended_incarnation, reason)| {
                    ended_sender == &sender
                        && ended_incarnation == &incarnation
                        && *reason == SessionEndReason::Shutdown
                })
            {
                return Err(format!("shutdown end lost the incarnation of {sender}"));
            }
        }
        // No retained owner remains, so a second close must not republish.
        handler.close().await.map_err(|error| error.to_string())?;
        if ends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
            != 2
        {
            return Err("repeated close republished a session end".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_session_close_keeps_agent_owner_for_retry() -> Result<(), String> {
        struct InterruptedHandler {
            closes: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl MessageHandler for InterruptedHandler {
            async fn handle(
                &self,
                msg: InboundMessage,
            ) -> echo_core::error::Result<OutboundMessage> {
                Ok(OutboundMessage::new(
                    &msg.channel_id,
                    msg.reply_target(),
                    msg.chat_type,
                    "reply",
                ))
            }
            async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
                Ok(())
            }
            async fn close(&self) -> echo_core::error::Result<()> {
                if self.closes.fetch_add(1, Ordering::AcqRel) == 0 {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
        }

        let closes = Arc::new(AtomicUsize::new(0));
        let ends = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler = SessionHandler::new(SessionConfig::default(), {
            let closes = Arc::clone(&closes);
            move |_instance: &ChannelSessionInstance| -> Box<dyn MessageHandler> {
                Box::new(InterruptedHandler {
                    closes: Arc::clone(&closes),
                })
            }
        })
        .with_on_session_end({
            let ends = Arc::clone(&ends);
            move |info: SessionEndInfo| {
                ends.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(info.reason);
            }
        });
        handler
            .handle(test_message("first", "m1"))
            .await
            .map_err(|error| error.to_string())?;
        if timeout(Duration::from_millis(20), handler.close())
            .await
            .is_ok()
        {
            return Err("interrupted Agent close unexpectedly finished".to_string());
        }
        if handler.active_sessions() != 1 || closes.load(Ordering::Acquire) != 1 {
            return Err("interrupted Agent close lost its owner".to_string());
        }
        if !ends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
        {
            return Err("interrupted close published a session end".to_string());
        }
        handler.close().await.map_err(|error| error.to_string())?;
        if handler.active_sessions() != 0 || closes.load(Ordering::Acquire) != 2 {
            return Err("Agent close retry did not settle".to_string());
        }
        let ends = ends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if ends != vec![SessionEndReason::Shutdown] {
            return Err(format!(
                "cancelled close retry published {ends:?} instead of one shutdown end"
            ));
        }
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_close_waits_for_legacy_stream_drop_before_handler_close() -> Result<(), String>
    {
        struct StreamDropFlag(Arc<AtomicBool>);
        impl Drop for StreamDropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        struct LegacyResourceHandler {
            started: Arc<Notify>,
            stream_dropped: Arc<AtomicBool>,
            closes: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl MessageHandler for LegacyResourceHandler {
            async fn handle(
                &self,
                msg: InboundMessage,
            ) -> echo_core::error::Result<OutboundMessage> {
                Ok(OutboundMessage::new(
                    &msg.channel_id,
                    msg.reply_target(),
                    msg.chat_type,
                    "unused",
                ))
            }
            async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
                Ok(())
            }
            async fn handle_stream<'a>(
                &'a self,
                _msg: InboundMessage,
            ) -> echo_core::error::Result<BoxStream<'a, echo_core::error::Result<OutboundMessage>>>
            {
                let started = Arc::clone(&self.started);
                let dropped = Arc::clone(&self.stream_dropped);
                Ok(async_stream::stream! {
                    let _drop_flag = StreamDropFlag(dropped);
                    started.notify_one();
                    std::future::pending::<()>().await;
                    #[allow(unreachable_code)]
                    yield Err(ReactError::Other("unreachable legacy stream".to_string()));
                }
                .boxed())
            }
            async fn close(&self) -> echo_core::error::Result<()> {
                if !self.stream_dropped.load(Ordering::Acquire) {
                    return Err(ReactError::Other(
                        "legacy stream resource was still active".to_string(),
                    ));
                }
                self.closes.fetch_add(1, Ordering::AcqRel);
                Ok(())
            }
        }

        let started = Arc::new(Notify::new());
        let stream_dropped = Arc::new(AtomicBool::new(false));
        let closes = Arc::new(AtomicUsize::new(0));
        let ends = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler = Arc::new(
            SessionHandler::new(SessionConfig::default(), {
                let started = Arc::clone(&started);
                let stream_dropped = Arc::clone(&stream_dropped);
                let closes = Arc::clone(&closes);
                move |_instance: &ChannelSessionInstance| -> Box<dyn MessageHandler> {
                    Box::new(LegacyResourceHandler {
                        started: Arc::clone(&started),
                        stream_dropped: Arc::clone(&stream_dropped),
                        closes: Arc::clone(&closes),
                    })
                }
            })
            .with_on_session_end({
                let ends = Arc::clone(&ends);
                let stream_dropped = Arc::clone(&stream_dropped);
                let closes = Arc::clone(&closes);
                move |info: SessionEndInfo| {
                    ends.lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push((
                            info.reason,
                            stream_dropped.load(Ordering::Acquire),
                            closes.load(Ordering::Acquire),
                        ));
                }
            }),
        );
        let stream_owner = Arc::clone(&handler);
        let stream_task = tokio::spawn(async move {
            let mut stream = stream_owner
                .handle_stream(test_message("legacy", "legacy-stream"))
                .await
                .map_err(|error| error.to_string())?;
            Ok::<_, String>(stream.next().await)
        });
        timeout(TEST_TIMEOUT, started.notified())
            .await
            .map_err(|_| "legacy stream did not start polling".to_string())?;

        handler.close().await.map_err(|error| error.to_string())?;
        let settled = timeout(TEST_TIMEOUT, stream_task)
            .await
            .map_err(|_| "legacy stream owner did not settle".to_string())?
            .map_err(|error| error.to_string())??;
        if settled.is_some()
            || !stream_dropped.load(Ordering::Acquire)
            || closes.load(Ordering::Acquire) != 1
        {
            return Err("legacy stream was not dropped before handler close".to_string());
        }
        let ends = ends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if ends != vec![(SessionEndReason::Shutdown, true, 1)] {
            return Err(format!(
                "legacy close settled stream/Agent/end out of order: {ends:?}"
            ));
        }
        Ok(())
    }

    struct RetainedPumpProbe {
        pending: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl MessageHandler for RetainedPumpProbe {
        async fn handle(&self, msg: InboundMessage) -> echo_core::error::Result<OutboundMessage> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            Ok(OutboundMessage::new(
                msg.channel_id,
                msg.chat_id,
                msg.chat_type,
                "中文🙂",
            ))
        }
        async fn reply(&self, _msg: OutboundMessage) -> echo_core::error::Result<()> {
            Ok(())
        }
        fn has_pending_work(&self) -> bool {
            self.pending.load(Ordering::Acquire)
        }
    }

    #[tokio::test]
    async fn original_retained_pump_prevents_idle_prune_after_admission_stream_ends()
    -> Result<(), String> {
        let pending = Arc::new(AtomicBool::new(true));
        let factory_pending = pending.clone();
        let handler = SessionHandler::new(
            SessionConfig::default().with_timeout(Duration::ZERO),
            move |_instance: &ChannelSessionInstance| {
                Box::new(RetainedPumpProbe {
                    pending: factory_pending.clone(),
                    calls: Arc::new(AtomicUsize::new(0)),
                }) as Box<dyn MessageHandler>
            },
        );
        handler
            .handle(test_message("queued", "queued-1"))
            .await
            .map_err(|error| error.to_string())?;
        let other = SessionKey::from_message(&InboundMessage::new(
            "qq",
            "other",
            "other",
            ChatType::Direct,
            "probe",
            "other-1",
        ))
        .map_err(|error| error.to_string())?;
        handler
            .prune_expired_except(&other, &CancellationToken::new())
            .await
            .map_err(|error| error.to_string())?;
        if handler.active_sessions() != 1 {
            return Err("idle prune retired the original retained pump".into());
        }
        pending.store(false, Ordering::Release);
        handler
            .prune_expired_except(&other, &CancellationToken::new())
            .await
            .map_err(|error| error.to_string())?;
        if handler.active_sessions() != 0 {
            return Err("settled original pump prevented normal idle pruning".into());
        }
        Ok(())
    }

    #[test]
    fn queued_response_template_keeps_the_retired_incarnation_fence() -> Result<(), String> {
        let msg = test_message("queued", "template-1");
        let key = SessionKey::from_message(&msg).map_err(|error| error.to_string())?;
        let instance = ChannelSessionInstance::from_key(&key, None);
        let template = instance.bind_outbound(OutboundMessage::new(
            "qq",
            msg.chat_id,
            ChatType::Direct,
            "中文🙂",
        ));
        let permit = template
            .begin_delivery()
            .map_err(|error| error.to_string())?;
        if permit.is_none() {
            return Err("queued template lost its original fence".into());
        }
        drop(permit);
        // Only the fence change is needed; discard the identity-only result now.
        let _ = instance.rotate();
        if template.begin_delivery().is_ok() {
            return Err("old queued response entered a replacement session".into());
        }
        Ok(())
    }

    #[tokio::test]
    async fn legacy_handler_does_not_execute_before_unsupported_ingress_is_reported()
    -> Result<(), String> {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = RetainedPumpProbe {
            pending: Arc::new(AtomicBool::new(false)),
            calls: calls.clone(),
        };
        let (receipt, receiver) = crate::channels::types::channel_ingress_receipt();
        let result = handler
            .admit_with_ingress(
                test_message("must not run", "unsupported-1"),
                CancellationToken::new(),
                receipt,
            )
            .await;
        if result.is_ok() || calls.load(Ordering::Acquire) != 0 || receiver.await.is_ok() {
            return Err("unsupported ingress executed a legacy effect or forged admission".into());
        }
        Ok(())
    }

    #[derive(Default)]
    struct DurableProbeState {
        creations: AtomicUsize,
        calls: AtomicUsize,
        legacy: AtomicUsize,
        closed: AtomicUsize,
        replies: StdMutex<Vec<OutboundMessage>>,
        children: StdMutex<Vec<CancellationToken>>,
        instances: StdMutex<Vec<ChannelSessionInstance>>,
    }

    struct DurableProbe {
        state: Arc<DurableProbeState>,
        supported: bool,
    }

    #[async_trait]
    impl MessageHandler for DurableProbe {
        async fn handle(&self, _msg: InboundMessage) -> echo_core::error::Result<OutboundMessage> {
            self.state.legacy.fetch_add(1, Ordering::AcqRel);
            Err(ReactError::Other(
                "fixture must not execute a legacy method".into(),
            ))
        }
        async fn reply(&self, msg: OutboundMessage) -> echo_core::error::Result<()> {
            self.state
                .replies
                .lock()
                .map_err(|_| ReactError::Other("fixture reply lock poisoned".into()))?
                .push(msg);
            Ok(())
        }
        fn bind_durable_ingress(&self, child: CancellationToken) -> echo_core::error::Result<()> {
            if !self.supported {
                return Err(ReactError::Other("fixture unsupported".into()));
            }
            self.state
                .children
                .lock()
                .map_err(|_| ReactError::Other("fixture child lock poisoned".into()))?
                .push(child);
            Ok(())
        }
        async fn admit_with_ingress(
            &self,
            _msg: InboundMessage,
            cancel: CancellationToken,
            receipt: ChannelIngressReceipt,
        ) -> echo_core::error::Result<()> {
            if cancel.is_cancelled() {
                return Err(ReactError::Other("fixture admission cancelled".into()));
            }
            self.state.calls.fetch_add(1, Ordering::AcqRel);
            receipt.publish(ChannelIngressDisposition::DurableInput);
            Ok(())
        }
        async fn close(&self) -> echo_core::error::Result<()> {
            self.state.closed.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    fn durable_probe_session(state: Arc<DurableProbeState>, supported: bool) -> SessionHandler {
        SessionHandler::with_defaults(
            move |instance: &ChannelSessionInstance| -> Box<dyn MessageHandler> {
                state.creations.fetch_add(1, Ordering::AcqRel);
                if let Ok(mut instances) = state.instances.lock() {
                    instances.push(instance.clone());
                }
                Box::new(DurableProbe {
                    state: state.clone(),
                    supported,
                })
            },
        )
        .with_durable_ingress()
    }

    #[tokio::test]
    async fn durable_factory_mismatch_keeps_original_owner_for_close_without_legacy_effect()
    -> Result<(), String> {
        let state = Arc::new(DurableProbeState::default());
        let handler = durable_probe_session(state.clone(), false);
        handler
            .bind_durable_ingress(CancellationToken::new())
            .map_err(|error| error.to_string())?;
        for _ in 0..2 {
            let (receipt, received) = channel_ingress_receipt();
            let result = handler
                .admit_with_ingress(
                    test_message("normal", "mismatch"),
                    CancellationToken::new(),
                    receipt,
                )
                .await;
            assert!(
                result.is_err_and(|error| error
                    .to_string()
                    .contains("inner handler does not support"))
            );
            assert!(received.await.is_err());
        }
        assert_eq!(state.creations.load(Ordering::Acquire), 1);
        assert_eq!(state.legacy.load(Ordering::Acquire), 0);
        assert_eq!(state.calls.load(Ordering::Acquire), 0);
        handler.close().await.map_err(|error| error.to_string())?;
        assert_eq!(state.closed.load(Ordering::Acquire), 1);
        Ok(())
    }

    #[tokio::test]
    async fn durable_session_child_propagates_stop_without_rebinding_or_cancelling_transport_parent()
    -> Result<(), String> {
        let state = Arc::new(DurableProbeState::default());
        let handler = durable_probe_session(state.clone(), true);
        let parent = CancellationToken::new();
        handler
            .bind_durable_ingress(parent.child_token())
            .map_err(|error| error.to_string())?;
        assert!(
            handler
                .bind_durable_ingress(CancellationToken::new())
                .is_err()
        );
        let (receipt, received) = channel_ingress_receipt();
        handler
            .admit_with_ingress(
                test_message("normal", "bound"),
                CancellationToken::new(),
                receipt,
            )
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(
            received.await.map_err(|error| error.to_string())?,
            ChannelIngressDisposition::DurableInput
        );
        let child = state
            .children
            .lock()
            .map_err(|_| "fixture child poisoned")?
            .first()
            .cloned()
            .ok_or("missing session child")?;
        assert!(!child.is_cancelled());
        child.cancel();
        assert!(!parent.is_cancelled());
        let (receipt, received) = channel_ingress_receipt();
        assert!(
            handler
                .admit_with_ingress(
                    test_message("normal", "closed-child"),
                    CancellationToken::new(),
                    receipt
                )
                .await
                .is_err()
        );
        assert!(received.await.is_err());
        handler.close().await.map_err(|error| error.to_string())?;
        assert!(!parent.is_cancelled());
        assert!(handler.bind_durable_ingress(parent.child_token()).is_err());
        assert_eq!(state.calls.load(Ordering::Acquire), 1);
        assert_eq!(state.closed.load(Ordering::Acquire), 1);
        Ok(())
    }

    #[tokio::test]
    async fn durable_reset_uses_shared_rotation_and_original_reply_with_current_fence()
    -> Result<(), String> {
        let state = Arc::new(DurableProbeState::default());
        let handler = durable_probe_session(state.clone(), true);
        let parent = CancellationToken::new();
        handler
            .bind_durable_ingress(parent.child_token())
            .map_err(|error| error.to_string())?;
        let initial = test_message("normal", "before-reset");
        let (receipt, received) = channel_ingress_receipt();
        handler
            .admit_with_ingress(initial.clone(), CancellationToken::new(), receipt)
            .await
            .map_err(|error| error.to_string())?;
        received.await.map_err(|error| error.to_string())?;
        let instance = state
            .instances
            .lock()
            .map_err(|_| "fixture instances poisoned")?
            .first()
            .cloned()
            .ok_or("missing original instance")?;
        let old_template = instance.bind_outbound(OutboundMessage::new(
            "qq",
            initial.reply_target(),
            ChatType::Direct,
            "old",
        ));
        let (receipt, received) = channel_ingress_receipt();
        handler
            .admit_with_ingress(
                test_message("/reset", "reset-1"),
                CancellationToken::new(),
                receipt,
            )
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(
            received.await.map_err(|error| error.to_string())?,
            ChannelIngressDisposition::ControlHandled
        );
        assert!(old_template.begin_delivery().is_err());
        {
            let replies = state
                .replies
                .lock()
                .map_err(|_| "fixture replies poisoned")?;
            let reply = replies.first().ok_or("reset reply was silently dropped")?;
            assert_eq!(reply.to, initial.reply_target());
            assert_eq!(reply.reply_to.as_deref(), Some("reset-1"));
            assert_eq!(reply.text, SessionConfig::default().reset_reply);
            assert!(
                reply
                    .begin_delivery()
                    .map_err(|error| error.to_string())?
                    .is_some()
            );
        }
        assert_eq!(state.creations.load(Ordering::Acquire), 2);
        assert_eq!(state.closed.load(Ordering::Acquire), 1);
        assert_eq!(state.legacy.load(Ordering::Acquire), 0);
        handler.close().await.map_err(|error| error.to_string())?;
        assert!(!parent.is_cancelled());
        assert_eq!(state.closed.load(Ordering::Acquire), 2);
        Ok(())
    }
}
