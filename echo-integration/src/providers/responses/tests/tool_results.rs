use super::*;
use echo_core::llm::types::ImageUrl;

#[test]
fn direct_tool_parts_survive_message_serde_without_text_flattening() -> Result<()> {
    let mut tool = Message::tool_result("call_1".into(), "inspect".into(), "".into());
    tool.content = MessageContent::Parts(vec![
        ContentPart::Text {
            text: "截图🙂".into(),
        },
        ContentPart::ImageUrl {
            image_url: ImageUrl {
                url: "data:image/png;base64,AAAA".into(),
                detail: Some("low".into()),
            },
        },
        ContentPart::File {
            name: "报告.pdf".into(),
            content: "JVBERi0=".into(),
        },
    ]);
    let restored: Message = serde_json::from_value(serde_json::to_value(tool)?)?;
    let input = messages_to_input(&[restored])?;
    assert_eq!(
        input.pointer("/0/call_id").and_then(Value::as_str),
        Some("call_1")
    );
    let output = input
        .pointer("/0/output")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_response("tool Parts must remain an array"))?;
    assert_eq!(
        output
            .iter()
            .filter_map(|part| part.get("type").and_then(Value::as_str))
            .collect::<Vec<_>>(),
        vec!["input_text", "input_image", "input_file"]
    );
    assert_eq!(
        input
            .pointer("/0/output/1/image_url")
            .and_then(Value::as_str),
        Some("data:image/png;base64,AAAA")
    );
    assert_eq!(
        input
            .pointer("/0/output/2/file_data")
            .and_then(Value::as_str),
        Some("data:application/pdf;base64,JVBERi0=")
    );
    Ok(())
}

#[test]
fn orphan_tool_result_and_unknown_role_are_rejected_before_wire() {
    let orphan = Message {
        role: Role::Tool,
        content: MessageContent::Text("result".into()),
        ..Default::default()
    };
    assert!(messages_to_input(&[orphan]).is_err());
    let custom = Message {
        role: Role::Custom("unknown-role".into()),
        content: MessageContent::Text("text".into()),
        ..Default::default()
    };
    assert!(messages_to_input(&[custom]).is_err());
}

#[test]
fn early_final_text_does_not_drop_later_tool_or_unknown_phase() -> Result<()> {
    let full = json!({"id":"interleaved","status":"completed","output":[
        {"type":"message","id":"early","phase":"final_answer","role":"assistant","content":[{"type":"output_text","text":"早候选","annotations":[]}]},
        {"type":"function_call","id":"fc_late","call_id":"late_call","name":"inspect","arguments":"{}","status":"completed"},
        {"type":"message","id":"last","phase":"future-phase","role":"assistant","content":[{"type":"refusal","refusal":"仍为原种类"}]}
    ]});
    let response = response_to_chat(full.clone())?;
    assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
    let mut adapter = ResponsesStreamAdapter::default();
    let chunk = adapter
        .map_event(json!({"type":"response.completed","response":full}))?
        .ok_or_else(|| invalid_response("missing terminal"))?;
    assert_eq!(chunk.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(
        messages_to_input(&[response.message])?
            .pointer("/2/phase")
            .and_then(Value::as_str),
        Some("future-phase")
    );
    Ok(())
}
