//! In-tree Subagent communication tools.
//!
//! `subagent_message` sends one bounded message from a running Subagent to
//! its parent (informational report or blocking clarification request) or to
//! a sibling attempt (queue-only steer), through the uplink channel the
//! dispatcher installed into the invocation's runtime context. Delivery is
//! fire-and-forget: the sender never waits for a reply, so parent/child
//! mutual waiting cannot deadlock a dispatch tree.
//!
//! `subagent_list` returns the bounded set of currently active attempts in
//! the shared control plane so the model can discover sibling execution ids
//! to address.
//!
//! Both tools are no-ops-with-explanation outside a dispatched Subagent
//! invocation (no lineage / no uplink in the ToolContext) instead of failing
//! hard, so a mis-registered agent still produces model-readable feedback.

use crate::agent::subagent::registry::SubagentRegistry;
use crate::tools::{Tool, ToolParameters, ToolResult};
use echo_core::tools::{
    SubagentUplinkKind, SubagentUplinkMessage, SubagentUplinkTarget, ToolContext,
};
use futures::future::BoxFuture;
use serde_json::{Value, json};

/// Upper bound for one message body, in Unicode scalar values.
const MAX_MESSAGE_CHARS: usize = 8_000;
/// Default (and upper) bound for `subagent_list` output size.
const DEFAULT_LIST_LIMIT: usize = 20;

fn bounded_text(value: &str) -> String {
    value.chars().take(MAX_MESSAGE_CHARS).collect()
}

/// 原消息工具的实例级目标边界。默认实例保留独立图消费者的future-task
/// 地址；不消费图的宿主可选择仅向父Agent和实际execution发消息。
pub struct SubagentMessageTool {
    allow_task_targets: bool,
}

impl SubagentMessageTool {
    pub fn new() -> Self {
        Self {
            allow_task_targets: true,
        }
    }

    /// 只允许原父Agent和已存在的execution地址，不改变消息队列/消费边界。
    pub fn invocations_only() -> Self {
        Self {
            allow_task_targets: false,
        }
    }
}

impl Default for SubagentMessageTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for SubagentMessageTool {
    fn name(&self) -> &str {
        "subagent_message"
    }

    fn description(&self) -> &str {
        "Send one message from this Subagent to its dispatching parent or to a \
         sibling attempt. Parent direction supports `report` (informational, \
         keep working) and `escalate` (request clarification; you still keep \
         working — do not wait for the answer). Sibling direction delivers a \
         queue-only note into the sibling's active turn; use `subagent_list` \
         to discover sibling execution ids. Messages are claims, not verified \
         evidence."
    }

    fn parameters(&self) -> serde_json::Value {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "direction": {
                    "type": "string",
                    "enum": ["parent", "sibling"],
                    "description": "Message target: the dispatching parent, or a sibling attempt."
                },
                "text": {
                    "type": "string",
                    "description": "Message body (non-empty, bounded)."
                },
                "intent": {
                    "type": "string",
                    "enum": ["report", "escalate"],
                    "description": "Parent direction only: informational report (default) or blocking clarification request."
                },
                "execution_id": {
                    "type": "string",
                    "description": "Sibling direction only: target a LIVE attempt by its execution id (from subagent_list)."
                },
                "task_id": {
                    "type": "string",
                    "description": "Sibling direction only: target a task in the same plan that has no live attempt yet (exactly one of execution_id / task_id)."
                }
            },
            "required": ["direction", "text"],
            "additionalProperties": false
        });
        if !self.allow_task_targets
            && let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut)
        {
            properties.remove("task_id");
        }
        schema
    }

    fn execute_with_context<'a>(
        &'a self,
        parameters: ToolParameters,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, crate::error::Result<ToolResult>> {
        Box::pin(async move {
            // 检查显式输入而非有效字符串，避免空值或混合地址重新走图分支。
            // 这是宿主选择的能力合同，不是用户交互权限门控。
            if !self.allow_task_targets && parameters.contains_key("task_id") {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "this Subagent message instance does not support task-addressed delivery; use an actual execution_id",
                ).into());
            }
            let Some(lineage) = ctx.subagent_lineage.clone() else {
                return Ok(ToolResult::error(
                    "subagent_message is only available inside a dispatched Subagent",
                ));
            };
            let Some(uplink) = ctx.uplink.clone() else {
                return Ok(ToolResult::error(
                    "no uplink channel is wired for this dispatch; messaging is unavailable",
                ));
            };

            let direction = parameters
                .get("direction")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let text = parameters
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if text.is_empty() {
                return Ok(ToolResult::error("text must be a non-empty string"));
            }
            if text.chars().count() > MAX_MESSAGE_CHARS {
                return Ok(ToolResult::error(format!(
                    "text exceeds {MAX_MESSAGE_CHARS} characters"
                )));
            }
            let text = bounded_text(&text);

            let target = match direction.as_str() {
                "parent" => {
                    let intent = match parameters.get("intent").and_then(Value::as_str) {
                        None | Some("report") => SubagentUplinkKind::Report,
                        Some("escalate") => SubagentUplinkKind::Escalate,
                        Some(other) => {
                            return Ok(ToolResult::error(format!(
                                "invalid intent '{other}' (expected report|escalate)"
                            )));
                        }
                    };
                    SubagentUplinkTarget::Parent { kind: intent, text }
                }
                "sibling" => {
                    let execution_id = parameters
                        .get("execution_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string);
                    let task_id = parameters
                        .get("task_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string);
                    let to = match (execution_id, task_id) {
                        (Some(execution_id), None) => {
                            echo_core::tools::SubagentPeerAddress::ByExecutionId(execution_id)
                        }
                        (None, Some(task_id)) => {
                            echo_core::tools::SubagentPeerAddress::ByTaskId(task_id)
                        }
                        _ => {
                            return Ok(ToolResult::error(if self.allow_task_targets {
                                "sibling direction requires exactly one of execution_id / task_id"
                            } else {
                                "sibling direction requires an actual execution_id"
                            }));
                        }
                    };
                    SubagentUplinkTarget::Sibling { to, text }
                }
                other => {
                    return Ok(ToolResult::error(format!(
                        "invalid direction '{other}' (expected parent|sibling)"
                    )));
                }
            };

            let receipt = uplink(SubagentUplinkMessage {
                from: lineage,
                target,
            })
            .await;

            tracing::debug!(
                tool = "subagent_message",
                status = %receipt.status,
                accepted = receipt.accepted,
                "subagent uplink settled"
            );

            Ok(ToolResult::success(
                json!({
                    "accepted": receipt.accepted,
                    "status": receipt.status,
                    "detail": receipt.detail,
                })
                .to_string(),
            ))
        })
    }
}

pub struct SubagentListTool {
    registry: std::sync::Arc<SubagentRegistry>,
}

impl SubagentListTool {
    pub fn new(registry: std::sync::Arc<SubagentRegistry>) -> Self {
        Self { registry }
    }
}

impl Tool for SubagentListTool {
    fn name(&self) -> &str {
        "subagent_list"
    }

    fn description(&self) -> &str {
        "List the currently active Subagent attempts visible in the shared \
         control plane (bounded). Use the execution ids as `subagent_message` \
         sibling targets."
    }

    fn risk_level(&self) -> echo_core::tools::ToolRiskLevel {
        echo_core::tools::ToolRiskLevel::ReadOnly
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "limit": {
                    "type": "integer",
                    "description": "Maximum entries to return (default 20, max 64)."
                }
            },
            "additionalProperties": false
        })
    }

    fn execute_with_context<'a>(
        &'a self,
        parameters: ToolParameters,
        _ctx: &'a ToolContext,
    ) -> BoxFuture<'a, crate::error::Result<ToolResult>> {
        let registry = self.registry.clone();
        Box::pin(async move {
            let limit = parameters
                .get("limit")
                .and_then(Value::as_u64)
                .map(|value| value as usize)
                .unwrap_or(DEFAULT_LIST_LIMIT);
            let limit = limit.clamp(1, 64);
            let attempts = registry.control_registry().active_snapshot(limit);
            Ok(ToolResult::success(
                json!({
                    "active": attempts
                        .iter()
                        .map(|summary| json!({
                            "execution_id": summary.execution_id,
                            "task_id": summary.task_id,
                            "attempt": summary.attempt,
                            "phase": format!("{:?}", summary.phase),
                        }))
                        .collect::<Vec<_>>(),
                    "count": attempts.len(),
                })
                .to_string(),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_schema_is_complete() {
        let tool = SubagentMessageTool::new();
        let schema = tool.parameters();
        assert!(schema["properties"]["direction"].is_object());
        assert_eq!(schema["required"][0], "direction");
    }

    #[test]
    fn list_schema_has_no_required_fields() {
        let tool = SubagentListTool::new(std::sync::Arc::new(SubagentRegistry::new()));
        let schema = tool.parameters();
        assert!(schema.get("required").is_none());
    }

    fn message_context(uplink: echo_core::tools::SubagentUplinkFn) -> ToolContext {
        ToolContext {
            subagent_lineage: Some(echo_core::tools::SubagentLineage {
                agent_name: Some("sender".into()),
                execution_id: Some("sender-execution".into()),
                parent_agent: Some("coordinator".into()),
                parent_execution_id: Some("parent-execution".into()),
                agent_path: Some("root/sender".into()),
                ..Default::default()
            }),
            uplink: Some(uplink),
            ..Default::default()
        }
    }

    #[test]
    fn invocation_only_schema_keeps_live_targets_and_default_retains_graph_targets() {
        for tool in [SubagentMessageTool::new(), SubagentMessageTool::default()] {
            assert!(tool.parameters().pointer("/properties/task_id").is_some());
        }
        let schema = SubagentMessageTool::invocations_only().parameters();
        assert!(schema.pointer("/properties/task_id").is_none());
        for field in ["direction", "text", "intent", "execution_id"] {
            assert!(
                schema
                    .get("properties")
                    .and_then(|properties| properties.get(field))
                    .is_some(),
                "missing {field}"
            );
        }
        assert_eq!(
            schema.get("additionalProperties"),
            Some(&Value::Bool(false))
        );
    }

    #[tokio::test]
    async fn invocation_only_rejects_every_explicit_task_target_before_uplink()
    -> crate::error::Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let uplink: echo_core::tools::SubagentUplinkFn = Arc::new(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                echo_core::tools::SubagentUplinkReceipt {
                    accepted: true,
                    status: "must_not_queue".into(),
                    detail: "".into(),
                }
            })
        });
        let context = message_context(uplink);
        let tool = SubagentMessageTool::invocations_only();
        for direction in ["parent", "sibling"] {
            for value in [json!("pending-node"), json!(""), Value::Null, json!(7)] {
                let parameters = [
                    ("direction".into(), json!(direction)),
                    ("text".into(), json!("do not enqueue this")),
                    ("task_id".into(), value),
                    ("execution_id".into(), json!("actual-execution")),
                ]
                .into_iter()
                .collect();
                let result = tool.execute_with_context(parameters, &context).await;
                assert!(
                    matches!(result,Err(crate::error::ReactError::Io(error)) if error.kind()==std::io::ErrorKind::Unsupported)
                );
            }
        }
        let context = ToolContext::default();
        let parameters = [("task_id".into(), json!("absent-node"))]
            .into_iter()
            .collect();
        assert!(
            matches!(tool.execute_with_context(parameters,&context).await,Err(crate::error::ReactError::Io(error)) if error.kind()==std::io::ErrorKind::Unsupported)
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "Unsupported addressing must not call an uplink or create a message"
        );
        Ok(())
    }

    #[tokio::test]
    async fn invocation_only_parent_intents_and_live_execution_keep_original_queue_receipts()
    -> crate::error::Result<()> {
        use std::sync::{Arc, Mutex};
        let messages = Arc::new(Mutex::new(Vec::<SubagentUplinkMessage>::new()));
        let observed = Arc::clone(&messages);
        let uplink: echo_core::tools::SubagentUplinkFn = Arc::new(move |message| {
            observed
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(message);
            Box::pin(async {
                echo_core::tools::SubagentUplinkReceipt {
                    accepted: true,
                    status: "queued_at_original_safe_boundary".into(),
                    detail: "accepted is not read or completed".into(),
                }
            })
        });
        let context = message_context(uplink);
        let tool = SubagentMessageTool::invocations_only();
        for intent in ["report", "escalate"] {
            let result = tool
                .execute_with_context(
                    [
                        ("direction".into(), json!("parent")),
                        ("intent".into(), json!(intent)),
                        ("text".into(), json!("原消息🧭")),
                    ]
                    .into_iter()
                    .collect(),
                    &context,
                )
                .await?;
            assert!(result.success);
            let receipt: Value = serde_json::from_str(&result.output)?;
            assert_eq!(receipt.get("accepted"), Some(&Value::Bool(true)));
            assert_eq!(
                receipt.get("status").and_then(Value::as_str),
                Some("queued_at_original_safe_boundary")
            );
        }
        let result = tool
            .execute_with_context(
                [
                    ("direction".into(), json!("sibling")),
                    ("execution_id".into(), json!("actual-peer")),
                    ("text".into(), json!("原消息🧭")),
                ]
                .into_iter()
                .collect(),
                &context,
            )
            .await?;
        assert!(result.success);
        let messages = messages.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(
            messages.len(),
            3,
            "each accepted tool call forwards its original message once"
        );
        assert!(
            matches!(messages.first().map(|message|&message.target),Some(SubagentUplinkTarget::Parent {kind:SubagentUplinkKind::Report,text}) if text=="原消息🧭")
        );
        assert!(
            matches!(messages.get(1).map(|message|&message.target),Some(SubagentUplinkTarget::Parent {kind:SubagentUplinkKind::Escalate,text}) if text=="原消息🧭")
        );
        assert!(
            matches!(messages.get(2).map(|message|&message.target),Some(SubagentUplinkTarget::Sibling {to:echo_core::tools::SubagentPeerAddress::ByExecutionId(id),text}) if id=="actual-peer" && text=="原消息🧭")
        );
        assert!(messages.iter().all(|message|message.from==context.subagent_lineage.clone().unwrap_or_default()));
        Ok(())
    }

    #[tokio::test]
    async fn default_task_target_uses_original_guidance_and_cannot_consume_same_attempt_twice()
    -> crate::error::Result<()> {
        use crate::agent::subagent::{SubagentAttemptIdentity, SubagentStatus};
        use std::sync::Arc;
        let registry = Arc::new(SubagentRegistry::new());
        let control = Arc::clone(registry.control_registry());
        let queued = Arc::clone(&control);
        let uplink: echo_core::tools::SubagentUplinkFn = Arc::new(move |message| {
            let queued = Arc::clone(&queued);
            Box::pin(async move {
                let accepted = match message.target {
                    SubagentUplinkTarget::Sibling {
                        to: echo_core::tools::SubagentPeerAddress::ByTaskId(id),
                        text,
                    } => queued
                        .queue_guidance_scoped("independent-graph", "run", &id, 1, text)
                        .is_ok(),
                    _ => false,
                };
                echo_core::tools::SubagentUplinkReceipt {
                    accepted,
                    status: "original_graph_queue".into(),
                    detail: "queue only".into(),
                }
            })
        });
        let result = SubagentMessageTool::default()
            .execute_with_context(
                [
                    ("direction".into(), json!("sibling")),
                    ("task_id".into(), json!("future-node")),
                    ("text".into(), json!("原图消息")),
                ]
                .into_iter()
                .collect(),
                &message_context(uplink),
            )
            .await?;
        assert!(result.success);
        let receipt: Value = serde_json::from_str(&result.output)?;
        assert_eq!(receipt.get("accepted"), Some(&Value::Bool(true)));
        let identity = SubagentAttemptIdentity::for_runtime_scope(
            "independent-graph",
            "run",
            "future-node",
            "actual-attempt",
            1,
        )
        .map_err(|error| crate::error::ReactError::Other(error.to_string()))?;
        let admission = control
            .admit(identity.clone(), echo_core::agent::CancellationToken::new())
            .map_err(|error| crate::error::ReactError::Other(error.to_string()))?;
        assert_eq!(admission.guidance, vec!["原图消息".to_string()]);
        assert!(
            control
                .admit(identity, echo_core::agent::CancellationToken::new())
                .is_err(),
            "the same attempt cannot reclaim the queued message"
        );
        assert!(
            control
                .queue_guidance_scoped("independent-graph", "run", "future-node", 1, "late")
                .is_err()
        );
        admission.settle(SubagentStatus::Completed);
        Ok(())
    }
}
