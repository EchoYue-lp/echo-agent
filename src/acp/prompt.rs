use crate::error::{ReactError, Result};
use crate::llm::types::{ContentPart, LinkedResource, Message};
use agent_client_protocol::schema::v1::{
    ContentBlock, EmbeddedResourceResource, PromptCapabilities,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
fn encoded(data: &str, maximum: usize) -> Result<()> {
    if data.is_empty() || data.len() > maximum || STANDARD.decode(data).is_err() {
        return Err(ReactError::Other("invalid ACP base64 data or size".into()));
    }
    Ok(())
}

pub(crate) enum MappedPrompt {
    Text(String),
    // Message字段随原生协议增长，间接承载避免撑大普通Text请求的临时枚举。
    Structured(Box<Message>),
}

pub(crate) fn map_prompt(
    blocks: &[ContentBlock],
    max_chars: usize,
    caps: &PromptCapabilities,
) -> Result<MappedPrompt> {
    if blocks.is_empty() {
        return Err(ReactError::Other(
            "ACP Prompt must contain at least one content block".to_string(),
        ));
    }
    let mut parts = Vec::with_capacity(blocks.len());
    let mut has_resource_link = false;
    let mut total_chars = 0usize;
    for block in blocks.iter().cloned() {
        let (part, measured) = match block {
            ContentBlock::Text(text) => {
                let measured = text.text.chars().count();
                (ContentPart::Text { text: text.text }, measured)
            }
            ContentBlock::ResourceLink(link) => {
                let encoded = serde_json::to_string(&link).map_err(|error| {
                    ReactError::Other(format!("failed to encode ACP ResourceLink: {error}"))
                })?;
                has_resource_link = true;
                let annotations = link
                    .annotations
                    .map(serde_json::to_value)
                    .transpose()
                    .map_err(|error| {
                        ReactError::Other(format!(
                            "failed to preserve ACP ResourceLink annotations: {error}"
                        ))
                    })?;
                let meta = link
                    .meta
                    .map(serde_json::to_value)
                    .transpose()
                    .map_err(|error| {
                        ReactError::Other(format!(
                            "failed to preserve ACP ResourceLink metadata: {error}"
                        ))
                    })?;
                (
                    ContentPart::ResourceLink {
                        resource: Box::new(LinkedResource {
                            annotations,
                            description: link.description,
                            mime_type: link.mime_type,
                            name: link.name,
                            size: link.size,
                            title: link.title,
                            uri: link.uri,
                            meta,
                        }),
                    },
                    encoded.chars().count(),
                )
            }
            ContentBlock::Image(image) if caps.image => {
                encoded(&image.data, max_chars)?;
                if !matches!(
                    image.mime_type.as_str(),
                    "image/jpeg" | "image/png" | "image/webp" | "image/gif"
                ) {
                    return Err(ReactError::Other("unsupported ACP image type".into()));
                }
                has_resource_link = true;
                let url = format!("data:{};base64,{}", image.mime_type, image.data);
                let count = url.len();
                (
                    ContentPart::ImageUrl {
                        image_url: crate::llm::types::ImageUrl { url, detail: None },
                    },
                    count,
                )
            }
            ContentBlock::Audio(audio) if caps.audio => {
                encoded(&audio.data, max_chars)?;
                let name = match audio.mime_type.as_str() {
                    "audio/wav" | "audio/x-wav" => "audio.wav",
                    "audio/mpeg" => "audio.mp3",
                    _ => return Err(ReactError::Other("unsupported ACP audio type".into())),
                };
                has_resource_link = true;
                let count = audio.data.len();
                (
                    ContentPart::File {
                        name: name.into(),
                        content: audio.data,
                    },
                    count,
                )
            }
            ContentBlock::Resource(resource) if caps.embedded_context => {
                has_resource_link = true;
                let count = serde_json::to_string(&resource)?.chars().count();
                let part = match resource.resource {
                    EmbeddedResourceResource::TextResourceContents(text) => ContentPart::Text {
                        text: format!("{}\n{}", text.uri, text.text),
                    },
                    EmbeddedResourceResource::BlobResourceContents(blob) => {
                        encoded(&blob.blob, max_chars)?;
                        ContentPart::File {
                            name: blob.uri,
                            content: blob.blob,
                        }
                    }
                    _ => return Err(ReactError::Other("unsupported ACP resource".into())),
                };
                (part, count)
            }
            _ => {
                return Err(ReactError::Other(
                    "ACP Prompt content type was not negotiated".to_string(),
                ));
            }
        };
        total_chars = total_chars
            .checked_add(measured)
            .and_then(|count| count.checked_add(2))
            .ok_or_else(|| ReactError::Other("ACP Prompt size overflow".to_string()))?;
        if total_chars > max_chars {
            return Err(ReactError::Other(format!(
                "ACP Prompt exceeds the configured {max_chars} character limit"
            )));
        }
        parts.push(part);
    }
    if has_resource_link {
        Ok(MappedPrompt::Structured(Box::new(
            Message::user_multimodal(parts),
        )))
    } else {
        let text = parts
            .into_iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        Ok(MappedPrompt::Text(text))
    }
}
