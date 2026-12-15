use super::*;
use crate::providers::client::{JsonSseEvent, stream_json_sse};
use echo_core::llm::{LlmTimeouts, types::ChatCompletionChunk};
use futures::{Stream, StreamExt};
use reqwest::RequestBuilder;
/// Send a request with `stream: true`, returning a parsed SSE chunk stream.
///
/// 复用caller已构造的同一原生请求，保留原URL/header/JSON而不另建请求配置载体。
///
/// `cancel_token` enables aborting the stream: the cancellation signal is checked
/// between each SSE chunk, and iteration stops immediately once cancelled.
/// A choice finish reason and usage are withheld until the final `[DONE]` marker.
#[tracing::instrument(skip(request, cancel_token), fields(model = %model))]
pub(super) async fn stream_post_json(
    provider: String,
    request: RequestBuilder,
    model: String,
    timeouts: LlmTimeouts,
    cancel_token: Option<tokio_util::sync::CancellationToken>,
) -> Result<impl Stream<Item = Result<ChatCompletionChunk>>> {
    let raw_stream = stream_json_sse(request, model, timeouts, cancel_token).await?;
    Ok(chat_chunks_from_json_sse(provider, raw_stream))
}

// 仍由同一reducer解释Chat语义；私有接缝允许测试注入真实decoder输出而不依赖TCP分帧。
pub(in crate::providers) fn chat_chunks_from_json_sse<S>(
    provider: String,
    raw_stream: S,
) -> impl Stream<Item = Result<ChatCompletionChunk>>
where
    S: Stream<Item = Result<JsonSseEvent>> + Send + 'static,
{
    async_stream::try_stream! {
        let mut terminal: Option<ChatCompletionChunk> = None;
        let mut stream_usage = None;
        let mut accumulated = echo_core::llm::types::Message::assistant(String::new());
        let mut text = String::new();
        let mut calls: std::collections::BTreeMap<u32, echo_core::llm::types::ToolCall> = std::collections::BTreeMap::new();
        let mut saw_choice = false;
        futures::pin_mut!(raw_stream);
        while let Some(event) = raw_stream.next().await {
            // 真实HTTP/网络/取消/坏JSON错误保原首因，不套D2。
            match event? {
                JsonSseEvent::Done => {
                    let Some(mut completed) = terminal else {
                        if saw_choice || accumulated.provider_response.is_some() { Err(incomplete_chat_response(chat_partial_message(&accumulated,&text,&calls)))?; }
                        Err(LlmError::InvalidResponse("Chat Completions [DONE] before any finish reason".into()))?;
                        return;
                    };
                    let partial = chat_partial_message(&accumulated,&text,&calls);
                    crate::providers::native_message::validate_completion(&partial,completed.choices.first().and_then(|choice|choice.finish_reason.as_deref()))?;
                    // Chat成功必须有真实原生响应身份；未知坐标仅随D2失败返回，
                    // 不能靠空值或生成的fallback取得成功资格。
                    if partial.provider_response.as_ref().and_then(|record| record.request_id.as_deref()).is_none_or(str::is_empty) {
                        Err(incomplete_chat_response(partial))?;
                    }
                    if let Some(choice) = completed.choices.first_mut() {
                        choice.delta.provider_response = accumulated.provider_response.clone();
                        // 仅回填已运输工具的真实坐标，不重发id/name/arguments或创建调用。
                        // 这样晚到ID在成功收口时也不会遗失原稀疏index。
                        if !calls.is_empty() {
                            choice.delta.tool_calls = Some(calls.iter().map(|(index, call)| echo_core::llm::types::DeltaToolCall {
                                provider_source: call.provider_source.clone(), index: *index,
                                id: None, call_type: None, function: None,
                            }).collect());
                        }
                    }
                    completed.usage = stream_usage.or(completed.usage);
                    yield completed;
                    return;
                }
                JsonSseEvent::Data(mut value) => {
                    // HTTP200 SSE供应商错误仍是typed8/allfalse，即使先前已有finish。
                    if let Some(error) = value.get("error") { Err(reported_provider_error(&provider,error))?; }
                    let mut observation = observe_chat_response(&provider,&value,accumulated.provider_response.as_ref())?;
                    let refusal = project_refusal(&mut value,"delta")?;
                    let has_text = value.pointer("/choices/0/delta/content").and_then(serde_json::Value::as_str).is_some_and(|t| !t.is_empty());
                    if has_text && !text.is_empty() && refusal != observation.replay.refusal {
                        Err(LlmError::InvalidResponse("Chat stream mixed content and refusal".into()))?;
                    }
                    observation.replay.refusal |= refusal;
                    let has_native_observation = value.get("id").is_some() || value.get("model").is_some() || value.get("usage").is_some();
                    strip_chat_observation_fields(&mut value);
                    let mut chunk = serde_json::from_value::<ChatCompletionChunk>(value)
                        .map_err(|error| LlmError::InvalidResponse(format!("invalid Chat Completions SSE event: {error}")))?;
                    if let Some(usage) = chunk.usage.take() { stream_usage = Some(usage); }
                    // 先前terminal后只许usage-only等无choice原件；不靠合成metadata delta绕过检查。
                    if terminal.is_some() && !chunk.choices.is_empty() {
                        Err(LlmError::InvalidResponse("Chat Completions emitted choices after its finish reason".into()))?;
                    }
                    if chunk.choices.is_empty() && !has_native_observation { continue; }
                    accumulated.provider_response = Some(observation);
                    // 真实ID后到时回填原map全部索引，不依赖再收到tool delta。
                    if let Some(request_id) = accumulated.provider_response.as_ref().and_then(|record| record.request_id.as_deref()) {
                        for (index, call) in &mut calls {
                            call.provider_source = Some(crate::providers::native_message::output_source(
                                echo_core::llm::LlmApiProtocol::ChatCompletions, request_id, &call.id,
                                *index, None, "tool_calls", None,
                            ));
                        }
                    }
                    if chunk.choices.is_empty() {
                        // metadata-only observation进入同一DeltaMessage；不是成功chunk，
                        // 不造文本/phase/tool或第二公开metadata载体。normalized usage仍hold。
                        chunk.choices.push(echo_core::llm::types::ChunkChoice {
                            index:0, delta:echo_core::llm::types::DeltaMessage {
                                provider_response:accumulated.provider_response.clone(), ..Default::default()
                            }, finish_reason:None,
                        });
                        yield chunk;
                        continue;
                    }
                    saw_choice = true;
                    if let Some(choice) = chunk.choices.first_mut() {
                        choice.delta.provider_response = accumulated.provider_response.clone();
                        if let Some(content) = &choice.delta.content { text.push_str(content); }
                        if let Some(reasoning) = &choice.delta.reasoning_content {
                            accumulated.reasoning_content.get_or_insert_with(String::new).push_str(reasoning);
                        }
                        for delta in choice.delta.tool_calls.as_deref().unwrap_or_default() {
                            let call = calls.entry(delta.index).or_insert_with(|| echo_core::llm::types::ToolCall {
                                provider_source:None,id:String::new(),call_type:"function".into(),
                                function:echo_core::llm::types::FunctionCall{name:String::new(),arguments:String::new()},
                            });
                            if let Some(id) = &delta.id {
                                if !call.id.is_empty() && call.id != *id { Err(LlmError::InvalidResponse("tool call identity changed".into()))?; }
                                call.id = id.clone();
                            }
                            if let Some(function) = &delta.function {
                                if let Some(name) = &function.name { call.function.name.push_str(name); }
                                if let Some(arguments) = &function.arguments { call.function.arguments.push_str(arguments); }
                            }
                            if let Some(request_id) = accumulated.provider_response.as_ref().and_then(|record|record.request_id.as_deref()) {
                                call.provider_source=Some(crate::providers::native_message::output_source(echo_core::llm::LlmApiProtocol::ChatCompletions,request_id,&call.id,delta.index,None,"tool_calls",None));
                            }
                        }
                    }
                    let finish = chunk.choices.first().and_then(|choice|choice.finish_reason.as_deref());
                    if let Some(reason) = finish {
                        if !matches!(reason,"stop"|"tool_calls"|"function_call") {
                            Err(incomplete_chat_response(chat_partial_message(&accumulated,&text,&calls)))?;
                        }
                        // 原内容与本次观察先运输；不公开finish/normalized usage，DONE才成功。
                        let mut progress = chunk.clone();
                        if let Some(choice) = progress.choices.first_mut() { choice.finish_reason=None; }
                        progress.usage=None;
                        yield progress;
                        if let Some(choice) = chunk.choices.first_mut() { choice.delta=Default::default(); }
                        terminal=Some(chunk);
                    } else { yield chunk; }
                }
            }
        }
        if saw_choice || accumulated.provider_response.is_some() { Err(incomplete_chat_response(chat_partial_message(&accumulated,&text,&calls)))?; }
        Err(LlmError::InvalidResponse("Chat Completions reached SSE EOF before any decoded response choice".into()))?;
    }
}

// 同一生产map，无新取消/终态权威；只提供provider模块内部的确定性组件接缝。
pub(in crate::providers) fn adapt_openai_stream<S>(
    stream: S,
    provider: String,
) -> BoxStream<'static, Result<ChatChunk>>
where
    S: futures::Stream<Item = Result<echo_core::llm::types::ChatCompletionChunk>> + Send + 'static,
{
    let mut request_id = String::new();
    let mut sequence = 0_u64;
    let mut observed_blocks = std::collections::BTreeMap::new();
    let mut tool_ids = std::collections::BTreeMap::new();
    Box::pin(futures::StreamExt::map(stream, move |result| {
        result.map(|chunk| {
            if request_id.is_empty() {
                request_id = if chunk.id.is_empty() {
                    crate::providers::native_message::fallback_request_id("chat")
                } else {
                    chunk.id.clone()
                };
            }
            let choice = chunk.choices.first();
            let mut delta = choice.map(|c| c.delta.clone()).unwrap_or_default();
            delta.assistant_blocks = None;
            delta.reasoning_blocks = None;
            let native_request_id = delta
                .provider_response
                .as_ref()
                .and_then(|record| record.request_id.clone());
            for tool in delta.tool_calls.as_mut().into_iter().flatten() {
                tool.provider_source = None;
                if let Some(id) = &tool.id {
                    tool_ids.insert(tool.index, id.clone());
                }
                if let (Some(id), Some(native_id)) =
                    (tool_ids.get(&tool.index), native_request_id.as_deref())
                {
                    tool.provider_source = Some(output_source(
                        echo_core::llm::LlmApiProtocol::ChatCompletions,
                        native_id,
                        id,
                        tool.index,
                        None,
                        "tool_calls",
                        None,
                    ));
                }
            }
            let finish_reason = choice.and_then(|c| c.finish_reason.clone());
            let message = Message {
                content: delta
                    .content
                    .clone()
                    .map(MessageContent::Text)
                    .unwrap_or_default(),
                reasoning_content: delta.reasoning_content.clone(),
                reasoning_blocks: delta.reasoning_blocks.clone(),
                ..Default::default()
            };
            let mut blocks = blocks_from_message(&message, &request_id, &provider, false);
            for block in &mut blocks {
                // 原有观察map保留已解码坐标（不保假原生ID），供晚到真实ID
                // 在闭合增量中补全；不从正文或phase重新猜来源。
                let source_coordinates = block.provider_source.as_ref().map(|source| {
                    (
                        source.item_id.clone(),
                        source.output_index,
                        source.content_index,
                        source.content_kind.clone(),
                        source.phase.clone(),
                    )
                });
                // canonical block.request_id仍可使用本地稳定scope；原生Source
                // 只放真实服务ID，未观察到时None，不把fallback伪装为原件。
                if let Some(native_id) = native_request_id.as_ref() {
                    if let Some(source) = block.provider_source.as_mut() {
                        source.request_id = native_id.clone();
                    }
                } else {
                    block.provider_source = None;
                }
                block.sequence = sequence;
                sequence = sequence.saturating_add(1);
                observed_blocks.insert(block.block_id.clone(), (block.clone(), source_coordinates));
            }
            if finish_reason.is_some() {
                for (block, coordinates) in observed_blocks.values() {
                    let mut closed = block.clone();
                    if let (
                        Some(native_id),
                        Some((item_id, output_index, content_index, content_kind, phase)),
                    ) = (native_request_id.as_ref(), coordinates)
                    {
                        closed.provider_source =
                            Some(echo_core::llm::types::ProviderOutputSource {
                                protocol: echo_core::llm::LlmApiProtocol::ChatCompletions,
                                request_id: native_id.clone(),
                                item_id: item_id.clone(),
                                output_index: *output_index,
                                content_index: *content_index,
                                content_kind: content_kind.clone(),
                                phase: phase.clone(),
                            });
                    }
                    closed.delta.clear();
                    closed.reasoning = None;
                    closed.complete = true;
                    closed.sequence = sequence;
                    sequence = sequence.saturating_add(1);
                    blocks.push(closed);
                }
            }
            if !blocks.is_empty() {
                delta.assistant_blocks = Some(blocks);
            }
            ChatChunk {
                delta,
                finish_reason,
                usage: chunk.usage.clone(),
            }
        })
    }))
}
