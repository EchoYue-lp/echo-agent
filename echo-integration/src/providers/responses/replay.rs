use super::*;

pub(super) fn portable_input(item: &Value) -> Result<Option<Value>> {
    match item.get("type").and_then(Value::as_str) {
        Some("reasoning") => Ok(None),
        Some("message") => {
            let mut text = String::new();
            for part in required_array(item, "content", "Responses history")? {
                text.push_str(
                    part.get("text")
                        .or_else(|| part.get("refusal"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid_response("Responses history missing text"))?,
                );
            }
            let mut message = json!({"type":"message","role":"assistant","content":text});
            if let Some(phase) = item.get("phase")
                && let Some(fields) = message.as_object_mut()
            {
                fields.insert("phase".into(), phase.clone());
            }
            Ok(Some(message))
        }
        Some("function_call") => Ok(Some(
            json!({"type":"function_call","call_id":item.get("call_id"),
            "name":item.get("name"),"arguments":item.get("arguments")}),
        )),
        _ => Err(invalid_response("unsupported Responses history item")),
    }
}

/// Rebuild native Responses items from the existing canonical message/tool
/// provenance. Runtime approvals have no provider source and are not wire data.
pub(super) fn native_history_to_responses(message: &Message) -> Result<Option<Vec<Value>>> {
    let blocks = message.assistant_blocks.as_deref().unwrap_or_default();
    let tools = message.tool_calls.as_deref().unwrap_or_default();
    let native = blocks.iter().any(|block| {
        block
            .provider_source
            .as_ref()
            .is_some_and(|source| source.protocol == LlmApiProtocol::Responses)
    }) || tools.iter().any(|tool| {
        tool.provider_source
            .as_ref()
            .is_some_and(|source| source.protocol == LlmApiProtocol::Responses)
    }) || message
        .provider_response
        .as_ref()
        .is_some_and(|record| record.protocol == LlmApiProtocol::Responses)
        && (blocks.iter().any(|block| block.provider_source.is_some())
            || tools.iter().any(|tool| tool.provider_source.is_some()));
    if !native {
        if blocks
            .iter()
            .any(|block| block.provider.as_deref() == Some("openai_responses"))
        {
            return Err(invalid_response(
                "Responses replay lacks actual native response identity",
            ));
        }
        return Ok(None);
    }
    let observation = message.provider_response.as_ref();
    if let Some(record) = observation
        && (record.protocol != LlmApiProtocol::Responses
            || record.provider.trim().is_empty()
            || record
                .request_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty()))
    {
        return Err(invalid_response(
            "Responses replay observation lacks matching actual protocol/provider/request",
        ));
    }
    let mut groups: Vec<Vec<&AssistantMessageBlock>> = Vec::new();
    for block in blocks {
        if let Some(group) = groups.iter_mut().find(|group| {
            group.first().is_some_and(|previous| {
                previous.request_id == block.request_id && previous.block_id == block.block_id
            })
        }) {
            group.push(block);
        } else {
            groups.push(vec![block]);
        }
    }
    let mut merged: Vec<AssistantMessageBlock> = Vec::new();
    for group in groups {
        // 未被native来源升级的runtime/approved诊断组从不进入vendor wire。
        if group.iter().all(|block| block.provider_source.is_none()) {
            if group
                .iter()
                .any(|block| block.provider.as_deref() == Some("openai_responses"))
            {
                return Err(invalid_response(
                    "Responses native block never received actual source",
                ));
            }
            continue;
        }
        let mut previous = (*group
            .first()
            .ok_or_else(|| invalid_response("Responses replay group missing"))?)
        .clone();
        for block in group.into_iter().skip(1) {
            match (&previous.provider, &block.provider) {
                (Some(before), Some(after)) if before != after => {
                    return Err(invalid_response(
                        "Responses replay canonical provider changed",
                    ));
                }
                (Some(_), None) => {
                    return Err(invalid_response(
                        "Responses replay canonical provider cleared",
                    ));
                }
                (None, Some(_)) => previous.provider = block.provider.clone(),
                _ => {}
            }
            match (&previous.provider_source, &block.provider_source) {
                (None, Some(_)) => previous.provider_source = block.provider_source.clone(),
                (Some(_), None) => {
                    return Err(invalid_response(
                        "Responses known native source cannot be cleared during replay",
                    ));
                }
                (Some(before), Some(after)) if before != after => {
                    let mut before = before.clone();
                    let mut after = after.clone();
                    let before_phase = before.phase.take();
                    let after_phase = after.phase.take();
                    if before != after
                        || before_phase
                            .as_ref()
                            .is_some_and(|phase| after_phase.as_ref() != Some(phase))
                    {
                        return Err(invalid_response(
                            "Responses canonical source changed during replay",
                        ));
                    }
                    if before_phase.is_none() && after_phase.is_some() {
                        previous.provider_source = block.provider_source.clone();
                    }
                }
                _ => {}
            }
            if block.phase != AssistantPhase::Unknown {
                previous.phase = block.phase;
            }
            previous.delta.push_str(&block.delta);
            previous.complete |= block.complete;
            if block.reasoning.is_some() {
                previous.reasoning = block.reasoning.clone();
            }
        }
        let source = previous
            .provider_source
            .as_ref()
            .ok_or_else(|| invalid_response("Responses replay native source missing"))?;
        if source.protocol != LlmApiProtocol::Responses {
            return Err(invalid_response(
                "Responses replay contains foreign protocol source",
            ));
        }
        if let Some(provider) = previous.provider.as_deref() {
            // block.provider是adapter标签或历史实际vendor；不强绑当前client配置的别名。
            if provider != "openai_responses"
                && observation.is_none_or(|record| record.provider != provider)
            {
                return Err(invalid_response(
                    "Responses replay contains foreign provider observation",
                ));
            }
        }
        if observation
            .is_some_and(|record| record.request_id.as_deref() != Some(source.request_id.as_str()))
        {
            return Err(invalid_response(
                "Responses replay source disagrees with actual observed request",
            ));
        }
        merged.push(previous);
    }
    let mut items: std::collections::BTreeMap<u32, Value> = std::collections::BTreeMap::new();
    let mut parts: std::collections::BTreeMap<(u32, u32), Value> =
        std::collections::BTreeMap::new();
    let opaque_summaries: HashMap<_, _> = merged
        .iter()
        .filter_map(|block| {
            let source = block.provider_source.as_ref()?;
            let Some(ReasoningBlock::Opaque { summary, .. }) = &block.reasoning else {
                return None;
            };
            Some((
                (
                    source.request_id.clone(),
                    source.item_id.clone(),
                    source.output_index,
                ),
                summary.clone(),
            ))
        })
        .collect();
    let mut reasoning_parts: std::collections::BTreeMap<(u32, String, u32), Value> =
        std::collections::BTreeMap::new();
    let mut owner = None::<String>;
    for block in merged {
        let source = block
            .provider_source
            .as_ref()
            .ok_or_else(|| invalid_response("native block source missing"))?;
        if owner
            .as_ref()
            .is_some_and(|owner| owner != &source.request_id)
        {
            return Err(invalid_response("Responses replay mixes request owners"));
        }
        owner.get_or_insert_with(|| source.request_id.clone());
        if source.item_id.is_empty() || source.request_id.is_empty() {
            return Err(invalid_response("Responses replay source identity missing"));
        }
        if let Some(ReasoningBlock::Opaque {
            provider,
            id,
            data,
            summary,
        }) = block.reasoning
        {
            if provider != "openai_responses" || id != source.item_id {
                return Err(invalid_response(
                    "Responses replay reasoning source mismatched",
                ));
            }
            // 同一item的明文可能先于encrypted原件到达；合并原字段，不覆盖其content。
            let item = items
                .entry(source.output_index)
                .or_insert_with(|| json!({"type":"reasoning","id":id}));
            if item.get("type").and_then(Value::as_str) != Some("reasoning")
                || item.get("id").and_then(Value::as_str) != Some(id.as_str())
            {
                return Err(invalid_response(
                    "Responses replay reasoning item metadata conflicts",
                ));
            }
            let object = item.as_object_mut().ok_or_else(|| {
                invalid_response("Responses replay reasoning item was not an object")
            })?;
            if object.contains_key("encrypted_content") {
                return Err(invalid_response(
                    "Responses replay has duplicate output index",
                ));
            }
            object.insert("encrypted_content".into(), json!(data));
            object.insert(
                "summary".into(),
                json!(
                    summary
                        .iter()
                        .map(|text| json!({"type":"summary_text","text":text}))
                        .collect::<Vec<_>>()
                ),
            );
            continue;
        }
        if block.phase == AssistantPhase::Reasoning {
            let index = source.content_index.ok_or_else(|| {
                invalid_response("Responses plaintext reasoning content index missing")
            })?;
            let kind = source
                .content_kind
                .as_deref()
                .ok_or_else(|| invalid_response("Responses plaintext reasoning kind missing"))?;
            let field = match kind {
                "reasoning_text" => "content",
                "summary_text" => "summary",
                _ => {
                    return Err(invalid_response(
                        "unsupported Responses plaintext reasoning kind",
                    ));
                }
            };
            let item = items
                .entry(source.output_index)
                .or_insert_with(|| json!({"type":"reasoning","id":source.item_id}));
            if item.get("type").and_then(Value::as_str) != Some("reasoning")
                || item.get("id").and_then(Value::as_str) != Some(source.item_id.as_str())
            {
                return Err(invalid_response(
                    "Responses plaintext reasoning item metadata conflicts",
                ));
            }
            // 仅去掉Opaque已携带的同源同索引summary；同文content也是独立原件。
            if field == "summary"
                && let Some(carried) = opaque_summaries
                    .get(&(
                        source.request_id.clone(),
                        source.item_id.clone(),
                        source.output_index,
                    ))
                    .and_then(|summary| {
                        usize::try_from(index)
                            .ok()
                            .and_then(|index| summary.get(index))
                    })
            {
                if carried != &block.delta {
                    return Err(invalid_response(
                        "Responses replay summary disagreed with opaque summary",
                    ));
                }
                continue;
            }
            if reasoning_parts
                .insert(
                    (source.output_index, field.to_string(), index),
                    json!({"type":kind,"text":block.delta}),
                )
                .is_some()
            {
                return Err(invalid_response(
                    "Responses plaintext reasoning duplicated content index",
                ));
            }
            continue;
        }
        let content_index = source
            .content_index
            .ok_or_else(|| invalid_response("Responses replay message content index missing"))?;
        let kind = source
            .content_kind
            .as_deref()
            .ok_or_else(|| invalid_response("Responses replay content kind missing"))?;
        let part = match kind {
            "output_text" => json!({"type":"output_text","text":block.delta,"annotations":[]}),
            "refusal" => json!({"type":"refusal","refusal":block.delta}),
            _ => {
                return Err(invalid_response(
                    "Responses replay unsupported message kind",
                ));
            }
        };
        if parts
            .insert((source.output_index, content_index), part)
            .is_some()
        {
            return Err(invalid_response(
                "Responses replay duplicated content index",
            ));
        }
        let item = items.entry(source.output_index).or_insert_with(|| {
            let mut value =
                json!({"type":"message","id":source.item_id,"role":"assistant","content":[]});
            if let (Some(phase), Some(object)) = (&source.phase, value.as_object_mut()) {
                object.insert("phase".into(), json!(phase));
            }
            value
        });
        if item.get("type").and_then(Value::as_str) != Some("message")
            || item.get("id").and_then(Value::as_str) != Some(source.item_id.as_str())
            || item.get("phase").and_then(Value::as_str) != source.phase.as_deref()
        {
            return Err(invalid_response("Responses replay item metadata conflicts"));
        }
    }
    for ((output_index, _), part) in parts {
        let content = items
            .get_mut(&output_index)
            .and_then(|item| item.get_mut("content"))
            .and_then(Value::as_array_mut)
            .ok_or_else(|| invalid_response("Responses replay message item missing"))?;
        content.push(part);
    }
    for ((output_index, field, _), part) in reasoning_parts {
        let object = items
            .get_mut(&output_index)
            .and_then(Value::as_object_mut)
            .ok_or_else(|| invalid_response("Responses plaintext reasoning item missing"))?;
        let content = object
            .entry(field)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| {
                invalid_response("Responses plaintext reasoning field was not an array")
            })?;
        content.push(part);
    }
    for tool in tools {
        let source = tool
            .provider_source
            .as_ref()
            .filter(|source| source.protocol == LlmApiProtocol::Responses)
            .ok_or_else(|| invalid_response("Responses replay tool source missing"))?;
        if observation
            .is_some_and(|record| record.request_id.as_deref() != Some(source.request_id.as_str()))
        {
            return Err(invalid_response(
                "Responses replay tool source disagrees with observed request",
            ));
        }
        if owner
            .as_ref()
            .is_some_and(|owner| owner != &source.request_id)
        {
            return Err(invalid_response(
                "Responses replay tool belongs to another response",
            ));
        }
        owner.get_or_insert_with(|| source.request_id.clone());
        if source.request_id.is_empty()
            || source.item_id.is_empty()
            || source.content_kind.as_deref() != Some("function_call")
        {
            return Err(invalid_response("Responses replay invalid tool source"));
        }
        let item = json!({"type":"function_call","id":source.item_id,"call_id":tool.id,"name":tool.function.name,"arguments":tool.function.arguments});
        if items.insert(source.output_index, item).is_some() {
            return Err(invalid_response(
                "Responses replay tool index conflicts with native item",
            ));
        }
    }
    if let Some(record) = observation {
        for item in items.values_mut() {
            let Some(metadata) = item
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| record.replay.items.get(id))
            else {
                continue;
            };
            let fields = item
                .as_object_mut()
                .ok_or_else(|| invalid_response("missing replay item"))?;
            if let Some(status) = &metadata.status {
                if status != "completed" {
                    return Err(invalid_response(
                        "cannot replay unfinished Responses output",
                    ));
                }
                fields.insert("status".into(), json!(status));
            }
            for (index, annotations) in &metadata.annotations {
                let part = fields
                    .get_mut("content")
                    .and_then(Value::as_array_mut)
                    .and_then(|parts| usize::try_from(*index).ok().and_then(|i| parts.get_mut(i)))
                    .filter(|part| part.get("type").and_then(Value::as_str) == Some("output_text"))
                    .and_then(Value::as_object_mut)
                    .ok_or_else(|| invalid_response("Responses annotation source missing"))?;
                part.insert("annotations".into(), json!(annotations));
            }
        }
    }
    Ok(Some(items.into_values().collect()))
}

pub(super) fn append_opaque_reasoning(target: &mut Vec<Value>, blocks: Option<&[ReasoningBlock]>) {
    for block in blocks.unwrap_or_default() {
        let ReasoningBlock::Opaque {
            provider,
            id,
            data,
            summary,
        } = block
        else {
            continue;
        };
        if provider != "openai_responses" {
            continue;
        }
        target.push(json!({
            "type": "reasoning",
            "id": id,
            "encrypted_content": data,
            "summary": summary.iter().map(|text| json!({
                "type": "summary_text",
                "text": text,
            })).collect::<Vec<_>>(),
        }));
    }
}
