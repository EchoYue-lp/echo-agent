use super::*;
// ── Anthropic API types ──────────────────────────────────────────────────────

/// Cache control marker for Anthropic prompt caching
#[derive(Serialize, Deserialize, Debug, Clone)]
pub(super) struct CacheControl {
    #[serde(rename = "type")]
    pub(super) cache_type: String,
}

impl CacheControl {
    pub(super) fn ephemeral() -> Self {
        Self {
            cache_type: "ephemeral".to_string(),
        }
    }
}

/// System prompt block that can carry cache_control
#[derive(Serialize)]
pub(super) struct SystemBlock {
    #[serde(rename = "type")]
    pub(super) block_type: String,
    pub(super) text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
pub(super) struct AnthropicRequest {
    pub(super) model: String,
    pub(super) max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) system: Option<Vec<SystemBlock>>,
    pub(super) messages: Vec<AnthropicMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tools: Option<Vec<AnthropicToolDef>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) stream: Option<bool>,
    /// 原生 thinking 控制；不可表达的显式配置在编码前报错。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) thinking: Option<AnthropicThinking>,
    /// 官方 schema：format 与 effort 均位于 output_config，禁止 top-level effort。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) output_config: Option<AnthropicOutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tool_choice: Option<AnthropicToolChoice>,
    /// `metadata:{user_id}` for prompt-cache isolation. Filled from
    /// `ChatRequest.user_id` when set;
    /// omitted entirely when `None` (stage4 P4.1: cache_user_id single-source).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) metadata: Option<AnthropicMetadata>,
}

/// Anthropic endpoint metadata carrying `user_id` for prompt-cache isolation.
#[derive(Serialize)]
pub(super) struct AnthropicMetadata {
    pub(super) user_id: String,
}

/// Anthropic `thinking` block. For 3.7–4.5 this is
/// `{type:"enabled", budget_tokens}`; for 4.6 it's `{type:"adaptive"}`.
#[derive(Serialize)]
pub(super) struct AnthropicThinking {
    #[serde(rename = "type")]
    pub(super) block_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) budget_tokens: Option<u32>,
}

pub(super) struct AnthropicControls {
    pub(super) tool_choice: Option<AnthropicToolChoice>,
    pub(super) thinking: Option<AnthropicThinking>,
    pub(super) output_config: Option<AnthropicOutputConfig>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum AnthropicToolChoice {
    Auto,
    None,
    Any,
    Tool { name: String },
}

#[derive(Serialize)]
pub(super) struct AnthropicOutputConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) format: Option<AnthropicJsonFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) effort: Option<String>,
}

#[derive(Serialize)]
pub(super) struct AnthropicJsonFormat {
    #[serde(rename = "type")]
    pub(super) format_type: &'static str,
    pub(super) schema: serde_json::Value,
}

#[derive(Serialize)]
pub(super) struct AnthropicMessage {
    pub(super) role: String,
    pub(super) content: AnthropicContent,
}

impl AnthropicMessage {
    pub(super) fn add_cache_control_ephemeral(&mut self) {
        self.content.add_cache_control_ephemeral();
    }

    pub(super) fn is_runtime_context(&self) -> bool {
        self.content.is_runtime_context()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum AnthropicContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl AnthropicContent {
    pub(super) fn add_cache_control_ephemeral(&mut self) {
        match self {
            AnthropicContent::Text(text) => {
                let text = std::mem::take(text);
                *self = AnthropicContent::Blocks(vec![ContentBlock::Text {
                    text,
                    cache_control: Some(CacheControl::ephemeral()),
                }]);
            }
            AnthropicContent::Blocks(blocks) => {
                if let Some(block) = blocks.iter_mut().rev().find(|block| block.is_cacheable()) {
                    block.set_cache_control(CacheControl::ephemeral());
                }
            }
        }
    }

    pub(super) fn is_runtime_context(&self) -> bool {
        match self {
            AnthropicContent::Text(text) => is_runtime_context_text(text),
            AnthropicContent::Blocks(blocks) => blocks.iter().any(ContentBlock::is_runtime_context),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type")]
pub(super) enum ContentBlock {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "image")]
    Image {
        source: ImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// PDF document content block.
    ///
    /// Anthropic only accepts `application/pdf` for base64 document sources
    /// (other mime types fail). Text-class files are inlined as Text blocks
    /// instead — see the `ContentPart::File` handling below.
    #[serde(rename = "document")]
    Document {
        source: ImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: AnthropicToolResultContent,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "thinking")]
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
    #[serde(other)]
    Other,
}

impl ContentBlock {
    pub(super) fn is_cacheable(&self) -> bool {
        matches!(
            self,
            ContentBlock::Text { .. }
                | ContentBlock::Image { .. }
                | ContentBlock::ToolResult { .. }
        )
    }

    pub(super) fn set_cache_control(&mut self, cache_control: CacheControl) {
        match self {
            ContentBlock::Text {
                cache_control: field,
                ..
            }
            | ContentBlock::Image {
                cache_control: field,
                ..
            }
            | ContentBlock::Document {
                cache_control: field,
                ..
            }
            | ContentBlock::ToolResult {
                cache_control: field,
                ..
            } => *field = Some(cache_control),
            ContentBlock::ToolUse { .. }
            | ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. }
            | ContentBlock::Other => {}
        }
    }

    pub(super) fn is_runtime_context(&self) -> bool {
        match self {
            ContentBlock::Text { text, .. } => is_runtime_context_text(text),
            ContentBlock::ToolResult { content, .. } => content.is_runtime_context(),
            _ => false,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ImageSource {
    Base64 {
        media_type: String,
        data: String,
    },
    #[serde(rename = "url")]
    Url_ {
        url: String,
    },
}

/// Parse a data URL into an Anthropic ImageSource
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(untagged)]
pub(super) enum AnthropicToolResultContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl AnthropicToolResultContent {
    pub(super) fn is_runtime_context(&self) -> bool {
        match self {
            Self::Text(text) => is_runtime_context_text(text),
            Self::Blocks(blocks) => blocks.iter().any(ContentBlock::is_runtime_context),
        }
    }
}

#[derive(Serialize)]
pub(super) struct AnthropicToolDef {
    pub(super) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) description: Option<String>,
    pub(super) input_schema: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) strict: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cache_control: Option<CacheControl>,
}
