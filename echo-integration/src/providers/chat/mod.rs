use echo_core::error::{LlmError, ReactError, Result};
use echo_core::llm::capabilities::{
    ModelFactInputs, ModelProfileResolution, ModelProfileResolver, ProviderCapabilityOverride,
};
use echo_core::llm::types::{ChatCompletionRequest, ContentPart, Message, MessageContent};
use echo_core::llm::{ChatChunk, ChatRequest, ChatResponse, LlmClient};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use reqwest::Client;
use reqwest::header::HeaderMap;
use std::sync::Arc;
use tracing::{Instrument, info_span};

use super::config::LlmConfig;
use super::native_message::{blocks_from_message, output_source};
use super::thinking::translate_chat_thinking;

use super::client::{ensure_request_not_cancelled, post_json, reported_provider_error};
mod request;
mod response;
mod stream;
#[cfg(test)]
use request::{normalize_messages, normalize_wire_parts};
use response::*;
pub(super) use stream::adapt_openai_stream;
#[cfg(test)]
pub(super) use stream::chat_chunks_from_json_sse;
use stream::stream_post_json;
#[cfg(test)]
mod tests;
use super::client::bearer_headers;
// ── OpenAI Client Implementation ───────────────────────────────────────────────

/// Chat Completions protocol client.
///
/// Implements the OpenAI Chat Completions wire protocol for any endpoint that
/// speaks it.
pub struct OpenAiClient {
    client: Arc<Client>,
    config: LlmConfig,
    model_profile_resolver: ModelProfileResolver,
    header_map: HeaderMap,
}

impl OpenAiClient {
    /// Create a client with a custom configuration
    pub fn new(config: LlmConfig) -> Result<Self> {
        let header_map = bearer_headers(&config)?;
        let model_profile_resolver = config
            .model_profile_resolver_at(std::time::SystemTime::now(), &ModelFactInputs::default());
        Ok(Self {
            client: Arc::new(Self::build_http_client()),
            config,
            model_profile_resolver,
            header_map,
        })
    }

    /// Create a client with a shared HTTP client
    pub fn with_client(client: Arc<Client>, config: LlmConfig) -> Result<Self> {
        let header_map = bearer_headers(&config)?;
        let model_profile_resolver = config
            .model_profile_resolver_at(std::time::SystemTime::now(), &ModelFactInputs::default());
        Ok(Self {
            client,
            config,
            model_profile_resolver,
            header_map,
        })
    }

    pub(crate) fn with_model_profile_resolver(mut self, resolver: ModelProfileResolver) -> Self {
        self.model_profile_resolver = resolver;
        self
    }

    fn build_http_client() -> Client {
        Client::new()
    }
}

impl LlmClient for OpenAiClient {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, Result<ChatResponse>> {
        let model = self.config.model.clone();
        Box::pin(
            async move {
                let timeouts = request.timeouts.unwrap_or(self.config.timeouts);
                let body = self.request_body(&request, false)?;

                let native: serde_json::Value = post_json(
                    self.client.clone(),
                    body,
                    self.header_map.clone(),
                    &self.config.base_url,
                    timeouts,
                    request.cancel_token.clone(),
                )
                .await?;

                let response = self.decode_response(native)?;
                ensure_request_not_cancelled(request.cancel_token.as_ref())?;
                Ok(response)
            }
            .instrument(info_span!("openai_chat", model = %model)),
        )
    }

    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatChunk>>>> {
        let model = self.config.model.clone();
        Box::pin(
            async move {
                let timeouts = request.timeouts.unwrap_or(self.config.timeouts);
                let body = self.request_body(&request, true)?;
                let adapted_request = self
                    .client
                    .post(self.config.base_url.clone())
                    .headers(self.header_map.clone())
                    .json(&body);

                let stream = stream_post_json(
                    self.config
                        .provider_name
                        .clone()
                        .unwrap_or_else(|| "openai_compatible".into()),
                    adapted_request,
                    self.config.model.clone(),
                    timeouts,
                    request.cancel_token,
                )
                .await?;

                let provider = self
                    .config
                    .provider_name
                    .clone()
                    .unwrap_or_else(|| "openai_compatible".into());
                Ok(super::native_message::bind_stream_origin(
                    adapt_openai_stream(stream, provider),
                    &self.config.base_url,
                ))
            }
            .instrument(info_span!("openai_chat_stream", model = %model)),
        )
    }

    fn model_name(&self) -> &str {
        &self.config.model
    }

    fn provider_name(&self) -> Option<&str> {
        self.config.provider_name.as_deref()
    }

    fn reported_usage(
        &self,
        observation: &echo_core::llm::types::ProviderResponseMetadata,
        _previous: Option<&echo_core::llm::types::Usage>,
    ) -> Result<Option<echo_core::llm::types::Usage>> {
        if observation.protocol != echo_core::llm::LlmApiProtocol::ChatCompletions
            || observation.provider
                != self
                    .config
                    .provider_name
                    .as_deref()
                    .unwrap_or("openai_compatible")
        {
            return Ok(None);
        }
        let Some(raw) = observation.usage.as_ref().filter(|raw| raw.is_object()) else {
            return Ok(None);
        };
        let usage =
            serde_json::from_value::<echo_core::llm::types::Usage>(raw.clone()).map_err(|_| {
                LlmError::InvalidResponse("reported Chat usage is not representable".into())
            })?;
        Ok((usage.prompt_tokens.is_some()
            || usage.completion_tokens.is_some()
            || usage.total_tokens.is_some())
        .then_some(usage))
    }

    fn protocol_capabilities(&self) -> ProviderCapabilityOverride {
        ProviderCapabilityOverride::openai_chat_protocol()
    }

    fn model_profile_resolution(&self) -> ModelProfileResolution {
        self.model_profile_resolver.resolve_for_protocol_at(
            self.config.provider_name.as_deref().unwrap_or(""),
            &self.config.model,
            self.config.api_protocol,
            Some(&self.config.base_url),
            std::time::SystemTime::now(),
        )
    }

    fn capabilities(&self) -> echo_core::llm::capabilities::ProviderCapabilities {
        self.model_profile_resolution().profile.capabilities
    }
}
