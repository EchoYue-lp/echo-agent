//! 将已解析的思考能力转换为请求字段，Messages 的块结构由协议目录处理。

use echo_core::llm::types::ThinkingTypeBlock;
use echo_core::llm::{ThinkingConfig, ThinkingLevel, ThinkingProtocol};

/// Chat wire fields derived from a [`ThinkingConfig`].
#[derive(Default, Debug)]
pub struct ThinkingWireFields {
    /// `reasoning_effort` (OpenAI / DeepSeek / Azure / Gemini-compat / GLM-5.x).
    pub reasoning_effort: Option<String>,
    /// `enable_thinking` (Qwen3).
    pub enable_thinking: Option<bool>,
    /// `thinking_budget` (Qwen3).
    pub thinking_budget: Option<u32>,
    /// `thinking:{type}` (Kimi 2.6 toggle and GLM-5.2+ companion).
    pub thinking_type: Option<ThinkingTypeBlock>,
    /// Whether to drop `temperature` (o-series / GPT-5 reasoning models reject it).
    pub drop_temperature: bool,
}

/// Chat 请求的严格适配入口。显式配置无法表达时返回错误，而非 warn/drop。
pub fn translate_chat_thinking(
    model_name: &str,
    provider: &str,
    thinking_protocol: ThinkingProtocol,
    thinking: &Option<ThinkingConfig>,
) -> echo_core::error::Result<ThinkingWireFields> {
    use echo_core::error::LlmError;
    let controls = echo_core::llm::capabilities::ChatControls::resolve(provider, model_name);
    let unsupported = |reason: &str| {
        LlmError::SerializationError(format!(
            "Chat Completions thinking for {provider}/{model_name}: {reason}"
        ))
    };
    let Some(cfg) = thinking else {
        return Ok(ThinkingWireFields {
            drop_temperature: controls.completion_tokens
                && thinking_protocol == ThinkingProtocol::OpenaiReasoningEffort,
            ..Default::default()
        });
    };
    if matches!(cfg, ThinkingConfig::BudgetTokens(0)) {
        return Err(
            unsupported("reasoning budget must be positive; use Disabled to disable").into(),
        );
    }
    let disabled = matches!(
        cfg,
        ThinkingConfig::Disabled | ThinkingConfig::Level(ThinkingLevel::None)
    );
    let effort = || {
        if disabled {
            "none"
        } else {
            cfg.to_reasoning_effort().unwrap_or("high")
        }
    };
    if let Some(accepted) = controls.allowed_efforts
        && thinking_protocol == ThinkingProtocol::OpenaiReasoningEffort
    {
        let level = effort();
        if !accepted.contains(&level) {
            return Err(
                unsupported("model does not support the requested reasoning_effort").into(),
            );
        }
        return Ok(ThinkingWireFields {
            reasoning_effort: Some(level.into()),
            ..Default::default()
        });
    }
    match thinking_protocol {
        ThinkingProtocol::None
        | ThinkingProtocol::ModelManaged
        | ThinkingProtocol::AnthropicAdaptive
        | ThinkingProtocol::AnthropicEffort
        | ThinkingProtocol::AnthropicThinkingBudget => Err(unsupported(
            "resolved model/protocol exposes no compatible request-side control",
        )
        .into()),
        ThinkingProtocol::OllamaThink => {
            // /v1/chat/completions 与 /api/chat 不同：前者使用 reasoning_effort。
            // bool-only 模型 recognized effort -> true；none -> false；GPT-OSS
            // 仅 low/medium/high，无法兑现 max 时显式拒绝。
            let level = effort();
            if controls.limited_effort
                && !matches!(
                    level,
                    "none" | "low" | "medium" | "high" | "minimal" | "xhigh"
                )
            {
                return Err(unsupported("GPT-OSS supports low/medium/high (and documented compatibility aliases), not max").into());
            }
            Ok(ThinkingWireFields {
                reasoning_effort: Some(level.into()),
                ..Default::default()
            })
        }
        ThinkingProtocol::OpenaiReasoningEffort => {
            if disabled && controls.thinking_required {
                return Err(unsupported("this reasoning model has no none/off switch").into());
            }
            Ok(ThinkingWireFields {
                reasoning_effort: Some(effort().into()),
                drop_temperature: controls.completion_tokens
                    && thinking_protocol == ThinkingProtocol::OpenaiReasoningEffort,
                ..Default::default()
            })
        }
        ThinkingProtocol::DeepseekReasoningEffort => {
            let level = cfg.deepseek_effort();
            Ok(ThinkingWireFields {
                thinking_type: Some(ThinkingTypeBlock {
                    block_type: if disabled { "disabled" } else { "enabled" }.into(),
                }),
                reasoning_effort: (!disabled).then(|| level.into()),
                drop_temperature: !disabled,
                ..Default::default()
            })
        }
        ThinkingProtocol::GlmReasoningEffort => {
            if controls.restricted_effort {
                let level = cfg.to_glm_reasoning_effort().unwrap_or("max");
                if !matches!(level, "low" | "high" | "max") {
                    return Err(unsupported(
                        "this GLM model only accepts enabled thinking with low/high/max",
                    )
                    .into());
                }
            }
            Ok(ThinkingWireFields {
                thinking_type: Some(ThinkingTypeBlock {
                    block_type: if disabled { "disabled" } else { "enabled" }.into(),
                }),
                reasoning_effort: (!disabled)
                    .then(|| cfg.to_glm_reasoning_effort().unwrap_or("high").into()),
                ..Default::default()
            })
        }
        ThinkingProtocol::EnableThinkingFlag => {
            if disabled && controls.thinking_required {
                return Err(unsupported("this model cannot disable thinking").into());
            }
            if controls.toggle_with_effort {
                return Ok(ThinkingWireFields {
                    enable_thinking: Some(!disabled),
                    reasoning_effort: (!disabled
                        && !matches!(cfg, ThinkingConfig::BudgetTokens(_)))
                    .then(|| effort().into()),
                    thinking_budget: if let ThinkingConfig::BudgetTokens(n) = cfg {
                        Some(*n)
                    } else {
                        None
                    },
                    ..Default::default()
                });
            }
            Ok(ThinkingWireFields {
                enable_thinking: Some(!disabled),
                thinking_budget: if let ThinkingConfig::BudgetTokens(n) = cfg {
                    Some(*n)
                } else {
                    None
                },
                ..Default::default()
            })
        }
        ThinkingProtocol::ThinkingType => {
            if !matches!(
                cfg,
                ThinkingConfig::Disabled
                    | ThinkingConfig::Level(ThinkingLevel::None | ThinkingLevel::High)
            ) {
                return Err(
                    unsupported("this model only supports a thinking on/off toggle").into(),
                );
            }
            Ok(ThinkingWireFields {
                thinking_type: Some(ThinkingTypeBlock {
                    block_type: if disabled { "disabled" } else { "enabled" }.into(),
                }),
                ..Default::default()
            })
        }
    }
}

#[cfg(test)]
#[path = "tests/thinking_tests.rs"]
mod tests;
