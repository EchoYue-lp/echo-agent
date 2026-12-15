use super::*;
use echo_core::error::{ConfigError, ReactError};
use echo_core::llm::{ChatRequest, LlmClient, Message};
use futures::FutureExt;
use std::panic::AssertUnwindSafe;

fn cannot_send_request() -> Result<RequestBuilder> {
    let client = Client::new();
    if client.post("http://[").build().is_ok() {
        return Err(ReactError::Other(
            "invalid URL fixture unexpectedly built".into(),
        ));
    }
    // URL解析错误保存在原RequestBuilder，send只能返回builder错误，没有TCP/DNS。
    Ok(client.post("http://["))
}

async fn boundary_error(
    timeouts: LlmTimeouts,
    token: Option<CancellationToken>,
) -> Result<ReactError> {
    let future = stream_json_sse(cannot_send_request()?, "test-model".into(), timeouts, token);
    match AssertUnwindSafe(future).catch_unwind().await {
        Ok(Err(error)) => Ok(error),
        Ok(Ok(_)) => Err(ReactError::Other(
            "invalid request unexpectedly returned stream".into(),
        )),
        Err(_) => Err(ReactError::Other(
            "existing stream deadline panicked before returning typed error".into(),
        )),
    }
}

fn require_config(error: ReactError, phase: &str) -> Result<()> {
    match error {
        ReactError::Config(inner) => match inner.as_ref() {
            ConfigError::ConfigFileError(message)
                if message.contains(phase) && message.contains("cannot be represented") =>
            {
                Ok(())
            }
            _ => Err(ReactError::Other(format!(
                "wrong configuration error: {inner}"
            ))),
        },
        other => Err(ReactError::Other(format!(
            "expected {phase} configuration error, got {other}"
        ))),
    }
}

fn require_original_builder_error(error: ReactError) -> Result<()> {
    match error {
        ReactError::Llm(inner) if matches!(inner.as_ref(), LlmError::NetworkError(message) if message.contains("builder")) => {
            Ok(())
        }
        other => Err(ReactError::Other(format!(
            "original builder failure changed: {other}"
        ))),
    }
}

#[tokio::test]
async fn overall_duration_max_is_typed_config_before_transport() -> Result<()> {
    require_config(
        boundary_error(
            LlmTimeouts::default().with_overall_timeout(Duration::MAX),
            None,
        )
        .await?,
        "overall",
    )
}

#[tokio::test]
async fn first_chunk_duration_max_is_typed_config_before_transport() -> Result<()> {
    require_config(
        boundary_error(
            LlmTimeouts::default().with_first_chunk_timeout(Duration::MAX),
            None,
        )
        .await?,
        "first chunk",
    )
}

#[tokio::test]
async fn idle_duration_max_is_typed_config_before_transport() -> Result<()> {
    require_config(
        boundary_error(
            LlmTimeouts::default().with_idle_timeout(Duration::MAX),
            None,
        )
        .await?,
        "idle",
    )
}

#[tokio::test]
async fn disabled_zero_and_valid_timeouts_keep_original_builder_failure() -> Result<()> {
    for timeouts in [
        LlmTimeouts::default(),
        LlmTimeouts::default()
            .without_first_chunk_timeout()
            .without_idle_timeout()
            .without_overall_timeout(),
        LlmTimeouts::default()
            .with_first_chunk_timeout(Duration::ZERO)
            .with_idle_timeout(Duration::ZERO)
            .with_overall_timeout(Duration::ZERO),
    ] {
        require_original_builder_error(boundary_error(timeouts, None).await?)?;
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_request_precedes_extreme_timeout_and_builder_error() -> Result<()> {
    let token = CancellationToken::new();
    token.cancel();
    let error = boundary_error(
        LlmTimeouts::default()
            .with_overall_timeout(Duration::MAX)
            .with_first_chunk_timeout(Duration::MAX)
            .with_idle_timeout(Duration::MAX),
        Some(token),
    )
    .await?;
    match error {
        ReactError::Llm(inner) if matches!(inner.as_ref(), LlmError::NetworkError(message) if message == "LLM stream cancelled") => {
            Ok(())
        }
        other => Err(ReactError::Other(format!(
            "cancellation first cause changed: {other}"
        ))),
    }
}

#[tokio::test]
async fn decoded_u64_max_millis_are_retained_and_checked_without_arbitrary_cap() -> Result<()> {
    for field in ["overall", "first_chunk", "idle"] {
        let mut map = serde_json::Map::new();
        for name in ["request", "first_chunk", "idle", "overall"] {
            map.insert(name.into(), serde_json::Value::Null);
        }
        map.insert(field.into(), serde_json::Value::from(u64::MAX));
        let timeouts: LlmTimeouts = serde_json::from_value(serde_json::Value::Object(map))
            .map_err(|error| LlmError::SerializationError(error.to_string()))?;
        let duration = match field {
            "overall" => timeouts.overall_timeout(),
            "first_chunk" => timeouts.first_chunk_timeout(),
            _ => timeouts.idle_timeout(),
        }
        .ok_or_else(|| ReactError::Other("large decoded duration was silently disabled".into()))?;
        assert_eq!(duration, Duration::from_millis(u64::MAX));
        let representable = tokio::time::Instant::now().checked_add(duration).is_some();
        let error = boundary_error(timeouts, None).await?;
        if representable {
            require_original_builder_error(error)?;
        } else {
            require_config(
                error,
                if field == "first_chunk" {
                    "first chunk"
                } else {
                    field
                },
            )?;
        }
    }
    Ok(())
}

async fn anthropic_error(
    client_timeouts: LlmTimeouts,
    override_timeouts: Option<LlmTimeouts>,
) -> Result<ReactError> {
    let client = super::super::anthropic::AnthropicClient::with_base_url(
        "http://[",
        "test-key",
        "claude-sonnet-4-6",
    )
    .with_timeouts(client_timeouts);
    let mut request = ChatRequest::new(vec![Message::user("hello".into())]);
    request.timeouts = override_timeouts;
    match AssertUnwindSafe(client.chat_stream(request))
        .catch_unwind()
        .await
    {
        Ok(Err(error)) => Ok(error),
        Ok(Ok(_)) => Err(ReactError::Other(
            "invalid public client URL unexpectedly returned stream".into(),
        )),
        Err(_) => Err(ReactError::Other(
            "existing public client timeout panicked".into(),
        )),
    }
}

#[tokio::test]
async fn public_request_override_replaces_invalid_client_timeout() -> Result<()> {
    require_original_builder_error(
        anthropic_error(
            LlmTimeouts::default().with_overall_timeout(Duration::MAX),
            Some(LlmTimeouts::default()),
        )
        .await?,
    )
}

#[tokio::test]
async fn public_request_extreme_override_returns_typed_config() -> Result<()> {
    require_config(
        anthropic_error(
            LlmTimeouts::default(),
            Some(LlmTimeouts::default().with_overall_timeout(Duration::MAX)),
        )
        .await?,
        "overall",
    )
}

#[tokio::test]
async fn original_decoder_rejects_unrepresentable_idle_wait() -> Result<()> {
    let source = futures::stream::pending::<std::result::Result<Vec<u8>, std::io::Error>>();
    let raw = decode_json_sse_bytes(source, Vec::new(), Some(Duration::MAX), None, None, None);
    futures::pin_mut!(raw);
    let outcome = tokio::time::timeout(
        Duration::from_millis(100),
        AssertUnwindSafe(raw.next()).catch_unwind(),
    )
    .await;
    match outcome {
        Ok(Ok(Some(Err(error)))) => require_config(error, "idle"),
        Ok(Err(_)) => Err(ReactError::Other("decoder idle deadline panicked".into())),
        _ => Err(ReactError::Other(
            "unrepresentable idle duration silently became a far-future wait".into(),
        )),
    }
}

#[tokio::test]
async fn original_decoder_preserves_valid_idle_and_overall_timeout_errors() -> Result<()> {
    let duration = Duration::from_millis(20);
    for overall in [false, true] {
        let source = futures::stream::pending::<std::result::Result<Vec<u8>, std::io::Error>>();
        let deadline = tokio::time::Instant::now()
            .checked_add(duration)
            .ok_or_else(|| ReactError::Other("small valid deadline unavailable".into()))?;
        let raw = decode_json_sse_bytes(
            source,
            Vec::new(),
            (!overall).then_some(duration),
            overall.then_some(duration),
            overall.then_some(deadline),
            None,
        );
        futures::pin_mut!(raw);
        let next = raw
            .next()
            .await
            .ok_or_else(|| ReactError::Other("parked source ended".into()))?;
        match next {
            Err(ReactError::Llm(inner))
                if matches!(inner.as_ref(), LlmError::NetworkError(message)
                if message.contains(if overall { "overall timeout after 20ms" } else { "idle timeout after 20ms" })) =>
                {}
            Err(other) => {
                return Err(ReactError::Other(format!(
                    "valid timeout error changed: {other}"
                )));
            }
            Ok(_) => return Err(ReactError::Other("parked source emitted an event".into())),
        }
    }
    Ok(())
}
