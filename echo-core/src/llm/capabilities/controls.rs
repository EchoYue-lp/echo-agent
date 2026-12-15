//! 协议编码所需的模型限制。集中在能力目录解析，适配器不再用名称推断字段。
#[derive(Clone, Copy, Debug)]
pub struct ChatControls {
    pub completion_tokens: bool,
    pub thinking_required: bool,
    pub toggle_with_effort: bool,
    pub allowed_efforts: Option<&'static [&'static str]>,
    pub limited_effort: bool,
    pub restricted_effort: bool,
}

pub(super) fn requires_glm_effort(model: &str) -> bool {
    ["glm-5.3", "glm-5.4"].iter().any(|prefix| {
        model
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('-'))
    })
}

pub(super) fn is_kimi_k3(model: &str) -> bool {
    matches!(
        model,
        "kimi-k3" | "kimi-k3.1-pro" | "kimi-k3.1-pro-highspeed"
    )
}

impl ChatControls {
    pub fn resolve(provider: &str, model: &str) -> Self {
        let name = model.to_ascii_lowercase();
        let model = name.as_str();
        let p = provider.to_ascii_lowercase();
        let provider = p.as_str();
        let o_series = ["o1", "o3", "o4"]
            .iter()
            .any(|prefix| model.starts_with(prefix));
        let toggle = matches!(
            provider,
            "dashscope" | "qwen" | "aliyun" | "alibaba" | "modelstudio" | "bailian"
        );
        let allowed_efforts: Option<&'static [&'static str]> = if is_kimi_k3(model) {
            Some(&["low", "high", "max"])
        } else if matches!(provider, "google" | "gemini") && model.starts_with("gemini-") {
            Some(match () {
                _ if model.starts_with("gemini-2.5") && model.contains("pro") => {
                    &["low", "medium", "high"]
                }
                _ if model.starts_with("gemini-2.5") => &["none", "low", "medium", "high"],
                _ if model.starts_with("gemini-3") && model.contains("flash") => {
                    &["minimal", "low", "medium", "high"]
                }
                _ if model.starts_with("gemini-3") && model.contains("pro") => &["low", "high"],
                _ => &[],
            })
        } else {
            None
        };
        Self {
            completion_tokens: matches!(provider, "openai" | "azure-openai")
                && (model.starts_with("gpt-5") || o_series),
            thinking_required: o_series
                || model == "gpt-5"
                || model.starts_with("gpt-5-")
                || (toggle
                    && (model.contains("-thinking")
                        || matches!(
                            model,
                            "qwen3.8-2.4t-a95b" | "qwen3.7-max-preview" | "qwen3.7-max-2026-05-17"
                        ))),
            toggle_with_effort: toggle && model == "qwen3.8-omni-flash",
            limited_effort: model.starts_with("gpt-oss"),
            restricted_effort: requires_glm_effort(model),
            allowed_efforts,
        }
    }
}

/// 自动工具选择独立于结构化输出和工具严格模式。
#[derive(Clone, Copy, Debug)]
pub struct MessageControls {
    pub auto_choice: bool,
    pub forced_choice: bool,
    pub strict_tools: bool,
    pub structured_output: bool,
    pub choice_none: bool,
}
impl MessageControls {
    pub fn resolve(provider: &str, model: &str, host: Option<&str>) -> Self {
        let native = provider == "anthropic" && host == Some("api.anthropic.com");
        let deepseek = provider == "deepseek" && host == Some("api.deepseek.com");
        let verified = native
            && matches!(
                model,
                "claude-sonnet-4-5"
                    | "claude-sonnet-4-5-20250929"
                    | "claude-opus-4-5"
                    | "claude-opus-4-5-20251101"
                    | "claude-haiku-4-5"
                    | "claude-haiku-4-5-20251001"
            );
        Self {
            auto_choice: native || deepseek,
            forced_choice: verified,
            strict_tools: verified,
            structured_output: verified,
            choice_none: verified || deepseek,
        }
    }
}
