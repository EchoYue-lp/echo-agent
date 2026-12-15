//! Compatible load-only recovery and explicit compression use the original
//! product scope with a distinct, durable runtime checkpoint identity.

use super::{AgentConfig, CancellationToken, ReactAgent};
use crate::agent::snapshot::AgentRunSnapshot;
use crate::compression::ContextCompressor;
use crate::error::Result;
use crate::memory::SqliteConversationStore;
use crate::state::{
    RuntimeGenerationRetireRequest, RuntimeStateExpectedVersion, RuntimeStateStore,
    RuntimeStateVersion, SqliteRuntimeStateStore,
};
use crate::testing::MockLlmClient;
use crate::trace::RunStore;
use echo_core::agent::AgentInvocationContext;
use echo_core::compression::{CompressionInput, CompressionOutput};
use echo_core::llm::types::Message;
use echo_state::sqlite::{DatabaseKind, SqliteDatabase};
use futures::future::BoxFuture;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Semaphore;

const SCOPE: &str = "original-product-conversation";
const A: &str = "original-runtime-a";
const B: &str = "new-runtime-b";

struct Fixture {
    conversations: Arc<SqliteConversationStore>,
    runtime: Arc<SqliteRuntimeStateStore>,
    model: Arc<MockLlmClient>,
}

impl Fixture {
    fn new() -> Result<Self> {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "entrypoint-generation",
            Some("original-workspace"),
        )?;
        Ok(Self {
            conversations: Arc::new(SqliteConversationStore::from_database(database.clone())?),
            runtime: Arc::new(SqliteRuntimeStateStore::from_database(database)?),
            model: Arc::new(MockLlmClient::new()),
        })
    }

    fn agent(&self) -> ReactAgent {
        let mut agent = ReactAgent::new(
            AgentConfig::minimal("entrypoint-model", "original-agent")
                .conversation_id(SCOPE)
                .enable_tool(false),
        )
        .with_llm_client(self.model.clone());
        agent.set_conversation_store(self.conversations.clone());
        agent.set_state_store(self.runtime.clone());
        agent
    }

    async fn persist(&self, runtime_id: &str, text: &str) -> Result<()> {
        // A real transcript producer establishes this generation and epoch.
        // No test writes a shadow checkpoint or seeds the hydration fields.
        let agent = self.agent();
        agent
            .context()
            .lock()
            .await
            .push(Message::user(text.into()));
        let snapshot =
            AgentRunSnapshot::from_agent_with_invocation(&agent, &invocation(runtime_id));
        let settlement = snapshot
            .save_transcript_projection(agent.context(), None)
            .await?;
        assert_eq!(
            settlement.status,
            crate::memory::TranscriptProjectionSettlementStatus::Settled
        );
        Ok(())
    }
}

fn invocation(runtime_id: &str) -> AgentInvocationContext {
    AgentInvocationContext {
        runtime_state_id: Some(runtime_id.into()),
        transcript_generation_id: Some(runtime_id.into()),
        ..Default::default()
    }
}

fn message_text(messages: &[Message]) -> Vec<Option<String>> {
    messages.iter().map(Message::text_content).collect()
}

struct RecordingCompressor {
    calls: Arc<AtomicUsize>,
}

impl ContextCompressor for RecordingCompressor {
    fn compress(&self, input: CompressionInput) -> BoxFuture<'_, Result<CompressionOutput>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let mut messages = input.messages;
            messages.push(Message::assistant("original compressor summary".into()));
            Ok(CompressionOutput {
                messages,
                evicted: Vec::new(),
                checkpoint: None,
            })
        })
    }
}

#[tokio::test]
async fn explicit_recovery_loads_the_requested_generation_without_model_or_tool() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.persist(A, "runtime A original body").await?;
    fixture.persist(B, "runtime B original body").await?;
    let before_a = fixture.runtime.load_runtime_state(SCOPE, A).await?.unwrap();
    let before_b = fixture.runtime.load_runtime_state(SCOPE, B).await?.unwrap();
    let agent = fixture.agent();
    assert!(agent.resume_from_state_store().await?.is_none());
    assert!(
        agent
            .resume_from_state_store_for_runtime(" \t")
            .await
            .is_err()
    );
    let restored = agent.resume_from_state_store_for_runtime(B).await?.unwrap();
    assert_eq!(restored.conversation_id, B);
    assert_eq!(agent.conversation_id(), Some(SCOPE));
    let messages = agent.get_messages().await;
    assert!(
        message_text(&messages)
            .iter()
            .flatten()
            .any(|text| text.contains("runtime B original body"))
    );
    assert!(
        !message_text(&messages)
            .iter()
            .flatten()
            .any(|text| text.contains("runtime A original body"))
    );
    assert_eq!(fixture.model.call_count(), 0);
    assert_eq!(
        fixture
            .runtime
            .load_runtime_state(SCOPE, A)
            .await?
            .unwrap()
            .version,
        before_a.version
    );
    assert_eq!(
        fixture
            .runtime
            .load_runtime_state(SCOPE, B)
            .await?
            .unwrap()
            .version,
        before_b.version
    );
    assert!(
        agent
            .resume_from_state_store_for_runtime("absent-runtime")
            .await?
            .is_none()
    );
    assert_eq!(fixture.model.call_count(), 0);
    Ok(())
}

#[tokio::test]
async fn explicit_recovery_keeps_retired_generation_fenced() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.persist(A, "old retired generation").await?;
    let before = fixture.runtime.load_runtime_state(SCOPE, A).await?.unwrap();
    let revision = match before.version {
        RuntimeStateVersion::Managed { revision } => revision,
        other => panic!("real producer must create managed authority: {other:?}"),
    };
    fixture
        .runtime
        .retire_runtime_generation(RuntimeGenerationRetireRequest::prepare(
            SCOPE,
            A,
            before.scope.revision,
            RuntimeStateExpectedVersion::Managed { revision },
        )?)
        .await?;
    let agent = fixture.agent();
    assert!(agent.resume_from_state_store_for_runtime(A).await.is_err());
    let after = fixture.runtime.load_runtime_state(SCOPE, A).await?.unwrap();
    assert!(matches!(after.version, RuntimeStateVersion::Retired { .. }));
    assert!(after.checkpoint.is_none());
    assert_eq!(fixture.model.call_count(), 0);
    Ok(())
}

#[tokio::test]
async fn same_revision_foreign_window_is_rejected_before_manual_trace_or_compressor() -> Result<()>
{
    let fixture = Fixture::new()?;
    fixture.persist(A, "A window must stay A").await?;
    fixture.persist(B, "B window must stay B").await?;
    let before_a = fixture.runtime.load_runtime_state(SCOPE, A).await?.unwrap();
    let before_b = fixture.runtime.load_runtime_state(SCOPE, B).await?.unwrap();
    assert_eq!(
        before_a.version, before_b.version,
        "the counterexample requires equal numeric versions"
    );
    let mut agent = fixture.agent();
    let traces = Arc::new(crate::trace::InMemoryRunStore::new());
    agent.set_run_store(traces.clone());
    let calls = Arc::new(AtomicUsize::new(0));
    agent
        .set_compressor(RecordingCompressor {
            calls: calls.clone(),
        })
        .await;
    assert!(
        agent
            .force_compress_context_with_invocation(None, &invocation(B))
            .await
            .is_err()
    );
    assert!(traces.list_all(100).await?.is_empty());
    agent.resume_from_state_store_for_runtime(A).await?.unwrap();
    let before_messages = agent.get_messages().await;
    let trace_count = traces.list_all(100).await?.len();
    assert!(
        agent
            .force_compress_context_with_invocation(None, &invocation(B))
            .await
            .is_err()
    );
    assert_eq!(traces.list_all(100).await?.len(), trace_count);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        message_text(&agent.get_messages().await),
        message_text(&before_messages)
    );
    assert_eq!(
        fixture
            .runtime
            .load_runtime_state(SCOPE, A)
            .await?
            .unwrap()
            .version,
        before_a.version
    );
    assert_eq!(
        fixture
            .runtime
            .load_runtime_state(SCOPE, B)
            .await?
            .unwrap()
            .version,
        before_b.version
    );
    // A plain/default snapshot cannot save A's hydrated window as raw SCOPE.
    let plain = AgentRunSnapshot::from_agent(&agent);
    assert!(
        plain
            .save_transcript_projection(agent.context(), None)
            .await
            .is_err()
    );
    assert!(
        fixture
            .runtime
            .load_runtime_state(SCOPE, SCOPE)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn explicit_manual_compression_saves_only_the_restored_runtime() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.persist(B, "the original restored B input").await?;
    let agent = fixture.agent();
    agent.resume_from_state_store_for_runtime(B).await?.unwrap();
    assert!(
        agent
            .resume_from_state_store_for_runtime("missing-checkpoint")
            .await?
            .is_none()
    );
    let calls = Arc::new(AtomicUsize::new(0));
    agent
        .set_compressor(RecordingCompressor {
            calls: calls.clone(),
        })
        .await;
    agent
        .force_compress_context_with_invocation(Some("keep original B"), &invocation(B))
        .await?;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let saved = fixture
        .runtime
        .load_runtime_state(SCOPE, B)
        .await?
        .unwrap()
        .checkpoint
        .unwrap();
    assert_eq!(saved.conversation_id, B);
    let restored = saved.restore_managed_runtime_payload()?;
    assert!(
        message_text(&restored.messages)
            .iter()
            .flatten()
            .any(|text| text.contains("original compressor summary"))
    );
    assert_eq!(
        restored
            .transcript_projection
            .as_ref()
            .unwrap()
            .generation_id,
        B
    );
    assert!(
        fixture
            .runtime
            .load_runtime_state(SCOPE, SCOPE)
            .await?
            .is_none()
    );
    assert_eq!(agent.conversation_id(), Some(SCOPE));
    assert_eq!(fixture.model.call_count(), 0);
    Ok(())
}

struct GatedCompressor {
    entered: Arc<Semaphore>,
    release: Arc<Semaphore>,
    calls: Arc<AtomicUsize>,
    cancelled: Arc<AtomicUsize>,
}

impl ContextCompressor for GatedCompressor {
    fn compress(&self, input: CompressionInput) -> BoxFuture<'_, Result<CompressionOutput>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.add_permits(1);
        Box::pin(async move {
            self.release.acquire().await.unwrap().forget();
            self.cancelled.store(
                usize::from(
                    input
                        .cancel_token
                        .as_ref()
                        .is_some_and(|token| token.is_cancelled()),
                ),
                Ordering::SeqCst,
            );
            Ok(CompressionOutput {
                messages: input.messages,
                evicted: Vec::new(),
                checkpoint: None,
            })
        })
    }
}

#[tokio::test]
async fn explicit_compression_retains_execution_lock_and_original_cancel_until_provider_settles()
-> Result<()> {
    let fixture = Fixture::new()?;
    fixture
        .persist(B, "B owned physical compression input")
        .await?;
    let agent = Arc::new(fixture.agent());
    agent.resume_from_state_store_for_runtime(B).await?.unwrap();
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let cancelled = Arc::new(AtomicUsize::new(0));
    agent
        .set_compressor(GatedCompressor {
            entered: entered.clone(),
            release: release.clone(),
            calls: calls.clone(),
            cancelled: cancelled.clone(),
        })
        .await;
    let cancel = CancellationToken::new();
    let mut identity = invocation(B);
    identity.cancel = Some(cancel.clone());
    let compression_agent = agent.clone();
    let mut compression = tokio::spawn(async move {
        compression_agent
            .force_compress_context_with_invocation(None, &identity)
            .await
    });
    entered.acquire().await.unwrap().forget();
    cancel.cancel();
    assert!(
        !compression.is_finished(),
        "cancel cannot claim an unsettled provider ended"
    );
    let mut resume = Box::pin(agent.resume_from_state_store_for_runtime(B));
    assert!(
        futures::poll!(resume.as_mut()).is_pending(),
        "recovery must not hydrate through active compression"
    );
    release.add_permits(1);
    let result = (&mut compression).await.unwrap();
    assert!(
        matches!(result, Err(crate::error::ReactError::Agent(ref error))
        if matches!(error.as_ref(), echo_core::error::AgentError::Cancelled(reason) if reason == "manual compression"))
    );
    assert!(resume.await?.is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.model.call_count(), 0);
    Ok(())
}

#[tokio::test]
async fn legacy_no_store_defaults_remain_valid_and_do_not_require_hydration() -> Result<()> {
    let agent = ReactAgent::new(AgentConfig::minimal("test-model", "standalone"));
    assert!(agent.resume_from_state_store().await?.is_none());
    agent
        .context()
        .lock()
        .await
        .push(Message::user("standalone original context".into()));
    agent
        .force_compress_context_with_options(None, None)
        .await?;
    assert!(!agent.get_messages().await.is_empty());
    Ok(())
}

#[tokio::test]
async fn explicit_manual_compression_rejects_a_hydrated_runtime_owned_by_another_scope()
-> Result<()> {
    let fixture = Fixture::new()?;
    let foreign_scope = "other-product-conversation";
    let foreign_runtime = "other-product-runtime";
    let mut producer = ReactAgent::new(
        AgentConfig::minimal("entrypoint-model", "same-role")
            .conversation_id(foreign_scope)
            .enable_tool(false),
    );
    producer.set_conversation_store(fixture.conversations.clone());
    producer.set_state_store(fixture.runtime.clone());
    producer
        .context()
        .lock()
        .await
        .push(Message::user("foreign window".into()));
    let snapshot =
        AgentRunSnapshot::from_agent_with_invocation(&producer, &invocation(foreign_runtime));
    snapshot
        .save_transcript_projection(producer.context(), None)
        .await?;
    let mut agent = fixture.agent();
    // This is the existing streaming hydration helper with a genuine typed
    // scope/runtime owner; it does not set test-only hydration state.
    agent
        .hydrate_managed_runtime_before_input_guard(foreign_scope, foreign_runtime)
        .await?;
    let traces = Arc::new(crate::trace::InMemoryRunStore::new());
    agent.set_run_store(traces.clone());
    let before = fixture
        .runtime
        .load_runtime_state(foreign_scope, foreign_runtime)
        .await?
        .unwrap();
    let messages = agent.get_messages().await;
    assert!(
        agent
            .force_compress_context_with_invocation(None, &invocation(foreign_runtime))
            .await
            .is_err()
    );
    assert!(traces.list_all(100).await?.is_empty());
    assert_eq!(
        message_text(&agent.get_messages().await),
        message_text(&messages)
    );
    assert_eq!(
        fixture
            .runtime
            .load_runtime_state(foreign_scope, foreign_runtime)
            .await?
            .unwrap()
            .version,
        before.version
    );
    assert_eq!(fixture.model.call_count(), 0);
    Ok(())
}
