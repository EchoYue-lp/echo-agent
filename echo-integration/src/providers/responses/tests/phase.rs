use super::*;
#[test]
fn provider_native_responses_rejects_known_phase_change() -> Result<()> {
    let mut adapter = ResponsesStreamAdapter::default();
    adapter.map_event(json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_1","type":"message","phase":"commentary","content":[]}}))?;
    let changed=adapter.map_event(json!({"type":"response.output_item.done","output_index":0,"item":{"id":"msg_1","type":"message","phase":"final_answer","content":[{"type":"output_text","text":"done"}]}}));
    assert!(changed.is_err());
    Ok(())
}

#[test]
fn empty_in_progress_is_provisional_and_confirmed_phase_cannot_change() -> Result<()> {
    for phase in ["commentary", "final_answer"] {
        let mut adapter = ResponsesStreamAdapter::default();
        adapter.map_event(
            json!({"type":"response.created","response":{"id":"r","status":"in_progress"}}),
        )?;
        adapter.map_event(json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"m","phase":"final_answer","status":"in_progress","content":[]}}))?;
        let delta=adapter.map_event(json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":"abc"}))?.ok_or_else(||invalid_response("missing delta"))?;
        let first = delta
            .delta
            .assistant_blocks
            .iter()
            .flatten()
            .next()
            .ok_or_else(|| invalid_response("missing text block"))?;
        assert_eq!(first.phase, AssistantPhase::Unknown);
        assert!(
            first
                .provider_source
                .as_ref()
                .is_some_and(|s| s.phase.is_none())
        );
        adapter.map_event(json!({"type":"response.output_text.done","item_id":"m","output_index":0,"content_index":0,"text":"abc"}))?;
        let done = |p: &str| json!({"type":"response.output_item.done","output_index":0,"item":{"id":"m","type":"message","status":"completed","phase":p,"role":"assistant","content":[{"type":"output_text","text":"abc"}]}});
        let confirmation = adapter
            .map_event(done(phase))?
            .ok_or_else(|| invalid_response("missing phase"))?;
        assert!(
            confirmation
                .delta
                .assistant_blocks
                .iter()
                .flatten()
                .any(|b| b.delta.is_empty() && b.phase == assistant_phase(Some(&json!(phase))))
        );
        assert!(adapter.validate_transport_end("EOF").is_err());
        assert!(adapter.map_event(done("partial_answer")).is_err());
    }
    Ok(())
}
