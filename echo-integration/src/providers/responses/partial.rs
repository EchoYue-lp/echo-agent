use super::*;

impl ResponsesStreamAdapter {
    pub(super) fn partial_from_response(&self, raw: &Value) -> Result<Message> {
        let mut native = raw.clone();
        // 同请求省略ID不清除已观察真ID；仅partial解码复用，不放宽成功缺ID错误。
        if native.get("id").is_none_or(Value::is_null)
            && let Some(actual) = self.native_request_id()
        {
            native
                .as_object_mut()
                .ok_or_else(|| invalid_response("partial response object missing"))?
                .insert("id".into(), json!(actual));
        }
        let output = native
            .get_mut("output")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| invalid_response("incomplete response output missing"))?;
        for item in output.iter_mut() {
            if item.get("type").and_then(Value::as_str) == Some("message")
                && item.get("phase").is_none()
                && let Some(phase) = item
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| self.confirmed_raw_phase(id))
            {
                item.as_object_mut()
                    .ok_or_else(|| invalid_response("incomplete item missing"))?
                    .insert("phase".into(), json!(phase));
            }
        }
        for block in self.partial.reasoning_blocks.iter().flatten() {
            let ReasoningBlock::Opaque {
                id, data, summary, ..
            } = block
            else {
                continue;
            };
            let item = output
                .iter_mut()
                .find(|item| item.get("id").and_then(Value::as_str) == Some(id.as_str()))
                .and_then(Value::as_object_mut)
                .ok_or_else(|| {
                    invalid_response("incomplete response omitted observed reasoning")
                })?;
            match item.get("encrypted_content") {
                Some(value) if value.as_str() != Some(data.as_str()) => {
                    return Err(invalid_response(
                        "incomplete response changed observed encrypted reasoning",
                    ));
                }
                None => {
                    item.insert("encrypted_content".into(), json!(data));
                }
                _ => {}
            }
            if let Some(parts) = item.get("summary").and_then(Value::as_array) {
                if parts.len() < summary.len()
                    || summary.iter().enumerate().any(|(index, text)| {
                        parts
                            .get(index)
                            .and_then(|part| part.get("text"))
                            .and_then(Value::as_str)
                            != Some(text.as_str())
                    })
                {
                    return Err(invalid_response(
                        "incomplete response changed observed reasoning summary",
                    ));
                }
            } else if item.get("summary").is_none() {
                item.insert(
                    "summary".into(),
                    json!(
                        summary
                            .iter()
                            .map(|text| json!({"type":"summary_text","text":text}))
                            .collect::<Vec<_>>()
                    ),
                );
            }
        }
        self.validate_partial_response(&native)?;
        let provider = if self.provider.is_empty() {
            "openai_responses"
        } else {
            &self.provider
        };
        match response_to_chat_for_provider(native, provider) {
            Err(echo_core::error::ReactError::Llm(error)) => match *error {
                LlmError::IncompleteResponse { mut partial } => {
                    partial.provider_response = self.partial.provider_response.clone();
                    for block in partial.assistant_blocks.iter_mut().flatten() {
                        if !self.request_id.is_empty() {
                            block.request_id = self.request_id.clone();
                        }
                    }
                    Ok(*partial)
                }
                error => Err(error.into()),
            },
            Err(error) => Err(error),
            Ok(_) => Err(invalid_response(
                "incomplete event contains completed response",
            )),
        }
    }

    /// 完整失败响应仍须与已解码片段同源；协议损坏不能被D2包装成可信partial。
    fn validate_partial_response(&self, raw: &Value) -> Result<()> {
        let output = required_array(raw, "output", "Responses incomplete response")?;
        for (index, (id, kind)) in &self.observed_items {
            let item = usize::try_from(*index)
                .ok()
                .and_then(|index| output.get(index))
                .ok_or_else(|| invalid_response("incomplete response omitted observed item"))?;
            if item.get("id").and_then(Value::as_str) != Some(id.as_str())
                || kind
                    .as_deref()
                    .is_some_and(|kind| item.get("type").and_then(Value::as_str) != Some(kind))
            {
                return Err(invalid_response(
                    "incomplete response changed observed item",
                ));
            }
            if self.raw_phases.contains_key(id)
                && item.get("phase").is_some_and(|phase| !phase.is_string())
            {
                return Err(invalid_response(
                    "incomplete response replaced observed phase with null or invalid value",
                ));
            }
            if let Some(previous) = self.phases.get(id) {
                let current = assistant_phase(item.get("phase"));
                if *previous != AssistantPhase::Unknown
                    && current != AssistantPhase::Unknown
                    && current != *previous
                {
                    return Err(invalid_response(
                        "incomplete response changed observed phase",
                    ));
                }
            }
            if let Some(current) = item.get("phase").and_then(Value::as_str)
                && self
                    .raw_phases
                    .get(id)
                    .is_some_and(|previous| previous != current)
            {
                return Err(invalid_response("incomplete response changed raw phase"));
            }
        }
        // item.done也会建立canonical原件而没有text.delta；按同一source坐标核验，不能覆盖。
        for block in self.partial.assistant_blocks.iter().flatten() {
            let (output_index, content_index, content_kind) = match block.provider_source.as_ref() {
                Some(source) => (
                    source.output_index,
                    source.content_index,
                    source.content_kind.as_deref(),
                ),
                None => {
                    let Some((_, index, part, kind)) = self
                        .emitted_text
                        .get(&block.block_id)
                        .and_then(|entry| entry.1.as_ref())
                    else {
                        continue;
                    };
                    (*index, *part, Some(kind.as_str()))
                }
            };
            let Some(index) = content_index else {
                continue;
            };
            let (field, value_field) = match content_kind {
                Some("summary_text") => ("summary", "text"),
                Some("reasoning_text" | "output_text") => ("content", "text"),
                Some("refusal") => ("content", "refusal"),
                _ => continue,
            };
            let part = usize::try_from(output_index)
                .ok()
                .and_then(|index| output.get(index))
                .and_then(|item| item.get(field))
                .and_then(Value::as_array)
                .and_then(|parts| {
                    usize::try_from(index)
                        .ok()
                        .and_then(|index| parts.get(index))
                })
                .ok_or_else(|| invalid_response("incomplete response omitted canonical content"))?;
            if part.get("type").and_then(Value::as_str) != content_kind {
                return Err(invalid_response(
                    "incomplete response changed canonical content kind",
                ));
            }
            let completed =
                required_string(part, value_field, "Responses incomplete canonical content")?;
            let observed = self
                .emitted_text
                .get(&block.block_id)
                .map(|entry| entry.0.as_str())
                .unwrap_or_default();
            if self.closed_blocks.contains(&block.block_id) && observed != completed {
                return Err(invalid_response(
                    "incomplete response changed closed canonical content",
                ));
            }
            let mut before = observed.to_string();
            reconcile_terminal_text(&mut before, completed, "incomplete canonical content")?;
        }
        for (key, text) in &self.text {
            let field = if key.kind == StreamTextKind::ReasoningSummary {
                "summary"
            } else {
                "content"
            };
            let value_field = if key.kind == StreamTextKind::Refusal {
                "refusal"
            } else {
                "text"
            };
            let part = usize::try_from(key.output_index)
                .ok()
                .and_then(|index| output.get(index))
                .and_then(|item| item.get(field))
                .and_then(Value::as_array)
                .and_then(|parts| {
                    usize::try_from(key.content_index)
                        .ok()
                        .and_then(|index| parts.get(index))
                })
                .ok_or_else(|| invalid_response("incomplete response omitted observed text"))?;
            let completed = required_string(part, value_field, "Responses incomplete content")?;
            let mut seen = text.clone();
            reconcile_terminal_text(&mut seen, completed, "incomplete content")?;
        }
        for (index, call) in &self.function_calls {
            let item = usize::try_from(*index)
                .ok()
                .and_then(|index| output.get(index))
                .ok_or_else(|| invalid_response("incomplete response omitted observed tool"))?;
            if item.get("id").and_then(Value::as_str) != Some(call.item_id.as_str())
                || item.get("call_id").and_then(Value::as_str) != Some(call.call_id.as_str())
                || item.get("name").and_then(Value::as_str) != Some(call.name.as_str())
            {
                return Err(invalid_response(
                    "incomplete response changed tool identity",
                ));
            }
            let completed = required_string(item, "arguments", "Responses incomplete tool")?;
            let mut seen = call.arguments.clone();
            reconcile_terminal_text(&mut seen, completed, "incomplete arguments")?;
        }
        Ok(())
    }

    pub(super) fn incomplete_error(&self) -> echo_core::error::ReactError {
        let mut partial = self.partial.clone();
        partial.role = Role::Assistant;
        partial.execution_status = None;
        partial.approved_assistant_blocks = None;
        let mut indexes = self.function_calls.keys().copied().collect::<Vec<_>>();
        indexes.sort_unstable();
        let calls = indexes
            .into_iter()
            .filter_map(|index| {
                self.function_calls.get(&index).map(|call| ToolCall {
                    provider_source: Some(output_source(
                        LlmApiProtocol::Responses,
                        self.native_request_id().unwrap_or(""),
                        &call.item_id,
                        index,
                        None,
                        "function_call",
                        None,
                    )),
                    id: call.call_id.clone(),
                    call_type: "function".into(),
                    function: FunctionCall {
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    },
                })
            })
            .collect::<Vec<_>>();
        partial.tool_calls = (!calls.is_empty()).then_some(calls);
        LlmError::IncompleteResponse {
            partial: Box::new(partial),
        }
        .into()
    }
}
