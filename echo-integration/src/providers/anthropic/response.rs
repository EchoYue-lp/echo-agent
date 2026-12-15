use super::*;
impl AnthropicClient {
    pub(super) fn convert_response(&self, resp: AnthropicResponse) -> Result<ChatResponse> {
        let mut raw = resp.0;
        strip_anthropic_framework_extensions(&mut raw);
        if !raw.is_object() {
            return Err(
                LlmError::InvalidResponse("Anthropic response must be an object".into()).into(),
            );
        }
        let provider_response = anthropic_response_metadata(&raw, &self.provider_name)?;

        let finish = anthropic_finish_reason(
            provider_response
                .stop_reason
                .as_ref()
                .and_then(serde_json::Value::as_str),
        );
        let content: Vec<ContentBlock> =
            serde_json::from_value(raw.get("content").cloned().ok_or_else(|| {
                LlmError::InvalidResponse("Anthropic response omitted content".into())
            })?)
            .map_err(|error| LlmError::InvalidResponse(error.to_string()))?;
        let native_request_id = provider_response
            .request_id
            .as_deref()
            .filter(|id| !id.is_empty());
        // 本地fallback只拥有规范块身份，绝不写成服务原生Source坐标。
        let request_id = native_request_id
            .map(str::to_string)
            .unwrap_or_else(|| crate::providers::native_message::fallback_request_id("anthropic"));
        let native_usage = raw
            .get("usage")
            .filter(|value| !value.is_null())
            .cloned()
            .map(serde_json::from_value::<AnthropicUsage>)
            .transpose()
            .map_err(|error| LlmError::InvalidResponse(error.to_string()))?;
        let mut assistant_blocks = Vec::new();
        let mut content_parts: Vec<String> = Vec::new();
        let mut reasoning_parts: Vec<String> = Vec::new();
        let mut reasoning_blocks: Vec<ReasoningBlock> = Vec::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut tool_ids = std::collections::HashSet::new();

        for (index, block) in content.iter().enumerate() {
            let sequence = u64::try_from(index).map_err(|_| {
                LlmError::InvalidResponse("Anthropic content index exceeds u64".into())
            })?;
            let (phase, delta, reasoning) = match block {
                ContentBlock::Text { text, .. } => (AssistantPhase::Unknown, text.clone(), None),
                ContentBlock::Thinking {
                    thinking,
                    signature,
                } => (
                    AssistantPhase::Reasoning,
                    thinking.clone(),
                    Some(thinking_reasoning(thinking, signature.as_deref())?),
                ),
                ContentBlock::RedactedThinking { data } => {
                    if data.is_empty() {
                        return Err(LlmError::InvalidResponse(
                            "Anthropic redacted_thinking omitted data".into(),
                        )
                        .into());
                    }
                    (
                        AssistantPhase::Reasoning,
                        String::new(),
                        Some(ReasoningBlock::Redacted { data: data.clone() }),
                    )
                }
                _ => (AssistantPhase::Unknown, String::new(), None),
            };
            let output_index = u32::try_from(index).map_err(|_| {
                LlmError::InvalidResponse("Anthropic content index exceeds u32".into())
            })?;
            let content_kind = match block {
                ContentBlock::Text { .. } => "text",
                ContentBlock::Thinking { .. } => "thinking",
                ContentBlock::RedactedThinking { .. } => "redacted_thinking",
                ContentBlock::ToolUse { .. } => "tool_use",
                _ => {
                    return Err(LlmError::InvalidResponse(
                        "unsupported Anthropic output block".into(),
                    )
                    .into());
                }
            };
            if !matches!(block, ContentBlock::ToolUse { .. }) {
                assistant_blocks.push(AssistantMessageBlock {
                    provider_source: native_request_id.map(|native_id| {
                        output_source(
                            LlmApiProtocol::Anthropic,
                            native_id,
                            &format!("{request_id}:content:{index}"),
                            output_index,
                            None,
                            content_kind,
                            None,
                        )
                    }),
                    block_id: format!("{request_id}:content:{index}"),
                    request_id: request_id.clone(),
                    sequence,
                    phase,
                    delta,
                    complete: finish.is_ok(),
                    provider: Some(self.provider_name.clone()),
                    reasoning,
                });
            }
            match block {
                ContentBlock::Text { text, .. } => content_parts.push(text.clone()),
                ContentBlock::ToolUse { id, name, input } => {
                    if id.is_empty()
                        || name.is_empty()
                        || !input.is_object()
                        || !tool_ids.insert(id.clone())
                    {
                        return Err(LlmError::InvalidResponse(
                            "Anthropic tool_use has malformed identity or input".into(),
                        )
                        .into());
                    }
                    tool_calls.push(ToolCall {
                        provider_source: Some(output_source(
                            LlmApiProtocol::Anthropic,
                            native_request_id.unwrap_or_default(),
                            id,
                            output_index,
                            None,
                            "tool_use",
                            None,
                        )),
                        id: id.clone(),
                        call_type: "function".to_string(),
                        function: FunctionCall {
                            name: name.clone(),
                            arguments: serde_json::to_string(input)
                                .map_err(|error| LlmError::SerializationError(error.to_string()))?,
                        },
                    });
                }
                ContentBlock::Thinking {
                    thinking,
                    signature,
                } => {
                    reasoning_parts.push(thinking.clone());
                    reasoning_blocks.push(thinking_reasoning(thinking, signature.as_deref())?);
                }
                ContentBlock::RedactedThinking { data } => {
                    reasoning_blocks.push(ReasoningBlock::Redacted { data: data.clone() });
                }
                _ => {}
            }
        }

        let mut message = Message {
            role: Role::Assistant,
            content: if content_parts.is_empty() {
                echo_core::llm::types::MessageContent::Empty
            } else {
                echo_core::llm::types::MessageContent::Text(content_parts.join(""))
            },
            tool_calls: if tool_calls.is_empty() {
                None
            } else {
                Some(tool_calls)
            },
            tool_call_id: None,
            name: None,
            reasoning_content: (!reasoning_parts.is_empty()).then(|| reasoning_parts.join("")),
            reasoning_blocks: (!reasoning_blocks.is_empty()).then_some(reasoning_blocks),
            assistant_blocks: (!assistant_blocks.is_empty()).then_some(assistant_blocks),
            execution_status: None,
            approved_assistant_blocks: None,
            tool_result_is_error: None,
            provider_response: Some(provider_response),
        };
        let finish_reason = match finish {
            Ok(reason) if !content.is_empty() => reason,
            Ok(_) => return Err(LlmError::EmptyResponse.into()),
            Err(_) => {
                return Err(LlmError::IncompleteResponse {
                    partial: Box::new(message),
                }
                .into());
            }
        };

        let validation = if finish_reason.as_deref() != Some("continue") {
            crate::providers::native_message::validate_completion(
                &message,
                finish_reason.as_deref(),
            )
        } else if message
            .tool_calls
            .as_ref()
            .is_some_and(|tools| !tools.is_empty())
            || message
                .content
                .as_text()
                .is_some_and(|text| !text.trim().is_empty())
        {
            crate::providers::native_message::validate_completion(&message, Some("stop"))
        } else {
            Ok(())
        };
        if let Err(error) = validation {
            if matches!(&error, echo_core::error::ReactError::Llm(inner) if matches!(inner.as_ref(), LlmError::EmptyResponse))
            {
                return Err(LlmError::IncompleteResponse {
                    partial: Box::new(message),
                }
                .into());
            }
            return Err(error);
        }

        if message
            .provider_response
            .as_ref()
            .and_then(|metadata| metadata.request_id.as_deref())
            .filter(|id| !id.is_empty())
            .is_none()
        {
            return Err(LlmError::InvalidResponse(
                "Anthropic completed response omitted native id".into(),
            )
            .into());
        }

        if let Some(metadata) = &mut message.provider_response {
            metadata.replay.endpoint = Some(
                crate::providers::native_message::endpoint_fingerprint(&self.base_url),
            );
        }
        // Extract token usage from Anthropic response
        let usage = native_usage.as_ref().map(|u| {
            let prompt = u.input_tokens;
            let completion = u.output_tokens;
            Usage {
                prompt_tokens: Some(prompt),
                completion_tokens: Some(completion),
                total_tokens: Some(prompt.saturating_add(completion)),
                cache_creation_input_tokens: u.cache_creation_input_tokens,
                cache_read_input_tokens: u.cache_read_input_tokens,
                ..Default::default()
            }
        });

        Ok(ChatResponse {
            message,
            finish_reason,
            usage: usage.clone(),
            raw: ChatCompletionResponse {
                id: request_id.clone(),
                choices: Vec::new(),
                created: None,
                model: raw
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                usage,
                extra: Some(raw),
            },
        })
    }
}

/// 只清协议wrapper/内容块的框架保留扩展；不递归改写工具input或原生usage中的用户数据。
pub(super) fn strip_anthropic_framework_extensions(raw: &mut serde_json::Value) {
    let Some(fields) = raw.as_object_mut() else {
        return;
    };
    for name in [
        "provider_response",
        "execution_status",
        "approved_assistant_blocks",
        "assistant_blocks",
        "provider_source",
    ] {
        fields.remove(name);
    }
    for wrapper in ["message", "content_block", "extra", "extensions"] {
        if let Some(value) = fields.get_mut(wrapper) {
            strip_anthropic_framework_extensions(value);
        }
    }
    if let Some(content) = fields
        .get_mut("content")
        .and_then(serde_json::Value::as_array_mut)
    {
        for block in content {
            strip_anthropic_framework_extensions(block);
        }
    }
}

/// 只从本协议外层原件提取已批准字段；通过Core公开serde校验固定记录，不依赖私有helper。
pub(super) fn anthropic_response_metadata(
    raw: &serde_json::Value,
    provider: &str,
) -> Result<ProviderResponseMetadata> {
    if !raw.is_object() {
        return Err(LlmError::InvalidResponse(
            "Anthropic native response wrapper must be an object".into(),
        )
        .into());
    }
    let request_id = match raw.get("id") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(id)) => Some(id.clone()),
        Some(_) => {
            return Err(LlmError::InvalidResponse(
                "Anthropic response id must be string or null".into(),
            )
            .into());
        }
    };
    let mut fields = serde_json::Map::new();
    fields.insert(
        "protocol".into(),
        serde_json::to_value(LlmApiProtocol::Anthropic)
            .map_err(|error| LlmError::SerializationError(error.to_string()))?,
    );
    fields.insert(
        "provider".into(),
        serde_json::Value::String(provider.into()),
    );
    if let Some(id) = request_id {
        fields.insert("request_id".into(), serde_json::Value::String(id));
    }
    for name in ["model", "stop_reason", "stop_sequence", "usage"] {
        if let Some(value) = raw.get(name) {
            fields.insert(name.into(), value.clone());
        }
    }
    // 原生Anthropic没有Responses status/incomplete_details；任意上游同名扩展不进入公共观察。
    serde_json::from_value(serde_json::Value::Object(fields)).map_err(|error| {
        LlmError::InvalidResponse(format!("Anthropic response observation invalid: {error}")).into()
    })
}

/// 同一响应的原生usage更新是累计计数/键值更新；绝不把output_tokens相加。
pub(super) fn merge_anthropic_usage_snapshot(
    saved: &mut serde_json::Value,
    update: &serde_json::Value,
) {
    match (saved.as_object_mut(), update.as_object()) {
        (Some(saved), Some(update)) => {
            for (key, value) in update {
                if let Some(previous) = saved.get_mut(key) {
                    merge_anthropic_usage_snapshot(previous, value);
                } else {
                    saved.insert(key.clone(), value.clone());
                }
            }
        }
        _ => *saved = update.clone(),
    }
}

/// Streaming and non-streaming responses use the same stop classification.
/// pause_turn is a normal continuation boundary, never a final answer.
pub(super) fn anthropic_finish_reason(reason: Option<&str>) -> Result<Option<String>> {
    match reason {
        Some("end_turn" | "stop_sequence" | "refusal") => Ok(Some("stop".to_string())),
        Some("tool_use") => Ok(Some("tool_calls".to_string())),
        Some("pause_turn") => Ok(Some("continue".to_string())),
        other => Err(LlmError::InvalidResponse(format!(
            "Anthropic response has incomplete or unknown stop reason: {other:?}"
        ))
        .into()),
    }
}

pub(super) fn thinking_reasoning(
    thinking: &str,
    signature: Option<&str>,
) -> Result<ReasoningBlock> {
    let Some(signature) = signature.filter(|signature| !signature.is_empty()) else {
        return Err(LlmError::InvalidResponse(
            "Anthropic native thinking requires its signature".into(),
        )
        .into());
    };
    Ok(ReasoningBlock::Signed {
        thinking: thinking.into(),
        signature: signature.into(),
    })
}
/// 保原响应存在性；在同一 decode 路径派生 typed 内容与固定公共观察。
#[derive(Deserialize)]
#[serde(transparent)]
pub(super) struct AnthropicResponse(pub(super) serde_json::Value);

#[derive(Serialize, Deserialize, Clone)]
pub(super) struct AnthropicUsage {
    input_tokens: u32,
    output_tokens: u32,
    #[serde(default)]
    cache_creation_input_tokens: Option<u32>,
    #[serde(default)]
    cache_read_input_tokens: Option<u32>,
    #[serde(flatten)]
    extra: std::collections::BTreeMap<String, serde_json::Value>,
}

pub(super) fn merge_reported_anthropic_usage(
    usage: &mut Usage,
    value: &serde_json::Value,
    from_delta: bool,
) -> Result<()> {
    if !from_delta && value.is_object() {
        serde_json::from_value::<AnthropicUsage>(value.clone()).map_err(|error| {
            LlmError::InvalidResponse(format!("Anthropic message_start usage invalid: {error}"))
        })?;
    }
    let read = |name: &str| -> Result<Option<u32>> {
        match value.get(name) {
            None => Ok(None),
            Some(serde_json::Value::Null)
                if name.starts_with("cache_") || (from_delta && name == "input_tokens") =>
            {
                Ok(None)
            }
            Some(value) => value
                .as_u64()
                .and_then(|number| u32::try_from(number).ok())
                .map(Some)
                .ok_or_else(|| {
                    LlmError::InvalidResponse(format!(
                        "Anthropic usage.{name} is not representable as u32"
                    ))
                    .into()
                }),
        }
    };
    if let Some(count) = read("input_tokens")? {
        usage.prompt_tokens = Some(count);
    }
    if let Some(count) = read("output_tokens")? {
        usage.completion_tokens = Some(count);
    }
    if let Some(count) = read("cache_creation_input_tokens")? {
        usage.cache_creation_input_tokens = Some(count);
    }
    if let Some(count) = read("cache_read_input_tokens")? {
        usage.cache_read_input_tokens = Some(count);
    }
    usage.total_tokens = usage
        .prompt_tokens
        .zip(usage.completion_tokens)
        .map(|(input, output)| input.saturating_add(output));
    Ok(())
}
