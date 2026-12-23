//! 物理模型请求准入。许可随原始 future 或流保留，直至 EOF 或物理对象析构。
//! 只代理原提供商的元数据，不推断新的能力、用量或重试策略。

use super::capabilities::{
    ModelProfileResolution, ProviderCapabilities, ProviderCapabilityOverride,
};
use super::{ChatChunk, ChatRequest, ChatResponse, LlmClient};
use crate::error::{AgentError, LlmError, ReactError, Result};
use crate::execution::{ModelAttempt, TerminalStatus};
use crate::tools::native_execution::ResourceAdmission;
use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use std::sync::Arc;
use std::time::Instant;

pub(super) async fn observe_response<T>(
    attempt: ModelAttempt,
    response: Result<T>,
    success_reason: &'static str,
) -> Result<T> {
    let cancelled = attempt.cancelled();
    let (status, reason) = match &response {
        Ok(_) => (TerminalStatus::Settled, success_reason),
        Err(ReactError::Llm(error))
            if matches!(
                error.as_ref(),
                LlmError::ApiError {
                    status: 400..=499,
                    ..
                } | LlmError::ProviderError { .. }
            ) =>
        {
            (TerminalStatus::Settled, "provider_rejected")
        }
        Err(_) => (TerminalStatus::Unknown, "provider_request_error"),
    };
    if let Err(failure) = attempt.finish(status, reason, cancelled).await {
        // 无法持久化时终止本轮。调用者不能把记录失败当作再次请求的依据。
        tracing::error!(%failure,"could not persist model request outcome");
        return Err(failure);
    }
    response
}

pub(super) fn observe_stream(
    attempt: ModelAttempt,
    stream: BoxStream<'static, Result<ChatChunk>>,
) -> BoxStream<'static, Result<ChatChunk>> {
    futures::stream::unfold(Some((stream, attempt)), |state| async move {
        let (mut stream, attempt) = state?;
        let next = stream.next().await;
        if let Some(Ok(chunk)) = next {
            return Some((Ok(chunk), Some((stream, attempt))));
        }
        drop(stream);
        let cancelled = attempt.cancelled();
        let (status, reason) = if cancelled {
            (TerminalStatus::Unknown, "cancelled_before_eof")
        } else if next.is_some() {
            (TerminalStatus::Unknown, "provider_stream_error")
        } else {
            (TerminalStatus::Settled, "provider_eof")
        };
        let persisted = attempt.finish(status, reason, cancelled).await;
        match (next, persisted) {
            (Some(item), receipt) => {
                if let Err(failure) = receipt {
                    tracing::error!(%failure, "could not persist model stream failure");
                }
                Some((item, None))
            }
            (None, Err(failure)) => Some((Err(failure), None)),
            (None, Ok(())) => None,
        }
    })
    .boxed()
}

fn retain_permit(
    stream: BoxStream<'static, Result<ChatChunk>>,
    permit: crate::tools::InvocationResourceGuard,
) -> BoxStream<'static, Result<ChatChunk>> {
    futures::stream::unfold((stream, permit), |(mut stream, permit)| async move {
        let item = stream.next().await;
        item.map(|item| (item, (stream, permit)))
    })
    .boxed()
}

pub struct AdmittedLlmClient {
    inner: Arc<dyn LlmClient>,
    admission: ResourceAdmission,
}

impl AdmittedLlmClient {
    pub fn new(inner: Arc<dyn LlmClient>, admission: ResourceAdmission) -> Self {
        Self { inner, admission }
    }

    fn cancel_for(request: &ChatRequest) -> crate::agent::CancellationToken {
        request.cancel_token.clone().unwrap_or_default()
    }

    fn deadline_for(request: &ChatRequest) -> Option<Instant> {
        request
            .timeouts
            .and_then(|timeouts| timeouts.request_timeout())
            .and_then(|timeout| Instant::now().checked_add(timeout))
    }

    async fn acquire(
        &self,
        request: &ChatRequest,
    ) -> crate::error::Result<crate::tools::InvocationResourceGuard> {
        let cancel = Self::cancel_for(request);
        self.admission
            .acquire(&cancel, Self::deadline_for(request))
            .await
            .map_err(|error| match error {
                crate::tools::NativeExecutionAdmissionError::Cancelled => {
                    ReactError::Agent(Box::new(AgentError::Cancelled(
                        "model request admission cancelled".into(),
                    )))
                }
                crate::tools::NativeExecutionAdmissionError::Deadline => {
                    ReactError::Agent(Box::new(AgentError::Timeout(
                        "model request admission deadline elapsed".into(),
                    )))
                }
                crate::tools::NativeExecutionAdmissionError::Closed => {
                    ReactError::Other("model request admission is closed".into())
                }
            })
    }
}

impl LlmClient for AdmittedLlmClient {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, crate::error::Result<ChatResponse>> {
        Box::pin(async move {
            let _permit = self.acquire(&request).await?;
            self.inner.chat(request).await
        })
    }

    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<'_, crate::error::Result<BoxStream<'static, crate::error::Result<ChatChunk>>>>
    {
        Box::pin(async move {
            let permit = self.acquire(&request).await?;
            let stream = self.inner.chat_stream(request).await?;
            Ok(retain_permit(stream, permit))
        })
    }

    fn chat_with_attempt(
        &self,
        request: ChatRequest,
        attempt: ModelAttempt,
    ) -> BoxFuture<'_, Result<ChatResponse>> {
        Box::pin(async move {
            let _permit = self.acquire(&request).await?;
            self.inner.chat_with_attempt(request, attempt).await
        })
    }

    fn chat_stream_with_attempt(
        &self,
        request: ChatRequest,
        attempt: ModelAttempt,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatChunk>>>> {
        Box::pin(async move {
            let permit = self.acquire(&request).await?;
            let stream = self
                .inner
                .chat_stream_with_attempt(request, attempt)
                .await?;
            Ok(retain_permit(stream, permit))
        })
    }

    fn model_name(&self) -> &str {
        self.inner.model_name()
    }

    fn provider_name(&self) -> Option<&str> {
        self.inner.provider_name()
    }

    fn reported_usage(
        &self,
        observation: &crate::llm::types::ProviderResponseMetadata,
        previous: Option<&crate::llm::types::Usage>,
    ) -> crate::error::Result<Option<crate::llm::types::Usage>> {
        self.inner.reported_usage(observation, previous)
    }

    fn protocol_capabilities(&self) -> ProviderCapabilityOverride {
        self.inner.protocol_capabilities()
    }

    fn model_profile_resolution(&self) -> ModelProfileResolution {
        self.inner.model_profile_resolution()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities()
    }
}
