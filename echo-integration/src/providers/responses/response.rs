use super::*;

#[derive(Debug, Deserialize)]

pub(super) struct ResponsesResponse {
    #[serde(default)]
    pub(super) id: String,
    #[serde(default)]
    pub(super) created_at: Option<u64>,
    #[serde(default)]
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) status: Option<String>,
    #[serde(default)]
    pub(super) output: Vec<ResponsesOutputItem>,
    #[serde(default)]
    pub(super) usage: Option<ResponsesUsage>,
    #[serde(default)]
    pub(super) error: Option<ResponsesError>,
    #[serde(default)]
    pub(super) incomplete_details: Option<IncompleteDetails>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ResponsesError {
    #[serde(default)]
    code: Option<String>,
    message: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct IncompleteDetails {
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ResponsesOutputItem {
    Message {
        #[serde(default)]
        content: Vec<ResponsesContent>,
    },
    FunctionCall {
        #[serde(default)]
        id: String,
        call_id: String,
        name: String,
        arguments: String,
    },
    Reasoning {
        id: String,
        /// 不透明推理负载。部分兼容网关没有加密推理，会显式返回 `null`
        /// 或空串；两者都表示"没有可回放的不透明内容"，不能当成协议错误。
        #[serde(default)]
        encrypted_content: Option<String>,
        #[serde(default)]
        summary: Vec<ReasoningText>,
        #[serde(default)]
        content: Vec<ReasoningText>,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ResponsesContent {
    OutputText {
        text: String,
    },
    Refusal {
        refusal: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
pub(super) struct ReasoningText {
    text: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct ResponsesUsage {
    input_tokens: u32,
    output_tokens: u32,
    total_tokens: u32,
    #[serde(default)]
    input_tokens_details: Option<TokenUsageDetails>,
    #[serde(default)]
    output_tokens_details: Option<TokenUsageDetails>,
}

impl From<ResponsesUsage> for Usage {
    fn from(value: ResponsesUsage) -> Self {
        Self {
            prompt_tokens: Some(value.input_tokens),
            completion_tokens: Some(value.output_tokens),
            total_tokens: Some(value.total_tokens),
            input_tokens_details: value.input_tokens_details,
            output_tokens_details: value.output_tokens_details,
            ..Default::default()
        }
    }
}

/// 只从真实response外层选定字段构造唯一Core记录，不接服务伪造的同名扩展。
pub(super) fn response_metadata(raw: &Value, provider: &str) -> Result<ProviderResponseMetadata> {
    let object = raw
        .as_object()
        .ok_or_else(|| invalid_response("Responses observation requires a response object"))?;
    let mut value = json!({"protocol":LlmApiProtocol::Responses,"provider":provider});
    let target = value
        .as_object_mut()
        .ok_or_else(|| invalid_response("observation object missing"))?;
    if let Some(id) = object.get("id") {
        match id {
            Value::String(id) if !id.is_empty() => {
                target.insert("request_id".into(), json!(id));
            }
            Value::Null => {}
            _ => {
                return Err(invalid_response(
                    "Responses observation id must be a nonempty string or null",
                ));
            }
        }
    }
    for key in ["model", "status", "incomplete_details", "usage"] {
        if let Some(raw) = object.get(key) {
            target.insert(key.into(), raw.clone());
        }
    }
    let mut record: ProviderResponseMetadata = serde_json::from_value(value)
        .map_err(|error| invalid_response(format!("invalid Responses observation: {error}")))?;
    // 仅提取原生 output 项内与回放有关的元数据。绝不从服务返回的 replay 扩展读取。
    if object.get("status").and_then(Value::as_str) == Some("completed") {
        for item in object
            .get("output")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let mut metadata = echo_core::llm::types::ResponseItemMetadata {
                status: item
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                ..Default::default()
            };
            for (index, part) in item
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
            {
                if let Some(annotations) = part.get("annotations") {
                    let annotations = annotations.as_array().ok_or_else(|| {
                        invalid_response("Responses annotations must be an array")
                    })?;
                    if !annotations.is_empty() {
                        let index = u32::try_from(index).map_err(|_| {
                            invalid_response("Responses annotation index exceeded u32")
                        })?;
                        metadata.annotations.insert(index, annotations.clone());
                    }
                }
            }
            if record
                .replay
                .items
                .insert(id.to_owned(), metadata)
                .is_some()
            {
                return Err(invalid_response("Responses duplicate output item id"));
            }
        }
    }
    Ok(record)
}

pub(super) fn invalid_response(message: impl Into<String>) -> echo_core::error::ReactError {
    LlmError::InvalidResponse(message.into()).into()
}

pub(super) fn require_non_empty(value: &str, field: &str) -> Result<()> {
    if value.is_empty() {
        return Err(invalid_response(format!(
            "Responses response omitted required {field}"
        )));
    }
    Ok(())
}

pub(super) fn ensure_completed_response(response: &ResponsesResponse, context: &str) -> Result<()> {
    require_non_empty(&response.id, "response id")?;
    if let Some(error) = response.error.as_ref() {
        let code = error
            .code
            .as_deref()
            .map(|code| format!("{code}: "))
            .unwrap_or_default();
        return Err(invalid_response(format!("{code}{}", error.message)));
    }
    if response.status.as_deref() != Some("completed") {
        let detail = response
            .incomplete_details
            .as_ref()
            .and_then(|details| details.reason.as_deref())
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        return Err(invalid_response(format!(
            "{context} ended with non-completed status '{}'{}",
            response.status.as_deref().unwrap_or("missing/null"),
            detail
        )));
    }
    Ok(())
}

/// Convert assistant-bearing Responses items to the Framework canonical block
/// shape. Tool calls remain in `ChatResponse.message.tool_calls`; this helper
/// only carries assistant text/reasoning identity, order and phase.
pub(super) fn native_assistant_blocks(
    raw: &Value,
    response_id: &str,
) -> Result<Vec<AssistantMessageBlock>> {
    let output = raw
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_response("Responses response omitted output array"))?;
    let native_request_id = raw
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let mut blocks = Vec::new();
    let mut sequence = 0_u64;
    let response_completed = raw.get("status").and_then(Value::as_str) == Some("completed");
    for (output_index, item) in output.iter().enumerate() {
        let item_type = required_non_empty_string(item, "type", "Responses output item")?;
        if response_completed
            && item
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status != "completed")
        {
            return Err(invalid_response(
                "Responses completed response contains unfinished item",
            ));
        }
        let output_index = u32::try_from(output_index)
            .map_err(|_| invalid_response("Responses output index exceeded u32"))?;
        match item_type {
            "message" => {
                let item_id =
                    required_non_empty_string(item, "id", "Responses message")?.to_owned();
                let phase = assistant_phase(item.get("phase"));
                let complete = item
                    .get("status")
                    .and_then(Value::as_str)
                    .map_or(response_completed, |status| status == "completed");
                let content = required_array(item, "content", "Responses message item")?;
                for (content_index, part) in content.iter().enumerate() {
                    let content_index = u32::try_from(content_index)
                        .map_err(|_| invalid_response("Responses content index exceeded u32"))?;
                    let part_type =
                        required_non_empty_string(part, "type", "Responses message content part")?;
                    let field = match part_type {
                        "output_text" => "text",
                        "refusal" => "refusal",
                        _ => continue,
                    };
                    let delta = required_string(part, field, "Responses message content part")?;
                    blocks.push(AssistantMessageBlock {
                        provider_source: native_request_id.map(|native| {
                            output_source(
                                LlmApiProtocol::Responses,
                                native,
                                &item_id,
                                output_index,
                                Some(content_index),
                                part_type,
                                item.get("phase").and_then(Value::as_str),
                            )
                        }),
                        block_id: format!("{item_id}:content:{content_index}"),
                        request_id: response_id.to_string(),
                        sequence,
                        phase,
                        delta: delta.to_string(),
                        complete,
                        provider: Some("openai_responses".to_string()),
                        reasoning: None,
                    });
                    sequence = sequence.saturating_add(1);
                }
            }
            "reasoning" => {
                let id = required_non_empty_string(item, "id", "Responses reasoning item")?;
                // 同一wire协议可返回encrypted原件或公开明文content；复用item校验，不伪造opaque数据。
                if !response_completed
                    && item.get("encrypted_content").is_none()
                    && !["summary", "content"].iter().any(|field| {
                        item.get(field)
                            .and_then(Value::as_array)
                            .is_some_and(|parts| !parts.is_empty())
                    })
                {
                    continue;
                }
                let opaque = reasoning_item_done(item)?
                    .and_then(|chunk| chunk.delta.reasoning_blocks)
                    .and_then(|blocks| blocks.into_iter().next());
                for (field, part_name) in [("summary", "summary"), ("content", "content")] {
                    for (index, part) in item
                        .get(field)
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .enumerate()
                    {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            let content_index = u32::try_from(index).map_err(|_| {
                                invalid_response("Responses reasoning content index exceeds u32")
                            })?;
                            let kind = part.get("type").and_then(Value::as_str).unwrap_or(
                                if field == "summary" {
                                    "summary_text"
                                } else {
                                    "reasoning_text"
                                },
                            );
                            blocks.push(AssistantMessageBlock {
                                provider_source: native_request_id.map(|native| {
                                    output_source(
                                        LlmApiProtocol::Responses,
                                        native,
                                        id,
                                        output_index,
                                        Some(content_index),
                                        kind,
                                        None,
                                    )
                                }),
                                block_id: format!("{id}:{part_name}:{index}"),
                                request_id: response_id.to_string(),
                                sequence,
                                phase: AssistantPhase::Reasoning,
                                delta: text.to_string(),
                                complete: response_completed
                                    || item.get("status").and_then(Value::as_str)
                                        == Some("completed"),
                                provider: Some("openai_responses".into()),
                                reasoning: None,
                            });
                            sequence = sequence.saturating_add(1);
                        }
                    }
                }
                if let Some(reasoning) = opaque {
                    blocks.push(AssistantMessageBlock {
                        provider_source: native_request_id.map(|native| {
                            output_source(
                                LlmApiProtocol::Responses,
                                native,
                                id,
                                output_index,
                                None,
                                "reasoning",
                                None,
                            )
                        }),
                        block_id: id.to_string(),
                        request_id: response_id.to_string(),
                        sequence,
                        phase: AssistantPhase::Reasoning,
                        delta: String::new(),
                        complete: response_completed
                            || item.get("status").and_then(Value::as_str) == Some("completed"),
                        provider: Some("openai_responses".to_string()),
                        reasoning: Some(reasoning),
                    });
                    sequence = sequence.saturating_add(1);
                }
            }
            _ => {}
        }
    }
    Ok(blocks)
}

pub(super) fn assistant_phase(value: Option<&Value>) -> AssistantPhase {
    match value.and_then(Value::as_str) {
        Some("commentary") => AssistantPhase::Commentary,
        Some("partial_answer") => AssistantPhase::PartialAnswer,
        Some("final_answer") => AssistantPhase::FinalAnswer,
        _ => AssistantPhase::Unknown,
    }
}

#[cfg(test)]
pub(super) fn response_to_chat(raw: Value) -> Result<ChatResponse> {
    response_to_chat_for_provider(raw, "openai_responses")
}

pub(super) fn response_to_chat_for_provider(raw: Value, provider: &str) -> Result<ChatResponse> {
    // 原error首因先于其它字段解码；复用typed8 helper，原type/code不压成字符串。
    if let Some(error) = raw.get("error").filter(|error| !error.is_null()) {
        return Err(crate::providers::client::reported_provider_error(provider, error).into());
    }
    let response: ResponsesResponse = serde_json::from_value(raw.clone()).map_err(|error| {
        LlmError::InvalidResponse(format!("invalid Responses response: {error}"))
    })?;
    // 真实服务error仍沿原错误边界；不得被派生的D2 partial覆盖。
    if response.error.is_some() {
        ensure_completed_response(&response, "Responses response")?;
    }
    let incomplete = response.status.as_deref() != Some("completed");
    if !incomplete {
        require_non_empty(&response.id, "response id")?;
    }
    let metadata = response_metadata(&raw, provider)?;
    if !incomplete && response.output.is_empty() {
        return Err(invalid_response(
            "Responses response completed with empty output",
        ));
    }
    let canonical_id = if response.id.is_empty() {
        crate::providers::native_message::fallback_request_id("responses")
    } else {
        response.id.clone()
    };
    let native_blocks = native_assistant_blocks(&raw, &canonical_id)?;

    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut reasoning_text = Vec::new();
    let mut reasoning_blocks = Vec::new();
    for (output_index, item) in response.output.into_iter().enumerate() {
        let output_index = u32::try_from(output_index)
            .map_err(|_| invalid_response("Responses output index exceeds u32"))?;
        match item {
            ResponsesOutputItem::Message { content, .. } => {
                for part in content {
                    match part {
                        ResponsesContent::OutputText { text: value } => text.push_str(&value),
                        ResponsesContent::Refusal { refusal } => text.push_str(&refusal),
                        ResponsesContent::Other => {}
                    }
                }
            }
            ResponsesOutputItem::FunctionCall {
                id,
                call_id,
                name,
                arguments,
                ..
            } => {
                require_non_empty(&call_id, "function_call.call_id")?;
                require_non_empty(&name, "function_call.name")?;
                if !incomplete {
                    require_non_empty(&arguments, "function_call.arguments")?;
                }
                require_non_empty(&id, "function_call.id")?;
                tool_calls.push(ToolCall {
                    provider_source: Some(output_source(
                        LlmApiProtocol::Responses,
                        &response.id,
                        &id,
                        output_index,
                        None,
                        "function_call",
                        None,
                    )),
                    id: call_id,
                    call_type: "function".to_string(),
                    function: FunctionCall { name, arguments },
                });
            }
            ResponsesOutputItem::Reasoning {
                id,
                encrypted_content,
                summary,
                content,
            } => {
                let summaries = summary
                    .into_iter()
                    .map(|part| part.text)
                    .collect::<Vec<_>>();
                let contents = content
                    .into_iter()
                    .map(|part| part.text)
                    .collect::<Vec<_>>();
                reasoning_text.extend(if contents.is_empty() {
                    summaries.clone()
                } else {
                    contents
                });
                require_non_empty(&id, "reasoning.id")?;
                let encrypted = encrypted_content.unwrap_or_default();
                if !encrypted.is_empty() {
                    reasoning_blocks.push(ReasoningBlock::Opaque {
                        provider: "openai_responses".to_string(),
                        id,
                        data: encrypted,
                        summary: summaries.clone(),
                    });
                }
            }
            ResponsesOutputItem::Other => {}
        }
    }

    let has_tool_calls = !tool_calls.is_empty();
    let message = Message {
        role: Role::Assistant,
        content: if text.is_empty() {
            MessageContent::Empty
        } else {
            MessageContent::Text(text)
        },
        tool_calls: has_tool_calls.then_some(tool_calls),
        reasoning_content: (!reasoning_text.is_empty()).then(|| reasoning_text.join("")),
        reasoning_blocks: (!reasoning_blocks.is_empty()).then_some(reasoning_blocks),
        assistant_blocks: (!native_blocks.is_empty()).then_some(native_blocks.clone()),
        provider_response: Some(metadata),
        ..Default::default()
    };
    if incomplete {
        return Err(LlmError::IncompleteResponse {
            partial: Box::new(message),
        }
        .into());
    }
    let usage = response.usage.map(Usage::from);
    let finish_reason = finish_reason(has_tool_calls);
    crate::providers::native_message::validate_completion(&message, finish_reason.as_deref())?;
    let compat_raw = ChatCompletionResponse {
        id: response.id,
        choices: vec![Choice {
            message: message.clone(),
            finish_reason: finish_reason.clone(),
            index: Some(0),
        }],
        created: response.created_at,
        model: response.model,
        usage: usage.clone(),
        extra: Some(raw),
    };
    Ok(ChatResponse {
        message,
        finish_reason,
        usage,
        raw: compat_raw,
    })
}

pub(super) fn finish_reason(has_tool_calls: bool) -> Option<String> {
    Some(if has_tool_calls { "tool_calls" } else { "stop" }.to_string())
}
