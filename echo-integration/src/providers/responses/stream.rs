use super::*;

#[path = "partial.rs"]
mod partial;

pub(super) fn adapt_responses_stream<S>(
    raw_stream: S,
    provider: String,
    mut diagnostics: Option<ResponsesDiagnostics>,
) -> BoxStream<'static, Result<ChatChunk>>
where
    S: futures::Stream<Item = Result<JsonSseEvent>> + Send + 'static,
{
    let stream = async_stream::try_stream! {
        let mut adapter = ResponsesStreamAdapter::new(provider);
        futures::pin_mut!(raw_stream);
        while let Some(event) = raw_stream.next().await {
            let event = match event {
                Ok(event) => event,
                Err(error) => {
                    if let Some(diagnostics) = &mut diagnostics {
                        diagnostics.finish("transport_error", true);
                    }
                    Err(error)?;
                    return;
                }
            };
            match event {
                JsonSseEvent::Done => {
                    let result = adapter.validate_transport_end("SSE [DONE]");
                    if let Some(diagnostics) = &mut diagnostics {
                        diagnostics.finish("transport_done", result.is_err());
                    }
                    result?;
                    return;
                }
                JsonSseEvent::Data(value) => {
                    if let Some(diagnostics) = &mut diagnostics {
                        diagnostics.event(&value, &adapter.raw_phases, &adapter.pending_phases);
                    }
                    let mapped = match adapter.map_event(value) {
                        Ok(chunk) => chunk,
                        Err(error) => {
                            if let Some(diagnostics) = &mut diagnostics {
                                diagnostics.finish("adapter_error", true);
                            }
                            Err(error)?;
                            return;
                        }
                    };
                    if let Some(chunk) = mapped {
                        yield chunk;
                    }
                }
            }
        }
        let result = adapter.validate_transport_end("SSE EOF");
        if let Some(diagnostics) = &mut diagnostics {
            diagnostics.finish("transport_eof", result.is_err());
        }
        result?;
    };
    Box::pin(stream)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StreamTextKind {
    Output,
    Refusal,
    Reasoning,
    ReasoningSummary,
}

impl StreamTextKind {
    fn index_field(self) -> &'static str {
        match self {
            Self::ReasoningSummary => "summary_index",
            Self::Output | Self::Refusal | Self::Reasoning => "content_index",
        }
    }

    fn is_reasoning(self) -> bool {
        matches!(self, Self::Reasoning | Self::ReasoningSummary)
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct StreamTextKey {
    kind: StreamTextKind,
    output_index: u32,
    content_index: u32,
    item_id: String,
}

#[derive(Debug)]
struct StreamFunctionCall {
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
}

type NativeTextCoordinate = (String, u32, Option<u32>, String);
type EmittedText = (String, Option<NativeTextCoordinate>);

#[derive(Default)]
pub(super) struct ResponsesStreamAdapter {
    provider: String,
    partial: Message,
    function_calls: HashMap<u32, StreamFunctionCall>,
    text: HashMap<StreamTextKey, String>,
    completed: bool,
    request_id: String,
    phases: HashMap<String, AssistantPhase>,
    raw_phases: HashMap<String, String>,
    pending_phases: HashMap<String, String>,
    // 同一既有block map保文本和原始坐标；坐标不含伪native request ID，不新建记录权威。
    emitted_text: HashMap<String, EmittedText>,
    closed_blocks: HashSet<String>,
    metadata_completed: HashSet<String>,
    sequence: u64,
    // 内容块事件只给出父item坐标，不声明父item类型；缺失类型保持未知。
    observed_items: HashMap<u32, (String, Option<String>)>,
    closed_arguments: HashSet<u32>,
}

impl ResponsesStreamAdapter {
    #[cfg(test)]
    pub(super) fn observed_item(&self, index: u32) -> Option<&(String, Option<String>)> {
        self.observed_items.get(&index)
    }

    #[cfg(test)]
    pub(super) fn completed(&self) -> bool {
        self.completed
    }
    #[cfg(test)]
    pub(super) fn observation(&self) -> Option<&ProviderResponseMetadata> {
        self.partial.provider_response.as_ref()
    }

    pub(super) fn new(provider: String) -> Self {
        Self {
            provider,
            ..Default::default()
        }
    }

    pub(super) fn map_event(&mut self, event: Value) -> Result<Option<ChatChunk>> {
        let event_type = required_non_empty_string(&event, "type", "Responses stream event")?;
        // 有效原ProviderError、坏JSON/字段、实际传输失败保持首因，不改成D2。
        if event_type == "error"
            || matches!(
                event_type,
                "response.failed" | "response.incomplete" | "response.cancelled"
            ) && event
                .get("response")
                .and_then(|raw| raw.get("error"))
                .is_some_and(|error| !error.is_null())
        {
            return self.map_native_event(event);
        }
        if self.completed {
            return self.map_native_event(event);
        }
        let native_was_unknown = self.native_request_id().is_none();
        let observed = if let Some(raw) = event.get("response") {
            self.observe_response(raw)?;
            true
        } else {
            false
        };
        if matches!(
            event_type,
            "response.incomplete" | "response.failed" | "response.cancelled"
        ) || event_type == "response.completed"
            && event
                .get("response")
                .and_then(|response| response.get("status"))
                .is_none_or(|status| status.as_str() != Some("completed"))
        {
            let raw = required_object(&event, "response", "Responses incomplete event")?;
            let partial = self.partial_from_response(raw)?;
            return Err(LlmError::IncompleteResponse {
                partial: Box::new(partial),
            }
            .into());
        }
        let block_sequence_start = self.sequence;
        let mut chunk = match self.map_native_event(event) {
            Err(echo_core::error::ReactError::Llm(error)) => match *error {
                LlmError::IncompleteResponse { mut partial } => {
                    partial.provider_response = self.partial.provider_response.clone();
                    return Err(LlmError::IncompleteResponse { partial }.into());
                }
                error => return Err(error.into()),
            },
            result => result?,
        };
        if observed && chunk.is_none() {
            chunk = Some(ChatChunk {
                delta: DeltaMessage::default(),
                finish_reason: None,
                usage: None,
            });
        }
        if let Some(chunk) = &mut chunk {
            if native_was_unknown && self.native_request_id().is_some() {
                self.bind_late_sources(chunk)?;
            }
            // 本chunk尚未公开，可按依赖重排后统一续接原全局sequence；既发观察身份不改。
            self.sequence = block_sequence_start;
            for block in chunk.delta.assistant_blocks.iter_mut().flatten() {
                block.sequence = self.sequence;
                self.sequence = self.sequence.saturating_add(1);
            }
            chunk.delta.provider_response = self.partial.provider_response.clone();
            self.partial.role = Role::Assistant;
            if let Some(text) = &chunk.delta.content {
                let mut content = self.partial.content.as_text().unwrap_or_default();
                content.push_str(text);
                self.partial.content = MessageContent::Text(content);
            }
            if let Some(text) = &chunk.delta.reasoning_content {
                self.partial
                    .reasoning_content
                    .get_or_insert_with(String::new)
                    .push_str(text);
            }
            if let Some(blocks) = &chunk.delta.assistant_blocks {
                self.partial
                    .assistant_blocks
                    .get_or_insert_with(Vec::new)
                    .extend(blocks.iter().cloned());
            }
            for block in chunk.delta.reasoning_blocks.iter().flatten() {
                let blocks = self.partial.reasoning_blocks.get_or_insert_with(Vec::new);
                if !blocks.contains(block) {
                    blocks.push(block.clone());
                }
            }
        }
        Ok(chunk)
    }

    /// 失败full response可以晚到或省略先前已给的reasoning原件；只合并同item真实已观察字段。
    pub(super) fn native_request_id(&self) -> Option<&str> {
        self.partial
            .provider_response
            .as_ref()
            .and_then(|record| record.request_id.as_deref())
    }

    fn confirmed_raw_phase(&self, item_id: &str) -> Option<&str> {
        self.raw_phases.get(item_id).map(String::as_str)
    }

    fn block_source(
        &mut self,
        block_id: &str,
        item_id: &str,
        index: u32,
        part: Option<u32>,
        kind: &str,
    ) -> Option<echo_core::llm::types::ProviderOutputSource> {
        self.emitted_text.entry(block_id.to_string()).or_default().1 =
            Some((item_id.to_string(), index, part, kind.to_string()));
        self.native_request_id().map(|native| {
            output_source(
                LlmApiProtocol::Responses,
                native,
                item_id,
                index,
                part,
                kind,
                self.confirmed_raw_phase(item_id),
            )
        })
    }

    /// 晚ID只修正既有来源，不重发正文/参数或修改已发canonical request/block身份。
    fn bind_late_sources(&mut self, chunk: &mut ChatChunk) -> Result<()> {
        let native = self
            .native_request_id()
            .ok_or_else(|| invalid_response("late source binding omitted native ID"))?
            .to_string();
        let mut updates = std::collections::BTreeMap::new();
        for block in self.partial.assistant_blocks.iter_mut().flatten() {
            if block.provider_source.is_some() {
                continue;
            }
            let (item, index, part, kind) = self
                .emitted_text
                .get(&block.block_id)
                .and_then(|entry| entry.1.as_ref())
                .ok_or_else(|| {
                    invalid_response("late source binding lost original block coordinates")
                })?;
            let source = output_source(
                LlmApiProtocol::Responses,
                &native,
                item,
                *index,
                *part,
                kind,
                self.raw_phases.get(item).map(String::as_str),
            );
            block.provider_source = Some(source.clone());
            let mut update = block.clone();
            update.provider_source = Some(source);
            update.delta.clear();
            update.reasoning = None;
            update.complete = false;
            updates.insert((block.request_id.clone(), block.block_id.clone()), update);
        }
        let mut prefix_updates = Vec::new();
        for (_, update) in updates {
            if chunk.delta.assistant_blocks.as_ref().is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    block.request_id == update.request_id
                        && block.block_id == update.block_id
                        && block.provider_source.is_some()
                })
            }) {
                continue;
            }
            prefix_updates.push(update);
        }
        if !prefix_updates.is_empty() {
            let blocks = chunk.delta.assistant_blocks.get_or_insert_with(Vec::new);
            // 已呈现child先迁到真实native坐标，依赖该prefix的Opaque parent随后才可投影。
            prefix_updates.append(blocks);
            *blocks = prefix_updates;
        }
        let mut indexes = self.function_calls.keys().copied().collect::<Vec<_>>();
        indexes.sort_unstable();
        for index in indexes {
            let call = self
                .function_calls
                .get(&index)
                .ok_or_else(|| invalid_response("late source tool disappeared"))?;
            let calls = chunk.delta.tool_calls.get_or_insert_with(Vec::new);
            if calls.iter().any(|call| call.index == index) {
                continue;
            }
            calls.push(DeltaToolCall {
                provider_source: Some(output_source(
                    LlmApiProtocol::Responses,
                    &native,
                    &call.item_id,
                    index,
                    None,
                    "function_call",
                    None,
                )),
                index,
                id: None,
                call_type: None,
                function: None,
            });
        }
        Ok(())
    }

    fn observe_response(&mut self, raw: &Value) -> Result<()> {
        let provider = if self.provider.is_empty() {
            "openai_responses"
        } else {
            &self.provider
        };
        if !["id", "model", "status", "incomplete_details", "usage"]
            .iter()
            .any(|field| raw.get(field).is_some())
        {
            return Err(invalid_response(
                "Responses observation contained no native fields",
            ));
        }
        let patch = response_metadata(raw, provider)?;
        if let Some(previous) = &self.partial.provider_response {
            if previous
                .request_id
                .as_ref()
                .zip(patch.request_id.as_ref())
                .is_some_and(|(a, b)| a != b)
            {
                return Err(invalid_response(
                    "Responses observation changed native request id",
                ));
            }
            let mut snapshot = serde_json::to_value(previous)?;
            let incoming = serde_json::to_value(patch)?;
            let target = snapshot
                .as_object_mut()
                .ok_or_else(|| invalid_response("observation snapshot missing"))?;
            for (key, value) in incoming
                .as_object()
                .ok_or_else(|| invalid_response("observation patch missing"))?
            {
                if key != "request_id" || !value.is_null() {
                    target.insert(key.clone(), value.clone());
                }
            }
            self.partial.provider_response = Some(serde_json::from_value(snapshot)?);
        } else {
            self.partial.provider_response = Some(patch);
        }
        self.partial.role = Role::Assistant;
        Ok(())
    }

    pub(super) fn map_native_event(&mut self, event: Value) -> Result<Option<ChatChunk>> {
        let event_type =
            required_non_empty_string(&event, "type", "Responses stream event")?.to_string();
        if event_type.ends_with(".delta")
            && event_type != "response.function_call_arguments.delta"
            && let (Some(id), Some(index)) = (
                event.get("item_id").and_then(Value::as_str),
                event
                    .get(if event_type.contains("summary") {
                        "summary_index"
                    } else {
                        "content_index"
                    })
                    .and_then(Value::as_u64),
            )
        {
            let part = if event_type.contains("summary") {
                "summary"
            } else {
                "content"
            };
            if self.closed_blocks.contains(&format!("{id}:{part}:{index}")) {
                return Err(invalid_response(
                    "Responses emitted delta after block completion",
                ));
            }
        }
        if event_type.starts_with("response.function_call_arguments.") {
            let index = required_u32(&event, "output_index", "Responses tool arguments")?;
            if event_type.ends_with(".delta") && self.closed_arguments.contains(&index) {
                return Err(invalid_response(
                    "Responses emitted arguments after arguments.done",
                ));
            }
            if event_type.ends_with(".done") {
                self.closed_arguments.insert(index);
            }
        }
        if let Some(index) = event
            .get("output_index")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
        {
            let (id, kind) = if matches!(
                event_type.as_str(),
                "response.content_part.added" | "response.content_part.done"
            ) {
                // 该事件的part是内容块，不是message父项；不能把reasoning父项
                // 改猜成message。ID仍立即登记，等待output_item或明确delta绑定类型。
                (event.get("item_id").and_then(Value::as_str), None)
            } else if let Some(item) = event.get("item") {
                (
                    item.get("id").and_then(Value::as_str),
                    item.get("type").and_then(Value::as_str),
                )
            } else {
                (
                    event.get("item_id").and_then(Value::as_str),
                    Some(if event_type.contains("function_call") {
                        "function_call"
                    } else if event_type.contains("reasoning") {
                        "reasoning"
                    } else {
                        "message"
                    }),
                )
            };
            if let Some(id) = id {
                if let Some(previous) = self.observed_items.get(&index)
                    && (previous.0 != id
                        || previous
                            .1
                            .as_deref()
                            .zip(kind)
                            .is_some_and(|(before, after)| before != after))
                {
                    // 只记录事件类别与身份变化类型，不输出正文、arguments或完整响应；
                    // 保留原拒绝条件，便于区分上游ID漂移和条目类型不一致。
                    return Err(invalid_response(format!(
                        "Responses output item identity changed (event={}, output_index={index}, id_changed={}, previous_type={}, current_type={})",
                        event_type.chars().take(96).collect::<String>(),
                        previous.0 != id,
                        previous
                            .1
                            .as_deref()
                            .unwrap_or("unknown")
                            .chars()
                            .take(64)
                            .collect::<String>(),
                        kind.unwrap_or("unknown")
                            .chars()
                            .take(64)
                            .collect::<String>(),
                    )));
                }
                if self
                    .observed_items
                    .iter()
                    .any(|(other, item)| *other != index && item.0 == id)
                {
                    return Err(invalid_response(
                        "Responses reused item id at different output index",
                    ));
                }
                let resolved_kind = kind.map(ToString::to_string).or_else(|| {
                    self.observed_items
                        .get(&index)
                        .and_then(|previous| previous.1.clone())
                });
                self.observed_items
                    .insert(index, (id.to_string(), resolved_kind));
            }
        }
        if self.request_id.is_empty() {
            self.request_id = event
                .get("response")
                .and_then(|response| response.get("id"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    crate::providers::native_message::fallback_request_id("responses")
                });
        }
        let mut discovered_phase = false;
        if let Some(item) = event.get("item")
            && item.get("type").and_then(Value::as_str) == Some("message")
            && let Some(id) = item.get("id").and_then(Value::as_str)
        {
            // 空的进行中条目没有正文，阶段到 item.done 或完整响应再确认。
            // 即使正文已单独关闭，仍需发送一次仅包含阶段的补全。
            let opening = event_type == "response.output_item.added"
                && item.get("status").and_then(Value::as_str) == Some("in_progress")
                && item
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
                && !self.raw_phases.contains_key(id);
            if let Some(raw_phase) = item.get("phase").and_then(Value::as_str) {
                if opening {
                    if self
                        .pending_phases
                        .get(id)
                        .is_some_and(|previous| previous != raw_phase)
                    {
                        return Err(invalid_response(
                            "Responses provisional phase changed before completion",
                        ));
                    }
                    self.pending_phases
                        .insert(id.to_owned(), raw_phase.to_owned());
                    return self.map_payload(event);
                }
                if self.raw_phases.get(id).is_some_and(|old| old != raw_phase) {
                    return Err(invalid_response("Responses raw phase changed"));
                }
                discovered_phase = !self.raw_phases.contains_key(id);
                self.pending_phases.remove(id);
                self.raw_phases.insert(id.to_owned(), raw_phase.to_owned());
            }
            let phase = assistant_phase(item.get("phase"));
            if let Some(previous) = self.phases.get(id)
                && *previous != AssistantPhase::Unknown
                && phase != AssistantPhase::Unknown
                && *previous != phase
            {
                return Err(invalid_response("Responses known message phase changed"));
            }
            if phase != AssistantPhase::Unknown || !self.phases.contains_key(id) {
                self.phases.insert(id.to_string(), phase);
            }
        }
        if event_type == "response.completed" {
            let response = required_object(&event, "response", "Responses completed event")?;
            let output = required_array(response, "output", "Responses response")?;
            for (index, (id, kind)) in &self.observed_items {
                let item = usize::try_from(*index)
                    .ok()
                    .and_then(|index| output.get(index))
                    .ok_or_else(|| {
                        invalid_response("Responses completed output omitted observed item")
                    })?;
                if item.get("id").and_then(Value::as_str) != Some(id.as_str())
                    || kind
                        .as_deref()
                        .is_some_and(|kind| item.get("type").and_then(Value::as_str) != Some(kind))
                {
                    return Err(invalid_response(
                        "Responses completed output changed observed item",
                    ));
                }
                if self.raw_phases.get(id).is_some_and(|phase| {
                    item.get("phase").and_then(Value::as_str) != Some(phase.as_str())
                }) {
                    return Err(invalid_response("Responses completed output changed phase"));
                }
                if let Some(previous) = self.phases.get(id) {
                    let current = assistant_phase(item.get("phase"));
                    if *previous != AssistantPhase::Unknown && current != *previous {
                        return Err(invalid_response("Responses completed output changed phase"));
                    }
                }
            }
            // Validate the same full response as the non-streaming adapter.
            let full = response_to_chat_for_provider(
                response.clone(),
                if self.provider.is_empty() {
                    "openai_responses"
                } else {
                    &self.provider
                },
            )?;
            let mut terminal = self
                .map_payload(event.clone())?
                .ok_or_else(|| invalid_response("terminal chunk was omitted"))?;
            let mut native = Vec::new();
            for block in native_assistant_blocks(response, &self.request_id)? {
                if self.metadata_completed.contains(&block.block_id) {
                    let previous = self
                        .emitted_text
                        .get(&block.block_id)
                        .map(|entry| entry.0.as_str())
                        .unwrap_or_default();
                    if previous != block.delta {
                        return Err(invalid_response(
                            "Responses completed output disagreed with closed block",
                        ));
                    }
                    continue;
                }
                let accumulated = &mut self
                    .emitted_text
                    .entry(block.block_id.clone())
                    .or_default()
                    .0;
                let suffix = reconcile_terminal_text(accumulated, &block.delta, "canonical block")?
                    .unwrap_or_default();
                let mut completed = block;
                completed.delta = suffix;
                completed.sequence = self.sequence;
                self.sequence = self.sequence.saturating_add(1);
                self.closed_blocks.insert(completed.block_id.clone());
                self.metadata_completed.insert(completed.block_id.clone());
                if !completed.delta.is_empty() {
                    let text = if completed.phase == AssistantPhase::Reasoning {
                        &mut terminal.delta.reasoning_content
                    } else {
                        &mut terminal.delta.content
                    };
                    text.get_or_insert_with(String::new)
                        .push_str(&completed.delta);
                }
                if let Some(reasoning) = completed.reasoning.clone() {
                    terminal
                        .delta
                        .reasoning_blocks
                        .get_or_insert_with(Vec::new)
                        .push(reasoning);
                }
                native.push(completed);
            }
            for (index, item) in required_array(response, "output", "Responses response")?
                .iter()
                .enumerate()
            {
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let index = u32::try_from(index)
                        .map_err(|_| invalid_response("Responses output index exceeds u32"))?;
                    if let Some(chunk) = self.function_call_item_done(
                        index,
                        required_non_empty_string(item, "id", "Responses tool item")?,
                        item,
                    )? {
                        terminal
                            .delta
                            .tool_calls
                            .get_or_insert_with(Vec::new)
                            .extend(chunk.delta.tool_calls.unwrap_or_default());
                    }
                }
            }
            if !native.is_empty() {
                terminal.delta.assistant_blocks = Some(native);
            }
            self.attach_tool_sources(&mut terminal);
            let _ = full;
            return Ok(Some(terminal));
        }
        let mut chunk = self.map_payload(event.clone())?;
        if let Some(chunk) = chunk.as_mut() {
            self.attach_tool_sources(chunk);
        }
        let mut native = Vec::new();
        if matches!(
            event_type.as_str(),
            "response.output_text.delta"
                | "response.refusal.delta"
                | "response.reasoning_text.delta"
                | "response.reasoning_summary_text.delta"
                | "response.output_text.done"
                | "response.refusal.done"
                | "response.reasoning_text.done"
                | "response.reasoning_summary_text.done"
        ) {
            let item_id = required_non_empty_string(&event, "item_id", "Responses text event")?;
            let reasoning = event_type.contains("reasoning");
            let index_field = if event_type.contains("summary") {
                "summary_index"
            } else {
                "content_index"
            };
            let index = required_u32(&event, index_field, "Responses text event")?;
            let part = if event_type.contains("summary") {
                "summary"
            } else {
                "content"
            };
            let block_id = format!("{item_id}:{part}:{index}");
            let text_done = event_type.ends_with(".done");
            let text = chunk
                .as_ref()
                .and_then(|value| {
                    if reasoning {
                        value.delta.reasoning_content.clone()
                    } else {
                        value.delta.content.clone()
                    }
                })
                .unwrap_or_default();
            let phase = if reasoning {
                AssistantPhase::Reasoning
            } else {
                self.phases
                    .get(item_id)
                    .copied()
                    .unwrap_or(AssistantPhase::Unknown)
            };
            if !self.closed_blocks.contains(&block_id) {
                self.emitted_text
                    .entry(block_id.clone())
                    .or_default()
                    .0
                    .push_str(&text);
                if text_done {
                    self.closed_blocks.insert(block_id.clone());
                }
                let native_kind = if event_type.contains("refusal") {
                    "refusal"
                } else if event_type.contains("summary") {
                    "summary_text"
                } else if reasoning {
                    "reasoning_text"
                } else {
                    "output_text"
                };
                native.push(AssistantMessageBlock {
                    provider_source: self.block_source(
                        &block_id,
                        item_id,
                        required_u32(&event, "output_index", "Responses text event")?,
                        Some(index),
                        native_kind,
                    ),
                    block_id,
                    request_id: self.request_id.clone(),
                    sequence: self.sequence,
                    phase,
                    delta: text,
                    complete: false,
                    provider: Some("openai_responses".into()),
                    reasoning: None,
                });
            }
        } else if event_type == "response.output_item.done" {
            let item = required_object(&event, "item", "Responses item done")?;
            let item_id = required_non_empty_string(item, "id", "Responses item")?;
            match item.get("type").and_then(Value::as_str) {
                Some("message") => {
                    let phase = assistant_phase(item.get("phase"));
                    for (index, part) in required_array(item, "content", "Responses item")?
                        .iter()
                        .enumerate()
                    {
                        let field = match part.get("type").and_then(Value::as_str) {
                            Some("output_text") => "text",
                            Some("refusal") => "refusal",
                            _ => continue,
                        };
                        let block_id = format!("{item_id}:content:{index}");
                        let already_closed = !self.closed_blocks.insert(block_id.clone());
                        // Native item content is closed, but optional message
                        // metadata can still arrive on the complete response.
                        if self.metadata_completed.contains(&block_id) {
                            continue;
                        }
                        let text = required_string(part, field, "Responses content")?;
                        let accumulated =
                            &mut self.emitted_text.entry(block_id.clone()).or_default().0;
                        let suffix =
                            reconcile_terminal_text(accumulated, text, field)?.unwrap_or_default();
                        // 相同item.done重入没有新正文/阶段时保持幂等；晚到的首次
                        // provider阶段仍必须运输，空content槽首次出现也不能丢失。
                        if already_closed && suffix.is_empty() && !discovered_phase {
                            continue;
                        }
                        native.push(AssistantMessageBlock {
                            provider_source: self.block_source(
                                &block_id,
                                item_id,
                                required_u32(&event, "output_index", "Responses message done")?,
                                Some(u32::try_from(index).map_err(|_| {
                                    invalid_response("Responses content index exceeds u32")
                                })?),
                                if field == "text" {
                                    "output_text"
                                } else {
                                    "refusal"
                                },
                            ),
                            block_id,
                            request_id: self.request_id.clone(),
                            sequence: self.sequence,
                            phase,
                            delta: suffix,
                            complete: false,
                            provider: Some("openai_responses".into()),
                            reasoning: None,
                        });
                    }
                }
                Some("reasoning") if !self.metadata_completed.contains(item_id) => {
                    let reasoning = chunk
                        .as_ref()
                        .and_then(|chunk| chunk.delta.reasoning_blocks.as_ref())
                        .and_then(|blocks| blocks.first())
                        .cloned();
                    if reasoning.is_some() {
                        self.metadata_completed.insert(item_id.to_string());
                        native.push(AssistantMessageBlock {
                            provider_source: self.block_source(
                                item_id,
                                item_id,
                                required_u32(&event, "output_index", "Responses reasoning done")?,
                                None,
                                "reasoning",
                            ),
                            block_id: item_id.to_string(),
                            request_id: self.request_id.clone(),
                            sequence: self.sequence,
                            phase: AssistantPhase::Reasoning,
                            delta: String::new(),
                            complete: true,
                            provider: Some("openai_responses".into()),
                            reasoning,
                        });
                    }
                    // Opaque与公开parts是同一item的独立原件；item.done先到也不能等completed才记住。
                    {
                        let mut unseen_reasoning = String::new();
                        for field in ["summary", "content"] {
                            for (index, part) in item
                                .get(field)
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                                .enumerate()
                            {
                                let text =
                                    required_string(part, "text", "Responses reasoning text")?;
                                let block_id = format!("{item_id}:{field}:{index}");
                                if self.metadata_completed.contains(&block_id) {
                                    continue;
                                }
                                let accumulated =
                                    &mut self.emitted_text.entry(block_id.clone()).or_default().0;
                                let suffix =
                                    reconcile_terminal_text(accumulated, text, "reasoning text")?
                                        .unwrap_or_default();
                                unseen_reasoning.push_str(&suffix);
                                self.closed_blocks.insert(block_id.clone());
                                self.metadata_completed.insert(block_id.clone());
                                native.push(AssistantMessageBlock {
                                    provider_source: self.block_source(
                                        &block_id,
                                        item_id,
                                        required_u32(
                                            &event,
                                            "output_index",
                                            "Responses reasoning done",
                                        )?,
                                        Some(u32::try_from(index).map_err(|_| {
                                            invalid_response("reasoning content index exceeds u32")
                                        })?),
                                        part.get("type").and_then(Value::as_str).unwrap_or(
                                            if field == "summary" {
                                                "summary_text"
                                            } else {
                                                "reasoning_text"
                                            },
                                        ),
                                    ),
                                    block_id,
                                    request_id: self.request_id.clone(),
                                    sequence: self.sequence,
                                    phase: AssistantPhase::Reasoning,
                                    delta: suffix,
                                    complete: true,
                                    provider: Some("openai_responses".into()),
                                    reasoning: None,
                                });
                            }
                        }
                        if !unseen_reasoning.is_empty() {
                            let value = chunk.get_or_insert_with(|| ChatChunk {
                                delta: DeltaMessage::default(),
                                finish_reason: None,
                                usage: None,
                            });
                            value
                                .delta
                                .reasoning_content
                                .get_or_insert_with(String::new)
                                .push_str(&unseen_reasoning);
                        }
                    }
                }
                _ => {}
            }
        }
        if !native.is_empty() {
            for block in &mut native {
                block.sequence = self.sequence;
                self.sequence = self.sequence.saturating_add(1);
            }
            let value = chunk.get_or_insert_with(|| ChatChunk {
                delta: DeltaMessage::default(),
                finish_reason: None,
                usage: None,
            });
            value.delta.assistant_blocks = Some(native);
        }
        Ok(chunk)
    }

    fn attach_tool_sources(&self, chunk: &mut ChatChunk) {
        for tool in chunk.delta.tool_calls.as_mut().into_iter().flatten() {
            if let Some(state) = self.function_calls.get(&tool.index) {
                tool.provider_source = self.native_request_id().map(|native| {
                    output_source(
                        LlmApiProtocol::Responses,
                        native,
                        &state.item_id,
                        tool.index,
                        None,
                        "function_call",
                        None,
                    )
                });
            }
        }
    }

    fn map_payload(&mut self, event: Value) -> Result<Option<ChatChunk>> {
        let event_type = required_non_empty_string(&event, "type", "Responses stream event")?;
        if self.completed {
            return Err(invalid_response(format!(
                "Responses stream emitted {event_type} after response.completed"
            )));
        }
        match event_type {
            "response.output_text.delta" => self.text_delta(&event, StreamTextKind::Output),
            "response.refusal.delta" => self.text_delta(&event, StreamTextKind::Refusal),
            "response.reasoning_text.delta" => self.text_delta(&event, StreamTextKind::Reasoning),
            "response.reasoning_summary_text.delta" => {
                self.text_delta(&event, StreamTextKind::ReasoningSummary)
            }
            "response.output_text.done" => self.text_done(&event, StreamTextKind::Output, "text"),
            "response.refusal.done" => self.text_done(&event, StreamTextKind::Refusal, "refusal"),
            "response.reasoning_text.done" => {
                self.text_done(&event, StreamTextKind::Reasoning, "text")
            }
            "response.reasoning_summary_text.done" => {
                self.text_done(&event, StreamTextKind::ReasoningSummary, "text")
            }
            "response.output_item.added" => self.output_item_added(&event),
            "response.output_item.done" => self.output_item_done(&event),
            "response.function_call_arguments.delta" => self.function_arguments_delta(&event),
            "response.function_call_arguments.done" => self.function_arguments_done(&event),
            "response.completed" => {
                let chunk = terminal_chunk(&event)?;
                self.completed = true;
                Ok(chunk)
            }
            "response.incomplete" | "response.failed" | "response.cancelled" => {
                if let Some(error) = event
                    .get("response")
                    .and_then(|response| response.get("error"))
                    .filter(|error| !error.is_null())
                {
                    Err(crate::providers::client::reported_provider_error(
                        if self.provider.is_empty() {
                            "openai_responses"
                        } else {
                            &self.provider
                        },
                        error,
                    )
                    .into())
                } else {
                    Err(stream_failure(&event).into())
                }
            }
            "error" => Err(crate::providers::client::reported_provider_error(
                if self.provider.is_empty() {
                    "openai_responses"
                } else {
                    &self.provider
                },
                event.get("error").unwrap_or(&event),
            )
            .into()),
            _ => Ok(None),
        }
    }

    pub(super) fn validate_transport_end(&self, boundary: &str) -> Result<()> {
        if !self.completed {
            if self.partial.provider_response.is_some()
                || self.partial.content.as_text().is_some()
                || self
                    .partial
                    .assistant_blocks
                    .as_ref()
                    .is_some_and(|blocks| !blocks.is_empty())
                || !self.function_calls.is_empty()
            {
                return Err(self.incomplete_error());
            }
            return Err(invalid_response(format!(
                "Responses stream reached {boundary} before response.completed"
            )));
        }
        Ok(())
    }

    fn text_delta(&mut self, event: &Value, kind: StreamTextKind) -> Result<Option<ChatChunk>> {
        let key = stream_text_key(event, kind)?;
        let delta = required_string(event, "delta", "Responses text delta")?;
        self.text.entry(key).or_default().push_str(delta);
        if delta.is_empty() {
            return Ok(None);
        }
        Ok(Some(text_chunk(delta.to_string(), kind.is_reasoning())))
    }

    fn text_done(
        &mut self,
        event: &Value,
        kind: StreamTextKind,
        value_field: &str,
    ) -> Result<Option<ChatChunk>> {
        let key = stream_text_key(event, kind)?;
        let completed = required_string(event, value_field, "Responses text done event")?;
        let accumulated = self.text.entry(key).or_default();
        let suffix = reconcile_terminal_text(accumulated, completed, value_field)?;
        Ok(suffix.map(|text| text_chunk(text, kind.is_reasoning())))
    }

    fn output_item_added(&mut self, event: &Value) -> Result<Option<ChatChunk>> {
        let output_index = required_u32(event, "output_index", "response.output_item.added")?;
        let item = required_object(event, "item", "response.output_item.added")?;
        let item_id = required_non_empty_string(item, "id", "Responses output item")?;
        let item_type = required_non_empty_string(item, "type", "Responses output item")?;
        if item_type != "function_call" {
            return Ok(None);
        }
        if self.function_calls.contains_key(&output_index) {
            return Err(invalid_response(format!(
                "duplicate function_call output_index {output_index}"
            )));
        }

        let call_id = required_non_empty_string(item, "call_id", "Responses function_call")?;
        let name = required_non_empty_string(item, "name", "Responses function_call")?;
        // `added` 只声明调用身份。OpenAI 会带一个空串，部分兼容网关直接省略
        // 该键（参数随后由 `response.function_call_arguments.delta` 补齐）；
        // 缺失/null 都等价于空串。完整性仍由 `item.done` 强制，不放宽终态。
        let arguments = match item.get("arguments") {
            None | Some(Value::Null) => "",
            Some(Value::String(value)) => value.as_str(),
            Some(_) => {
                return Err(invalid_response(
                    "Responses function_call arguments was not a string",
                ));
            }
        };
        let initial_arguments = (!arguments.is_empty()).then(|| arguments.to_string());
        self.function_calls.insert(
            output_index,
            StreamFunctionCall {
                item_id: item_id.to_string(),
                call_id: call_id.to_string(),
                name: name.to_string(),
                arguments: arguments.to_string(),
            },
        );
        Ok(Some(tool_chunk(
            output_index,
            Some(call_id.to_string()),
            Some(name.to_string()),
            initial_arguments,
        )))
    }

    fn function_arguments_delta(&mut self, event: &Value) -> Result<Option<ChatChunk>> {
        let output_index = required_u32(
            event,
            "output_index",
            "response.function_call_arguments.delta",
        )?;
        let item_id =
            required_non_empty_string(event, "item_id", "response.function_call_arguments.delta")?;
        let delta = required_string(event, "delta", "response.function_call_arguments.delta")?;
        let state = self.function_calls.get_mut(&output_index).ok_or_else(|| {
            invalid_response(format!(
                "function arguments delta preceded function_call item {output_index}"
            ))
        })?;
        validate_item_id(state, item_id, output_index)?;
        state.arguments.push_str(delta);
        if delta.is_empty() {
            return Ok(None);
        }
        Ok(Some(tool_chunk(
            output_index,
            None,
            None,
            Some(delta.to_string()),
        )))
    }

    fn function_arguments_done(&mut self, event: &Value) -> Result<Option<ChatChunk>> {
        let output_index = required_u32(
            event,
            "output_index",
            "response.function_call_arguments.done",
        )?;
        let item_id =
            required_non_empty_string(event, "item_id", "response.function_call_arguments.done")?;
        let arguments =
            required_non_empty_string(event, "arguments", "response.function_call_arguments.done")?;
        let state = self.function_calls.get_mut(&output_index).ok_or_else(|| {
            invalid_response(format!(
                "function arguments done preceded function_call item {output_index}"
            ))
        })?;
        validate_item_id(state, item_id, output_index)?;
        let suffix = reconcile_terminal_text(&mut state.arguments, arguments, "arguments")?;
        Ok(suffix.map(|arguments| tool_chunk(output_index, None, None, Some(arguments))))
    }

    fn output_item_done(&mut self, event: &Value) -> Result<Option<ChatChunk>> {
        let output_index = required_u32(event, "output_index", "response.output_item.done")?;
        let item = required_object(event, "item", "response.output_item.done")?;
        let item_id = required_non_empty_string(item, "id", "Responses output item")?;
        let item_type = required_non_empty_string(item, "type", "Responses output item")?;
        match item_type {
            "function_call" => self.function_call_item_done(output_index, item_id, item),
            "message" => self.message_item_done(output_index, item_id, item),
            "reasoning" => reasoning_item_done(item),
            _ => Ok(None),
        }
    }

    fn message_item_done(
        &mut self,
        output_index: u32,
        item_id: &str,
        item: &Value,
    ) -> Result<Option<ChatChunk>> {
        let content = required_array(item, "content", "Responses message item")?;
        let mut unseen = String::new();
        for (index, part) in content.iter().enumerate() {
            let content_index = u32::try_from(index)
                .map_err(|_| invalid_response("Responses message content index exceeded u32"))?;
            let part_type =
                required_non_empty_string(part, "type", "Responses message content part")?;
            let (kind, field) = match part_type {
                "output_text" => (StreamTextKind::Output, "text"),
                "refusal" => (StreamTextKind::Refusal, "refusal"),
                _ => continue,
            };
            let completed =
                required_string(part, field, "Responses terminal message content part")?;
            let key = StreamTextKey {
                kind,
                output_index,
                content_index,
                item_id: item_id.to_string(),
            };
            let accumulated = self.text.entry(key).or_default();
            if let Some(suffix) = reconcile_terminal_text(accumulated, completed, field)? {
                unseen.push_str(&suffix);
            }
        }
        Ok((!unseen.is_empty()).then(|| text_chunk(unseen, false)))
    }

    fn function_call_item_done(
        &mut self,
        output_index: u32,
        item_id: &str,
        item: &Value,
    ) -> Result<Option<ChatChunk>> {
        let call_id = required_non_empty_string(item, "call_id", "Responses function_call")?;
        let name = required_non_empty_string(item, "name", "Responses function_call")?;
        let arguments = required_non_empty_string(item, "arguments", "Responses function_call")?;
        let Some(state) = self.function_calls.get_mut(&output_index) else {
            self.function_calls.insert(
                output_index,
                StreamFunctionCall {
                    item_id: item_id.to_string(),
                    call_id: call_id.to_string(),
                    name: name.to_string(),
                    arguments: arguments.to_string(),
                },
            );
            return Ok(Some(tool_chunk(
                output_index,
                Some(call_id.to_string()),
                Some(name.to_string()),
                Some(arguments.to_string()),
            )));
        };
        validate_item_id(state, item_id, output_index)?;
        if state.call_id != call_id || state.name != name {
            return Err(invalid_response(format!(
                "function_call identity changed at output_index {output_index}"
            )));
        }
        let suffix = reconcile_terminal_text(&mut state.arguments, arguments, "arguments")?;
        Ok(suffix.map(|arguments| tool_chunk(output_index, None, None, Some(arguments))))
    }
}

fn stream_text_key(event: &Value, kind: StreamTextKind) -> Result<StreamTextKey> {
    Ok(StreamTextKey {
        kind,
        output_index: required_u32(event, "output_index", "Responses text event")?,
        content_index: required_u32(event, kind.index_field(), "Responses text event")?,
        item_id: required_non_empty_string(event, "item_id", "Responses text event")?.to_string(),
    })
}

fn reconcile_terminal_text(
    accumulated: &mut String,
    completed: &str,
    field: &str,
) -> Result<Option<String>> {
    if accumulated.as_str() == completed {
        return Ok(None);
    }
    let Some(suffix) = completed.strip_prefix(accumulated.as_str()) else {
        return Err(invalid_response(format!(
            "Responses {field} done payload disagreed with accumulated deltas"
        )));
    };
    let suffix = suffix.to_string();
    *accumulated = completed.to_string();
    Ok((!suffix.is_empty()).then_some(suffix))
}

fn validate_item_id(state: &StreamFunctionCall, item_id: &str, output_index: u32) -> Result<()> {
    if state.item_id != item_id {
        return Err(invalid_response(format!(
            "function_call item_id changed at output_index {output_index}"
        )));
    }
    Ok(())
}

fn text_chunk(text: String, reasoning: bool) -> ChatChunk {
    ChatChunk {
        delta: DeltaMessage {
            content: (!reasoning).then_some(text.clone()),
            reasoning_content: reasoning.then_some(text),
            ..Default::default()
        },
        finish_reason: None,
        usage: None,
    }
}

fn tool_chunk(
    index: u32,
    id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
) -> ChatChunk {
    ChatChunk {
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
    }
}

pub(super) fn reasoning_item_done(item: &Value) -> Result<Option<ChatChunk>> {
    let id = required_non_empty_string(item, "id", "Responses reasoning item")?;
    // `null` 与空串都表示"没有不透明负载"：兼容网关没有加密推理时会这样返回，
    // 公开文本仍通过 reasoning_text 事件单独下发。只有出现非字符串、非 null 的
    // 形状才是真正的协议错误。
    let data = match item.get("encrypted_content") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.is_empty() => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => {
            return Err(invalid_response(
                "Responses reasoning encrypted_content was not a string",
            ));
        }
    };
    let Some(data) = data else {
        // 没有不透明负载时仍要求这条 reasoning 至少带公开文本：一个
        // `item.done` 既无不透明数据也无公开文本，说明这一轮丢了内容，
        // 不能静默跳过（原合同保持不变）。
        let has_public_text = ["summary", "content"].into_iter().any(|field| {
            item.get(field)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.is_empty())
                })
        });
        if !has_public_text {
            return Err(invalid_response(
                "Responses reasoning omitted both opaque data and public text",
            ));
        }
        return Ok(None);
    };
    let summary = item
        .get("summary")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| event_string(part, "text"))
        .collect();
    Ok(Some(ChatChunk {
        delta: DeltaMessage {
            reasoning_blocks: Some(vec![ReasoningBlock::Opaque {
                provider: "openai_responses".to_string(),
                id: id.to_string(),
                data: data.to_string(),
                summary,
            }]),
            ..Default::default()
        },
        finish_reason: None,
        usage: None,
    }))
}

fn terminal_chunk(event: &Value) -> Result<Option<ChatChunk>> {
    let Some(response) = event.get("response") else {
        return Err(LlmError::InvalidResponse(
            "Responses terminal event omitted response".to_string(),
        )
        .into());
    };
    let parsed: ResponsesResponse = serde_json::from_value(response.clone()).map_err(|error| {
        LlmError::InvalidResponse(format!("invalid terminal Responses event: {error}"))
    })?;
    ensure_completed_response(&parsed, "Responses terminal event")?;
    if parsed.output.is_empty() {
        return Err(invalid_response(
            "Responses terminal event completed with empty output",
        ));
    }
    let has_tool_calls = parsed
        .output
        .iter()
        .any(|item| matches!(item, ResponsesOutputItem::FunctionCall { .. }));
    Ok(Some(ChatChunk {
        delta: DeltaMessage::default(),
        finish_reason: finish_reason(has_tool_calls),
        usage: parsed.usage.map(Usage::from),
    }))
}

fn stream_failure(event: &Value) -> LlmError {
    let explicit_message = event
        .get("response")
        .and_then(|response| response.get("error"))
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str);
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown terminal event");
    let status = event
        .get("response")
        .and_then(|response| response.get("status"))
        .and_then(Value::as_str)
        .unwrap_or(event_type);
    LlmError::InvalidResponse(
        explicit_message
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("Responses stream ended with {status}")),
    )
}

fn event_string(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn required_object<'a>(value: &'a Value, key: &str, context: &str) -> Result<&'a Value> {
    value
        .get(key)
        .filter(|field| field.is_object())
        .ok_or_else(|| invalid_response(format!("{context} omitted required object {key}")))
}

pub(super) fn required_array<'a>(
    value: &'a Value,
    key: &str,
    context: &str,
) -> Result<&'a [Value]> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| invalid_response(format!("{context} omitted required array {key}")))
}

pub(super) fn required_string<'a>(value: &'a Value, key: &str, context: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_response(format!("{context} omitted required string {key}")))
}

pub(super) fn required_non_empty_string<'a>(
    value: &'a Value,
    key: &str,
    context: &str,
) -> Result<&'a str> {
    let field = required_string(value, key, context)?;
    if field.is_empty() {
        return Err(invalid_response(format!(
            "{context} supplied empty required string {key}"
        )));
    }
    Ok(field)
}

fn required_u32(value: &Value, key: &str, context: &str) -> Result<u32> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| invalid_response(format!("{context} omitted required integer {key}")))
}
