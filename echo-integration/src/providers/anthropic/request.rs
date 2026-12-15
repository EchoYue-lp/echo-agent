use super::*;
impl AnthropicClient {
    /// 只转换协议事实；模型支持沿现有 sourced resolver，不在适配器建立第二份配置。
    fn validate_request_features(&self, request: &ChatRequest) -> Result<AnthropicControls> {
        validate_model_input_modalities(&self.model, &self.input_modalities, &request.messages)?;
        let invalid = |feature: &str, reason: &str| {
            LlmError::InvalidResponse(format!(
                "Anthropic {feature} is unsupported for model '{}': {reason}",
                self.model
            ))
        };
        let resolution = self.model_profile_resolution();
        let tools = request.tools.as_deref().unwrap_or_default();
        if !tools.is_empty() && !resolution.profile.supports_tools {
            return Err(invalid("tools", "resolved exact model disables tool support").into());
        }
        let tool_choice = request.tool_choice.as_ref().map(|choice| match choice {
            ToolChoice::Auto => AnthropicToolChoice::Auto,
            ToolChoice::None => AnthropicToolChoice::None,
            ToolChoice::Required => AnthropicToolChoice::Any,
            ToolChoice::Function { name } => AnthropicToolChoice::Tool { name: name.clone() },
        });
        if matches!(
            request.tool_choice,
            Some(ToolChoice::Required | ToolChoice::Function { .. })
        ) && tools.is_empty()
        {
            return Err(invalid("tool_choice", "required/function requires exposed tools").into());
        }
        if let Some(ToolChoice::Function { name }) = &request.tool_choice
            && (name.trim().is_empty() || !tools.iter().any(|tool| tool.function.name == *name))
        {
            return Err(invalid(
                "tool_choice",
                "selected function must be nonempty and exposed",
            )
            .into());
        }
        if let Some(choice) = request.tool_choice.as_ref() {
            self.require_tool_choice_support(&resolution, choice)?;
        }
        for tool in tools {
            if tool.tool_type != "function" || tool.function.name.trim().is_empty() {
                return Err(
                    invalid("tools", "only named client function tools are supported").into(),
                );
            }
            if tool.function.strict.is_some() {
                // final JSON Schema flag 不证明工具 strict；v1 无独立 strict fact，未知模型必须拒绝。
                self.require_strict_tool_support()?;
            }
        }
        let (thinking, effort) = build_anthropic_thinking(
            &self.model,
            resolution.profile.thinking_protocol,
            &request.thinking,
            request.max_tokens.unwrap_or(4096),
        )?;
        let active_thinking = thinking
            .as_ref()
            .is_some_and(|value| value.block_type != "disabled")
            || resolution.profile.thinking_protocol == ThinkingProtocol::AnthropicAdaptive;
        if active_thinking
            && matches!(
                request.tool_choice,
                Some(ToolChoice::Required | ToolChoice::Function { .. })
            )
        {
            return Err(invalid(
                "thinking + tool_choice",
                "forced tool use cannot be combined with thinking",
            )
            .into());
        }
        if let Some(temperature) = request.temperature {
            if !temperature.is_finite() || !(0.0..=1.0).contains(&temperature) {
                return Err(
                    invalid("temperature", "value is outside the native provider range").into(),
                );
            }
            if active_thinking {
                return Err(invalid("thinking + temperature", "explicit sampling with thinking is not verified; omit temperature or disable thinking").into());
            }
        }
        let format = match &request.response_format {
            None | Some(ResponseFormat::Text) => None,
            Some(ResponseFormat::JsonObject) => {
                return Err(invalid(
                    "response_format JsonObject",
                    "Messages has no proven native JSON-object-only mode; use JsonSchema",
                )
                .into());
            }
            Some(ResponseFormat::JsonSchema { json_schema }) => {
                self.require_schema_support(&resolution, "structured final output")?;
                if !json_schema.strict || !json_schema.schema.is_object() {
                    return Err(invalid(
                        "response_format JsonSchema",
                        "native json_schema requires a schema object and strict=true",
                    )
                    .into());
                }
                Some(AnthropicJsonFormat {
                    format_type: "json_schema",
                    schema: json_schema.schema.clone(),
                })
            }
        };
        if effort.is_some()
            && matches!(
                resolution.profile.thinking_protocol,
                ThinkingProtocol::AnthropicAdaptive
            )
        {
            return Err(invalid(
                "effort",
                "adaptive-only model effort controls need exact primary support evidence",
            )
            .into());
        }
        let output_config = (format.is_some() || effort.is_some())
            .then_some(AnthropicOutputConfig { format, effort });
        Ok(AnthropicControls {
            tool_choice,
            thinking,
            output_config,
        })
    }

    fn require_strict_tool_support(&self) -> Result<()> {
        if self.controls().strict_tools {
            return Ok(());
        }
        Err(LlmError::InvalidResponse("Anthropic strict tool input is unsupported/unverified for this exact endpoint/model; final structured_output capability is not evidence for tool strict".into()).into())
    }

    fn require_tool_choice_support(
        &self,
        resolution: &ModelProfileResolution,
        choice: &ToolChoice,
    ) -> Result<()> {
        let controls = self.controls();
        let native = match choice {
            ToolChoice::Auto => controls.auto_choice,
            ToolChoice::None => controls.choice_none,
            ToolChoice::Required | ToolChoice::Function { .. } => controls.forced_choice,
        };
        let exact = resolution.registered_facts.iter().any(|facts| {
            matches!(
                facts.metadata.source,
                ModelFactSource::ExactModel | ModelFactSource::CallerOverride
            ) && resolution.applied_facts.contains(&facts.metadata)
                && match choice {
                    ToolChoice::Auto => {
                        facts.capabilities.tool_support == Some(true)
                            || facts.profile.supports_tools == Some(true)
                    }
                    ToolChoice::None => {
                        facts.capabilities.supports_tool_choice_none == Some(true)
                            || facts.profile.supports_tool_choice_none == Some(true)
                    }
                    // 统一 v1 没有 forced-choice 单独能力事实；普通 tool_support 不授予强制选择。
                    ToolChoice::Required | ToolChoice::Function { .. } => false,
                }
        });
        let supported = match choice {
            ToolChoice::None => resolution.profile.supports_tool_choice_none,
            _ => resolution.profile.supports_tools,
        };
        if supported && (native || exact) {
            return Ok(());
        }
        Err(LlmError::InvalidResponse("Anthropic tool_choice unsupported/unverified for exact endpoint/model and selected choice".into()).into())
    }

    fn require_schema_support(
        &self,
        resolution: &ModelProfileResolution,
        feature: &str,
    ) -> Result<()> {
        let exact = resolution.registered_facts.iter().any(|facts| {
            matches!(
                facts.metadata.source,
                ModelFactSource::ExactModel | ModelFactSource::CallerOverride
            ) && resolution.applied_facts.contains(&facts.metadata)
                && (facts.capabilities.structured_output == Some(true)
                    || facts.profile.supports_structured_output == Some(true))
        });
        if resolution.profile.capabilities.structured_output
            && (self.controls().structured_output || exact)
        {
            return Ok(());
        }
        Err(LlmError::InvalidResponse(format!(
            "Anthropic {feature} unsupported/unverified for exact provider/model '{}'/ '{}'; configure a sourced exact model fact", self.provider_name, self.model
        )).into())
    }

    pub(super) fn convert_request(&self, request: &ChatRequest) -> Result<AnthropicRequest> {
        let controls = self.validate_request_features(request)?;
        let mut system_parts: Vec<String> = Vec::new();
        let mut messages: Vec<AnthropicMessage> = Vec::new();
        let mut pending_tools = std::collections::HashSet::new();
        // 多个 Core tool_result 可合成一条 wire User，断点必须经过同一转换映射。
        let mut source_to_wire = vec![None; request.messages.len()];

        let endpoint = crate::providers::native_message::endpoint_fingerprint(&self.base_url);
        for (source_index, msg) in request.messages.iter().enumerate() {
            let same_origin = crate::providers::native_message::same_origin(
                msg,
                LlmApiProtocol::Anthropic,
                &self.provider_name,
                &endpoint,
            );
            let reasoning = if same_origin {
                msg.reasoning_blocks.as_deref()
            } else {
                None
            };
            if msg.is_provider_response_observation_only() {
                continue;
            }
            if msg.role == Role::System {
                if let MessageContent::Parts(parts) = &msg.content
                    && parts.iter().any(|part| {
                        !matches!(
                            part,
                            ContentPart::Text { .. } | ContentPart::ResourceLink { .. }
                        )
                    })
                {
                    return Err(LlmError::InvalidResponse(
                        "Anthropic system content supports text only".into(),
                    )
                    .into());
                }
                if let Some(text) = msg.content.as_text() {
                    system_parts.push(text);
                }
                continue;
            }

            if msg.role == Role::Tool {
                let tool_use_id = msg
                    .tool_call_id
                    .clone()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        LlmError::InvalidResponse(
                            "Anthropic tool_result omitted tool_call_id".into(),
                        )
                    })?;
                if !pending_tools.remove(&tool_use_id) {
                    return Err(LlmError::InvalidResponse(
                        "Anthropic tool_result is duplicate or has no preceding tool_use".into(),
                    )
                    .into());
                }
                let result = ContentBlock::ToolResult {
                    tool_use_id,
                    content: tool_result_content(&msg.content)?,
                    is_error: msg.tool_result_is_error,
                    cache_control: None,
                };
                // 并行工具回填必须处于同一个紧随 assistant 的 user 消息，顺序沿输入保留。
                if let Some(last) = messages.last_mut()
                    && last.role == "user"
                    && let AnthropicContent::Blocks(blocks) = &mut last.content
                    && blocks
                        .iter()
                        .all(|block| matches!(block, ContentBlock::ToolResult { .. }))
                {
                    blocks.push(result);
                } else {
                    messages.push(AnthropicMessage {
                        role: "user".into(),
                        content: AnthropicContent::Blocks(vec![result]),
                    });
                }
                if let Some(target) = source_to_wire.get_mut(source_index) {
                    *target = messages.len().checked_sub(1);
                }
                continue;
            }
            if !pending_tools.is_empty() {
                return Err(LlmError::InvalidResponse(
                    "Anthropic tool results must precede the next conversation message".into(),
                )
                .into());
            }
            if !matches!(msg.role, Role::User | Role::Assistant) {
                return Err(LlmError::InvalidResponse(
                    "Anthropic messages support user/assistant roles only".into(),
                )
                .into());
            }
            if msg.role == Role::Assistant {
                if let MessageContent::Parts(parts) = &msg.content
                    && parts.iter().any(|part| {
                        !matches!(
                            part,
                            ContentPart::Text { .. } | ContentPart::ResourceLink { .. }
                        )
                    })
                {
                    return Err(LlmError::InvalidResponse(
                        "Anthropic assistant input cannot represent Image/File parts".into(),
                    )
                    .into());
                }
                for call in msg.tool_calls.as_deref().unwrap_or_default() {
                    if call.id.is_empty()
                        || call.function.name.is_empty()
                        || !pending_tools.insert(call.id.clone())
                    {
                        return Err(LlmError::InvalidResponse(
                            "Anthropic tool_use requires unique nonempty id/name".into(),
                        )
                        .into());
                    }
                }
            }

            if msg.role == Role::Assistant
                && let Some(mut blocks) = native_anthropic_history(msg)?
            {
                if !same_origin {
                    blocks.retain(|block| {
                        !matches!(
                            block,
                            ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
                        )
                    });
                    if blocks.is_empty() {
                        continue;
                    }
                }
                messages.push(AnthropicMessage {
                    role: "assistant".into(),
                    content: AnthropicContent::Blocks(blocks),
                });
                if let Some(target) = source_to_wire.get_mut(source_index) {
                    *target = messages.len().checked_sub(1);
                }
                continue;
            }

            if msg.role == Role::Assistant
                && let Some(ref tool_calls) = msg.tool_calls
            {
                let mut blocks: Vec<ContentBlock> = Vec::new();
                append_reasoning_blocks(&mut blocks, reasoning)?;
                if let Some(ref text) = msg.content.as_text()
                    && !text.is_empty()
                {
                    blocks.push(ContentBlock::Text {
                        text: text.clone(),
                        cache_control: None,
                    });
                }
                for tc in tool_calls {
                    let input = parse_tool_input(&tc.function.arguments)?;
                    blocks.push(ContentBlock::ToolUse {
                        id: tc.id.clone(),
                        name: tc.function.name.clone(),
                        input,
                    });
                }
                messages.push(AnthropicMessage {
                    role: "assistant".to_string(),
                    content: AnthropicContent::Blocks(blocks),
                });
                if let Some(target) = source_to_wire.get_mut(source_index) {
                    *target = messages.len().checked_sub(1);
                }
                continue;
            }

            let content = match &msg.content {
                MessageContent::Parts(parts) => {
                    let mut blocks: Vec<ContentBlock> = Vec::new();
                    if msg.role == Role::Assistant {
                        append_reasoning_blocks(&mut blocks, reasoning)?;
                    }
                    blocks.extend(
                        parts
                            .iter()
                            .map(part_to_content_block)
                            .collect::<Result<Vec<_>>>()?,
                    );
                    if blocks.is_empty() {
                        AnthropicContent::Text(String::new())
                    } else {
                        AnthropicContent::Blocks(blocks)
                    }
                }
                _ if msg.role == Role::Assistant && reasoning.is_some() => {
                    let mut blocks = Vec::new();
                    append_reasoning_blocks(&mut blocks, reasoning)?;
                    if let Some(text) = msg.content.as_text()
                        && !text.is_empty()
                    {
                        blocks.push(ContentBlock::Text {
                            text,
                            cache_control: None,
                        });
                    }
                    AnthropicContent::Blocks(blocks)
                }
                _ => AnthropicContent::Text(msg.content.as_text().unwrap_or_default()),
            };

            messages.push(AnthropicMessage {
                role: msg.role.as_str().to_string(),
                content,
            });
            if let Some(target) = source_to_wire.get_mut(source_index) {
                *target = messages.len().checked_sub(1);
            }
        }

        // ── Cache breakpoint strategy (delegated to AnthropicCachePlan) ──
        //
        // Build a read-only layout view from the request messages + tools, then
        // let `AnthropicCachePlan` decide which breakpoints to place. This
        // consolidates the strategy in one place and makes it unit-testable.
        //
        // When `cache_hints` is present on the request, the agent layer has
        // pre-computed the layout; we build a plan from those hints.
        // Otherwise we build the layout here and apply the default plan.

        let tools_ref: &[echo_core::llm::types::ToolDefinition] =
            request.tools.as_deref().unwrap_or(&[]);
        let layout =
            echo_core::llm::cache::PromptCacheLayout::from_messages(&request.messages, tools_ref);
        let history_start = layout.segment_ranges().history.start;
        let cache_plan = if let Some(ref hints) = request.cache_hints
            && !hints.breakpoints.is_empty()
        {
            // Agent layer provided explicit breakpoints via CacheHints.
            use echo_core::llm::cache::BreakpointTarget as BT;
            AnthropicCachePlan {
                breakpoints: hints.breakpoints.clone(),
                has_system_breakpoint: hints
                    .breakpoints
                    .iter()
                    .any(|b| matches!(b, BT::SystemLastBlock)),
                has_tool_breakpoint: hints
                    .breakpoints
                    .iter()
                    .any(|b| matches!(b, BT::ToolsLastTool)),
            }
        } else {
            // No explicit breakpoints: either no `cache_hints` at all, or the
            // main think path which sends `Some(CacheHints { breakpoints: vec![], .. })`
            // — the agent layer computes the layout for the stable-prefix hash
            // but leaves breakpoint derivation to the provider. Deriving here
            // (rather than at the agent layer) keeps the layering clean: echo-agent
            // must not depend on the Anthropic-specific `AnthropicCachePlan`.
            // WITHOUT this fallback the main path would place ZERO cache_control
            // (has_system/tool=false, history_breakpoint_count=0) and Anthropic
            // would never cache the stable prefix on the highest-volume path.
            AnthropicCachePlan::from_layout(&layout)
        };

        // Build tools with cache_control on the last tool.
        let tools: Option<Vec<AnthropicToolDef>> = request.tools.as_ref().map(|tools| {
            let count = tools.len();
            tools
                .iter()
                .enumerate()
                .map(|(i, t)| AnthropicToolDef {
                    name: t.function.name.clone(),
                    description: Some(t.function.description.clone()),
                    input_schema: t.function.parameters.clone(),
                    strict: t.function.strict,
                    cache_control: if cache_plan.has_tool_breakpoint && i == count - 1 {
                        Some(CacheControl::ephemeral())
                    } else {
                        None
                    },
                })
                .collect()
        });

        // Convert system prompt to blocks format with cache_control.
        let system = (!system_parts.is_empty()).then(|| {
            let text = system_parts.join("\n\n");
            vec![SystemBlock {
                block_type: "text".to_string(),
                text,
                cache_control: if cache_plan.has_system_breakpoint {
                    Some(CacheControl::ephemeral())
                } else {
                    None
                },
            }]
        });

        // Place cache breakpoints on conversation messages.
        if cache_plan.history_breakpoint_count() > 0 {
            let used_breakpoints = usize::from(cache_plan.has_system_breakpoint)
                + usize::from(cache_plan.has_tool_breakpoint && tools.is_some());
            let remaining_breakpoints = 4usize.saturating_sub(used_breakpoints);

            if remaining_breakpoints > 0 {
                if cache_plan.breakpoints.is_empty() {
                    // Default fallback (no explicit history indices).
                    apply_conversation_cache_breakpoints(&mut messages, remaining_breakpoints);
                } else {
                    // Map BreakpointTarget to concrete message indices and apply.
                    let mut msg_indices: Vec<usize> = cache_plan
                        .breakpoints
                        .iter()
                        .filter_map(|bp| match bp {
                            echo_core::llm::cache::BreakpointTarget::HistoryIndex(i) => {
                                history_start
                                    .checked_add(*i)
                                    .and_then(|source| source_to_wire.get(source))
                                    .copied()
                                    .flatten()
                            }
                            echo_core::llm::cache::BreakpointTarget::HistoryLastStable => {
                                messages.iter().rposition(|msg| !msg.is_runtime_context())
                            }
                            _ => None,
                        })
                        .collect();
                    msg_indices.sort_unstable();
                    msg_indices.dedup();
                    for &idx in msg_indices.iter().take(remaining_breakpoints) {
                        if let Some(msg) = messages.get_mut(idx) {
                            msg.add_cache_control_ephemeral();
                        }
                    }
                }
            }
        }

        // thinking、format、effort 一次校验，同源用于流式和非流式请求。
        let max_tokens = request.max_tokens.unwrap_or(4096);
        let body = AnthropicRequest {
            model: self.model.clone(),
            max_tokens,
            system,
            messages,
            temperature: request.temperature,
            tools,
            stream: None,
            thinking: controls.thinking,
            output_config: controls.output_config,
            tool_choice: controls.tool_choice,
            metadata: request.user_id.as_ref().map(|uid| AnthropicMetadata {
                user_id: uid.clone(),
            }),
        };
        if tracing::enabled!(tracing::Level::DEBUG)
            && let Ok(value) = serde_json::to_value(&body)
        {
            echo_core::llm::cache::wire::log_wire_prompt(&value, "anthropic");
        }
        Ok(body)
    }
}

/// 显式请求不可被 clamp/drop 成另一个承诺；native budget 至少 1024 且小于输出上限。
pub(super) fn build_anthropic_thinking(
    model: &str,
    thinking_protocol: ThinkingProtocol,
    thinking: &Option<echo_core::llm::ThinkingConfig>,
    max_tokens: u32,
) -> Result<(Option<AnthropicThinking>, Option<String>)> {
    use echo_core::llm::{ThinkingConfig as C, ThinkingLevel as L, ThinkingProtocol as T};
    let Some(cfg) = thinking.as_ref() else {
        return Ok((None, None));
    };
    let invalid = |reason: &str| {
        LlmError::InvalidResponse(format!(
            "Anthropic thinking unsupported for model '{model}': {reason}"
        ))
    };
    let disabled = matches!(cfg, C::Disabled | C::Level(L::None | L::Minimal));
    match thinking_protocol {
        T::DeepseekReasoningEffort => {
            if matches!(cfg, C::BudgetTokens(_)) {
                return Err(invalid("an exact thinking budget is not supported").into());
            }
            let level = cfg.deepseek_effort();
            let enabled = level != "none";
            Ok((Some(AnthropicThinking {
                block_type: if enabled { "enabled" } else { "disabled" },
                budget_tokens: None,
            }), enabled.then(|| level.into())))
        }
        T::AnthropicThinkingBudget => {
            if disabled {
                return Ok((Some(AnthropicThinking { block_type: "disabled", budget_tokens: None }), None));
            }
            let budget = match cfg {
                C::BudgetTokens(tokens) => *tokens,
                _ => cfg.to_anthropic_budget(max_tokens).ok_or_else(|| invalid("cannot resolve budget"))?,
            };
            if budget < 1024 || budget >= max_tokens {
                return Err(invalid("budget_tokens must be >=1024 and strictly less than max_tokens").into());
            }
            Ok((Some(AnthropicThinking { block_type: "enabled", budget_tokens: Some(budget) }), None))
        }
        T::AnthropicEffort => {
            if matches!(cfg, C::BudgetTokens(_)) {
                return Err(invalid("an exact token budget is not representable by adaptive effort").into());
            }
            if disabled {
                return Ok((Some(AnthropicThinking { block_type: "disabled", budget_tokens: None }), None));
            }
            Ok((Some(AnthropicThinking { block_type: "adaptive", budget_tokens: None }), cfg.to_anthropic_effort().map(str::to_string)))
        }
        T::AnthropicAdaptive => Err(invalid("explicit controls on adaptive-only models need exact primary evidence; no setting was silently dropped").into()),
        _ => Err(invalid("resolved model has no Anthropic thinking dialect").into()),
    }
}

pub(super) fn append_reasoning_blocks(
    target: &mut Vec<ContentBlock>,
    reasoning_blocks: Option<&[ReasoningBlock]>,
) -> Result<()> {
    for block in reasoning_blocks.unwrap_or_default() {
        let content = match block {
            ReasoningBlock::Signed {
                thinking,
                signature,
            } => {
                if signature.is_empty() {
                    return Err(LlmError::InvalidResponse(
                        "Anthropic replay thinking signature is empty".into(),
                    )
                    .into());
                }
                ContentBlock::Thinking {
                    thinking: thinking.clone(),
                    signature: Some(signature.clone()),
                }
            }
            ReasoningBlock::Redacted { data } => {
                ContentBlock::RedactedThinking { data: data.clone() }
            }
            // Opaque state belongs to another protocol and must not cross the
            // Anthropic protocol boundary when a conversation switches models.
            ReasoningBlock::Opaque { .. } => continue,
        };
        target.push(content);
    }
    Ok(())
}

pub(super) fn apply_conversation_cache_breakpoints(
    messages: &mut [AnthropicMessage],
    remaining_breakpoints: usize,
) {
    if remaining_breakpoints == 0 || messages.is_empty() {
        return;
    }

    let stable_end = messages
        .iter()
        .rposition(|message| !message.is_runtime_context())
        .map(|index| index + 1)
        .unwrap_or(0);
    if stable_end == 0 {
        return;
    }

    let mut indexes = Vec::new();
    if remaining_breakpoints >= 2 && stable_end >= 4 {
        indexes.push((stable_end - 1) * 3 / 4);
    }
    indexes.push(stable_end - 1);
    indexes.sort_unstable();
    indexes.dedup();

    for index in indexes.into_iter().take(remaining_breakpoints) {
        if let Some(message) = messages.get_mut(index) {
            message.add_cache_control_ephemeral();
        }
    }
}

pub(super) fn is_runtime_context_text(text: &str) -> bool {
    // 仅合法 v2 Tail 信封属于追加式动态尾段；不能按裸 runtime_context 正文猜测。
    // 与共享框架判据一致，缓存断点停在动态尾段之前。
    echo_core::compression::is_dynamic_context_text(text)
}

pub(super) fn data_url_to_image_source(url: &str) -> ImageSource {
    if let Some(rest) = url.strip_prefix("data:")
        && let Some((media_type, b64_data)) = rest.split_once(';')
        && let Some(data) = b64_data.strip_prefix("base64,")
    {
        return ImageSource::Base64 {
            media_type: media_type.to_string(),
            data: data.to_string(),
        };
    }
    ImageSource::Url_ {
        url: url.to_string(),
    }
}

/// 工具内容使用 native string/blocks union；不能经 as_text 吞掉 Image/File。
pub(super) fn tool_result_content(content: &MessageContent) -> Result<AnthropicToolResultContent> {
    Ok(match content {
        MessageContent::Text(text) => AnthropicToolResultContent::Text(text.clone()),
        MessageContent::Empty => AnthropicToolResultContent::Text(String::new()),
        MessageContent::Parts(parts) => AnthropicToolResultContent::Blocks(
            parts
                .iter()
                .map(part_to_content_block)
                .collect::<Result<Vec<_>>>()?,
        ),
    })
}

pub(super) fn part_to_content_block(part: &ContentPart) -> Result<ContentBlock> {
    Ok(match part {
        ContentPart::Text { text } => ContentBlock::Text {
            text: text.clone(),
            cache_control: None,
        },
        ContentPart::ImageUrl { image_url } => ContentBlock::Image {
            source: checked_image_source(&image_url.url)?,
            cache_control: None,
        },
        ContentPart::ResourceLink { resource } => ContentBlock::Text {
            text: resource.model_text(),
            cache_control: None,
        },
        ContentPart::File { name, content } => file_to_content_block(name, content)?,
    })
}

pub(super) fn checked_image_source(url: &str) -> Result<ImageSource> {
    let source = data_url_to_image_source(url);
    let invalid = || {
        LlmError::InvalidResponse(
            "Anthropic image source must be a supported base64 image or an HTTP(S) URL".into(),
        )
    };
    match &source {
        ImageSource::Base64 { media_type, data } => {
            if !matches!(
                media_type.as_str(),
                "image/jpeg" | "image/png" | "image/gif" | "image/webp"
            ) || data.is_empty()
                || base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data).is_err()
            {
                return Err(invalid().into());
            }
        }
        ImageSource::Url_ { url } => {
            if !reqwest::Url::parse(url).ok().is_some_and(|parsed| {
                matches!(parsed.scheme(), "https" | "http") && parsed.host_str().is_some()
            }) {
                return Err(invalid().into());
            }
        }
    }
    Ok(source)
}

/// PDF 保留 base64；文本保留完整 UTF-8 原文；其它二进制显式拒绝，不能伪名称占位。
pub(super) fn file_to_content_block(name: &str, content_base64: &str) -> Result<ContentBlock> {
    let invalid = |reason: &str| {
        LlmError::InvalidResponse(format!(
            "Anthropic file representation unsupported: {reason}"
        ))
    };
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, content_base64)
        .map_err(|_| invalid("invalid base64"))?;
    let ext = name
        .rsplit('.')
        .next()
        .map(|value| value.to_ascii_lowercase());
    match ext.as_deref() {
        Some("pdf") => Ok(ContentBlock::Document {
            source: ImageSource::Base64 {
                media_type: "application/pdf".into(),
                data: content_base64.into(),
            },
            cache_control: None,
        }),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp") => {
            let mime = match ext.as_deref() {
                Some("jpg" | "jpeg") => "image/jpeg",
                Some("gif") => "image/gif",
                Some("webp") => "image/webp",
                _ => "image/png",
            };
            Ok(ContentBlock::Image {
                source: checked_image_source(&format!("data:{mime};base64,{content_base64}"))?,
                cache_control: None,
            })
        }
        Some(
            "txt" | "md" | "markdown" | "json" | "xml" | "yaml" | "yml" | "csv" | "tsv" | "rs"
            | "py" | "js" | "ts" | "tsx" | "jsx" | "go" | "java" | "c" | "cpp" | "h" | "sh"
            | "toml" | "ini" | "log" | "sql",
        ) => {
            let text = String::from_utf8(bytes).map_err(|_| invalid("text file is not UTF-8"))?;
            Ok(ContentBlock::Text {
                text: format!("\n[Attachment: {name}]\n```\n{text}\n```"),
                cache_control: None,
            })
        }
        _ => Err(invalid(
            "binary MIME is not representable by the current native content contract",
        )
        .into()),
    }
}

pub(super) fn parse_tool_input(arguments: &str) -> Result<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(arguments)
        .map_err(|_| LlmError::InvalidResponse("Anthropic tool input is not valid JSON".into()))?;
    if !value.is_object() {
        return Err(
            LlmError::InvalidResponse("Anthropic tool input must be an object".into()).into(),
        );
    }
    Ok(value)
}

/// Native provider source alone orders replay. Runtime-approved presentation
/// blocks are a separate projection and are never serialized to vendor wire.
pub(super) fn native_anthropic_history(message: &Message) -> Result<Option<Vec<ContentBlock>>> {
    let native = message.assistant_blocks.as_deref().unwrap_or_default();
    let tools = message.tool_calls.as_deref().unwrap_or_default();
    let observation = message
        .provider_response
        .as_ref()
        .filter(|metadata| metadata.protocol == LlmApiProtocol::Anthropic);
    // D2未知原生身份只供检查；不能因缺Source而退回普通历史路径。
    if observation.is_some_and(|metadata| metadata.request_id.as_deref().is_none_or(str::is_empty))
    {
        return Err(LlmError::InvalidResponse(
            "Anthropic native replay omitted observed request id".into(),
        )
        .into());
    }
    let has_native = native.iter().any(|block| {
        block
            .provider_source
            .as_ref()
            .is_some_and(|source| source.protocol == LlmApiProtocol::Anthropic)
    }) || tools.iter().any(|tool| {
        tool.provider_source
            .as_ref()
            .is_some_and(|source| source.protocol == LlmApiProtocol::Anthropic)
    });
    if !has_native {
        return Ok(None);
    }
    let invalid =
        |reason: &str| LlmError::InvalidResponse(format!("Anthropic native replay {reason}"));
    // 先沿既有canonical身份收齐前缀，再用原生Source决定可重放组与顺序。
    // None本身不授权wire；只有同组后继真实Source可补全，不能借其它组/协议的Source。
    let mut canonical: Vec<AssistantMessageBlock> = Vec::new();
    for block in native {
        if let Some(saved) = canonical
            .iter_mut()
            .find(|saved| saved.request_id == block.request_id && saved.block_id == block.block_id)
        {
            match (&saved.provider_source, &block.provider_source) {
                (None, Some(_)) => saved.provider_source = block.provider_source.clone(),
                (Some(before), Some(after)) if before == after => {}
                (None, None) => {}
                _ => return Err(invalid("source changed or was removed").into()),
            }
            if let Some(after) = block.provider.as_ref() {
                if saved
                    .provider
                    .as_ref()
                    .is_some_and(|before| before != after)
                {
                    return Err(invalid("canonical provider changed").into());
                }
                // provider也是单调观察；缺字段不能擦除已知身份或跳过中间foreign段。
                saved.provider = Some(after.clone());
            }
            saved.delta.push_str(&block.delta);
            saved.complete |= block.complete;
            if block.phase != AssistantPhase::Unknown {
                saved.phase = block.phase;
            }
            if block.reasoning.is_some() {
                saved.reasoning = block.reasoning.clone();
            }
        } else {
            canonical.push(block.clone());
        }
    }
    let mut merged: std::collections::BTreeMap<u32, AssistantMessageBlock> =
        std::collections::BTreeMap::new();
    let mut owner = None::<String>;
    for block in canonical.into_iter().filter(|block| {
        block
            .provider_source
            .as_ref()
            .is_some_and(|source| source.protocol == LlmApiProtocol::Anthropic)
    }) {
        let source = block
            .provider_source
            .as_ref()
            .ok_or_else(|| invalid("source omitted"))?;
        if source.request_id.is_empty()
            || observation.is_some_and(|metadata| {
                metadata.request_id.as_deref() != Some(source.request_id.as_str())
            })
        {
            return Err(invalid("source request id is empty or differs from observation").into());
        }
        if observation.is_some_and(|metadata| {
            block
                .provider
                .as_ref()
                .is_some_and(|owner| owner != &metadata.provider)
        }) {
            return Err(invalid("canonical provider differs from observation").into());
        }
        if owner
            .as_ref()
            .is_some_and(|owner| owner != &source.request_id)
        {
            return Err(invalid("mixed request owners").into());
        }
        owner.get_or_insert_with(|| source.request_id.clone());
        if merged.insert(source.output_index, block).is_some() {
            return Err(invalid("duplicate native position across canonical groups").into());
        }
    }
    let mut ordered = std::collections::BTreeMap::new();
    for (index, block) in merged {
        let value = match block.reasoning {
            Some(ReasoningBlock::Signed {
                thinking,
                signature,
            }) => {
                if signature.is_empty() {
                    return Err(invalid("thinking signature is empty").into());
                }
                ContentBlock::Thinking {
                    thinking,
                    signature: Some(signature),
                }
            }
            Some(ReasoningBlock::Redacted { data }) => ContentBlock::RedactedThinking { data },
            Some(ReasoningBlock::Opaque { .. }) => {
                return Err(invalid("foreign reasoning payload").into());
            }
            None if block.phase != AssistantPhase::Reasoning => ContentBlock::Text {
                text: block.delta,
                cache_control: None,
            },
            None => return Err(invalid("thinking signature missing").into()),
        };
        ordered.insert(index, value);
    }
    for tool in tools {
        let source = tool
            .provider_source
            .as_ref()
            .filter(|source| source.protocol == LlmApiProtocol::Anthropic)
            .ok_or_else(|| invalid("tool source missing"))?;
        if source.request_id.is_empty()
            || observation.is_some_and(|metadata| {
                metadata.request_id.as_deref() != Some(source.request_id.as_str())
            })
        {
            return Err(invalid("tool request id is empty or differs from observation").into());
        }
        if owner
            .as_ref()
            .is_some_and(|owner| owner != &source.request_id)
        {
            return Err(invalid("tool request owner changed").into());
        }
        owner.get_or_insert_with(|| source.request_id.clone());
        let input = serde_json::from_str(&tool.function.arguments)
            .map_err(|error| invalid(&format!("tool arguments invalid: {error}")))?;
        if ordered
            .insert(
                source.output_index,
                ContentBlock::ToolUse {
                    id: tool.id.clone(),
                    name: tool.function.name.clone(),
                    input,
                },
            )
            .is_some()
        {
            return Err(invalid("duplicate native position").into());
        }
    }
    Ok(Some(ordered.into_values().collect()))
}
