//! Anthropic Messages API provider
//!
//! Implements [`LlmClient`] for Anthropic's `/v1/messages` endpoint.
//! System messages are sent as a top-level `system` field (not in the messages array).

use echo_core::agent::{AssistantMessageBlock, AssistantPhase};
use echo_core::error::{LlmError, Result};
use echo_core::llm::capabilities::{
    ModelFactSource, ModelProfileResolution, ModelProfileResolver, ProviderCapabilityOverride,
};
use echo_core::llm::types::{
    ChatCompletionResponse, ContentPart, DeltaFunctionCall, DeltaMessage, DeltaToolCall,
    FunctionCall, Message, MessageContent, ProviderResponseMetadata, ReasoningBlock,
    ResponseFormat, Role, ToolCall, Usage,
};
use echo_core::llm::{
    ChatChunk, ChatRequest, ChatResponse, LlmApiProtocol, LlmClient, LlmTimeouts,
    ModelInputModality, ThinkingProtocol, ToolChoice,
};
use futures::StreamExt;
use futures::future::BoxFuture;

use super::client::{
    JsonSseEvent, ensure_request_not_cancelled, post_json_request, stream_json_sse,
};
use super::config::{protocol_fact_set, validate_model_input_modalities};
use super::native_message::output_source;
use futures::stream::BoxStream;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{Instrument, info_span};

mod cache;

pub use cache::AnthropicCachePlan;

pub struct AnthropicClient {
    client: Arc<Client>,
    api_key: String,
    model: String,
    base_url: String,
    provider_name: String,
    model_profile_resolver: ModelProfileResolver,
    input_modalities: Vec<ModelInputModality>,
    timeouts: LlmTimeouts,
}

mod request;
mod response;
mod stream;
mod types;
use request::*;
use response::*;
use stream::*;
use types::*;
#[cfg(test)]
mod tests;
impl AnthropicClient {
    fn controls(&self) -> echo_core::llm::capabilities::MessageControls {
        let endpoint = reqwest::Url::parse(&self.base_url).ok();
        echo_core::llm::capabilities::MessageControls::resolve(
            &self.provider_name,
            &self.model,
            endpoint.as_ref().and_then(reqwest::Url::host_str),
        )
    }

    pub fn new(api_key: impl Into<String>, model: impl Into<String>) -> Self {
        let model = model.into();
        let base_url = "https://api.anthropic.com/v1/messages".to_string();
        let provider_name = "anthropic".to_string();
        let model_profile_resolver = ModelProfileResolver::new().register_protocol_facts(
            &provider_name,
            protocol_fact_set(LlmApiProtocol::Anthropic, std::time::SystemTime::now()),
        );
        Self {
            client: Arc::new(Self::build_http_client()),
            api_key: api_key.into(),
            model,
            base_url,
            provider_name,
            model_profile_resolver,
            input_modalities: ModelInputModality::all_supported(),
            timeouts: LlmTimeouts::default(),
        }
    }

    pub fn with_base_url(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        let base_url = base_url.into();
        let model = model.into();
        let provider_name = "anthropic".to_string();
        let model_profile_resolver = ModelProfileResolver::new().register_protocol_facts(
            &provider_name,
            protocol_fact_set(LlmApiProtocol::Anthropic, std::time::SystemTime::now()),
        );
        Self {
            client: Arc::new(Self::build_http_client()),
            api_key: api_key.into(),
            model,
            base_url,
            provider_name,
            model_profile_resolver,
            input_modalities: ModelInputModality::all_supported(),
            timeouts: LlmTimeouts::default(),
        }
    }

    pub(crate) fn with_http_client(mut self, client: Arc<Client>) -> Self {
        self.client = client;
        self
    }

    pub(crate) fn with_model_profile_resolver(
        mut self,
        provider_name: impl Into<String>,
        resolver: ModelProfileResolver,
    ) -> Self {
        self.provider_name = provider_name.into();
        self.model_profile_resolver = resolver;
        self
    }

    pub fn with_input_modalities(mut self, input_modalities: Vec<ModelInputModality>) -> Self {
        self.input_modalities = if input_modalities.is_empty() {
            ModelInputModality::text_only()
        } else {
            input_modalities
        };
        self
    }

    /// Set the request and streaming timeout policy.
    pub fn with_timeouts(mut self, timeouts: LlmTimeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    fn build_http_client() -> Client {
        Client::new()
    }
}
impl LlmClient for AnthropicClient {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, Result<ChatResponse>> {
        let model = self.model.clone();
        Box::pin(
            async move {
                let timeouts = request.timeouts.unwrap_or(self.timeouts);
                let body = self.convert_request(&request)?;
                let request_builder = self
                    .client
                    .post(&self.base_url)
                    .header("x-api-key", &self.api_key)
                    .header("anthropic-version", "2023-06-01")
                    .header("anthropic-beta", "prompt-caching-2024-07-31")
                    .header("content-type", "application/json")
                    .json(&body);
                let request_builder = match timeouts.request_timeout() {
                    Some(timeout) => request_builder.timeout(timeout),
                    None => request_builder,
                };
                let mut raw: serde_json::Value =
                    post_json_request(request_builder, request.cancel_token.clone()).await?;
                strip_anthropic_framework_extensions(&mut raw);
                let anthropic_resp: AnthropicResponse = serde_json::from_value(raw.clone())
                    .map_err(|error| LlmError::InvalidResponse(error.to_string()))?;
                let mut response = self.convert_response(anthropic_resp)?;
                // 原响应的缺省/null与供应商扩展只在现有 raw 通道保留；不能经 typed 重序列化补造字段。
                response.raw.extra = Some(raw);
                ensure_request_not_cancelled(request.cancel_token.as_ref())?;
                Ok(response)
            }
            .instrument(info_span!("anthropic_chat", model = %model)),
        )
    }

    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<ChatChunk>>>> {
        let model = self.model.clone();
        Box::pin(
            async move {
                let timeouts = request.timeouts.unwrap_or(self.timeouts);
                super::config::validate_model_controls(
                    &self.model_profile_resolution(),
                    &request,
                    true,
                )?;
                let mut body = self.convert_request(&request)?;
                body.stream = Some(true);

                let cancel_token = request.cancel_token.clone();
                let stream_request = self
                    .client
                    .post(&self.base_url)
                    .header("x-api-key", &self.api_key)
                    .header("anthropic-version", "2023-06-01")
                    .header("anthropic-beta", "prompt-caching-2024-07-31")
                    .header("content-type", "application/json")
                    .json(&body);
                let raw_stream =
                    stream_json_sse(stream_request, self.model.clone(), timeouts, cancel_token)
                        .await?;
                Ok(super::native_message::bind_stream_origin(
                    adapt_anthropic_stream(raw_stream, self.provider_name.clone()),
                    &self.base_url,
                ))
            }
            .instrument(info_span!("anthropic_chat_stream", model = %model)),
        )
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    fn provider_name(&self) -> Option<&str> {
        Some(&self.provider_name)
    }

    fn reported_usage(
        &self,
        observation: &ProviderResponseMetadata,
        previous: Option<&Usage>,
    ) -> Result<Option<Usage>> {
        if observation.protocol != LlmApiProtocol::Anthropic
            || observation.provider != self.provider_name
        {
            return Ok(None);
        }
        let Some(raw) = observation.usage.as_ref().filter(|raw| raw.is_object()) else {
            return Ok(None);
        };
        let mut usage = previous.cloned().unwrap_or_default();
        // 原metadata已经合并累积字段；复用stream的规范化器，只替换出现的计数。
        merge_reported_anthropic_usage(&mut usage, raw, true)?;
        Ok((usage.prompt_tokens.is_some()
            || usage.completion_tokens.is_some()
            || usage.cache_read_input_tokens.is_some()
            || usage.cache_creation_input_tokens.is_some())
        .then_some(usage))
    }

    fn protocol_capabilities(&self) -> ProviderCapabilityOverride {
        let mut capabilities = ProviderCapabilityOverride::anthropic_protocol();
        capabilities.supports_tool_choice_none = Some(true);
        // 表示适配器可编码；实际模型资格由 sourced resolution 决定。
        capabilities.structured_output = Some(true);
        capabilities
    }

    fn model_profile_resolution(&self) -> ModelProfileResolution {
        let mut facts = protocol_fact_set(LlmApiProtocol::Anthropic, std::time::SystemTime::now());
        let controls = self.controls();
        facts.capabilities.supports_tool_choice_none = Some(controls.choice_none);
        // schema 编码已实现，但未知模型不可从 protocol 直接继承支持。
        facts.capabilities.structured_output = Some(controls.structured_output);
        if controls.structured_output {
            facts.metadata.provenance = "Anthropic structured outputs GA 2026-02-04; https://claude.com/resources/articles/structured-outputs-on-the-claude-developer-platform".into();
        }
        self.model_profile_resolver
            .clone()
            .register_protocol_facts(&self.provider_name, facts)
            .resolve_for_protocol_at(
                &self.provider_name,
                &self.model,
                LlmApiProtocol::Anthropic,
                Some(&self.base_url),
                std::time::SystemTime::now(),
            )
    }

    fn capabilities(&self) -> echo_core::llm::capabilities::ProviderCapabilities {
        self.model_profile_resolution().profile.capabilities
    }
}
