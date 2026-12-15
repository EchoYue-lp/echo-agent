use super::*;
#[derive(Default)]
pub(super) struct NativeAnthropicStream {
    request_id: String,
    provider: String,
    sequence: u64,
    blocks: std::collections::BTreeMap<usize, serde_json::Value>,
    seen_indexes: std::collections::HashSet<usize>,
    has_native_content: bool,
    reasoning: std::collections::HashMap<usize, ReasoningBlock>,
    tools: std::collections::HashMap<usize, (String, String, String)>,
    usage: Usage,
    finish: Option<String>,
    has_output: bool,
    output_text: String,
    completed_tools: Vec<ToolCall>,
    provider_response: Option<ProviderResponseMetadata>,
    observed_blocks: Vec<AssistantMessageBlock>,
}

impl NativeAnthropicStream {
    #[cfg(test)]
    pub(super) fn usage(&self) -> &Usage {
        &self.usage
    }

    pub(super) fn new(provider: String) -> Self {
        Self {
            provider,
            ..Default::default()
        }
    }

    fn native_request_id(&self) -> Option<&str> {
        self.provider_response
            .as_ref()
            .and_then(|metadata| metadata.request_id.as_deref())
            .filter(|id| !id.is_empty())
    }

    fn block(
        &mut self,
        index: usize,
        phase: AssistantPhase,
        delta: String,
        complete: bool,
        reasoning: Option<ReasoningBlock>,
    ) -> Result<AssistantMessageBlock> {
        let output_index = u32::try_from(index)
            .map_err(|_| LlmError::InvalidResponse("Anthropic block index exceeds u32".into()))?;
        let kind = match &reasoning {
            Some(ReasoningBlock::Redacted { .. }) => "redacted_thinking",
            _ if phase == AssistantPhase::Reasoning => "thinking",
            _ => "text",
        };
        let block = AssistantMessageBlock {
            provider_source: self.native_request_id().map(|native_id| {
                output_source(
                    LlmApiProtocol::Anthropic,
                    native_id,
                    &format!("{}:content:{index}", self.request_id),
                    output_index,
                    None,
                    kind,
                    None,
                )
            }),
            block_id: format!("{}:content:{index}", self.request_id),
            request_id: self.request_id.clone(),
            sequence: self.sequence,
            phase,
            delta,
            complete,
            provider: Some(self.provider.clone()),
            reasoning,
        };
        self.sequence = self.sequence.saturating_add(1);
        Ok(block)
    }

    fn canonical(
        &mut self,
        index: usize,
        phase: AssistantPhase,
        text: String,
        complete: bool,
        reasoning: Option<ReasoningBlock>,
    ) -> Result<ChatChunk> {
        let block = self.block(index, phase, text.clone(), complete, reasoning.clone())?;
        self.observed_blocks.push(block.clone());
        Ok(ChatChunk {
            delta: DeltaMessage {
                content: (phase != AssistantPhase::Reasoning && !text.is_empty())
                    .then_some(text.clone()),
                reasoning_content: (phase == AssistantPhase::Reasoning && !text.is_empty())
                    .then_some(text),
                reasoning_blocks: reasoning.map(|value| vec![value]),
                assistant_blocks: Some(vec![block]),
                ..Default::default()
            },
            finish_reason: None,
            usage: None,
        })
    }

    fn metadata_chunk(&self) -> ChatChunk {
        ChatChunk {
            delta: DeltaMessage {
                provider_response: self.provider_response.clone(),
                ..Default::default()
            },
            finish_reason: None,
            usage: None,
        }
    }

    fn update_metadata(&mut self, event: &serde_json::Value) -> Result<()> {
        let metadata = self.provider_response.as_mut().ok_or_else(|| {
            LlmError::InvalidResponse("Anthropic metadata update preceded message_start".into())
        })?;
        if let Some(delta) = event.get("delta") {
            if !delta.is_object() {
                return Err(LlmError::InvalidResponse(
                    "Anthropic message_delta.delta must be object".into(),
                )
                .into());
            }
            if delta.get("stop_reason").is_some() {
                metadata.stop_reason = delta.get("stop_reason").cloned();
            }
            if delta.get("stop_sequence").is_some() {
                metadata.stop_sequence = delta.get("stop_sequence").cloned();
            }
        }
        if let Some(update) = event.get("usage").cloned() {
            if let Some(saved) = metadata.usage.as_mut() {
                merge_anthropic_usage_snapshot(saved, &update);
            } else {
                metadata.usage = Some(update);
            }
        }
        // serde是唯一共享shape校验；缺失/null和未知嵌套值沿其公开合同。
        *metadata = serde_json::from_value(
            serde_json::to_value(&*metadata)
                .map_err(|error| LlmError::SerializationError(error.to_string()))?,
        )
        .map_err(|error| {
            LlmError::InvalidResponse(format!("Anthropic response observation invalid: {error}"))
        })?;
        Ok(())
    }

    /// 用同一canonical事实构造失败观察；不会发布、执行工具或建立完成资格。
    pub(super) fn incomplete_error(&mut self) -> Result<echo_core::error::ReactError> {
        let mut blocks = self.observed_blocks.clone();
        let mut active_reasoning = self
            .reasoning
            .iter()
            .map(|(index, reasoning)| (*index, reasoning.clone()))
            .collect::<Vec<_>>();
        active_reasoning.sort_by_key(|(index, _)| *index);
        for (index, reasoning) in active_reasoning {
            blocks.push(self.block(
                index,
                AssistantPhase::Reasoning,
                String::new(),
                false,
                Some(reasoning),
            )?);
        }
        let mut reasoning_by_index = std::collections::BTreeMap::new();
        let block_prefix = format!("{}:content:", self.request_id);
        for block in &blocks {
            if let Some(reasoning) = block.reasoning.as_ref() {
                // 这是本adapter生成的内部块坐标；未知native ID时不能借Source排序。
                let index = block
                    .block_id
                    .strip_prefix(block_prefix.as_str())
                    .and_then(|index| index.parse::<u32>().ok())
                    .ok_or_else(|| {
                        LlmError::InvalidResponse(
                            "Anthropic partial block omitted internal index".into(),
                        )
                    })?;
                reasoning_by_index.insert(index, reasoning.clone());
            }
        }
        let reasoning_blocks = reasoning_by_index.into_values().collect::<Vec<_>>();
        let mut reasoning_text = String::new();
        for reasoning in &reasoning_blocks {
            match reasoning {
                ReasoningBlock::Signed { thinking, .. } => reasoning_text.push_str(thinking),
                ReasoningBlock::Opaque { data, .. } => {
                    let raw: serde_json::Value = serde_json::from_str(data)
                        .map_err(|error| LlmError::InvalidResponse(error.to_string()))?;
                    if let Some(text) = raw.get("thinking").and_then(serde_json::Value::as_str) {
                        reasoning_text.push_str(text);
                    }
                }
                ReasoningBlock::Redacted { .. } => {}
            }
        }
        let mut tools = self.completed_tools.clone();
        for (index, (id, name, arguments)) in &self.tools {
            let index_u32 = u32::try_from(*index).map_err(|_| {
                LlmError::InvalidResponse("Anthropic partial tool index exceeds u32".into())
            })?;
            let arguments = if arguments.is_empty() {
                self.blocks
                    .get(index)
                    .and_then(|block| block.get("input"))
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}))
                    .to_string()
            } else {
                arguments.clone()
            };
            tools.push(ToolCall {
                provider_source: Some(output_source(
                    LlmApiProtocol::Anthropic,
                    self.native_request_id().unwrap_or_default(),
                    id,
                    index_u32,
                    None,
                    "tool_use",
                    None,
                )),
                id: id.clone(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: name.clone(),
                    arguments,
                },
            });
        }
        tools.sort_by_key(|tool| {
            tool.provider_source
                .as_ref()
                .map(|source| source.output_index)
        });
        let partial = Message {
            role: Role::Assistant,
            content: if self.output_text.is_empty() {
                MessageContent::Empty
            } else {
                MessageContent::Text(self.output_text.clone())
            },
            tool_calls: (!tools.is_empty()).then_some(tools),
            reasoning_content: (!reasoning_text.is_empty()).then_some(reasoning_text),
            reasoning_blocks: (!reasoning_blocks.is_empty()).then_some(reasoning_blocks),
            assistant_blocks: (!blocks.is_empty()).then_some(blocks),
            provider_response: self.provider_response.clone(),
            execution_status: None,
            approved_assistant_blocks: None,
            ..Default::default()
        };
        Ok(LlmError::IncompleteResponse {
            partial: Box::new(partial),
        }
        .into())
    }

    fn merge_usage(&mut self, value: &serde_json::Value, from_delta: bool) -> Result<()> {
        merge_reported_anthropic_usage(&mut self.usage, value, from_delta)
    }

    pub(super) fn map(&mut self, mut event: serde_json::Value) -> Result<Vec<ChatChunk>> {
        strip_anthropic_framework_extensions(&mut event);
        use serde_json::Value;
        let invalid = |text: &str| LlmError::InvalidResponse(format!("Anthropic stream {text}"));
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("event omitted type"))?;
        if self.finish.is_some()
            && !matches!(kind, "message_delta" | "message_stop" | "ping" | "error")
        {
            return Err(invalid("content followed message_delta").into());
        }
        let mut chunks = Vec::new();
        match kind {
            "message_start" => {
                if !self.request_id.is_empty() {
                    return Err(invalid("duplicate message_start").into());
                }
                let message = event
                    .get("message")
                    .ok_or_else(|| invalid("omitted message_start body"))?;
                self.provider_response =
                    Some(anthropic_response_metadata(message, &self.provider)?);
                self.request_id = message
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| {
                        crate::providers::native_message::fallback_request_id("anthropic")
                    });
                if let Some(usage) = message.get("usage") {
                    self.merge_usage(usage, false)?;
                }
                chunks.push(self.metadata_chunk());
            }
            "content_block_start" => {
                let index = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| invalid("omitted block index"))?;
                let block = event
                    .get("content_block")
                    .ok_or_else(|| invalid("omitted content_block"))?
                    .clone();
                let decoded: ContentBlock = serde_json::from_value(block.clone())
                    .map_err(|error| invalid(&format!("content block start invalid: {error}")))?;
                match &decoded {
                    ContentBlock::Text { .. } => {}
                    ContentBlock::Thinking { .. } => {
                        if block
                            .get("signature")
                            .is_some_and(|value| !value.is_string())
                        {
                            return Err(invalid(
                                "thinking signature must be a string when present",
                            )
                            .into());
                        }
                    }
                    ContentBlock::ToolUse { id, name, input } => {
                        if id.is_empty()
                            || name.is_empty()
                            || !input.is_object()
                            || self.tools.values().any(|(other, _, _)| other == id)
                            || self.completed_tools.iter().any(|tool| tool.id == *id)
                        {
                            return Err(invalid("tool start has malformed identity/input").into());
                        }
                    }
                    ContentBlock::RedactedThinking { data } if !data.is_empty() => {}
                    _ => return Err(invalid("unknown or unsupported content block start").into()),
                }
                if self.request_id.is_empty()
                    || !self.seen_indexes.insert(index)
                    || self.blocks.insert(index, block.clone()).is_some()
                {
                    return Err(invalid("block start preceded message or duplicated index").into());
                }
                self.has_native_content = true;
                match decoded {
                    ContentBlock::Text { text, .. } => {
                        if !text.is_empty() {
                            self.has_output = true;
                            self.output_text.push_str(&text);
                            chunks.push(self.canonical(
                                index,
                                AssistantPhase::Unknown,
                                text,
                                false,
                                None,
                            )?);
                        }
                    }
                    ContentBlock::Thinking {
                        thinking,
                        signature,
                    } => {
                        self.reasoning.insert(
                            index,
                            ReasoningBlock::Signed {
                                thinking: thinking.clone(),
                                signature: signature.unwrap_or_default(),
                            },
                        );
                        if !thinking.is_empty() {
                            chunks.push(self.canonical(
                                index,
                                AssistantPhase::Reasoning,
                                thinking,
                                false,
                                None,
                            )?);
                        }
                    }
                    ContentBlock::RedactedThinking { data } => {
                        self.reasoning
                            .insert(index, ReasoningBlock::Redacted { data });
                    }
                    ContentBlock::ToolUse { id, name, .. } => {
                        self.tools
                            .insert(index, (id.clone(), name.clone(), String::new()));
                        chunks.push(anthropic_tool_chunk(index, Some(id), Some(name), None)?);
                    }
                    _ => return Err(invalid("unsupported decoded content block start").into()),
                }
            }
            "content_block_delta" => {
                let index = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| invalid("omitted block index"))?;
                let block = self
                    .blocks
                    .get(&index)
                    .ok_or_else(|| invalid("delta preceded block start"))?;
                let block_kind = block
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let delta = event.get("delta").ok_or_else(|| invalid("omitted delta"))?;
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") if block_kind == "text" => {
                        let text = delta
                            .get("text")
                            .and_then(Value::as_str)
                            .ok_or_else(|| invalid("text delta omitted text"))?;
                        self.has_output |= !text.is_empty();
                        self.output_text.push_str(text);
                        chunks.push(self.canonical(
                            index,
                            AssistantPhase::Unknown,
                            text.to_string(),
                            false,
                            None,
                        )?);
                    }
                    Some("thinking_delta") if block_kind == "thinking" => {
                        let text = delta
                            .get("thinking")
                            .and_then(Value::as_str)
                            .ok_or_else(|| invalid("thinking delta omitted text"))?;
                        if let Some(ReasoningBlock::Signed { thinking, .. }) =
                            self.reasoning.get_mut(&index)
                        {
                            thinking.push_str(text);
                        }
                        chunks.push(self.canonical(
                            index,
                            AssistantPhase::Reasoning,
                            text.to_string(),
                            false,
                            None,
                        )?);
                    }
                    Some("signature_delta") if block_kind == "thinking" => {
                        let text = delta
                            .get("signature")
                            .and_then(Value::as_str)
                            .ok_or_else(|| invalid("signature delta omitted signature"))?;
                        if let Some(ReasoningBlock::Signed { signature, .. }) =
                            self.reasoning.get_mut(&index)
                        {
                            signature.push_str(text);
                            if let Some(fields) =
                                self.blocks.get_mut(&index).and_then(Value::as_object_mut)
                            {
                                fields.insert("signature".into(), Value::String(signature.clone()));
                            }
                        }
                    }
                    Some("input_json_delta") if block_kind == "tool_use" => {
                        let partial = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .ok_or_else(|| invalid("input delta omitted partial_json"))?;
                        if let Some((_, _, args)) = self.tools.get_mut(&index) {
                            args.push_str(partial);
                        }
                        chunks.push(anthropic_tool_chunk(
                            index,
                            None,
                            None,
                            Some(partial.to_string()),
                        )?);
                    }
                    _ => return Err(invalid("delta type disagreed with block type").into()),
                }
            }
            "content_block_stop" => {
                let index = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| invalid("omitted block index"))?;
                let block = self
                    .blocks
                    .remove(&index)
                    .ok_or_else(|| invalid("stop preceded block start or duplicated stop"))?;
                if let Some((id, name, args)) = self.tools.remove(&index) {
                    let arguments = if args.is_empty() {
                        block
                            .get("input")
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!({}))
                            .to_string()
                    } else {
                        args.clone()
                    };
                    let value: Value = serde_json::from_str(&arguments)
                        .map_err(|error| invalid(&format!("invalid tool arguments: {error}")))?;
                    if !value.is_object() {
                        return Err(invalid("tool arguments must be an object").into());
                    }
                    self.completed_tools.push(ToolCall {
                        provider_source: Some(output_source(
                            LlmApiProtocol::Anthropic,
                            self.native_request_id().unwrap_or_default(),
                            &id,
                            u32::try_from(index).map_err(|_| invalid("tool index exceeds u32"))?,
                            None,
                            "tool_use",
                            None,
                        )),
                        id,
                        call_type: "function".into(),
                        function: FunctionCall {
                            name,
                            arguments: arguments.clone(),
                        },
                    });
                    if args.is_empty() {
                        chunks.push(anthropic_tool_chunk(index, None, None, Some(arguments))?);
                    }
                    self.has_output = true;
                } else if let Some(reasoning) = self.reasoning.remove(&index) {
                    let reasoning = match reasoning {
                        ReasoningBlock::Signed {
                            thinking,
                            signature,
                        } if signature.is_empty() => thinking_reasoning(
                            &thinking,
                            block.get("signature").and_then(Value::as_str),
                        )?,
                        other => other,
                    };
                    chunks.push(self.canonical(
                        index,
                        AssistantPhase::Reasoning,
                        String::new(),
                        true,
                        Some(reasoning),
                    )?);
                } else {
                    chunks.push(self.canonical(
                        index,
                        AssistantPhase::Unknown,
                        String::new(),
                        true,
                        None,
                    )?);
                }
            }
            "message_delta" => {
                if self.request_id.is_empty() {
                    return Err(invalid("message_delta preceded message_start").into());
                }
                if let Some(usage) = event.get("usage") {
                    self.merge_usage(usage, true)?;
                }
                self.update_metadata(&event)?;
                let reason = self
                    .provider_response
                    .as_ref()
                    .and_then(|metadata| metadata.stop_reason.as_ref())
                    .and_then(Value::as_str);
                self.finish = match reason {
                    None => None,
                    Some(reason) => match anthropic_finish_reason(Some(reason)) {
                        Ok(finish) => finish,
                        Err(_) => return Err(self.incomplete_error()?),
                    },
                };
                if !self.blocks.is_empty() && self.finish.is_some() {
                    return Err(self.incomplete_error()?);
                }
                chunks.push(self.metadata_chunk());
            }
            "message_stop" => {
                if !self.has_native_content {
                    return Err(LlmError::EmptyResponse.into());
                }
                if self.finish.is_none()
                    || !self.blocks.is_empty()
                    || (!self.has_output
                        && !(self.finish.as_deref() == Some("continue") && self.has_native_content))
                {
                    return Err(self.incomplete_error()?);
                }
                let message = Message {
                    content: MessageContent::Text(self.output_text.clone()),
                    tool_calls: (!self.completed_tools.is_empty())
                        .then(|| self.completed_tools.clone()),
                    ..Default::default()
                };
                if self.finish.as_deref() != Some("continue") {
                    crate::providers::native_message::validate_completion(
                        &message,
                        self.finish.as_deref(),
                    )?;
                } else if self.has_output {
                    crate::providers::native_message::validate_completion(&message, Some("stop"))?;
                }
                if self.native_request_id().is_none() {
                    return Err(invalid("completed response omitted native id").into());
                }
                chunks.push(ChatChunk {
                    delta: DeltaMessage {
                        provider_response: self.provider_response.clone(),
                        ..Default::default()
                    },
                    finish_reason: self.finish.clone(),
                    usage: self
                        .provider_response
                        .as_ref()
                        .and_then(|observation| observation.usage.as_ref())
                        .filter(|usage| usage.is_object())
                        .map(|_| self.usage.clone()),
                });
            }
            "error" => {
                // 保留流内原错误type/message及其它字段；没有真实HTTP失败码时不捏造status。
                let detail = event.get("error").unwrap_or(&event);
                return Err(crate::providers::client::reported_provider_error(
                    &self.provider,
                    detail,
                )
                .into());
            }
            "ping" => {}
            _ => {}
        }
        for chunk in &mut chunks {
            for tool in chunk.delta.tool_calls.as_mut().into_iter().flatten() {
                let index =
                    usize::try_from(tool.index).map_err(|_| invalid("tool index exceeds usize"))?;
                let id = self
                    .tools
                    .get(&index)
                    .map(|value| value.0.as_str())
                    .or_else(|| {
                        self.completed_tools
                            .iter()
                            .find(|call| {
                                call.provider_source
                                    .as_ref()
                                    .is_some_and(|source| source.output_index == tool.index)
                            })
                            .map(|call| call.id.as_str())
                    })
                    .ok_or_else(|| invalid("tool source identity missing"))?;
                tool.provider_source = self.native_request_id().map(|native_id| {
                    output_source(
                        LlmApiProtocol::Anthropic,
                        native_id,
                        id,
                        tool.index,
                        None,
                        "tool_use",
                        None,
                    )
                });
            }
        }
        Ok(chunks)
    }
}

fn anthropic_tool_chunk(
    index: usize,
    id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
) -> Result<ChatChunk> {
    let index = u32::try_from(index)
        .map_err(|_| LlmError::InvalidResponse("Anthropic tool index exceeds u32".into()))?;
    Ok(ChatChunk {
        delta: DeltaMessage {
            tool_calls: Some(vec![DeltaToolCall {
                provider_source: None,
                index,
                id,
                call_type: Some("function".to_string()),
                function: Some(DeltaFunctionCall { name, arguments }),
            }]),
            ..Default::default()
        },
        finish_reason: None,
        usage: None,
    })
}

pub(super) fn adapt_anthropic_stream<S>(
    raw_stream: S,
    provider: String,
) -> BoxStream<'static, Result<ChatChunk>>
where
    S: futures::Stream<Item = Result<JsonSseEvent>> + Send + 'static,
{
    Box::pin(async_stream::try_stream! {
        let mut adapter = NativeAnthropicStream::new(provider);
        futures::pin_mut!(raw_stream);
        while let Some(event) = raw_stream.next().await {
            match event? {
                JsonSseEvent::Done => Err(LlmError::InvalidResponse("Anthropic [DONE] preceded message_stop".into()))?,
                JsonSseEvent::Data(value) => {
                    let stopped = value.get("type").and_then(serde_json::Value::as_str) == Some("message_stop");
                    for chunk in adapter.map(value)? { yield chunk; }
                    if stopped { return; }
                }
            }
        }
        // 配置身份本身不是原生观察；已接纳的实际字段（含显式null）或内容才构成D2 partial。
        let observed = adapter.provider_response.as_ref().is_some_and(|metadata| {
            adapter.has_native_content
                || metadata.request_id.is_some()
                || metadata.model.is_some()
                || metadata.stop_reason.is_some()
                || metadata.stop_sequence.is_some()
                || metadata.usage.is_some()
        });
        if observed { Err(adapter.incomplete_error()?)?; }
        Err(LlmError::InvalidResponse("Anthropic SSE EOF before message_stop".into()))?;
    })
}
