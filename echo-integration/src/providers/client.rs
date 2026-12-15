use echo_core::error::{LlmError, Result};
use echo_core::llm::LlmTimeouts;
#[cfg(test)]
use echo_core::llm::types::ChatCompletionChunk;
use futures::Stream;
use futures::StreamExt;
use reqwest::Client;
use reqwest::RequestBuilder;
use reqwest::header::HeaderMap;
use serde::de::DeserializeOwned;
use std::io::{Cursor, Read};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::info;

/// Assemble request headers
pub(super) fn bearer_headers(model: &super::config::LlmConfig) -> Result<HeaderMap> {
    let mut header_map = HeaderMap::new();
    header_map.insert(
        "Authorization",
        format!("Bearer {}", model.api_key).parse().map_err(|e| {
            echo_core::error::ReactError::Other(format!("Invalid Authorization header: {}", e))
        })?,
    );
    header_map.insert(
        "Content-Type",
        "application/json".parse().map_err(|e| {
            echo_core::error::ReactError::Other(format!("Invalid Content-Type header: {}", e))
        })?,
    );
    Ok(header_map)
}

/// 同一SSE边界只运输结构化provider失败；不从message或type/code推自动重试许可。
pub(crate) fn reported_provider_error(provider: &str, error: &serde_json::Value) -> LlmError {
    let Some(object) = error.as_object() else {
        return LlmError::InvalidResponse(format!(
            "{provider} SSE error was not an object: {error}"
        ));
    };
    let Some(message) = object.get("message").and_then(serde_json::Value::as_str) else {
        return LlmError::InvalidResponse(format!(
            "{provider} SSE error omitted string message: {error}"
        ));
    };
    let error_type = match object.get("type") {
        Some(serde_json::Value::String(value)) => Some(value.clone()),
        None | Some(serde_json::Value::Null) => None,
        Some(_) => {
            return LlmError::InvalidResponse(format!(
                "{provider} SSE error type was not a string: {error}"
            ));
        }
    };
    LlmError::ProviderError {
        provider: provider.to_string(),
        error_type,
        code: object.get("code").cloned(),
        message: message.to_string(),
        retryable: false,
    }
}

fn timeout_error(kind: &str, duration: Duration) -> LlmError {
    LlmError::NetworkError(format!(
        "LLM stream {kind} timeout after {}ms",
        duration.as_millis()
    ))
}

fn request_cancelled_error() -> LlmError {
    LlmError::NetworkError("LLM request cancelled".to_string())
}

pub(crate) fn ensure_request_not_cancelled(cancel_token: Option<&CancellationToken>) -> Result<()> {
    if cancel_token.is_some_and(CancellationToken::is_cancelled) {
        Err(request_cancelled_error().into())
    } else {
        Ok(())
    }
}

// 极值配置在本地同样可能让Instant加法panic；复用原timeout权威，无法表示时显式报配置错误。
fn checked_stream_deadline(
    started_at: tokio::time::Instant,
    duration: Duration,
    kind: &str,
) -> Result<tokio::time::Instant> {
    started_at.checked_add(duration).ok_or_else(|| {
        echo_core::error::ConfigError::ConfigFileError(format!(
            "LLM stream {kind} timeout cannot be represented as an Instant deadline"
        ))
        .into()
    })
}

async fn wait_for_deadline(
    timeout: Option<Duration>,
    deadline: Option<tokio::time::Instant>,
) -> Duration {
    match (timeout, deadline) {
        (Some(timeout), Some(deadline)) => {
            tokio::time::sleep_until(deadline).await;
            timeout
        }
        _ => std::future::pending().await,
    }
}

pub(crate) fn split_sse_event(buffer: &mut String) -> Option<String> {
    let lf = buffer.find("\n\n");
    let crlf = buffer.find("\r\n\r\n");
    let (pos, sep_len) = match (lf, crlf) {
        (Some(a), Some(b)) if a <= b => (a, 2),
        (Some(_), Some(b)) => (b, 4),
        (Some(a), None) => (a, 2),
        (None, Some(b)) => (b, 4),
        (None, None) => return None,
    };
    let event = buffer.get(..pos)?.to_string();
    let remaining = buffer.get(pos.saturating_add(sep_len)..)?.to_string();
    *buffer = remaining;
    Some(event)
}

pub(crate) fn parse_sse_data(event: &str) -> Option<String> {
    let mut data_lines = Vec::new();
    for raw_line in event.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty()
            || line.starts_with(':')
            || line.starts_with("event:")
            || line.starts_with("id:")
            || line.starts_with("retry:")
        {
            continue;
        }
        if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.strip_prefix(' ').unwrap_or(data).to_string());
        }
    }
    if data_lines.is_empty() {
        None
    } else {
        Some(data_lines.join("\n"))
    }
}

/// Incremental SSE decoder shared by provider adapters. It preserves partial
/// UTF-8 code points and only exposes complete blank-line-delimited events.
pub(crate) struct SseDecoder {
    pending_bytes: Vec<u8>,
    buffer: String,
}

impl SseDecoder {
    pub(crate) fn new() -> Self {
        Self {
            pending_bytes: Vec::new(),
            buffer: String::new(),
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<()> {
        self.pending_bytes.extend_from_slice(bytes);
        match std::str::from_utf8(&self.pending_bytes) {
            Ok(text) => {
                self.buffer.push_str(text);
                self.pending_bytes.clear();
                Ok(())
            }
            Err(error) if error.error_len().is_none() => Ok(()),
            Err(error) => Err(LlmError::InvalidResponse(format!(
                "invalid UTF-8 in SSE stream: {error}"
            ))
            .into()),
        }
    }

    pub(crate) fn next_event(&mut self) -> Option<String> {
        split_sse_event(&mut self.buffer)
    }

    pub(crate) fn finish(self) -> Result<Option<String>> {
        if !self.pending_bytes.is_empty() {
            return Err(LlmError::InvalidResponse("truncated UTF-8 at SSE EOF".to_string()).into());
        }
        // An SSE event is complete only after a blank-line delimiter.  A
        // delimiterless payload must never be reinterpreted as a valid event
        // merely because its JSON happens to be complete.
        if self.buffer.is_empty() {
            Ok(None)
        } else {
            Err(LlmError::InvalidResponse("truncated SSE event at EOF".to_string()).into())
        }
    }
}

#[cfg(test)]
enum ParsedSseChunk {
    Done,
    Chunk(ChatCompletionChunk),
}

/// Provider-neutral payload decoded from one SSE event.
pub(crate) enum JsonSseEvent {
    /// Compatibility terminator used by Chat Completions streams.
    Done,
    /// Semantic JSON event payload.
    Data(serde_json::Value),
}

fn parse_json_sse_event(data: &str) -> Result<Option<JsonSseEvent>> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed == "[DONE]" {
        return Ok(Some(JsonSseEvent::Done));
    }
    serde_json::from_str(trimmed)
        .map(JsonSseEvent::Data)
        .map(Some)
        .map_err(|error| LlmError::InvalidResponse(format!("invalid SSE JSON: {error}")).into())
}

#[cfg(test)]
fn parse_sse_chunk(data: &str) -> Result<Option<ParsedSseChunk>> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed == "[DONE]" {
        return Ok(Some(ParsedSseChunk::Done));
    }
    let chunk = serde_json::from_str::<ChatCompletionChunk>(trimmed)
        .map_err(|error| LlmError::InvalidResponse(format!("invalid SSE JSON: {error}")))?;
    if chunk.usage.is_some() {
        tracing::debug!(
            has_choices = !chunk.choices.is_empty(),
            "SSE chunk with usage parsed successfully"
        );
    }
    Ok(Some(ParsedSseChunk::Chunk(chunk)))
}

/// Send a JSON request and return the complete JSON response body.
pub(crate) async fn post_json<T>(
    client: Arc<Client>,
    request_body: serde_json::Value,
    header_map: HeaderMap,
    url: &str,
    timeouts: LlmTimeouts,
    cancel_token: Option<CancellationToken>,
) -> Result<T>
where
    T: DeserializeOwned + Send + 'static,
{
    let request = client.post(url).headers(header_map).json(&request_body);
    let request = match timeouts.request_timeout() {
        Some(timeout) => request.timeout(timeout),
        None => request,
    };
    post_json_request(request, cancel_token).await
}

/// Send a request and decode its complete JSON response while honoring the
/// owning request cancellation token across the entire transport lifecycle.
///
/// The same boundary covers waiting for response headers, reading an error or
/// success body, and decoding JSON. Dropping the in-flight reqwest future on
/// cancellation closes the response body and releases the connection.
pub(crate) async fn post_json_request<T>(
    request: RequestBuilder,
    cancel_token: Option<CancellationToken>,
) -> Result<T>
where
    T: DeserializeOwned + Send + 'static,
{
    let transport_future = async {
        let response = request
            .send()
            .await
            .map_err(|error| LlmError::NetworkError(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let error_text = response.bytes().await.map_or_else(
                |_| "Unknown error".to_string(),
                |bytes| String::from_utf8_lossy(&bytes).into_owned(),
            );
            return Err::<Vec<u8>, echo_core::error::ReactError>(
                LlmError::ApiError {
                    status,
                    message: error_text,
                }
                .into(),
            );
        }

        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(|error| LlmError::InvalidResponse(error.to_string()).into())
    };
    tokio::pin!(transport_future);

    let transport_result = tokio::select! {
        biased;
        _ = async {
            match cancel_token.as_ref() {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        } => Err(request_cancelled_error().into()),
        result = &mut transport_future => result,
    };
    ensure_request_not_cancelled(cancel_token.as_ref())?;
    let raw_bytes = transport_result?;

    tracing::debug!(raw_len = raw_bytes.len(), "Raw API response received");

    decode_json_bytes(raw_bytes, cancel_token).await
}

struct CancellationReader<R> {
    inner: R,
    cancel_token: CancellationToken,
}

impl<R: Read> Read for CancellationReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel_token.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "LLM request cancelled during JSON decode",
            ));
        }
        let bounded_len = buffer.len().min(8 * 1024);
        let bounded = buffer.get_mut(..bounded_len).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "JSON decode buffer boundary was invalid",
            )
        })?;
        self.inner.read(bounded)
    }
}

fn decode_json_reader<T, R>(reader: R, cancel_token: CancellationToken) -> Result<T>
where
    T: DeserializeOwned,
    R: Read,
{
    let decoded = serde_json::from_reader(CancellationReader {
        inner: reader,
        cancel_token: cancel_token.clone(),
    });
    if cancel_token.is_cancelled() {
        return Err(request_cancelled_error().into());
    }
    decoded.map_err(|error| LlmError::InvalidResponse(error.to_string()).into())
}

async fn decode_json_bytes<T>(
    raw_bytes: Vec<u8>,
    cancel_token: Option<CancellationToken>,
) -> Result<T>
where
    T: DeserializeOwned + Send + 'static,
{
    let cancel_token = cancel_token.unwrap_or_default();
    if cancel_token.is_cancelled() {
        return Err(request_cancelled_error().into());
    }

    let decode_cancel = cancel_token.clone();
    let mut decode_task = tokio::task::spawn_blocking(move || {
        decode_json_reader(Cursor::new(raw_bytes), decode_cancel)
    });
    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => {
            decode_task.abort();
            let _settled = decode_task.await;
            Err(request_cancelled_error().into())
        },
        result = &mut decode_task => {
            let decoded = result.map_err(|error| {
                LlmError::InvalidResponse(format!("JSON decode task failed: {error}"))
            })??;
            if cancel_token.is_cancelled() {
                Err(request_cancelled_error().into())
            } else {
                Ok(decoded)
            }
        },
    }
}

/// Send a JSON request and decode its SSE response without assuming a provider
/// event schema. Chat Completions, Responses, and Anthropic share this
/// transport while retaining independent semantic event adapters.
pub(crate) async fn stream_json_sse(
    request: RequestBuilder,
    model: String,
    timeouts: LlmTimeouts,
    cancel_token: Option<tokio_util::sync::CancellationToken>,
) -> Result<impl Stream<Item = Result<JsonSseEvent>>> {
    let first_chunk_timeout = timeouts.first_chunk_timeout();
    let idle_timeout = timeouts.idle_timeout();
    let overall_timeout = timeouts.overall_timeout();
    let started_at = tokio::time::Instant::now();
    let deadlines: Result<_> = (|| {
        let overall_deadline = overall_timeout
            .map(|duration| checked_stream_deadline(started_at, duration, "overall"))
            .transpose()?;
        let first_chunk_deadline = first_chunk_timeout
            .map(|duration| {
                checked_stream_deadline(started_at, duration, "first chunk")
                    .map(|deadline| (duration, deadline))
            })
            .transpose()?;
        // 首次I/O前先拒绝不可表示的idle配置；每次实际等待仍按原idle边界重建。
        if let Some(duration) = idle_timeout {
            checked_stream_deadline(started_at, duration, "idle")?;
        }
        Ok((overall_deadline, first_chunk_deadline))
    })();
    // 保留原biased取消首因；已取消请求不能被配置验证或已就绪transport错误覆盖。
    if cancel_token
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err(LlmError::NetworkError("LLM stream cancelled".to_string()).into());
    }
    let (overall_deadline, first_chunk_deadline) = deadlines?;
    info!(
        "Stream completion: model={}, first_chunk_timeout_ms={:?}, idle_timeout_ms={:?}, overall_timeout_ms={:?}",
        model,
        first_chunk_timeout.map(|duration| duration.as_millis()),
        idle_timeout.map(|duration| duration.as_millis()),
        overall_timeout.map(|duration| duration.as_millis())
    );

    let start_stream = async {
        let response = request
            .send()
            .await
            .map_err(|error| LlmError::NetworkError(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let message = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(LlmError::ApiError { status, message });
        }
        let mut byte_stream = Box::pin(response.bytes_stream());
        let first_bytes = byte_stream
            .next()
            .await
            .ok_or_else(|| {
                LlmError::InvalidResponse("LLM stream ended before the first chunk".to_string())
            })?
            .map_err(|error| LlmError::NetworkError(error.to_string()))?;
        Ok((byte_stream, first_bytes))
    };
    tokio::pin!(start_stream);
    let (byte_stream, first_bytes) = tokio::select! {
        biased;
        _ = async {
            match cancel_token.as_ref() {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        } => return Err(LlmError::NetworkError("LLM stream cancelled".to_string()).into()),
        duration = wait_for_deadline(overall_timeout, overall_deadline) => {
            return Err(timeout_error("overall", duration).into());
        },
        result = async {
            match first_chunk_deadline {
                Some((duration, deadline)) => tokio::time::timeout_at(deadline, &mut start_stream)
                    .await
                    .map_err(|_| timeout_error("first chunk", duration)),
                None => Ok((&mut start_stream).await),
            }
        } => result?,
    }?;

    Ok(decode_json_sse_bytes(
        byte_stream,
        first_bytes,
        idle_timeout,
        overall_timeout,
        overall_deadline,
        cancel_token,
    ))
}

// 同一生产decoder和原deadline；只把已取得的bytes输入做成私有可注入边界。
fn decode_json_sse_bytes<S, B, E>(
    byte_stream: S,
    first_bytes: B,
    idle_timeout: Option<Duration>,
    overall_timeout: Option<Duration>,
    overall_deadline: Option<tokio::time::Instant>,
    cancel_token: Option<CancellationToken>,
) -> impl Stream<Item = Result<JsonSseEvent>>
where
    S: Stream<Item = std::result::Result<B, E>> + Send + 'static,
    B: AsRef<[u8]> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    async_stream::try_stream! {
        futures::pin_mut!(byte_stream);
        let mut decoder = SseDecoder::new();
        decoder.push(first_bytes.as_ref())?;
        while let Some(event) = decoder.next_event() {
            // yield恢复后仍检查同一请求，缓存中的finish/DONE不能越过取消边界。
            if cancel_token.as_ref().is_some_and(CancellationToken::is_cancelled) {
                Err(LlmError::NetworkError("LLM stream cancelled".to_string()))?;
            }
            let parsed = parse_sse_data(&event)
                .map(|data| parse_json_sse_event(&data))
                .transpose()?
                .flatten();
            if let Some(parsed) = parsed {
                let done = matches!(parsed, JsonSseEvent::Done);
                yield parsed;
                if done {
                    return;
                }
            }
        }

        loop {
            let next_bytes = byte_stream.next();
            tokio::pin!(next_bytes);
            let bytes = tokio::select! {
                biased;
                _ = async {
                    match cancel_token.as_ref() {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => Err::<_, echo_core::error::ReactError>(
                    LlmError::NetworkError("LLM stream cancelled".to_string()).into()
                ),
                duration = wait_for_deadline(overall_timeout, overall_deadline) => {
                    Err(timeout_error("overall", duration).into())
                },
                result = async {
                    match idle_timeout {
                        Some(duration) => {
                            let deadline = checked_stream_deadline(
                                tokio::time::Instant::now(), duration, "idle"
                            )?;
                            tokio::time::timeout_at(deadline, next_bytes)
                                .await
                                .map_err(|_| echo_core::error::ReactError::from(timeout_error("idle", duration)))
                        },
                        None => Ok(next_bytes.await),
                    }
                } => result,
            }?;
            let Some(bytes) = bytes else {
                break;
            };
            let bytes = bytes.map_err(|error| LlmError::NetworkError(error.to_string()))?;
            decoder.push(bytes.as_ref())?;
            while let Some(event) = decoder.next_event() {
                // 与首批bytes相同：交付每个缓存事件前复核，已yield的事件不撤回。
                if cancel_token.as_ref().is_some_and(CancellationToken::is_cancelled) {
                    Err(LlmError::NetworkError("LLM stream cancelled".to_string()))?;
                }
                let parsed = parse_sse_data(&event)
                    .map(|data| parse_json_sse_event(&data))
                    .transpose()?
                    .flatten();
                if let Some(parsed) = parsed {
                    let done = matches!(parsed, JsonSseEvent::Done);
                    yield parsed;
                    if done {
                        return;
                    }
                }
            }
        }

        if let Some(event) = decoder.finish()? {
            let data = parse_sse_data(&event).ok_or_else(|| {
                LlmError::InvalidResponse("truncated SSE event at EOF".to_string())
            })?;
            if let Some(parsed) = parse_json_sse_event(&data)? {
                yield parsed;
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/deadlines.rs"]
mod stream_deadline_input_tests;
#[cfg(test)]
#[path = "tests/transport.rs"]
mod tests;
