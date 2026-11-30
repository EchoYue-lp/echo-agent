//! Invocation-local, bounded display observations. Nothing here is a journal,
//! approval witness, checkpoint, canonical event or execution outcome.

use echo_core::agent::{
    AssistantPreviewEvent, AssistantPreviewRequest, AssistantPreviewResetReason,
    AssistantPreviewSink,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) const PREVIEW_CADENCE: Duration = Duration::from_millis(40);
const MAX_PENDING_BYTES: usize = 64 * 1024;
const MAX_PACKET_BYTES: usize = 8 * 1024;
const MAX_REQUEST_BYTES: usize = 256 * 1024;
const MAX_ACTIVE_BLOCKS: usize = 8;
const MAX_ID_BYTES: usize = 1024;
const MAX_PACKETS_PER_FLUSH: usize = 16;

#[derive(Default)]
struct ObservationState {
    request_index: u64,
    current: Option<AssistantPreviewRequest>,
    current_started: bool,
    ever_started: bool,
    closed: bool,
}

pub(crate) struct PreviewObserver {
    sink: AssistantPreviewSink,
    state: Mutex<ObservationState>,
}

impl PreviewObserver {
    pub(crate) fn new(sink: AssistantPreviewSink) -> Arc<Self> {
        Arc::new(Self {
            sink,
            state: Mutex::new(ObservationState::default()),
        })
    }

    fn deliver(&self, event: AssistantPreviewEvent) {
        // A display callback must never unwind the original execution owner.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.sink)(event))).is_err() {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.closed = true;
            state.current = None;
        }
    }

    fn is_current(&self, request: &AssistantPreviewRequest) -> bool {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        !state.closed && state.current.as_ref() == Some(request)
    }

    pub(crate) fn begin(
        self: &Arc<Self>,
        request_id: String,
        cancel: Option<crate::agent::CancellationToken>,
    ) -> Option<RequestPreview> {
        let (previous, request) = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.closed {
                return None;
            }
            let index = state.request_index.checked_add(1)?;
            state.request_index = index;
            let request = AssistantPreviewRequest {
                request_id,
                request_index: index,
            };
            let previous = state
                .current
                .replace(request.clone())
                .filter(|_| state.current_started);
            state.current_started = false;
            (previous, request)
        };
        if let Some(previous) = previous {
            self.deliver(AssistantPreviewEvent::Reset {
                request: Some(previous),
                reason: AssistantPreviewResetReason::RequestReplaced,
            });
        }
        Some(RequestPreview {
            observer: self.clone(),
            request,
            cancel,
            source: PreviewSource::Unchosen,
            blocks: Vec::new(),
            pending_bytes: 0,
            request_bytes: 0,
            last_emit: None,
            handed_off: false,
            retired: false,
        })
    }

    fn start_request(&self, request: &AssistantPreviewRequest) -> bool {
        let begin = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.closed || state.current.as_ref() != Some(request) {
                return false;
            }
            let begin = !state.current_started;
            state.current_started = true;
            state.ever_started = true;
            begin
        };
        if begin {
            self.deliver(AssistantPreviewEvent::Begin {
                request: request.clone(),
            });
        }
        self.is_current(request)
    }

    fn reset_request(
        &self,
        request: &AssistantPreviewRequest,
        reason: AssistantPreviewResetReason,
    ) {
        let selected = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.closed || state.current.as_ref() != Some(request) {
                return;
            }
            let published = state.current_started;
            state.current_started = false;
            state
                .current
                .take()
                .filter(|_| published || reason == AssistantPreviewResetReason::OverBudget)
        };
        if let Some(request) = selected {
            self.deliver(AssistantPreviewEvent::Reset {
                request: Some(request),
                reason,
            });
        }
    }

    pub(crate) fn reset_current(&self, reason: AssistantPreviewResetReason) {
        let selected = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.closed {
                return;
            }
            let published = state.current_started;
            state.current_started = false;
            state.current.take().filter(|_| published)
        };
        if let Some(request) = selected {
            self.deliver(AssistantPreviewEvent::Reset {
                request: Some(request),
                reason,
            });
        }
    }

    pub(crate) fn close(&self, reason: AssistantPreviewResetReason) {
        let published = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.closed {
                return;
            }
            state.closed = true;
            state.current = None;
            state.current_started = false;
            state.ever_started
        };
        if published {
            self.deliver(AssistantPreviewEvent::Reset {
                request: None,
                reason,
            });
        }
    }

    pub(crate) fn producer_guard(self: &Arc<Self>) -> PreviewProducerGuard {
        PreviewProducerGuard {
            observer: self.clone(),
        }
    }
}

pub(crate) struct PreviewProducerGuard {
    observer: Arc<PreviewObserver>,
}

impl PreviewProducerGuard {
    pub(crate) fn finish(&self, outcome: crate::agent::AgentSteerTurnOutcome) {
        use crate::agent::AgentSteerTurnOutcome;
        let reason = match outcome {
            AgentSteerTurnOutcome::Completed => AssistantPreviewResetReason::Finished,
            AgentSteerTurnOutcome::Cancelled => AssistantPreviewResetReason::Cancelled,
            AgentSteerTurnOutcome::Failed | AgentSteerTurnOutcome::Dropped => {
                AssistantPreviewResetReason::Failed
            }
        };
        self.observer.close(reason);
    }
}

impl Drop for PreviewProducerGuard {
    fn drop(&mut self) {
        self.observer.close(AssistantPreviewResetReason::Failed);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviewSource {
    Unchosen,
    Native,
    Legacy,
}

struct PreviewBlock {
    source_request_id: String,
    block_id: String,
    pending: String,
    next_piece: u64,
}

pub(crate) struct RequestPreview {
    observer: Arc<PreviewObserver>,
    request: AssistantPreviewRequest,
    cancel: Option<crate::agent::CancellationToken>,
    source: PreviewSource,
    blocks: Vec<PreviewBlock>,
    pending_bytes: usize,
    request_bytes: usize,
    last_emit: Option<Instant>,
    handed_off: bool,
    retired: bool,
}

impl RequestPreview {
    pub(crate) fn has_pending(&self) -> bool {
        !self.retired && self.pending_bytes != 0
    }

    fn retire(&mut self, reason: AssistantPreviewResetReason) {
        self.retired = true;
        self.blocks.clear();
        self.pending_bytes = 0;
        self.observer.reset_request(&self.request, reason);
    }

    pub(crate) fn reset(&mut self, reason: AssistantPreviewResetReason) {
        self.retire(reason);
    }

    fn append(&mut self, source_request: &str, block_id: &str, delta: &str) {
        if self.retired || delta.is_empty() || !self.observer.is_current(&self.request) {
            return;
        }
        if source_request.is_empty()
            || block_id.is_empty()
            || source_request.len() > MAX_ID_BYTES
            || block_id.len() > MAX_ID_BYTES
            || self.pending_bytes.saturating_add(delta.len()) > MAX_PENDING_BYTES
            || self.request_bytes.saturating_add(delta.len()) > MAX_REQUEST_BYTES
        {
            self.retire(AssistantPreviewResetReason::OverBudget);
            return;
        }
        let position = self.blocks.iter().position(|block| {
            block.source_request_id == source_request && block.block_id == block_id
        });
        let position = match position {
            Some(position) => position,
            None if self.blocks.len() < MAX_ACTIVE_BLOCKS => {
                self.blocks.push(PreviewBlock {
                    source_request_id: source_request.into(),
                    block_id: block_id.into(),
                    pending: String::new(),
                    next_piece: 0,
                });
                self.blocks.len().saturating_sub(1)
            }
            None => {
                self.retire(AssistantPreviewResetReason::OverBudget);
                return;
            }
        };
        if !self.observer.start_request(&self.request) {
            return;
        }
        if let Some(block) = self.blocks.get_mut(position) {
            block.pending.push_str(delta);
        }
        self.pending_bytes = self.pending_bytes.saturating_add(delta.len());
        self.request_bytes = self.request_bytes.saturating_add(delta.len());
    }

    pub(crate) fn observe(&mut self, chunk: &crate::llm::types::ChatCompletionChunk) {
        if self.retired || !self.observer.is_current(&self.request) {
            return;
        }
        let Some(choice) = chunk.choices.first() else {
            return;
        };
        if chunk.choices.len() != 1 {
            self.retire(AssistantPreviewResetReason::Failed);
            return;
        }
        let native = choice.delta.assistant_blocks.as_deref().unwrap_or_default();
        if !native.is_empty() {
            if self.source == PreviewSource::Unchosen {
                self.source = PreviewSource::Native;
            }
            if self.source == PreviewSource::Native {
                for block in native {
                    if self.retired {
                        break;
                    }
                    let plain = block.phase != echo_core::agent::AssistantPhase::Reasoning
                        && block.reasoning.is_none()
                        && block
                            .provider_source
                            .as_ref()
                            .and_then(|source| source.content_kind.as_deref())
                            .is_some_and(|kind| matches!(kind, "text" | "output_text"));
                    if plain {
                        self.append(&block.request_id, &block.block_id, &block.delta);
                    } else if (block.phase == echo_core::agent::AssistantPhase::Reasoning
                        || block.reasoning.is_some()
                        || !block.delta.is_empty()
                        || block
                            .provider_source
                            .as_ref()
                            .and_then(|source| source.content_kind.as_deref())
                            .is_some_and(|kind| !matches!(kind, "text" | "output_text")))
                        && self.blocks.iter().any(|known| {
                            known.source_request_id == block.request_id
                                && known.block_id == block.block_id
                        })
                    {
                        // Late metadata cannot reopen a retired or newly opaque source.
                        self.retire(AssistantPreviewResetReason::Failed);
                    }
                }
            }
        } else if let Some(content) = choice
            .delta
            .content
            .as_deref()
            .filter(|text| !text.is_empty())
        {
            if self.source == PreviewSource::Unchosen {
                self.source = PreviewSource::Legacy;
            }
            if self.source == PreviewSource::Legacy {
                let request = self.request.request_id.clone();
                self.append(&request, &format!("{request}:assistant"), content);
            }
        }
        self.flush_due();
    }

    pub(crate) fn flush_due(&mut self) {
        if self
            .last_emit
            .is_none_or(|last| last.elapsed() >= PREVIEW_CADENCE)
        {
            self.flush_pending();
        }
    }

    pub(crate) fn flush_pending(&mut self) {
        if self.retired || !self.observer.is_current(&self.request) {
            return;
        }
        if !self.has_pending() {
            return;
        }
        for _ in 0..MAX_PACKETS_PER_FLUSH {
            let Some(block) = self
                .blocks
                .iter_mut()
                .find(|block| !block.pending.is_empty())
            else {
                break;
            };
            let boundary = if block.pending.len() <= MAX_PACKET_BYTES {
                block.pending.len()
            } else {
                block
                    .pending
                    .char_indices()
                    .map(|(index, _)| index)
                    .take_while(|index| *index <= MAX_PACKET_BYTES)
                    .last()
                    .unwrap_or(0)
            };
            if boundary == 0 {
                self.retire(AssistantPreviewResetReason::OverBudget);
                return;
            }
            let remaining = block.pending.split_off(boundary);
            let delta = std::mem::replace(&mut block.pending, remaining);
            let piece_index = block.next_piece;
            let Some(next_piece) = piece_index.checked_add(1) else {
                self.retire(AssistantPreviewResetReason::OverBudget);
                return;
            };
            block.next_piece = next_piece;
            self.pending_bytes = self.pending_bytes.saturating_sub(delta.len());
            self.observer.deliver(AssistantPreviewEvent::Text {
                request: self.request.clone(),
                source_request_id: block.source_request_id.clone(),
                block_id: block.block_id.clone(),
                piece_index,
                delta,
            });
        }
        self.last_emit = Some(Instant::now());
    }

    pub(crate) fn hand_off(&mut self) {
        self.flush_pending();
        self.handed_off = true;
    }
}

impl Drop for RequestPreview {
    fn drop(&mut self) {
        if !self.handed_off && !self.retired {
            let reason = if self
                .cancel
                .as_ref()
                .is_some_and(crate::agent::CancellationToken::is_cancelled)
            {
                AssistantPreviewResetReason::Cancelled
            } else {
                AssistantPreviewResetReason::Failed
            };
            self.observer.reset_request(&self.request, reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{
        Agent, AgentEvent, AgentInvocationContext, CancellationToken, ReactAgentBuilder,
    };
    use crate::error::{ReactError, Result};
    use crate::llm::types::{DeltaMessage, Message};
    use crate::llm::{ChatChunk, ChatRequest, ChatResponse, LlmClient};
    use echo_core::agent::{Critic, Critique};
    use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    type PreviewEvents = Arc<Mutex<Vec<AssistantPreviewEvent>>>;
    type PreviewCapture = (AssistantPreviewSink, PreviewEvents, Arc<Notify>);

    fn capture() -> PreviewCapture {
        let events = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let saved = events.clone();
        let changed = notify.clone();
        (
            Arc::new(move |event| {
                saved
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(event);
                changed.notify_one();
            }),
            events,
            notify,
        )
    }

    fn legacy(text: &str) -> Result<crate::llm::types::ChatCompletionChunk> {
        Ok(serde_json::from_value(serde_json::json!({
            "id":"preview","object":"chat.completion.chunk","created":0,"model":"fixture",
            "choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]
        }))?)
    }

    fn native(
        kind: Option<&str>,
        phase: &str,
        text: &str,
    ) -> Result<crate::llm::types::ChatCompletionChunk> {
        Ok(serde_json::from_value(serde_json::json!({
            "id":"preview","object":"chat.completion.chunk","created":0,"model":"fixture",
            "choices":[{"index":0,"delta":{"content":"DUPLICATE-LEGACY",
                "assistant_blocks":[{"request_id":"native-request","block_id":"native-block","sequence":0,
                    "phase":phase,"delta":text,"complete":false,"provider":"fixture",
                    "provider_source":{"protocol":"responses","request_id":"provider-request","item_id":"item",
                        "output_index":0,"content_index":0,"content_kind":kind},"reasoning":null}]},"finish_reason":null}]
        }))?)
    }

    #[test]
    fn preview_utf8_packets_source_lock_and_request_retirement_preserve_original_text() -> Result<()>
    {
        let (sink, events, _) = capture();
        let observer = PreviewObserver::new(sink);
        let mut request = observer
            .begin("framework-request".into(), None)
            .ok_or_else(|| ReactError::Other("preview request missing".into()))?;
        let original = "中文🙂".repeat(2000);
        request.observe(&native(Some("output_text"), "unknown", &original)?);
        request.observe(&legacy("DO-NOT-SWITCH-SOURCE")?);
        let mut metadata = native(None, "final_answer", "")?;
        if let Some(block) = metadata
            .choices
            .first_mut()
            .and_then(|choice| choice.delta.assistant_blocks.as_mut())
            .and_then(|blocks| blocks.first_mut())
        {
            block.provider_source = None;
            block.complete = true;
        }
        request.observe(&metadata);
        request.hand_off();
        let recorded = events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let mut actual = String::new();
        let mut expected_piece = 0;
        for event in &recorded {
            if let AssistantPreviewEvent::Text {
                source_request_id,
                block_id,
                piece_index,
                delta,
                ..
            } = event
            {
                assert_eq!(source_request_id, "native-request");
                assert_eq!(block_id, "native-block");
                assert_eq!(*piece_index, expected_piece);
                expected_piece += 1;
                assert!(delta.len() <= MAX_PACKET_BYTES);
                actual.push_str(delta);
            }
        }
        assert_eq!(actual, original);
        assert!(expected_piece > 1);
        assert!(
            !recorded
                .iter()
                .any(|event| matches!(event, AssistantPreviewEvent::Reset { .. })),
            "empty completion metadata cannot discard the original text before critic"
        );
        let mut next = observer
            .begin("next-request".into(), None)
            .ok_or_else(|| ReactError::Other("next request missing".into()))?;
        next.observe(&legacy("new")?);
        next.hand_off();
        request.observe(&native(Some("output_text"), "unknown", "STALE")?);
        observer.close(AssistantPreviewResetReason::Finished);
        let recorded = events.lock().unwrap_or_else(|error| error.into_inner());
        assert!(
            recorded
                .iter()
                .any(|event| matches!(event, AssistantPreviewEvent::Reset {
            request:Some(request),reason:AssistantPreviewResetReason::RequestReplaced,
        } if request.request_id=="framework-request"))
        );
        assert!(recorded.iter().any(|event|matches!(event, AssistantPreviewEvent::Begin { request } if request.request_index==2)));
        assert!(!recorded.iter().any(|event|matches!(event,AssistantPreviewEvent::Text { delta,.. } if delta.contains("STALE"))));
        Ok(())
    }

    #[test]
    fn preview_unknown_reasoning_and_overflow_never_expose_forbidden_or_partial_bodies()
    -> Result<()> {
        for (kind, phase) in [
            (None, "unknown"),
            (Some("reasoning"), "reasoning"),
            (Some("opaque"), "unknown"),
        ] {
            let (sink, events, _) = capture();
            let observer = PreviewObserver::new(sink);
            let mut request = observer
                .begin("request".into(), None)
                .ok_or_else(|| ReactError::Other("request missing".into()))?;
            request.observe(&native(kind, phase, "SECRET")?);
            request.hand_off();
            observer.close(AssistantPreviewResetReason::Finished);
            assert!(
                events
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .is_empty()
            );
        }
        let (signed_sink, signed_events, _) = capture();
        let signed_observer = PreviewObserver::new(signed_sink);
        let mut signed = signed_observer
            .begin("signed".into(), None)
            .ok_or_else(|| ReactError::Other("signed request missing".into()))?;
        let mut chunk = native(Some("output_text"), "unknown", "SECRET-SIGNED")?;
        if let Some(block) = chunk
            .choices
            .first_mut()
            .and_then(|choice| choice.delta.assistant_blocks.as_mut())
            .and_then(|blocks| blocks.first_mut())
        {
            block.reasoning = Some(crate::llm::types::ReasoningBlock::Signed {
                thinking: "SECRET".into(),
                signature: "opaque-signature".into(),
            });
        }
        signed.observe(&chunk);
        signed.hand_off();
        signed_observer.close(AssistantPreviewResetReason::Finished);
        assert!(
            signed_events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        let (sink, events, _) = capture();
        let observer = PreviewObserver::new(sink);
        let mut request = observer
            .begin("bounded".into(), None)
            .ok_or_else(|| ReactError::Other("request missing".into()))?;
        request.observe(&legacy(&"🙂".repeat(MAX_PENDING_BYTES))?);
        request.observe(&legacy("cannot restart after overflow")?);
        let recorded = events.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(recorded.len(), 1);
        assert!(matches!(
            recorded.first(),
            Some(AssistantPreviewEvent::Reset {
                request: Some(_),
                reason: AssistantPreviewResetReason::OverBudget,
            })
        ));
        drop(recorded);
        let (sink, events, _) = capture();
        let observer = PreviewObserver::new(sink);
        let mut request = observer
            .begin("many-blocks".into(), None)
            .ok_or_else(|| ReactError::Other("request missing".into()))?;
        for index in 0..=MAX_ACTIVE_BLOCKS {
            let mut chunk = native(Some("text"), "unknown", "piece")?;
            if let Some(block) = chunk
                .choices
                .first_mut()
                .and_then(|choice| choice.delta.assistant_blocks.as_mut())
                .and_then(|blocks| blocks.first_mut())
            {
                block.block_id = format!("block-{index}");
            }
            request.observe(&chunk);
        }
        assert!(
            events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|event| matches!(
                    event,
                    AssistantPreviewEvent::Reset {
                        reason: AssistantPreviewResetReason::OverBudget,
                        ..
                    }
                ))
        );
        Ok(())
    }

    struct BarrierModel {
        waiting: Arc<Notify>,
        release: Arc<Notify>,
        calls: AtomicUsize,
    }

    impl LlmClient for BarrierModel {
        fn chat(&self, _request: ChatRequest) -> BoxFuture<'_, Result<ChatResponse>> {
            Box::pin(async { Err(ReactError::Other("stream-only preview fixture".into())) })
        }
        fn chat_stream(
            &self,
            _request: ChatRequest,
        ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatChunk>>>> {
            let waiting = self.waiting.clone();
            let release = self.release.clone();
            let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move {
                Ok(Box::pin(async_stream::stream! {
                    yield Ok(ChatChunk { delta:DeltaMessage { content:Some("草稿一🙂".into()),..Default::default() },finish_reason:None,usage:None });
                    yield Ok(ChatChunk { delta:DeltaMessage { content:Some("草稿二中文".into()),..Default::default() },finish_reason:None,usage:None });
                    if first { waiting.notify_one(); release.notified().await; }
                    yield Ok(ChatChunk { delta:DeltaMessage::default(),finish_reason:Some("stop".into()),usage:None });
                }) as BoxStream<'static, Result<ChatChunk>>)
            })
        }
        fn model_name(&self) -> &str {
            "preview-barrier"
        }
    }

    struct BarrierCritic {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        calls: AtomicUsize,
    }
    impl Critic for BarrierCritic {
        fn critique<'a>(
            &'a self,
            _task: &'a str,
            _answer: &'a str,
            _context: &'a str,
        ) -> BoxFuture<'a, Result<Critique>> {
            Box::pin(async move {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                Ok(Critique {
                    score: 10.0,
                    passed: true,
                    feedback: "pass after original barrier".into(),
                    suggestions: vec![],
                })
            })
        }
    }

    async fn wait_for(notify: &Notify, predicate: impl Fn() -> bool) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let changed = notify.notified();
                if predicate() {
                    break;
                }
                changed.await;
            }
        })
        .await
        .map_err(|_| ReactError::Other("preview barrier did not advance".into()))
    }

    async fn real_preview_barriers(wrapped: bool, empty_guard: bool) -> Result<()> {
        let waiting = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let critic_entered = Arc::new(Notify::new());
        let critic_release = Arc::new(Notify::new());
        let model = Arc::new(BarrierModel {
            waiting: waiting.clone(),
            release: release.clone(),
            calls: AtomicUsize::new(0),
        });
        let critic = Arc::new(BarrierCritic {
            entered: critic_entered.clone(),
            release: critic_release.clone(),
            calls: AtomicUsize::new(0),
        });
        let mut concrete = ReactAgentBuilder::new()
            .llm_client(model)
            .auto_project_rules(false)
            .max_iterations(2)
            .build()?;
        concrete.config_mut().verifier_enabled = true;
        concrete.set_critic(critic.clone());
        if empty_guard {
            concrete.set_guard_manager(crate::guard::GuardManager::new());
        }
        let agent: crate::workflow::SharedAgent = if wrapped {
            crate::agent::AgentHandle::new(concrete)
                .as_shared_agent()
                .await
        } else {
            Arc::new(concrete)
        };
        let (sink, preview, changed) = capture();
        let canonical = Arc::new(Mutex::new(Vec::new()));
        let received = canonical.clone();
        let source = agent.clone();
        let collect = tokio::spawn(async move {
            let mut stream = source
                .execute_stream_message_with_preview(
                    Message::user("read through both original barriers".into()),
                    CancellationToken::new(),
                    AgentInvocationContext::default(),
                    Some(sink),
                )
                .await?;
            while let Some(event) = stream.next().await {
                received
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(event?);
            }
            Result::<()>::Ok(())
        });
        tokio::time::timeout(Duration::from_secs(2), waiting.notified())
            .await
            .map_err(|_| ReactError::Other("provider EOF barrier missing".into()))?;
        wait_for(&changed, || {
            let values = preview.lock().unwrap_or_else(|error| error.into_inner());
            let text: String = values
                .iter()
                .filter_map(|event| match event {
                    AssistantPreviewEvent::Text { delta, .. } => Some(delta.as_str()),
                    _ => None,
                })
                .collect();
            text == "草稿一🙂草稿二中文"
        })
        .await?;
        assert_eq!(
            critic.calls.load(Ordering::SeqCst),
            0,
            "provider has not reached EOF"
        );
        assert!(
            !canonical
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|event| matches!(
                    event,
                    AgentEvent::AssistantMessage { .. } | AgentEvent::FinalAnswer(_)
                ))
        );
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), critic_entered.notified())
            .await
            .map_err(|_| ReactError::Other("critic barrier missing".into()))?;
        assert!(
            !canonical
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|event| matches!(
                    event,
                    AgentEvent::AssistantMessage { .. } | AgentEvent::FinalAnswer(_)
                ))
        );
        assert!(
            !preview
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|event| matches!(event, AssistantPreviewEvent::Reset { request: None, .. }))
        );
        critic_release.notify_one();
        collect
            .await
            .map_err(|error| ReactError::Other(error.to_string()))??;
        assert!(canonical.lock().unwrap_or_else(|error|error.into_inner()).iter().any(|event|
            matches!(event,AgentEvent::FinalAnswer(answer) if answer=="草稿一🙂草稿二中文")));
        assert!(
            preview
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|event| matches!(
                    event,
                    AssistantPreviewEvent::Reset {
                        request: None,
                        reason: AssistantPreviewResetReason::Finished
                    }
                ))
        );
        let previous = preview
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        let mut plain = agent
            .execute_stream_message_with_invocation_context(
                Message::user("plain call must not inherit previous preview".into()),
                CancellationToken::new(),
                AgentInvocationContext::default(),
            )
            .await?;
        while let Some(event) = plain.next().await {
            event?;
        }
        assert_eq!(
            preview
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .len(),
            previous
        );
        agent.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn preview_real_producer_flushes_before_provider_eof_and_critic_without_canonical_publication()
    -> Result<()> {
        real_preview_barriers(false, false).await
    }

    #[tokio::test]
    async fn preview_shared_agent_wrapper_forwards_empty_guard_and_does_not_leak_to_next_invocation()
    -> Result<()> {
        real_preview_barriers(true, true).await
    }

    struct PassingCustomGuard;
    impl echo_core::guard::Guard for PassingCustomGuard {
        fn name(&self) -> &str {
            "passing custom guard still forbids preview"
        }
        fn check<'a>(
            &'a self,
            _content: &'a str,
            _direction: echo_core::guard::GuardDirection,
        ) -> BoxFuture<'a, Result<echo_core::guard::GuardResult>> {
            Box::pin(async { Ok(echo_core::guard::GuardResult::Pass) })
        }
    }

    struct ProfiledMock {
        configured: Arc<dyn LlmClient>,
        inner: Arc<crate::testing::MockLlmClient>,
    }
    impl LlmClient for ProfiledMock {
        fn chat(&self, request: ChatRequest) -> BoxFuture<'_, Result<ChatResponse>> {
            self.inner.chat(request)
        }
        fn chat_stream(
            &self,
            request: ChatRequest,
        ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatChunk>>>> {
            self.inner.chat_stream(request)
        }
        fn model_name(&self) -> &str {
            self.configured.model_name()
        }
        fn provider_name(&self) -> Option<&str> {
            self.configured.provider_name()
        }
        fn capabilities(&self) -> crate::llm::ProviderCapabilities {
            self.configured.capabilities()
        }
        fn protocol_capabilities(&self) -> crate::llm::ProviderCapabilityOverride {
            self.configured.protocol_capabilities()
        }
        fn model_profile_resolution(&self) -> crate::llm::ModelProfileResolution {
            self.configured.model_profile_resolution()
        }
    }

    #[tokio::test]
    async fn preview_nonempty_custom_guard_and_structured_json_are_suppressed_on_real_producer()
    -> Result<()> {
        for guarded in [true, false] {
            let llm =
                Arc::new(crate::testing::MockLlmClient::new().with_response("{\"allowed\":true}"));
            let config = crate::llm::LlmConfig::for_provider(
                "openai",
                "http://127.0.0.1:9/v1/chat/completions",
                "fixture-only",
                "gpt-4o",
                crate::llm::LlmApiProtocol::ChatCompletions,
            )?;
            // Real configured protocol/profile facts, while only the mock sends
            // responses. No fabricated capability flag bypasses the JSON gate.
            let profiled = Arc::new(ProfiledMock {
                configured: Arc::from(config.build_client()?),
                inner: llm.clone(),
            });
            let mut agent = ReactAgentBuilder::new()
                .configured_llm_client(profiled, config)
                .auto_project_rules(false)
                .max_iterations(2)
                .build()?;
            if guarded {
                agent.set_guard_manager(crate::guard::GuardManager::from_guards(vec![Arc::new(
                    PassingCustomGuard,
                )]));
            } else {
                agent.config_mut().response_format = Some(crate::llm::ResponseFormat::JsonObject);
            }
            let (sink, events, _) = capture();
            let mut stream = agent
                .chat_stream_message_with_preview(
                    Message::user("give the typed answer".into()),
                    CancellationToken::new(),
                    AgentInvocationContext::default(),
                    Some(sink),
                )
                .await?;
            let mut final_answer = None;
            while let Some(event) = stream.next().await {
                if let AgentEvent::FinalAnswer(answer) = event? {
                    final_answer = Some(answer);
                }
            }
            assert_eq!(final_answer.as_deref(), Some("{\"allowed\":true}"));
            assert_eq!(
                llm.call_count(),
                1,
                "suppression must not be an earlier admission failure"
            );
            assert!(
                events
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .is_empty()
            );
            agent.close().await?;
        }
        Ok(())
    }

    struct RejectOnce(AtomicUsize);
    impl Critic for RejectOnce {
        fn critique<'a>(
            &'a self,
            _task: &'a str,
            _answer: &'a str,
            _context: &'a str,
        ) -> BoxFuture<'a, Result<Critique>> {
            Box::pin(async move {
                let accepted = self.0.fetch_add(1, Ordering::SeqCst) > 0;
                Ok(Critique {
                    score: if accepted { 10.0 } else { 0.0 },
                    passed: accepted,
                    feedback: "repair original candidate".into(),
                    suggestions: vec![],
                })
            })
        }
    }

    #[tokio::test]
    async fn preview_critic_rejection_resets_original_request_without_publishing_rejected_candidate()
    -> Result<()> {
        let llm = Arc::new(
            crate::testing::MockLlmClient::new()
                .with_response("rejected draft")
                .with_response("approved answer"),
        );
        let mut agent = ReactAgentBuilder::new()
            .llm_client(llm)
            .auto_project_rules(false)
            .max_iterations(3)
            .build()?;
        agent.config_mut().verifier_enabled = true;
        let critic = Arc::new(RejectOnce(AtomicUsize::new(0)));
        agent.set_critic(critic.clone());
        let (sink, events, _) = capture();
        let mut stream = agent
            .chat_stream_message_with_preview(
                Message::user("verify the actual candidate".into()),
                CancellationToken::new(),
                AgentInvocationContext::default(),
                Some(sink),
            )
            .await?;
        let mut canonical = Vec::new();
        while let Some(event) = stream.next().await {
            canonical.push(event?);
        }
        assert_eq!(critic.0.load(Ordering::SeqCst), 2);
        assert!(!canonical.iter().any(|event|matches!(event,AgentEvent::AssistantMessage {block} if block.delta.contains("rejected draft"))));
        assert!(canonical.iter().any(
            |event| matches!(event,AgentEvent::FinalAnswer(answer) if answer=="approved answer")
        ));
        {
            let saved = events.lock().unwrap_or_else(|error| error.into_inner());
            assert!(saved.iter().any(|event|matches!(event,AssistantPreviewEvent::Text {request,delta,..} if request.request_index==1 && delta.contains("rejected"))));
            let reset=saved.iter().position(|event|matches!(event,AssistantPreviewEvent::Reset {request:Some(request),reason:AssistantPreviewResetReason::CriticRejected} if request.request_index==1))
            .ok_or_else(||ReactError::Other("rejected request was not retired".into()))?;
            let begin=saved.iter().position(|event|matches!(event,AssistantPreviewEvent::Begin {request} if request.request_index==2))
            .ok_or_else(||ReactError::Other("repair request missing".into()))?;
            assert!(reset < begin);
        }
        agent.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn preview_cancellation_closes_observation_and_preserves_original_cancelled_terminal()
    -> Result<()> {
        let waiting = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let model = Arc::new(BarrierModel {
            waiting: waiting.clone(),
            release,
            calls: AtomicUsize::new(0),
        });
        let agent = Arc::new(
            ReactAgentBuilder::new()
                .llm_client(model)
                .auto_project_rules(false)
                .max_iterations(2)
                .build()?,
        );
        let (sink, preview, changed) = capture();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let source = agent.clone();
        let collected = tokio::spawn(async move {
            let mut stream = source
                .execute_stream_message_with_preview(
                    Message::user("cancel original preview producer".into()),
                    token,
                    AgentInvocationContext::default(),
                    Some(sink),
                )
                .await?;
            let mut result = Vec::new();
            while let Some(event) = stream.next().await {
                result.push(event?);
            }
            Result::<_>::Ok(result)
        });
        wait_for(&changed, || {
            preview
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|event| matches!(event, AssistantPreviewEvent::Text { .. }))
        })
        .await?;
        cancel.cancel();
        let canonical = tokio::time::timeout(Duration::from_secs(2), collected)
            .await
            .map_err(|_| ReactError::Other("original cancelled producer did not reach EOF".into()))?
            .map_err(|error| ReactError::Other(error.to_string()))??;
        assert!(
            !canonical
                .iter()
                .any(|event| matches!(event, AgentEvent::FinalAnswer(_)))
        );
        assert!(
            canonical
                .iter()
                .any(|event| matches!(event,AgentEvent::ExecutionStatus(status)
            if status.status==echo_core::agent::ExecutionStatusKind::Cancelled))
        );
        assert!(
            preview
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|event| matches!(
                    event,
                    AssistantPreviewEvent::Reset {
                        request: None,
                        reason: AssistantPreviewResetReason::Cancelled
                    }
                ))
        );
        agent.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn preview_queued_invocations_keep_distinct_owned_callbacks_and_request_indices()
    -> Result<()> {
        let waiting = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let model = Arc::new(BarrierModel {
            waiting: waiting.clone(),
            release: release.clone(),
            calls: AtomicUsize::new(0),
        });
        let agent = Arc::new(
            ReactAgentBuilder::new()
                .llm_client(model)
                .auto_project_rules(false)
                .max_iterations(2)
                .build()?,
        );
        let (sink_a, events_a, changed_a) = capture();
        let (sink_b, events_b, _) = capture();
        let a = agent.clone();
        let first = tokio::spawn(async move {
            let mut stream = a
                .execute_stream_message_with_preview(
                    Message::user("original A".into()),
                    CancellationToken::new(),
                    AgentInvocationContext::default(),
                    Some(sink_a),
                )
                .await?;
            while let Some(event) = stream.next().await {
                event?;
            }
            Result::<()>::Ok(())
        });
        tokio::time::timeout(Duration::from_secs(2), waiting.notified())
            .await
            .map_err(|_| ReactError::Other("A did not reach its original model barrier".into()))?;
        let b = agent.clone();
        let second = tokio::spawn(async move {
            let mut stream = b
                .execute_stream_message_with_preview(
                    Message::user("queued B".into()),
                    CancellationToken::new(),
                    AgentInvocationContext::default(),
                    Some(sink_b),
                )
                .await?;
            while let Some(event) = stream.next().await {
                event?;
            }
            Result::<()>::Ok(())
        });
        wait_for(&changed_a, || {
            let saved = events_a.lock().unwrap_or_else(|error| error.into_inner());
            saved
                .iter()
                .filter_map(|event| match event {
                    AssistantPreviewEvent::Text { delta, .. } => Some(delta.as_str()),
                    _ => None,
                })
                .collect::<String>()
                == "草稿一🙂草稿二中文"
        })
        .await?;
        assert!(
            events_b
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        release.notify_one();
        first
            .await
            .map_err(|error| ReactError::Other(error.to_string()))??;
        second
            .await
            .map_err(|error| ReactError::Other(error.to_string()))??;
        {
            let a = events_a.lock().unwrap_or_else(|error| error.into_inner());
            let b = events_b.lock().unwrap_or_else(|error| error.into_inner());
            let request = |saved: &[AssistantPreviewEvent]| {
                saved
                    .iter()
                    .find_map(|event| match event {
                        AssistantPreviewEvent::Begin { request } => Some(request.clone()),
                        _ => None,
                    })
                    .ok_or_else(|| ReactError::Other("owned preview Begin missing".into()))
            };
            let request_a = request(&a)?;
            let request_b = request(&b)?;
            assert_eq!(request_a.request_index, 1);
            assert_eq!(request_b.request_index, 1);
            assert_ne!(request_a.request_id, request_b.request_id);
            assert!(a.iter().all(
            |event| !matches!(event,AssistantPreviewEvent::Text {request,..} if request!=&request_a)
        ));
            assert!(b.iter().all(
            |event| !matches!(event,AssistantPreviewEvent::Text {request,..} if request!=&request_b)
        ));
        }
        agent.close().await?;
        Ok(())
    }

    struct WrappedDropModel {
        before_eof: Arc<Notify>,
        allow_late_piece: Arc<Notify>,
        late_piece_processed: Arc<Notify>,
        allow_eof: Arc<Notify>,
        calls: AtomicUsize,
    }

    impl LlmClient for WrappedDropModel {
        fn chat(&self, _request: ChatRequest) -> BoxFuture<'_, Result<ChatResponse>> {
            Box::pin(async {
                Err(ReactError::Other(
                    "wrapped preview fixture is streaming".into(),
                ))
            })
        }
        fn chat_stream(
            &self,
            _request: ChatRequest,
        ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatChunk>>>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let before_eof = self.before_eof.clone();
            let allow_late_piece = self.allow_late_piece.clone();
            let late_piece_processed = self.late_piece_processed.clone();
            let allow_eof = self.allow_eof.clone();
            Box::pin(async move {
                Ok(Box::pin(async_stream::stream! {
                    yield Ok(ChatChunk { delta: DeltaMessage { content: Some("original-before-drop".into()), ..Default::default() }, finish_reason: None, usage: None });
                    before_eof.notify_one();
                    allow_late_piece.notified().await;
                    yield Ok(ChatChunk { delta: DeltaMessage { content: Some("LATE-PREVIEW-AFTER-OUTER-DROP".into()), ..Default::default() }, finish_reason: None, usage: None });
                    // The next poll follows processing of the actual late chunk.
                    late_piece_processed.notify_one();
                    allow_eof.notified().await;
                    yield Ok(ChatChunk { delta: DeltaMessage::default(), finish_reason: Some("stop".into()), usage: None });
                }) as BoxStream<'static, Result<ChatChunk>>)
            })
        }
        fn model_name(&self) -> &str {
            "wrapped-preview-drop"
        }
    }

    struct WrappedDropOwnerProbe {
        alive: Arc<std::sync::atomic::AtomicBool>,
        released: Arc<Notify>,
    }
    impl Drop for WrappedDropOwnerProbe {
        fn drop(&mut self) {
            self.alive.store(false, Ordering::SeqCst);
            self.released.notify_one();
        }
    }

    #[tokio::test]
    async fn preview_wrapped_consumer_drop_fences_late_text_while_original_provider_and_owner_remain_live()
    -> Result<()> {
        let before_eof = Arc::new(Notify::new());
        let allow_late_piece = Arc::new(Notify::new());
        let late_piece_processed = Arc::new(Notify::new());
        let allow_eof = Arc::new(Notify::new());
        let model = Arc::new(WrappedDropModel {
            before_eof: before_eof.clone(),
            allow_late_piece: allow_late_piece.clone(),
            late_piece_processed: late_piece_processed.clone(),
            allow_eof: allow_eof.clone(),
            calls: AtomicUsize::new(0),
        });
        let concrete = ReactAgentBuilder::new()
            .llm_client(model.clone())
            .auto_project_rules(false)
            .max_iterations(2)
            .build()?;
        let wrapped = crate::agent::AgentHandle::new(concrete)
            .as_shared_agent()
            .await;
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let released = Arc::new(Notify::new());
        let invocation = AgentInvocationContext {
            resource_guards: vec![echo_core::tools::InvocationResourceGuard::new(
                WrappedDropOwnerProbe {
                    alive: alive.clone(),
                    released: released.clone(),
                },
            )],
            ..Default::default()
        };
        let cancel = CancellationToken::new();
        let (sink, events, changed) = capture();
        let mut stream = wrapped
            .chat_stream_message_with_preview(
                Message::user("observe and then drop the outer wrapper".into()),
                cancel.clone(),
                invocation,
                Some(sink),
            )
            .await?;
        // Drain the initial canonical status, leaving the relay waiting on the
        // real inner source before any model EOF/publication can arrive.
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(event) = stream.next().await {
                if matches!(event?, AgentEvent::ExecutionStatus(status)
                    if status.status == echo_core::agent::ExecutionStatusKind::Waiting)
                {
                    return Result::<()>::Ok(());
                }
            }
            Err(ReactError::Other(
                "wrapped source ended before original Waiting".into(),
            ))
        })
        .await
        .map_err(|_| ReactError::Other("original wrapped Waiting missing".into()))??;
        tokio::time::timeout(Duration::from_secs(2), before_eof.notified())
            .await
            .map_err(|_| ReactError::Other("provider did not stop before EOF".into()))?;
        wait_for(&changed, || events.lock().unwrap_or_else(|error|error.into_inner()).iter().any(|event|
            matches!(event, AssistantPreviewEvent::Text {delta,..} if delta == "original-before-drop"))).await?;
        drop(stream);
        assert!(
            events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|event| matches!(
                    event,
                    AssistantPreviewEvent::Reset {
                        request: None,
                        reason: AssistantPreviewResetReason::ConsumerClosed
                    }
                )),
            "dropping only the outer wrapper must retire its display immediately"
        );
        assert!(
            !cancel.is_cancelled(),
            "observation retirement cannot cancel the caller's execution"
        );
        assert!(alive.load(Ordering::SeqCst));
        allow_late_piece.notify_one();
        tokio::time::timeout(Duration::from_secs(2), late_piece_processed.notified())
            .await
            .map_err(|_| {
                ReactError::Other("observation drop stopped the original producer".into())
            })?;
        assert!(
            alive.load(Ordering::SeqCst),
            "provider EOF is still blocked and its owner must remain held"
        );
        assert!(!cancel.is_cancelled());
        // Let the original source flush its late pending preview and settle by
        // its existing relay/EOF behavior; do not manufacture an outcome.
        allow_eof.notify_one();
        tokio::time::timeout(Duration::from_secs(2), released.notified())
            .await
            .map_err(|_| {
                ReactError::Other("original wrapped owner did not physically release".into())
            })?;
        wrapped.close().await?;
        assert!(!alive.load(Ordering::SeqCst));
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        let saved = events.lock().unwrap_or_else(|error| error.into_inner());
        let closed = saved
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AssistantPreviewEvent::Reset {
                        request: None,
                        reason: AssistantPreviewResetReason::ConsumerClosed
                    }
                )
            })
            .ok_or_else(|| ReactError::Other("outer preview close fence missing".into()))?;
        assert_eq!(
            saved.len(),
            closed.saturating_add(1),
            "late preview cannot pass the retired outer observation"
        );
        assert!(!saved.iter().any(
            |event| matches!(event,AssistantPreviewEvent::Text {delta,..}
            if delta.contains("LATE-PREVIEW-AFTER-OUTER-DROP"))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn preview_consumer_drop_retires_observation_without_replacing_original_physical_owner()
    -> Result<()> {
        let model = Arc::new(BarrierModel {
            waiting: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            calls: AtomicUsize::new(0),
        });
        let agent = ReactAgentBuilder::new()
            .llm_client(model)
            .auto_project_rules(false)
            .max_iterations(2)
            .build()?;
        let (sink, preview, changed) = capture();
        let stream = agent
            .chat_stream_message_with_preview(
                Message::user("close the observer".into()),
                CancellationToken::new(),
                AgentInvocationContext::default(),
                Some(sink),
            )
            .await?;
        wait_for(&changed, || {
            preview
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|event| matches!(event, AssistantPreviewEvent::Text { .. }))
        })
        .await?;
        drop(stream);
        assert!(
            preview
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|event| matches!(
                    event,
                    AssistantPreviewEvent::Reset {
                        request: None,
                        reason: AssistantPreviewResetReason::ConsumerClosed
                    }
                ))
        );
        tokio::time::timeout(Duration::from_secs(2), agent.close())
            .await
            .map_err(|_| {
                ReactError::Other("original owner did not close after consumer drop".into())
            })??;
        let saved = preview.lock().unwrap_or_else(|error| error.into_inner());
        let retired = saved
            .iter()
            .position(|event| matches!(event, AssistantPreviewEvent::Reset { request: None, .. }))
            .ok_or_else(|| ReactError::Other("observer retirement missing".into()))?;
        assert!(
            !saved
                .iter()
                .skip(retired.saturating_add(1))
                .any(|event| matches!(event, AssistantPreviewEvent::Text { .. }))
        );
        Ok(())
    }
}
