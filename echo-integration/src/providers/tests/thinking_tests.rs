use super::*;
use echo_core::llm::ThinkingLevel;
use echo_core::llm::capabilities::{ModelProfile, ProviderCapabilities};

fn translate(
    model: &str,
    provider: &str,
    thinking: Option<ThinkingConfig>,
) -> echo_core::error::Result<ThinkingWireFields> {
    let protocol = ModelProfile::new(model, provider, ProviderCapabilities::openai_compatible())
        .thinking_protocol;
    translate_chat_thinking(model, provider, protocol, &thinking)
}

#[test]
fn gpt5_high_maps_to_reasoning_effort_and_drops_temperature() -> echo_core::error::Result<()> {
    let r = translate(
        "gpt-5.6-sol",
        "openai",
        Some(ThinkingConfig::Level(ThinkingLevel::High)),
    )?;
    assert_eq!(r.reasoning_effort.as_deref(), Some("high"));
    assert!(r.enable_thinking.is_none());
    assert!(r.thinking_budget.is_none());
    assert!(r.thinking_type.is_none());
    assert!(
        r.drop_temperature,
        "GPT-5 reasoning models must drop temperature (would 400)"
    );
    Ok(())
}

#[test]
fn restricted_levels_reject_unsupported_effort() {
    assert!(
        translate(
            "gemini-3-pro",
            "google",
            Some(ThinkingConfig::Level(ThinkingLevel::Minimal))
        )
        .is_err()
    );
}

#[test]
fn openai_xhigh_effort() -> echo_core::error::Result<()> {
    let r = translate(
        "gpt-5.6-sol",
        "openai",
        Some(ThinkingConfig::Level(ThinkingLevel::Xhigh)),
    )?;
    assert_eq!(r.reasoning_effort.as_deref(), Some("xhigh"));
    Ok(())
}

#[test]
fn openai_max_is_not_collapsed_to_xhigh() -> echo_core::error::Result<()> {
    let r = translate(
        "gpt-5.6-sol",
        "openai",
        Some(ThinkingConfig::Level(ThinkingLevel::Max)),
    )?;
    assert_eq!(r.reasoning_effort.as_deref(), Some("max"));
    Ok(())
}

#[test]
fn deepseek_uses_reasoning_effort_and_thinking_type_enabled() -> echo_core::error::Result<()> {
    // DeepSeek-V3.2+ uses BOTH reasoning_effort AND thinking:{type:"enabled"}
    // per the official API spec. The thinking.type toggle is the on/off
    // switch; reasoning_effort controls intensity (high/max only).
    let r = translate(
        "deepseek-v4",
        "deepseek",
        Some(ThinkingConfig::Level(ThinkingLevel::High)),
    )?;
    assert_eq!(r.reasoning_effort.as_deref(), Some("high"));
    assert!(
        r.thinking_type.is_some(),
        "DeepSeek must send thinking.type alongside reasoning_effort"
    );
    assert_eq!(
        r.thinking_type
            .as_ref()
            .map(|block| block.block_type.as_str()),
        Some("enabled"),
        "thinking.type must be 'enabled' for high effort"
    );
    assert!(r.enable_thinking.is_none());
    assert!(r.drop_temperature);
    Ok(())
}

#[test]
fn deepseek_disabled_sends_thinking_type_disabled_no_reasoning_effort()
-> echo_core::error::Result<()> {
    // When thinking is disabled, DeepSeek must use thinking:{type:"disabled"}
    // WITHOUT reasoning_effort. Sending ANY reasoning_effort value (even
    // "low") engages the thinking loop because the server maps low→high.
    let r = translate(
        "deepseek-v4-pro",
        "deepseek",
        Some(ThinkingConfig::Disabled),
    )?;
    assert!(
        r.reasoning_effort.is_none(),
        "DeepSeek disabled: must NOT send reasoning_effort (any value engages thinking)"
    );
    assert!(
        r.thinking_type.is_some(),
        "DeepSeek disabled: must send thinking.type"
    );
    assert_eq!(
        r.thinking_type
            .as_ref()
            .map(|block| block.block_type.as_str()),
        Some("disabled"),
        "thinking.type must be 'disabled'"
    );
    assert!(
        !r.drop_temperature,
        "non-thinking mode must keep temperature"
    );
    Ok(())
}

#[test]
fn declared_chat_effort_maps_xhigh_to_supported_high() -> echo_core::error::Result<()> {
    let r = translate(
        "deepseek-v4-pro",
        "deepseek",
        Some(ThinkingConfig::Level(ThinkingLevel::Xhigh)),
    )?;
    assert_eq!(r.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(
        r.thinking_type
            .as_ref()
            .map(|block| block.block_type.as_str()),
        Some("enabled")
    );
    assert!(r.drop_temperature);
    Ok(())
}

#[test]
fn deepseek_low_remains_low() -> echo_core::error::Result<()> {
    let r = translate(
        "deepseek-v4-pro",
        "deepseek",
        Some(ThinkingConfig::Level(ThinkingLevel::Low)),
    )?;
    assert_eq!(r.reasoning_effort.as_deref(), Some("low"));
    assert_eq!(
        r.thinking_type
            .as_ref()
            .map(|block| block.block_type.as_str()),
        Some("enabled")
    );
    Ok(())
}

#[test]
fn deepseek_medium_clamps_to_high() -> echo_core::error::Result<()> {
    let r = translate(
        "deepseek-v4-pro",
        "deepseek",
        Some(ThinkingConfig::Level(ThinkingLevel::Medium)),
    )?;
    assert_eq!(r.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(
        r.thinking_type
            .as_ref()
            .map(|block| block.block_type.as_str()),
        Some("enabled")
    );
    Ok(())
}

#[test]
fn deepseek_budget_tokens_low_uses_low() -> echo_core::error::Result<()> {
    let r = translate(
        "deepseek-v4-pro",
        "deepseek",
        Some(ThinkingConfig::BudgetTokens(2000)),
    )?;
    assert_eq!(r.reasoning_effort.as_deref(), Some("low"));
    assert_eq!(
        r.thinking_type
            .as_ref()
            .map(|block| block.block_type.as_str()),
        Some("enabled")
    );
    Ok(())
}

#[test]
fn deepseek_via_dashscope_uses_enable_thinking() -> echo_core::error::Result<()> {
    // CRITICAL: the SAME deepseek-v4-pro model, hosted on Alibaba Cloud
    // Model Studio (Bailian / DashScope), uses `enable_thinking` — NOT
    // reasoning_effort. Provider takes precedence over model name.
    // Verified: https://help.aliyun.com/zh/model-studio/deep-thinking
    let r = translate(
        "deepseek-v4-pro",
        "dashscope",
        Some(ThinkingConfig::Level(ThinkingLevel::High)),
    )?;
    assert_eq!(r.enable_thinking, Some(true));
    assert!(
        r.reasoning_effort.is_none(),
        "DeepSeek via DashScope must use enable_thinking, not reasoning_effort"
    );
    assert!(!r.drop_temperature);
    Ok(())
}

#[test]
fn qwen_via_aliyun_provider_alias_uses_enable_thinking() -> echo_core::error::Result<()> {
    // Any alias of the Bailian provider must resolve to enable_thinking.
    let r = translate(
        "qwen3-max",
        "aliyun",
        Some(ThinkingConfig::BudgetTokens(4096)),
    )?;
    assert_eq!(r.enable_thinking, Some(true));
    assert_eq!(r.thinking_budget, Some(4096));
    assert!(r.reasoning_effort.is_none());
    Ok(())
}

#[test]
fn qwen3_enable_thinking_flag() -> echo_core::error::Result<()> {
    let r = translate(
        "qwen3-235b-a22b",
        "dashscope",
        Some(ThinkingConfig::Level(ThinkingLevel::Medium)),
    )?;
    assert!(r.reasoning_effort.is_none());
    assert_eq!(r.enable_thinking, Some(true));
    assert!(r.thinking_budget.is_none());
    assert!(!r.drop_temperature);
    Ok(())
}

#[test]
fn qwen3_budget_tokens_emits_thinking_budget() -> echo_core::error::Result<()> {
    let r = translate(
        "qwen3-max",
        "dashscope",
        Some(ThinkingConfig::BudgetTokens(8000)),
    )?;
    assert_eq!(r.thinking_budget, Some(8000));
    assert_eq!(r.enable_thinking, Some(true));
    Ok(())
}

#[test]
fn kimi_26_uses_thinking_type_block_only() -> echo_core::error::Result<()> {
    let r = translate(
        "kimi-k2.6",
        "moonshot",
        Some(ThinkingConfig::Level(ThinkingLevel::High)),
    )?;
    assert!(r.thinking_type.is_some());
    assert_eq!(
        r.thinking_type
            .as_ref()
            .map(|block| block.block_type.as_str()),
        Some("enabled")
    );
    assert!(
        r.reasoning_effort.is_none(),
        "Kimi K2.6 exposes a toggle, not an effort level"
    );
    assert!(r.enable_thinking.is_none());
    assert!(!r.drop_temperature);
    Ok(())
}

#[test]
fn kimi_26_disabled_emits_disabled_type() -> echo_core::error::Result<()> {
    let r = translate("kimi-k2.6", "moonshot", Some(ThinkingConfig::Disabled))?;
    assert_eq!(
        r.thinking_type
            .as_ref()
            .map(|block| block.block_type.as_str()),
        Some("disabled")
    );
    Ok(())
}

#[test]
fn glm_52_uses_reasoning_effort_and_thinking_type() -> echo_core::error::Result<()> {
    // GLM-5.2: reasoning_effort (max/xhigh/high/...) + thinking.type.
    let r = translate(
        "glm-5.2",
        "zhipu",
        Some(ThinkingConfig::Level(ThinkingLevel::Xhigh)),
    )?;
    assert_eq!(r.reasoning_effort.as_deref(), Some("xhigh"));
    assert!(r.thinking_type.is_some());
    assert_eq!(
        r.thinking_type
            .as_ref()
            .map(|block| block.block_type.as_str()),
        Some("enabled")
    );
    Ok(())
}

#[test]
fn unsupported_explicit_thinking_is_rejected() {
    assert!(translate("gpt-4o", "openai", Some(ThinkingConfig::medium())).is_err());
}

#[test]
fn chat_uses_effort_for_declared_local_thinking() -> echo_core::error::Result<()> {
    let fields = translate_chat_thinking(
        "gpt-oss:20b",
        "ollama",
        ThinkingProtocol::OllamaThink,
        &Some(ThinkingConfig::medium()),
    )?;
    assert_eq!(fields.reasoning_effort.as_deref(), Some("medium"));
    Ok(())
}

#[test]
fn none_thinking_emits_no_wire_fields() -> echo_core::error::Result<()> {
    let fields = translate_chat_thinking(
        "gpt-5.6-sol",
        "openai",
        ThinkingProtocol::OpenaiReasoningEffort,
        &None,
    )?;
    assert!(fields.reasoning_effort.is_none() && fields.thinking_type.is_none());
    assert!(fields.drop_temperature);
    Ok(())
}
#[test]
fn strict_chat_thinking_uses_vendor_transport_not_native_ollama() -> echo_core::error::Result<()> {
    let ollama = translate_chat_thinking(
        "qwen3:32b",
        "ollama",
        ThinkingProtocol::OllamaThink,
        &Some(ThinkingConfig::Disabled),
    )?;
    assert_eq!(ollama.reasoning_effort.as_deref(), Some("none"));
    assert!(ollama.thinking_type.is_none());
    let deepseek = translate_chat_thinking(
        "deepseek-v4-pro",
        "deepseek",
        ThinkingProtocol::DeepseekReasoningEffort,
        &Some(ThinkingConfig::Level(ThinkingLevel::Xhigh)),
    )?;
    assert_eq!(deepseek.reasoning_effort.as_deref(), Some("high"));
    let qwen = translate_chat_thinking(
        "qwen3-plus",
        "bailian",
        ThinkingProtocol::EnableThinkingFlag,
        &Some(ThinkingConfig::BudgetTokens(4096)),
    )?;
    assert_eq!(qwen.enable_thinking, Some(true));
    assert_eq!(qwen.thinking_budget, Some(4096));
    assert!(
        translate_chat_thinking(
            "glm-5.3",
            "zhipu",
            ThinkingProtocol::GlmReasoningEffort,
            &Some(ThinkingConfig::Disabled)
        )
        .is_err()
    );
    assert!(
        translate_chat_thinking(
            "custom",
            "custom",
            ThinkingProtocol::None,
            &Some(ThinkingConfig::medium())
        )
        .is_err()
    );
    assert!(
        translate_chat_thinking(
            "managed",
            "custom",
            ThinkingProtocol::ModelManaged,
            &Some(ThinkingConfig::Disabled)
        )
        .is_err()
    );
    Ok(())
}
#[test]
fn strict_chat_thinking_respects_resolved_negative_and_qwen_exact_conditions()
-> echo_core::error::Result<()> {
    for provider in ["custom", "gemini", "ollama"] {
        for protocol in [ThinkingProtocol::None, ThinkingProtocol::ModelManaged] {
            assert!(
                translate_chat_thinking(
                    "gemini-2.5-flash",
                    provider,
                    protocol,
                    &Some(ThinkingConfig::medium())
                )
                .is_err()
            );
        }
    }
    for model in [
        "qwen3.8-2.4t-a95b",
        "qwen3.7-max-preview",
        "qwen3.7-max-2026-05-17",
    ] {
        assert!(
            translate_chat_thinking(
                model,
                "bailian",
                ThinkingProtocol::EnableThinkingFlag,
                &Some(ThinkingConfig::Disabled)
            )
            .is_err()
        );
    }
    // 同一模型名不覆盖其它服务显式提供的能力事实。
    let custom = translate_chat_thinking(
        "qwen3.7-max-preview",
        "custom",
        ThinkingProtocol::EnableThinkingFlag,
        &Some(ThinkingConfig::Disabled),
    )?;
    assert_eq!(custom.enable_thinking, Some(false));
    let omni = translate_chat_thinking(
        "qwen3.8-omni-flash",
        "bailian",
        ThinkingProtocol::EnableThinkingFlag,
        &Some(ThinkingConfig::Level(ThinkingLevel::High)),
    )?;
    assert_eq!(omni.enable_thinking, Some(true));
    assert_eq!(omni.reasoning_effort.as_deref(), Some("high"));
    assert!(omni.thinking_budget.is_none());
    let omni_budget = translate_chat_thinking(
        "qwen3.8-omni-flash",
        "bailian",
        ThinkingProtocol::EnableThinkingFlag,
        &Some(ThinkingConfig::BudgetTokens(4096)),
    )?;
    assert_eq!(omni_budget.thinking_budget, Some(4096));
    assert!(omni_budget.reasoning_effort.is_none());
    Ok(())
}
