use super::*;
use echo_core::llm::types::Message;

fn sys(t: &str) -> Message {
    Message::system(t.to_string())
}
fn user(t: &str) -> Message {
    Message::user(t.to_string())
}
fn rt(t: &str) -> Message {
    Message::user(format!("[runtime_context:{t}]"))
}

#[test]
fn plan_skips_runtime_context_in_breakpoints() {
    let msgs = vec![
        sys("You are Echo Agent"),
        user("h1"),
        user("h2"),
        user("h3"),
        user("h4"),
        rt("turn\ncwd: /tmp"),
    ];
    let tools = vec![];
    let layout = PromptCacheLayout::from_messages(&msgs, &tools);
    let plan = AnthropicCachePlan::from_layout(&layout);
    // runtime_context should not appear in breakpoints
    assert!(
        !plan
            .breakpoints
            .iter()
            .any(|b| matches!(b, BreakpointTarget::HistoryIndex(i) if *i >= layout.history.len()))
    );
    assert!(plan.has_history_last_stable());
    assert!(!plan.has(BreakpointTarget::ToolsLastTool));
}

#[test]
fn plan_truncates_to_four_breakpoints() {
    // 10 history messages → eligible for full breakpoint set
    let msgs: Vec<Message> = (0..10).map(|i| user(&format!("h{i}"))).collect();
    let tools = vec![];
    let layout = PromptCacheLayout::from_messages(&msgs, &tools);
    let plan = AnthropicCachePlan::from_layout(&layout);
    assert!(plan.breakpoints.len() <= 4);
}

#[test]
fn no_history_breakpoints_for_short_conversation() {
    let msgs = vec![sys("S"), user("only one")];
    let tools = vec![];
    let layout = PromptCacheLayout::from_messages(&msgs, &tools);
    let plan = AnthropicCachePlan::from_layout(&layout);
    // only 1 history message → no history breakpoints
    assert!(
        !plan
            .breakpoints
            .iter()
            .any(|b| matches!(b, BreakpointTarget::HistoryIndex(_)))
    );
    // HistoryLastStable should still be present (non-empty history)
    assert!(plan.has_history_last_stable());
}

#[test]
fn system_and_tools_breakpoints_when_present() {
    let msgs = vec![sys("S")];
    let tools = vec![echo_core::llm::types::ToolDefinition {
        tool_type: "function".to_string(),
        function: echo_core::llm::types::FunctionSpec {
            name: "test_tool".to_string(),
            description: "A test tool".to_string(),
            parameters: serde_json::json!({}),
            strict: None,
        },
    }];
    let layout = PromptCacheLayout::from_messages(&msgs, &tools);
    let plan = AnthropicCachePlan::from_layout(&layout);
    assert!(plan.has_system_breakpoint);
    assert!(plan.has_tool_breakpoint);
}

#[test]
fn from_layout_or_default_falls_back_when_none() {
    let plan = AnthropicCachePlan::from_layout_or_default(None);
    assert!(plan.breakpoints.is_empty());
    assert!(plan.has_system_breakpoint);
    assert!(plan.has_tool_breakpoint);
}
