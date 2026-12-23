//! 原模型客户端与真实 SQLite 执行者的容量、取消和物理 EOF 合同。
#![cfg(feature = "sqlite")]

use echo_core::{
    agent::CancellationToken,
    error::{LlmError, ReactError, Result},
    execution::{ExecutionScope, ExecutionStatus, ExecutionStore, TerminalStatus},
    llm::{
        AdmittedLlmClient, ChatChunk, ChatRequest, ChatResponse, DeltaMessage, LlmClient,
        LlmTimeouts, Message,
    },
    tools::native_execution::ResourceAdmission,
};
use echo_state::sqlite::{
    DatabaseKind, SqliteDatabase, SqliteExecutionStore, ensure_execution_schema,
};
use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Semaphore;

struct Provider(AtomicUsize);
impl LlmClient for Provider {
    fn model_name(&self) -> &str {
        "model-contract"
    }
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, Result<ChatResponse>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            match request.user_id.as_deref() {
                Some("reject") => Err(LlmError::ApiError {
                    status: 429,
                    message: "throttle".into(),
                }
                .into()),
                Some("network") => Err(LlmError::NetworkError("lost response".into()).into()),
                _ => Ok(ChatResponse {
                    message: Message::assistant("result".into()),
                    finish_reason: Some("stop".into()),
                    usage: None,
                    raw: Default::default(),
                }),
            }
        })
    }
    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatChunk>>>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let mut chunks = vec![Ok(ChatChunk {
                delta: DeltaMessage::default(),
                finish_reason: Some("stop".into()),
                usage: None,
            })];
            if request.user_id.as_deref() == Some("error") {
                chunks.push(Err(LlmError::NetworkError("truncated stream".into()).into()));
            }
            Ok(futures::stream::iter(chunks).boxed())
        })
    }
}

struct Fixture {
    store: Arc<SqliteExecutionStore>,
    scope: ExecutionScope,
    permits: Arc<Semaphore>,
    provider: Arc<Provider>,
    client: AdmittedLlmClient,
}
impl Fixture {
    fn new() -> Result<Self> {
        let db = SqliteDatabase::open_in_memory_core(DatabaseKind::Workspace, "g", Some("scope"))?;
        ensure_execution_schema(&db)?;
        let store = Arc::new(SqliteExecutionStore::new(db));
        let scope = ExecutionScope::new("scope".into(), store.clone());
        let permits = Arc::new(Semaphore::new(1));
        let provider = Arc::new(Provider(AtomicUsize::new(0)));
        let client = AdmittedLlmClient::new(
            provider.clone(),
            ResourceAdmission::from_semaphore(permits.clone()),
        );
        Ok(Self {
            store,
            scope,
            permits,
            provider,
            client,
        })
    }
    fn assert_terminal(
        &self,
        id: &str,
        status: TerminalStatus,
        reason: &str,
        cancelled: bool,
    ) -> Result<()> {
        let receipt = self
            .store
            .receipt(id)?
            .ok_or_else(|| ReactError::Other("missing model receipt".into()))?;
        assert_eq!(receipt.status, ExecutionStatus::Terminal(status));
        assert_eq!(receipt.terminal_reason.as_deref(), Some(reason));
        assert_eq!(receipt.cancel_requested, cancelled);
        Ok(())
    }
}

#[tokio::test]
async fn waiting_for_capacity_does_not_start_a_provider_or_lose_a_permit() -> Result<()> {
    let f = Fixture::new()?;
    let permit = f
        .permits
        .acquire()
        .await
        .map_err(|e| ReactError::Other(e.to_string()))?;
    for id in ["cancel", "deadline", "drop"] {
        let token = CancellationToken::new();
        let mut request = ChatRequest {
            cancel_token: Some(token.clone()),
            ..Default::default()
        };
        let attempt = f
            .scope
            .clone()
            .admit_model(id.into(), None, Some(token.clone()))
            .await?;
        assert_eq!(
            f.store.receipt(id)?.map(|r| r.status),
            Some(ExecutionStatus::Admitted)
        );
        if id == "deadline" {
            request.timeouts = Some(
                LlmTimeouts::default().with_request_timeout(std::time::Duration::from_millis(5)),
            );
        }
        let mut waiting = f.client.chat_stream_with_attempt(request, attempt);
        assert!(futures::poll!(&mut waiting).is_pending());
        if id == "cancel" {
            token.cancel();
        }
        if id == "drop" {
            drop(waiting);
        } else {
            assert!(waiting.await.is_err());
        }
        f.assert_terminal(id, TerminalStatus::Cancelled, "not_started", id == "cancel")?;
        assert_eq!(f.provider.0.load(Ordering::SeqCst), 0);
        assert_eq!(f.permits.available_permits(), 0);
    }
    drop(permit);
    assert_eq!(f.permits.available_permits(), 1);
    Ok(())
}

#[tokio::test]
async fn terminal_chunk_is_not_eof_and_dropped_or_failed_streams_stay_unknown() -> Result<()> {
    let f = Fixture::new()?;
    for id in ["eof", "drop", "cancel", "error"] {
        let token = CancellationToken::new();
        let request = ChatRequest {
            cancel_token: Some(token.clone()),
            user_id: Some(id.into()),
            ..Default::default()
        };
        let attempt = f
            .scope
            .clone()
            .admit_model(id.into(), None, Some(token.clone()))
            .await?;
        let mut stream = f.client.chat_stream_with_attempt(request, attempt).await?;
        let first = stream
            .next()
            .await
            .ok_or_else(|| ReactError::Other("no first chunk".into()))??;
        assert_eq!(first.finish_reason.as_deref(), Some("stop"));
        assert_eq!(
            f.store.receipt(id)?.map(|r| r.status),
            Some(ExecutionStatus::Running)
        );
        assert!(f.store.reconcile_after_restart("scope")?.is_empty());
        assert_eq!(f.permits.available_permits(), 0);
        match id {
            "eof" => {
                assert!(stream.next().await.is_none());
                assert_eq!(f.permits.available_permits(), 1);
                f.assert_terminal(id, TerminalStatus::Settled, "provider_eof", false)?;
            }
            "error" => {
                assert!(matches!(stream.next().await, Some(Err(ReactError::Llm(_)))));
                f.assert_terminal(id, TerminalStatus::Unknown, "provider_stream_error", false)?;
            }
            "cancel" => {
                token.cancel();
                drop(stream);
                f.assert_terminal(id, TerminalStatus::Unknown, "cancelled_before_eof", true)?;
            }
            _ => {
                drop(stream);
                f.assert_terminal(id, TerminalStatus::Unknown, "model_owner_lost", false)?;
            }
        }
    }
    assert_eq!(f.permits.available_permits(), 1);
    assert_eq!(f.provider.0.load(Ordering::SeqCst), 4);
    Ok(())
}

#[tokio::test]
async fn non_streaming_rejection_and_loss_have_independent_receipts() -> Result<()> {
    let f = Fixture::new()?;
    for id in ["reject", "network", "reply"] {
        let request = ChatRequest {
            user_id: Some(id.into()),
            ..Default::default()
        };
        let attempt = f
            .scope
            .clone()
            .admit_model(id.into(), Some("parent".into()), None)
            .await?;
        let result = f.client.chat_with_attempt(request, attempt).await;
        assert_eq!(result.is_ok(), id == "reply");
        assert!(
            f.scope
                .clone()
                .admit_model(id.into(), None, None)
                .await
                .is_err()
        );
        assert_eq!(f.permits.available_permits(), 1);
    }
    f.assert_terminal(
        "reject",
        TerminalStatus::Settled,
        "provider_rejected",
        false,
    )?;
    f.assert_terminal(
        "network",
        TerminalStatus::Unknown,
        "provider_request_error",
        false,
    )?;
    f.assert_terminal("reply", TerminalStatus::Settled, "provider_response", false)?;
    assert_eq!(f.provider.0.load(Ordering::SeqCst), 3);
    Ok(())
}
