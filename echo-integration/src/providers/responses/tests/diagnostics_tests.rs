use super::*;
use crate::providers::client::JsonSseEvent;
use echo_core::error::{LlmError, Result};
use echo_core::llm::LlmApiProtocol;
use futures::StreamExt;
use std::sync::{Arc, Mutex};
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber;
use tracing::{Event, Metadata, Subscriber, span};

#[derive(Clone, Default)]
struct RecordingSubscriber(Arc<Mutex<Vec<Value>>>);

impl Subscriber for RecordingSubscriber {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
    fn event(&self, event: &Event<'_>) {
        if event.metadata().target() != TARGET {
            return;
        }
        struct Receipt(Option<Value>);
        impl Visit for Receipt {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "responses_diagnostic" {
                    self.0 = serde_json::from_str(&format!("{value:?}")).ok();
                }
            }
        }
        let mut receipt = Receipt(None);
        event.record(&mut receipt);
        if let Some(value) = receipt.0
            && let Ok(mut events) = self.0.lock()
        {
            events.push(value);
        }
    }
}

fn config() -> Result<LlmConfig> {
    LlmConfig::for_provider(
        "custom-provider",
        "https://api.deepseek.com",
        "KEY_SECRET",
        "deepseek-flash",
        LlmApiProtocol::Responses,
    )
}

#[test]
fn request_fingerprint_covers_actual_body_without_logging_payload_or_url_credentials() -> Result<()>
{
    let mut config = config()?;
    config.base_url = "https://username:URL_SECRET@api.deepseek.com/private/URL_SECRET?key=QUERY_SECRET#FRAGMENT_SECRET".into();
    let body = json!({"model":"deepseek-flash","input":[{"role":"user","content":[
        {"type":"input_text","text":"BODY_SECRET中文🙂"},
        {"type":"input_image","image_url":"IMAGE_SECRET"}]}],
        "tools":[{"type":"function","name":"read_file","description":"DESCRIPTION_SECRET",
            "strict":false,"parameters":{"type":"object","properties":{"path":{"type":"string","default":"DEFAULT_SECRET"}}}}],
        "user":"USER_SECRET","instructions":"INSTRUCTION_SECRET","reasoning":{"effort":"low"},"stream":true});
    let summary = request_summary(&config, &body);
    let text = summary.to_string();
    for secret in [
        "KEY_SECRET",
        "URL_SECRET",
        "QUERY_SECRET",
        "FRAGMENT_SECRET",
        "BODY_SECRET",
        "IMAGE_SECRET",
        "DESCRIPTION_SECRET",
        "DEFAULT_SECRET",
        "USER_SECRET",
        "INSTRUCTION_SECRET",
    ] {
        assert!(!text.contains(secret), "diagnostic leaked {secret}");
    }
    assert_eq!(summary.get("tool_count"), Some(&json!(1)));
    assert_eq!(
        summary.pointer("/input_part_types/input_image"),
        Some(&json!(1))
    );
    assert_eq!(
        summary.pointer("/request_fingerprint/sha256"),
        Some(&json!(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&body)?)
        )))
    );
    assert_eq!(
        summary.pointer("/request_fingerprint/serialized_bytes"),
        Some(&json!(serde_json::to_vec(&body)?.len()))
    );
    Ok(())
}

#[test]
fn reasoning_shape_exposes_counts_without_replaying_payloads() {
    let item = item_summary(&json!({
        "type":"reasoning","encrypted_content":"SEALED_SECRET",
        "summary":[{"type":"summary_text","text":"SUMMARY_SECRET"}],
        "content":[{"type":"reasoning_text","text":"TEXT_SECRET"}]
    }));
    assert_eq!(item.get("content_parts"), Some(&json!(1)));
    assert_eq!(item.get("summary_parts"), Some(&json!(1)));
    assert_eq!(item.get("encrypted_content_present"), Some(&json!(true)));
    assert!(!item.to_string().contains("SECRET"));
    for empty in [json!(null), json!("")] {
        assert_eq!(
            item_summary(&json!({"type":"reasoning","encrypted_content":empty}))
                .get("encrypted_content_present"),
            Some(&json!(false))
        );
    }
}

#[test]
fn phases_preserve_missing_null_empty_unknown_and_unicode_without_unbounded_text() {
    assert_eq!(phase(None), json!({"kind":"missing"}));
    assert_eq!(phase(Some(&Value::Null)), json!({"kind":"null"}));
    assert_eq!(phase(Some(&json!(""))).get("value"), Some(&json!("")));
    let raw = "未来阶段🙂".repeat(100);
    let full = json!(raw);
    let recorded = phase(Some(&full));
    assert_eq!(
        recorded.get("characters"),
        Some(&json!(raw.chars().count()))
    );
    assert_eq!(
        recorded
            .get("value")
            .and_then(Value::as_str)
            .map(|text| text.chars().count()),
        Some(MAX_LABEL)
    );
    assert_eq!(
        phase(Some(&json!(false))).get("kind"),
        Some(&json!("invalid"))
    );
}

#[tokio::test]
async fn actual_adapter_logs_conflicting_phases_and_keeps_original_failure() -> Result<()> {
    let recorder = RecordingSubscriber::default();
    let events = recorder.0.clone();
    let outcome = async {
        let diagnostic = ResponsesDiagnostics::start(&config()?, &json!({"input":"BODY_SECRET","stream":true}));
        let wire = futures::stream::iter([
            Ok(JsonSseEvent::Data(json!({"type":"response.created","sequence_number":0,"response":{"id":"NATIVE_SECRET","model":"deepseek-flash","status":"in_progress"}}))),
            Ok(JsonSseEvent::Data(json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"id":"ITEM_SECRET","type":"message","phase":"commentary","content":[]}}))),
            Ok(JsonSseEvent::Data(json!({"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":{"id":"ITEM_SECRET","type":"message","phase":"final_answer","content":[{"type":"output_text","text":"BODY_SECRET"}]}}))),
        ]);
        let chunks = super::super::stream::adapt_responses_stream(wire, "custom-provider".into(), Some(diagnostic)).collect::<Vec<_>>().await;
        Ok::<_, echo_core::error::ReactError>(chunks)
    }.with_subscriber(recorder).await?;
    let original = outcome
        .into_iter()
        .find_map(std::result::Result::err)
        .ok_or_else(|| LlmError::InvalidResponse("original phase conflict was swallowed".into()))?;
    assert!(original.to_string().contains("Responses raw phase changed"));
    let receipts = events
        .lock()
        .map_err(|_| LlmError::InvalidResponse("recorded log lock poisoned".into()))?;
    let end = receipts
        .iter()
        .find(|row| row.get("stage") == Some(&json!("adapter_error")))
        .ok_or_else(|| LlmError::InvalidResponse("adapter failure diagnostic missing".into()))?;
    assert_eq!(end.pointer("/detail/event_count"), Some(&json!(3)));
    let conflict = end
        .pointer("/detail/last_events")
        .and_then(Value::as_array)
        .and_then(|events| events.last())
        .ok_or_else(|| LlmError::InvalidResponse("phase event missing".into()))?;
    assert_eq!(
        conflict.pointer("/previous_phase/value"),
        Some(&json!("commentary"))
    );
    assert_eq!(
        conflict.pointer("/item/phase/value"),
        Some(&json!("final_answer"))
    );
    assert_eq!(conflict.get("phase_changed"), Some(&json!(true)));
    let trace = end.get("trace_id");
    assert!(trace.and_then(Value::as_str).is_some());
    assert!(receipts.iter().all(|row| row.get("trace_id") == trace));
    let all = serde_json::to_string(&*receipts)?;
    for secret in ["KEY_SECRET", "BODY_SECRET", "NATIVE_SECRET", "ITEM_SECRET"] {
        assert!(!all.contains(secret));
    }
    assert_eq!(
        receipts
            .iter()
            .filter(|row| row.get("stage") == Some(&json!("adapter_error")))
            .count(),
        1
    );
    assert!(
        !receipts
            .iter()
            .any(|row| row.get("stage") == Some(&json!("consumer_dropped")))
    );
    Ok(())
}

#[test]
fn token_frames_are_bounded_and_late_phase_conflict_survives_the_log_cap() -> Result<()> {
    let mut diagnostic = ResponsesDiagnostics::start(&config()?, &json!({"stream":true}));
    let phases = HashMap::from([("item".to_string(), "commentary".to_string())]);
    for index in 0..1000_u64 {
        diagnostic.event(&json!({"type":"response.output_text.delta","item_id":"item","output_index":0,"content_index":0,"sequence_number":index,"delta":"TOKEN_SECRET"}),&phases,&HashMap::new());
    }
    assert_eq!(diagnostic.emitted, 1);
    assert_eq!(diagnostic.suppressed, 999);
    for index in 0..150_u64 {
        diagnostic.event(
            &json!({"type":"response.content_part.done","output_index":index}),
            &phases,
            &HashMap::new(),
        );
    }
    let emitted = diagnostic.emitted;
    diagnostic.event(&json!({"type":"response.output_item.done","output_index":0,"item":{"id":"item","type":"message","phase":"final_answer","content":[{"type":"output_text","text":"TOKEN_SECRET"}]}}),&phases,&HashMap::new());
    assert_eq!(diagnostic.emitted, emitted.saturating_add(1));
    assert_eq!(diagnostic.tail.len(), MAX_TAIL);
    assert_eq!(
        diagnostic
            .tail
            .back()
            .and_then(|row| row.get("phase_changed")),
        Some(&json!(true))
    );
    assert!(!serde_json::to_string(&diagnostic.tail)?.contains("TOKEN_SECRET"));
    diagnostic.finish("test_finished", false);
    Ok(())
}
