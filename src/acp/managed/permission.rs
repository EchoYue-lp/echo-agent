use super::*;
use crate::human_loop::{HumanLoopKind, HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};
use futures::future::BoxFuture;
use std::time::Duration;

/// 将真实工具审批交给原 ACP 客户端。仅接受本次请求提供的一次性选项。
pub struct AcpPermissionProvider {
    session_id: v::SessionId,
    client: ConnectionTo<Client>,
    forms: bool,
}

impl AcpPermissionProvider {
    pub fn new(session_id: v::SessionId, client: ConnectionTo<Client>) -> Self {
        Self {
            session_id,
            client,
            forms: false,
        }
    }
}

impl AcpPermissionProvider {
    /// 只有在客户端协商了表单能力时才发起反向澄清。
    pub fn for_session(context: &AcpSessionContext, client: ConnectionTo<Client>) -> Self {
        Self {
            session_id: context.session_id.clone(),
            client,
            forms: context
                .client_capabilities
                .elicitation
                .as_ref()
                .is_some_and(|e| e.form.is_some()),
        }
    }

    async fn question(&self, req: HumanLoopRequest) -> Result<HumanLoopResponse> {
        let declined = || HumanLoopResponse::Rejected {
            reason: Some("ACP input unavailable".into()),
        };
        if !self.forms {
            return Ok(declined());
        }
        let options = if req.kind == HumanLoopKind::Selection {
            match req.options {
                Some(list) if !list.is_empty() => Some(list),
                _ => return Ok(declined()),
            }
        } else {
            None
        };
        let field = v::StringPropertySchema::new()
            .max_length(4096u32)
            .enum_values(options.clone());
        let schema = v::ElicitationSchema::new().property(
            "answer",
            v::ElicitationPropertySchema::String(field),
            true,
        );
        let scope =
            v::ElicitationScope::Session(v::ElicitationSessionScope::new(self.session_id.clone()));
        let mode = v::ElicitationMode::Form(v::ElicitationFormMode::new(scope, schema));
        let request = v::CreateElicitationRequest::new(mode, req.prompt);
        let limit = req
            .timeout
            .unwrap_or(Duration::from_secs(600))
            .min(Duration::from_secs(600));
        let answer =
            match tokio::time::timeout(limit, self.client.send_request(request).block_task()).await
            {
                Ok(Ok(v)) => v,
                Err(_) => return Ok(HumanLoopResponse::Timeout),
                _ => return Ok(declined()),
            };
        if let v::ElicitationAction::Accept(accepted) = answer.action
            && let Some(fields) = accepted.content
            && let Some(v::ElicitationContentValue::String(text)) = fields.get("answer")
            && text.chars().count() <= 4096
        {
            return match options {
                Some(list) if list.contains(text) => Ok(HumanLoopResponse::Selection {
                    selection: text.clone(),
                    instructions: None,
                }),
                None => Ok(HumanLoopResponse::Text(text.clone())),
                _ => Ok(declined()),
            };
        }
        Ok(declined())
    }
}

impl HumanLoopProvider for AcpPermissionProvider {
    fn request(&self, req: HumanLoopRequest) -> BoxFuture<'_, Result<HumanLoopResponse>> {
        Box::pin(async move {
            if req
                .session_id
                .as_deref()
                .is_some_and(|s| s != self.session_id.0.as_ref())
            {
                return Ok(HumanLoopResponse::Rejected {
                    reason: Some("not an ACP tool approval for this session".into()),
                });
            }
            if req.kind != HumanLoopKind::Approval {
                return self.question(req).await;
            }
            let id = req
                .request_id
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let fields = v::ToolCallUpdateFields::new()
                .title(req.tool_name.unwrap_or(req.prompt))
                .raw_input(req.args);
            let request = v::RequestPermissionRequest::new(
                self.session_id.clone(),
                v::ToolCallUpdate::new(id, fields),
                vec![
                    v::PermissionOption::new(
                        "allow-once",
                        "仅本次允许",
                        v::PermissionOptionKind::AllowOnce,
                    ),
                    v::PermissionOption::new(
                        "reject-once",
                        "拒绝",
                        v::PermissionOptionKind::RejectOnce,
                    ),
                ],
            );
            let timeout = req
                .timeout
                .unwrap_or(Duration::from_secs(600))
                .min(Duration::from_secs(600));
            let response =
                tokio::time::timeout(timeout, self.client.send_request(request).block_task()).await;
            match response {
                Ok(Ok(answer)) if matches!(&answer.outcome,v::RequestPermissionOutcome::Selected(s) if s.option_id.0.as_ref()=="allow-once") => {
                    Ok(HumanLoopResponse::Approved)
                }
                Err(_) => Ok(HumanLoopResponse::Timeout),
                _ => Ok(HumanLoopResponse::Rejected {
                    reason: Some("ACP permission was not granted".into()),
                }),
            }
        })
    }
}
