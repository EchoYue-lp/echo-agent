use super::*;
/// 保留历史中的原协议 reasoning_content，移除仅属 Framework 的观察字段。
/// Chat 的 tool/system/assistant content 只允许文本；富工具结果由既有
/// runtime 另发 user multimodal 消息，直接调用 LlmClient 时不能静默丢媒体。
pub(super) fn normalize_messages(messages: Vec<Message>) -> Result<Vec<Message>> {
    messages
        .into_iter()
        .filter(|message| !message.is_provider_response_observation_only())
        .map(|mut msg| {
            // 空原生Source ID只属于D2 partial；剥字段前拒绝，防止partial
            // 被转换成可回放的完整工具。外部完整调用的provider_source=None仍合法。
            if msg.tool_calls.as_deref().unwrap_or_default().iter().any(|call|
                call.provider_source.as_ref().is_some_and(|source| source.request_id.is_empty())) {
                return Err(request_error("D2 partial tool source cannot be replayed in Chat history"));
            }
            msg.provider_response = None;
            msg.reasoning_blocks = None;
            msg.assistant_blocks = None;
            msg.execution_status = None;
            msg.approved_assistant_blocks = None;
            msg.tool_result_is_error = None;
            for tool in msg.tool_calls.as_mut().into_iter().flatten() {
                tool.provider_source = None;
            }
            let role = msg.role.as_str();
            if !matches!(role, "user" | "assistant" | "tool" | "system" | "developer") {
                return Err(request_error(format!("unsupported message role '{role}'")));
            }
            if role == "tool" && msg.tool_call_id.as_deref().is_none_or(str::is_empty) {
                return Err(request_error("tool message requires tool_call_id"));
            }
            if let MessageContent::Parts(parts) = &mut msg.content {
                let mut rewritten = Vec::with_capacity(parts.len());
                for part in parts.drain(..) {
                    rewritten.push(match part {
                        ContentPart::ResourceLink { resource } => ContentPart::Text {
                            text: resource.model_text(),
                        },
                        ContentPart::ImageUrl { .. } | ContentPart::File { .. }
                            if role != "user" =>
                        {
                            return Err(request_error(format!(
                                "{role} content supports text parts only; image/file requires a separate user multimodal message"
                            )));
                            }
                        other => other,
                    });
                }
                msg.content = MessageContent::Parts(rewritten);
            }
            Ok(msg)
        })
        .collect()
}

fn request_error(message: impl Into<String>) -> ReactError {
    LlmError::SerializationError(format!("Chat Completions request: {}", message.into())).into()
}

/// Core ContentPart 保持 provider-neutral；只在 Chat 请求的 wire 边界按
/// Chat Completions 合同转换 file 的 filename/file_data 嵌套，不改变文件
/// 持久化格式或原始 base64。
pub(super) fn normalize_wire_parts(body: &mut serde_json::Value) -> Result<()> {
    let messages = body
        .get_mut("messages")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or_else(|| request_error("messages must be an array"))?;
    for message in messages {
        if let Some(parts) = message
            .get_mut("content")
            .and_then(serde_json::Value::as_array_mut)
        {
            for part in parts {
                if part.get("type").and_then(serde_json::Value::as_str) != Some("file") {
                    continue;
                }
                let name = part
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| request_error("file requires a filename"))?;
                let content = part
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| request_error("file requires base64 content"))?;
                let bytes =
                    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, content)
                        .map_err(|_| request_error("file content is invalid base64"))?;
                if is_text_class_filename(name) {
                    let decoded = String::from_utf8(bytes)
                        .map_err(|_| request_error("text attachment is not valid UTF-8"))?;
                    *part = serde_json::json!({"type":"text","text":format!("[Attachment: {name}]\n{decoded}")});
                } else if name.to_ascii_lowercase().ends_with(".pdf") {
                    *part = serde_json::json!({"type":"file","file":{
                        "filename":name,"file_data":format!("data:application/pdf;base64,{content}")
                    }});
                } else {
                    return Err(request_error(
                        "binary file input is not supported by this exact Chat provider/model; original file was not replaced by a placeholder",
                    ));
                }
            }
        }
    }
    Ok(())
}

fn validate_tool_choice(request: &ChatRequest) -> Result<()> {
    use echo_core::llm::ToolChoice;
    let tools = request.tools.as_deref().unwrap_or_default();
    let mut names = std::collections::HashSet::new();
    for tool in tools {
        if tool.tool_type != "function"
            || tool.function.name.trim().is_empty()
            || !names.insert(&tool.function.name)
            || !tool.function.parameters.is_object()
        {
            return Err(request_error(
                "Chat requires unique named functions with object parameters",
            ));
        }
    }
    match request.tool_choice.as_ref() {
        Some(ToolChoice::Required | ToolChoice::Function { .. }) if tools.is_empty() => {
            return Err(request_error(
                "required/function tool_choice requires exposed tools",
            ));
        }
        _ => {}
    }
    if let Some(ToolChoice::Function { name }) = &request.tool_choice
        && (name.trim().is_empty() || !tools.iter().any(|tool| tool.function.name == *name))
    {
        return Err(request_error(
            "selected function must be nonempty and present in exposed tools",
        ));
    }
    Ok(())
}

/// Whether a filename looks like a text-class file (mirrors the Anthropic
/// provider's allowlist so both gateways behave identically).
fn is_text_class_filename(name: &str) -> bool {
    matches!(
        name.rsplit('.')
            .next()
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some(
            "txt"
                | "md"
                | "markdown"
                | "json"
                | "xml"
                | "yaml"
                | "yml"
                | "csv"
                | "tsv"
                | "rs"
                | "py"
                | "js"
                | "ts"
                | "tsx"
                | "jsx"
                | "go"
                | "java"
                | "c"
                | "cpp"
                | "h"
                | "sh"
                | "toml"
                | "ini"
                | "log"
                | "sql"
        )
    )
}

impl OpenAiClient {
    /// 流/非流共用一份请求构造与验证，防止模式切换丢失工具或媒体合同。
    pub(super) fn request_body(
        &self,
        request: &ChatRequest,
        streaming: bool,
    ) -> Result<serde_json::Value> {
        ensure_request_not_cancelled(request.cancel_token.as_ref())?;
        self.config.validate_input_modalities(&request.messages)?;
        validate_tool_choice(request)?;
        if request
            .temperature
            .is_some_and(|t| !t.is_finite() || !(0.0..=2.0).contains(&t))
            || request.max_tokens == Some(0)
        {
            return Err(request_error("invalid Chat temperature or token limit"));
        }
        let resolution = self.model_profile_resolution();
        crate::providers::config::validate_model_controls(&resolution, request, streaming)?;
        let provider = self
            .config
            .provider_name
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        let t = translate_chat_thinking(
            &self.config.model,
            &provider,
            resolution.profile.thinking_protocol,
            &request.thinking,
        )?;
        if t.drop_temperature && request.temperature.is_some() {
            return Err(request_error(
                "temperature is not supported with this reasoning model/mode; omit it explicitly",
            ));
        }
        let (max_tokens, max_completion_tokens) =
            if echo_core::llm::capabilities::ChatControls::resolve(&provider, &self.config.model)
                .completion_tokens
            {
                (None, request.max_tokens)
            } else {
                (request.max_tokens, None)
            };
        let req = ChatCompletionRequest {
            model: self.config.model.clone(),
            messages: normalize_messages(request.messages.clone())?,
            temperature: if t.drop_temperature {
                None
            } else {
                request.temperature
            },
            max_tokens,
            max_completion_tokens,
            stream: streaming.then_some(true),
            stream_options: streaming.then(|| serde_json::json!({"include_usage":true})),
            tools: request.tools.clone(),
            tool_choice: request.tool_choice.clone(),
            response_format: request.response_format.clone(),
            reasoning_effort: t.reasoning_effort,
            enable_thinking: t.enable_thinking,
            thinking_budget: t.thinking_budget,
            thinking_type: t.thinking_type,
            think: None,
            user_id: request.user_id.clone(),
        };
        let mut body = serde_json::to_value(req)
            .map_err(|error| LlmError::SerializationError(error.to_string()))?;
        let endpoint =
            crate::providers::native_message::endpoint_fingerprint(&self.config.base_url);
        let wire = body
            .get_mut("messages")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or_else(|| request_error("Chat messages missing"))?;
        for (projected, original) in wire.iter_mut().zip(
            request
                .messages
                .iter()
                .filter(|m| !m.is_provider_response_observation_only()),
        ) {
            let fields = projected
                .as_object_mut()
                .ok_or_else(|| request_error("Chat message missing"))?;
            let assistant = matches!(original.role, echo_core::llm::types::Role::Assistant);
            if !assistant
                || !crate::providers::native_message::same_origin(
                    original,
                    echo_core::llm::LlmApiProtocol::ChatCompletions,
                    self.provider_name().unwrap_or("openai_compatible"),
                    &endpoint,
                )
            {
                fields.remove("reasoning_content");
            }
            if assistant
                && original.provider_response.as_ref().is_some_and(|r| {
                    r.protocol == echo_core::llm::LlmApiProtocol::ChatCompletions
                        && r.replay.refusal
                })
            {
                let text = fields
                    .remove("content")
                    .filter(serde_json::Value::is_string)
                    .ok_or_else(|| request_error("Chat refusal text missing"))?;
                fields.insert("refusal".into(), text);
                fields.insert("content".into(), serde_json::Value::Null);
            }
        }
        if let Some(fields) = body.as_object_mut()
            && let Some(key) = fields.remove("user_id")
        {
            fields.insert("prompt_cache_key".into(), key);
        }
        normalize_wire_parts(&mut body)?;
        echo_core::llm::cache::wire::log_wire_prompt(&body, "chat");
        Ok(body)
    }
}
