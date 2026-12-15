use super::*;
/// 拒答沿正文通道呈现，历史保留 refusal 类型。
pub(super) fn project_refusal(native: &mut serde_json::Value, key: &str) -> Result<bool> {
    let Some(msg) = native
        .get_mut("choices")
        .and_then(|v| v.get_mut(0))
        .and_then(|c| c.get_mut(key))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Ok(false);
    };
    let Some(raw) = msg.get("refusal").filter(|v| !v.is_null()) else {
        return Ok(false);
    };
    let text = raw
        .as_str()
        .ok_or_else(|| LlmError::InvalidResponse("Chat refusal must be a string".into()))?;
    if text.is_empty() {
        return Ok(false);
    }
    if msg
        .get("content")
        .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
    {
        return Err(LlmError::InvalidResponse("Chat refusal conflicts with content".into()).into());
    }
    msg.insert("content".into(), raw.clone());
    Ok(true)
}

/// 同一Chat请求的原生外层观察。公开serde负责Frame固定字段/presence校验；
/// 不引用Core私有helper，不从正文、模型别名或canonical fallback重建服务ID。
pub(super) fn observe_chat_response(
    provider: &str,
    native: &serde_json::Value,
    previous: Option<&echo_core::llm::types::ProviderResponseMetadata>,
) -> Result<echo_core::llm::types::ProviderResponseMetadata> {
    use echo_core::llm::LlmApiProtocol;
    if !native.is_object() {
        return Err(LlmError::InvalidResponse("Chat response must be an object".into()).into());
    }
    if let Some(previous) = previous
        && (previous.provider != provider || previous.protocol != LlmApiProtocol::ChatCompletions)
    {
        return Err(
            LlmError::InvalidResponse("Chat observation request scope changed".into()).into(),
        );
    }
    let native_id = match native.get("id") {
        Some(serde_json::Value::String(id)) if !id.is_empty() => Some(id.clone()),
        Some(serde_json::Value::String(_)) => {
            return Err(
                LlmError::InvalidResponse("Chat native response id was empty".into()).into(),
            );
        }
        None | Some(serde_json::Value::Null) => None,
        Some(_) => {
            return Err(
                LlmError::InvalidResponse("Chat response id must be a string".into()).into(),
            );
        }
    };
    if let (Some(previous), Some(id)) = (
        previous.and_then(|p| p.request_id.as_ref()),
        native_id.as_ref(),
    ) && previous != id
    {
        return Err(LlmError::InvalidResponse(
            "Chat response id changed within one request".into(),
        )
        .into());
    }
    let mut record = match previous {
        Some(previous) => serde_json::to_value(previous),
        None => Ok(serde_json::json!({"protocol":"chat_completions","provider":provider})),
    }
    .map_err(|error| LlmError::SerializationError(error.to_string()))?;
    let fields = record.as_object_mut().ok_or_else(|| {
        LlmError::InvalidResponse("Chat observation record is not an object".into())
    })?;
    if let Some(id) = native_id {
        fields.insert("request_id".into(), serde_json::Value::String(id));
    }
    // 原件显式null必须insert；缺key保留本请求先前值。usage是替换快照，绝不相加。
    for name in ["model", "usage"] {
        if let Some(value) = native.get(name) {
            fields.insert(name.into(), value.clone());
        }
    }
    if let Some(choice) = native
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
        && let Some(value) = choice.get("finish_reason")
    {
        fields.insert("stop_reason".into(), value.clone());
    }
    serde_json::from_value(record).map_err(|error| {
        LlmError::InvalidResponse(format!("invalid native Chat observation: {error}")).into()
    })
}

/// 在typed Message/Delta serde之前移除不属于Chat wire的Frame观察，避免连
/// malformed的伪造同名字段都被当作合法Core输入。reasoning_content不在剥除名单。
pub(super) fn strip_chat_observation_fields(native: &mut serde_json::Value) {
    let Some(root) = native.as_object_mut() else {
        return;
    };
    for name in [
        "provider_response",
        "execution_status",
        "approved_assistant_blocks",
        "assistant_blocks",
    ] {
        root.remove(name);
    }
    for choice in root
        .get_mut("choices")
        .and_then(serde_json::Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        for name in ["message", "delta"] {
            if let Some(message) = choice
                .get_mut(name)
                .and_then(serde_json::Value::as_object_mut)
            {
                for field in [
                    "provider_response",
                    "execution_status",
                    "approved_assistant_blocks",
                    "assistant_blocks",
                    "reasoning_blocks",
                    "tool_result_is_error",
                ] {
                    message.remove(field);
                }
                for call in message
                    .get_mut("tool_calls")
                    .and_then(serde_json::Value::as_array_mut)
                    .into_iter()
                    .flatten()
                {
                    if let Some(call) = call.as_object_mut() {
                        call.remove("provider_source");
                    }
                }
            }
        }
    }
}

/// D2只搬运已正确解码的部分消息；批准和执行状态永不继承。
pub(super) fn incomplete_chat_response(mut partial: echo_core::llm::types::Message) -> LlmError {
    partial.execution_status = None;
    partial.approved_assistant_blocks = None;
    LlmError::IncompleteResponse {
        partial: Box::new(partial),
    }
}

pub(super) fn chat_partial_message(
    accumulated: &echo_core::llm::types::Message,
    text: &str,
    calls: &std::collections::BTreeMap<u32, echo_core::llm::types::ToolCall>,
) -> echo_core::llm::types::Message {
    let mut partial = accumulated.clone();
    partial.content = echo_core::llm::types::MessageContent::Text(text.to_string());
    partial.tool_calls = (!calls.is_empty()).then(|| {
        calls
            .iter()
            .map(|(index, call)| {
                let mut call = call.clone();
                // 原生ID可以在usage-only中后到；失败构造时从原map按真实index完整回填，
                // 不要求后面再有tool delta，也不使用canonical fallback冒服务ID。
                let request_id = accumulated
                    .provider_response
                    .as_ref()
                    .and_then(|record| record.request_id.as_deref())
                    .unwrap_or("");
                // 仅D2 partial用空坐标表示未知原生ID；同消息观察仍为None。
                // 此局部校验／失败副本不作为成功回放或跨请求owner。
                call.provider_source = Some(crate::providers::native_message::output_source(
                    echo_core::llm::LlmApiProtocol::ChatCompletions,
                    request_id,
                    &call.id,
                    *index,
                    None,
                    "tool_calls",
                    None,
                ));
                call
            })
            .collect()
    });
    partial
}

impl OpenAiClient {
    pub(super) fn decode_response(&self, mut native: serde_json::Value) -> Result<ChatResponse> {
        if let Some(error) = native.get("error") {
            return Err(reported_provider_error(
                self.config
                    .provider_name
                    .as_deref()
                    .unwrap_or("openai_compatible"),
                error,
            )
            .into());
        }
        let mut observation = observe_chat_response(
            self.config
                .provider_name
                .as_deref()
                .unwrap_or("openai_compatible"),
            &native,
            None,
        )?;
        observation.replay.refusal = project_refusal(&mut native, "message")?;
        strip_chat_observation_fields(&mut native);
        let mut raw: echo_core::llm::types::ChatCompletionResponse = serde_json::from_value(native)
            .map_err(|error| LlmError::InvalidResponse(error.to_string()))?;
        let request_id = raw.id.clone();
        // Provider JSON can contain similarly named extension fields;
        // only the runtime may supply execution/approved observations.
        for choice in &mut raw.choices {
            choice.message.execution_status = None;
            choice.message.approved_assistant_blocks = None;
            choice.message.assistant_blocks = None;
            choice.message.reasoning_blocks = None;
            choice.message.tool_result_is_error = None;
            for (index, tool) in choice
                .message
                .tool_calls
                .as_mut()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let index = u32::try_from(index)
                    .map_err(|_| LlmError::InvalidResponse("Chat tool index exceeds u32".into()))?;
                tool.provider_source = Some(output_source(
                    echo_core::llm::LlmApiProtocol::ChatCompletions,
                    &request_id,
                    &tool.id,
                    index,
                    None,
                    "tool_calls",
                    None,
                ));
            }
        }
        let choice = raw.choices.first().ok_or(LlmError::EmptyResponse)?;
        let mut message = choice.message.clone();
        message.provider_response = Some(observation);
        if !matches!(
            choice.finish_reason.as_deref(),
            Some("stop" | "tool_calls" | "function_call")
        ) {
            return Err(incomplete_chat_response(message).into());
        }
        crate::providers::native_message::validate_completion(
            &message,
            choice.finish_reason.as_deref(),
        )?;
        if message
            .provider_response
            .as_ref()
            .and_then(|record| record.request_id.as_deref())
            .is_none_or(str::is_empty)
        {
            return Err(incomplete_chat_response(message).into());
        }

        if let Some(metadata) = &mut message.provider_response {
            metadata.replay.endpoint = Some(
                crate::providers::native_message::endpoint_fingerprint(&self.config.base_url),
            );
        }
        let assistant_blocks = blocks_from_message(
            &message,
            &request_id,
            self.config
                .provider_name
                .as_deref()
                .unwrap_or("openai_compatible"),
            true,
        );
        if !assistant_blocks.is_empty() {
            message.assistant_blocks = Some(assistant_blocks);
        }
        let response = ChatResponse {
            message,
            finish_reason: choice.finish_reason.clone(),
            usage: raw.usage.clone(),
            raw,
        };
        Ok(response)
    }
}
