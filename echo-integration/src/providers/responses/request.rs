use super::*;

impl ResponsesClient {
    pub(super) fn request_body(&self, request: &ChatRequest, stream: bool) -> Result<Value> {
        self.config.validate_input_modalities(&request.messages)?;
        validate_response_tools(request.tools.as_deref())?;
        if let Some(choice) = request.tool_choice.as_ref() {
            validate_response_tool_choice(choice, request.tools.as_deref())?;
        }
        let resolution = self.model_profile_resolution();
        crate::providers::config::validate_model_controls(&resolution, request, stream)?;
        let protocol = resolution.profile.thinking_protocol;
        validate_responses_thinking(protocol, &request.thinking)?;
        let effort = request.thinking.as_ref().and_then(|cfg| match cfg {
            ThinkingConfig::Disabled
            | ThinkingConfig::Level(echo_core::llm::ThinkingLevel::None) => Some("none"),
            _ if protocol == ThinkingProtocol::DeepseekReasoningEffort => {
                Some(cfg.deepseek_effort())
            }
            _ => cfg.to_reasoning_effort(),
        });
        // 显式采样参数不能在thinking转换中静默消失；默认None继续沿模型默认。
        if effort.is_some_and(|level| level != "none") && request.temperature.is_some() {
            return Err(request_error(
                "temperature cannot be honored with this reasoning configuration",
            ));
        }
        if request
            .temperature
            .is_some_and(|value| !value.is_finite() || !(0.0..=2.0).contains(&value))
        {
            return Err(request_error("temperature must be finite and in [0,2]"));
        }
        if request.max_tokens == Some(0) {
            return Err(request_error("max_output_tokens must be greater than zero"));
        }
        let mut body = json!({
            "model": self.config.model,
            "input": build_input(&request.messages, Some((self.provider_name().unwrap_or("openai_responses"),
                &crate::providers::native_message::endpoint_fingerprint(&self.config.base_url))))?,
            "store": false,
            "stream": stream,
            "include": ["reasoning.encrypted_content"],
        });
        let Some(object) = body.as_object_mut() else {
            return Ok(body);
        };

        insert_option(object, "max_output_tokens", request.max_tokens);
        insert_option(object, "temperature", request.temperature);
        if let Some(tools) = request.tools.as_ref() {
            object.insert("tools".to_string(), tools_to_responses(tools));
        }
        if let Some(choice) = request.tool_choice.as_ref() {
            object.insert("tool_choice".to_string(), tool_choice_to_responses(choice));
        }
        if let Some(format) = request
            .response_format
            .as_ref()
            .filter(|format| !matches!(format, ResponseFormat::Text))
        {
            object.insert("text".to_string(), response_format_to_responses(format));
        }
        if let Some(effort) = effort {
            object.insert(
                "reasoning".to_string(),
                if protocol == ThinkingProtocol::DeepseekReasoningEffort {
                    json!({"effort":effort})
                } else {
                    json!({"effort":effort,"summary":"auto"})
                },
            );
        }
        if let Some(user_id) = request.user_id.as_ref() {
            object.insert("prompt_cache_key".to_string(), json!(user_id));
        }
        echo_core::llm::cache::wire::log_wire_prompt(&body, "responses");
        Ok(body)
    }
}

fn insert_option<T: serde::Serialize>(
    object: &mut serde_json::Map<String, Value>,
    key: &str,
    value: Option<T>,
) {
    let Some(value) = value else {
        return;
    };
    if let Ok(value) = serde_json::to_value(value) {
        object.insert(key.to_string(), value);
    }
}

#[cfg(test)]
pub(super) fn messages_to_input(messages: &[Message]) -> Result<Value> {
    build_input(messages, None)
}

fn build_input(messages: &[Message], destination: Option<(&str, &str)>) -> Result<Value> {
    fn validate_message_modalities(message: &Message) -> Result<()> {
        let Some(parts) = message.content.parts() else {
            return Ok(());
        };
        let developer_or_user = matches!(message.role, Role::User)
            || matches!(&message.role, Role::Custom(role) if role == "developer");
        for part in parts {
            match part {
                ContentPart::File { .. } if !developer_or_user => {
                    return Err(request_error(
                        "input_file content requires user or developer role",
                    ));
                }
                ContentPart::ImageUrl { .. } if !developer_or_user => {
                    return Err(request_error(
                        "input_image content requires user or developer role",
                    ));
                }
                ContentPart::Text { .. }
                | ContentPart::ResourceLink { .. }
                | ContentPart::ImageUrl { .. }
                | ContentPart::File { .. } => {}
            }
        }
        Ok(())
    }

    let mut input = Vec::new();
    for message in messages {
        // Frame失败结算只耐久保存这组精确形状；不把它变成空assistant wire。
        if message.is_provider_response_observation_only() {
            continue;
        }
        if !matches!(message.role, Role::Tool) {
            validate_message_modalities(message)?;
        }
        if matches!(message.role, Role::Assistant) {
            let same = destination.is_none_or(|(provider, endpoint)| {
                crate::providers::native_message::same_origin(
                    message,
                    LlmApiProtocol::Responses,
                    provider,
                    endpoint,
                )
            });
            if let Some(native) = native_history_to_responses(message)? {
                // 先验证原始坐标。跨源历史重新构造为可移植的输入消息，
                // 保留正文、阶段和工具配对，不传递原生私有条目和文件引用。
                for item in native {
                    if same {
                        input.push(item);
                    } else if let Some(portable) = portable_input(&item)? {
                        input.push(portable);
                    }
                }
                continue;
            }
            if same {
                append_opaque_reasoning(&mut input, message.reasoning_blocks.as_deref());
            }
        }

        if matches!(message.role, Role::Tool) {
            let call_id = message
                .tool_call_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    request_error("Responses tool result requires a nonempty call_id")
                })?;
            input.push(json!({
                "type":"function_call_output", "call_id":call_id,
                "output":tool_result_to_responses(&message.content)?,
            }));
            continue;
        }
        if matches!(&message.role, Role::Custom(role) if role != "developer") {
            return Err(request_error("Responses message role is unsupported"));
        }

        if !matches!(message.content, MessageContent::Empty) {
            input.push(json!({
                "type": "message",
                "role": responses_role(&message.role),
                "content": content_to_responses(&message.content)?,
            }));
        }

        for tool_call in message.tool_calls.as_deref().unwrap_or_default() {
            input.push(json!({
                "type": "function_call",
                "call_id": tool_call.id,
                "name": tool_call.function.name,
                "arguments": tool_call.function.arguments,
            }));
        }
    }
    Ok(Value::Array(input))
}

fn responses_role(role: &Role) -> &str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "user",
        Role::Custom(role) if role == "developer" => "developer",
        Role::Custom(_) => "user",
    }
}

fn request_error(message: impl Into<String>) -> echo_core::error::ReactError {
    LlmError::SerializationError(format!("Responses request: {}", message.into())).into()
}

fn content_to_responses(content: &MessageContent) -> Result<Value> {
    match content {
        MessageContent::Text(text) => Ok(json!([{ "type":"input_text", "text":text }])),
        MessageContent::Empty => Ok(json!([])),
        MessageContent::Parts(parts) => {
            let mut values = Vec::with_capacity(parts.len());
            for part in parts {
                let value = match part {
                    ContentPart::Text { text } => json!({
                        "type": "input_text",
                        "text": text,
                    }),
                    ContentPart::ImageUrl { image_url } => {
                        let detail = image_url.detail.as_deref().unwrap_or("auto");
                        if image_url.url.is_empty()
                            || !matches!(detail, "auto" | "low" | "high" | "original")
                        {
                            return Err(request_error(
                                "input_image requires image_url and a supported detail value",
                            ));
                        }
                        json!({"type":"input_image", "detail":detail, "image_url":image_url.url})
                    }
                    ContentPart::File { name, content } => {
                        if name.is_empty() || content.is_empty() {
                            return Err(request_error(
                                "input_file requires filename and base64 file data",
                            ));
                        }
                        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, content)
                            .map_err(|_| request_error("input_file content is not valid base64"))?;
                        let mime = if name.to_ascii_lowercase().ends_with(".pdf") {
                            "application/pdf"
                        } else {
                            "application/octet-stream"
                        };
                        json!({"type":"input_file", "filename":name, "file_data":format!("data:{mime};base64,{content}")})
                    }
                    ContentPart::ResourceLink { resource } => json!({
                        "type": "input_text",
                        "text": resource.model_text(),
                    }),
                };
                values.push(value);
            }
            Ok(Value::Array(values))
        }
    }
}

fn tools_to_responses(tools: &[ToolDefinition]) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|tool| {
                json!({
                    "type": tool.tool_type,
                    "name": tool.function.name,
                    "description": tool.function.description,
                    "parameters": tool.function.parameters,
                    // Responses uses a flat function tool shape. `None` keeps
                    // the existing permissive default; an explicit value is
                    // preserved so strict tool validation is not conflated
                    // with structured final-output strictness.
                    "strict": tool.function.strict.unwrap_or(false),
                })
            })
            .collect(),
    )
}

fn validate_response_tools(tools: Option<&[ToolDefinition]>) -> Result<()> {
    let mut names = HashSet::new();
    for tool in tools.unwrap_or_default() {
        if !names.insert(tool.function.name.as_str()) {
            return Err(request_error(
                "Responses function tool names must be unique",
            ));
        }
        if tool.tool_type != "function" {
            return Err(request_error(format!(
                "Responses does not support tool type '{}'",
                tool.tool_type
            )));
        }
        if tool.function.name.is_empty() {
            return Err(request_error("Responses function tool name is empty"));
        }
        if !tool.function.parameters.is_object() {
            return Err(request_error(format!(
                "Responses function '{}' parameters must be a JSON object",
                tool.function.name
            )));
        }
    }
    Ok(())
}

fn validate_response_tool_choice(
    choice: &ToolChoice,
    tools: Option<&[ToolDefinition]>,
) -> Result<()> {
    match choice {
        ToolChoice::Auto | ToolChoice::None => Ok(()),
        ToolChoice::Required => {
            if tools.unwrap_or_default().is_empty() {
                return Err(request_error(
                    "Responses required tool choice needs at least one function tool",
                ));
            }
            Ok(())
        }
        ToolChoice::Function { name } => {
            if name.is_empty() {
                return Err(request_error(
                    "Responses selected function tool name is empty",
                ));
            }
            if tools
                .unwrap_or_default()
                .iter()
                .any(|tool| tool.function.name == *name)
            {
                Ok(())
            } else {
                Err(request_error(format!(
                    "Responses selected function '{name}' is not exposed"
                )))
            }
        }
    }
}

fn validate_responses_thinking(
    protocol: ThinkingProtocol,
    thinking: &Option<ThinkingConfig>,
) -> Result<()> {
    if thinking.is_none() {
        return Ok(());
    }
    if matches!(thinking, Some(ThinkingConfig::BudgetTokens(_))) {
        return Err(request_error(
            "Responses supports reasoning.effort, not an exact token budget",
        ));
    }
    if !matches!(
        protocol,
        ThinkingProtocol::OpenaiReasoningEffort | ThinkingProtocol::DeepseekReasoningEffort
    ) {
        return Err(request_error(
            "the resolved model has no Responses reasoning.effort control",
        ));
    }
    Ok(())
}

fn tool_choice_to_responses(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => Value::String("auto".to_string()),
        ToolChoice::None => Value::String("none".to_string()),
        ToolChoice::Required => Value::String("required".to_string()),
        ToolChoice::Function { name } => {
            json!({"type": "function", "name": name})
        }
    }
}

/// Convert a tool result without routing through `MessageContent::as_text`.
/// Responses accepts text, image, and file output parts natively; flattening
/// those parts would silently discard a tool observation needed for replay.
fn tool_result_to_responses(content: &MessageContent) -> Result<Value> {
    // 文本工具输出仍用原生字符串；Parts共用同一映射，维持文字/图片/文件原序。
    match content {
        MessageContent::Text(text) => Ok(Value::String(text.clone())),
        MessageContent::Empty => Ok(Value::String(String::new())),
        MessageContent::Parts(_) => content_to_responses(content),
    }
}

fn response_format_to_responses(format: &ResponseFormat) -> Value {
    let format = match format {
        ResponseFormat::Text => json!({"type": "text"}),
        ResponseFormat::JsonObject => json!({"type": "json_object"}),
        ResponseFormat::JsonSchema { json_schema } => json!({
            "type": "json_schema",
            "name": json_schema.name,
            "schema": json_schema.schema,
            "strict": json_schema.strict,
        }),
    };
    json!({"format": format})
}
