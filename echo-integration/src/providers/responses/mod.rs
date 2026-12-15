//! OpenAI Responses API adapter.
//!
//! The adapter keeps the framework's provider-neutral `LlmClient` contract and
//! translates full local conversation history into Responses input items. embedding application
//! therefore remains file/local-history authoritative and does not depend on
//! `previous_response_id`, hosted conversations, or server-side storage.

use echo_core::agent::{AssistantMessageBlock, AssistantPhase};
use echo_core::error::{LlmError, Result};
#[cfg(test)]
use echo_core::llm::ThinkingLevel;
use echo_core::llm::capabilities::{
    ModelFactInputs, ModelProfileResolution, ModelProfileResolver, ProviderCapabilityOverride,
};
use echo_core::llm::types::{
    ChatCompletionResponse, Choice, ContentPart, DeltaFunctionCall, DeltaMessage, DeltaToolCall,
    FunctionCall, Message, MessageContent, ProviderResponseMetadata, ReasoningBlock,
    ResponseFormat, Role, TokenUsageDetails, ToolCall, ToolDefinition, Usage,
};
use echo_core::llm::{
    ChatChunk, ChatRequest, ChatResponse, LlmClient, ThinkingConfig, ThinkingProtocol, ToolChoice,
};
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use reqwest::Client;
use reqwest::header::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, info_span};

use super::client::bearer_headers;
use super::client::{JsonSseEvent, ensure_request_not_cancelled, post_json, stream_json_sse};
use super::config::LlmConfig;
use super::native_message::output_source;
use echo_core::llm::LlmApiProtocol;

mod diagnostics;
use diagnostics::ResponsesDiagnostics;

mod replay;
mod request;
use replay::*;
mod response;
mod stream;

#[cfg(test)]
use request::messages_to_input;
use response::*;
use stream::*;

/// Client for the OpenAI Responses API.
pub struct ResponsesClient {
    client: Arc<Client>,
    config: LlmConfig,
    model_profile_resolver: ModelProfileResolver,
    header_map: HeaderMap,
}

impl ResponsesClient {
    /// Create a Responses client from an injected provider configuration.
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

    pub(crate) fn with_model_profile_resolver(mut self, resolver: ModelProfileResolver) -> Self {
        self.model_profile_resolver = resolver;
        self
    }

    /// Create a Responses client with a shared HTTP client.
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

    /// Send a complete Responses request body without narrowing its schema.
    ///
    /// This is the low-level path for hosted tools, background responses,
    /// conversations, metadata, service tiers, and future Responses fields
    /// that are intentionally outside the provider-neutral [`ChatRequest`].
    pub async fn create_raw(&self, request: Value) -> Result<Value> {
        post_json(
            self.client.clone(),
            request,
            self.header_map.clone(),
            &self.config.base_url,
            self.config.timeouts,
            None,
        )
        .await
    }

    /// Stream complete semantic Responses events without narrowing the event schema.
    pub async fn create_raw_stream(
        &self,
        request: Value,
        cancel_token: Option<CancellationToken>,
    ) -> Result<BoxStream<'static, Result<Value>>> {
        let request = self
            .client
            .post(&self.config.base_url)
            .headers(self.header_map.clone())
            .json(&request);
        let raw_stream = stream_json_sse(
            request,
            self.config.model.clone(),
            self.config.timeouts,
            cancel_token,
        )
        .await?;
        let stream = async_stream::try_stream! {
            futures::pin_mut!(raw_stream);
            while let Some(event) = raw_stream.next().await {
                match event? {
                    JsonSseEvent::Done => return,
                    JsonSseEvent::Data(value) => yield value,
                }
            }
        };
        Ok(Box::pin(stream))
    }

    fn build_http_client() -> Client {
        Client::new()
    }
}

impl LlmClient for ResponsesClient {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, Result<ChatResponse>> {
        let model = self.config.model.clone();
        Box::pin(
            async move {
                self.config.validate_input_modalities(&request.messages)?;
                let timeouts = request.timeouts.unwrap_or(self.config.timeouts);
                let body = self.request_body(&request, false)?;
                let raw = post_json(
                    self.client.clone(),
                    body,
                    self.header_map.clone(),
                    &self.config.base_url,
                    timeouts,
                    request.cancel_token.clone(),
                )
                .await?;
                let mut response = response_to_chat_for_provider(
                    raw,
                    self.config
                        .provider_name
                        .as_deref()
                        .unwrap_or("openai_responses"),
                )?;
                if let Some(record) = &mut response.message.provider_response {
                    record.replay.endpoint = Some(super::native_message::endpoint_fingerprint(
                        &self.config.base_url,
                    ));
                }
                ensure_request_not_cancelled(request.cancel_token.as_ref())?;
                Ok(response)
            }
            .instrument(info_span!("openai_responses", model = %model)),
        )
    }

    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatChunk>>>> {
        let model = self.config.model.clone();
        Box::pin(
            async move {
                self.config.validate_input_modalities(&request.messages)?;
                let timeouts = request.timeouts.unwrap_or(self.config.timeouts);
                let cancel_token = request.cancel_token.clone();
                let body = self.request_body(&request, true)?;
                let mut diagnostics = ResponsesDiagnostics::start(&self.config, &body);
                let request = self
                    .client
                    .post(&self.config.base_url)
                    .headers(self.header_map.clone())
                    .json(&body);
                let raw_stream = match stream_json_sse(
                    request,
                    self.config.model.clone(),
                    timeouts,
                    cancel_token,
                )
                .await
                {
                    Ok(stream) => stream,
                    Err(error) => {
                        diagnostics.finish("transport_start_error", true);
                        return Err(error);
                    }
                };
                let stream = adapt_responses_stream(
                    raw_stream,
                    self.config
                        .provider_name
                        .clone()
                        .unwrap_or_else(|| "openai_responses".into()),
                    Some(diagnostics),
                );
                Ok(super::native_message::bind_stream_origin(
                    stream,
                    &self.config.base_url,
                ))
            }
            .instrument(info_span!("openai_responses_stream", model = %model)),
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
        observation: &ProviderResponseMetadata,
        _previous: Option<&Usage>,
    ) -> Result<Option<Usage>> {
        if observation.protocol != echo_core::llm::LlmApiProtocol::Responses
            || observation.provider
                != self
                    .config
                    .provider_name
                    .as_deref()
                    .unwrap_or("openai_responses")
        {
            return Ok(None);
        }
        let Some(raw) = observation.usage.as_ref().filter(|raw| {
            raw.is_object() && !raw.as_object().is_none_or(|fields| fields.is_empty())
        }) else {
            return Ok(None);
        };
        let usage = serde_json::from_value::<ResponsesUsage>(raw.clone())
            .map_err(|_| invalid_response("reported Responses usage is not representable"))?;
        Ok(Some(Usage::from(usage)))
    }

    fn protocol_capabilities(&self) -> ProviderCapabilityOverride {
        ProviderCapabilityOverride::openai_responses_protocol()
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

#[cfg(test)]
mod tests;
