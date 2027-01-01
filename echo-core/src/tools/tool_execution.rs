//! 工具执行的值合同和有界暂存。执行者保留唯一的持久租约，
//! 本模块只持有尚待提交的输出。消费者可在原事务中提交整个批次。

use super::{ToolFailureCategory, ToolResult, ToolSideEffect};
use crate::error::{ReactError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

pub const TOOL_ARGS_PREVIEW_CHARS: usize = 160;
pub const DEFAULT_DETAIL_PAGE_BYTES: usize = 64 * 1024;
pub const STREAM_BATCH_CHUNKS: usize = 32;
pub const STREAM_BATCH_BYTES: usize = 64 * 1024;
pub const CHUNK_PAGE_ROWS: usize = 512;
pub const INLINE_RESULT_CHUNK_BYTES: usize = 16 * 1024;
pub const STREAM_KIND: &str = "stream";

/// 一个 Unicode 标量最长占 4 字节。过小预算至少允许一个标量推进。
pub fn page_budget(limit: usize) -> usize {
    limit.clamp(4, DEFAULT_DETAIL_PAGE_BYTES)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    Interrupted,
    Unknown,
}

impl From<&ToolResult> for ToolExecutionStatus {
    fn from(result: &ToolResult) -> Self {
        if ToolEffectState::from(result) == ToolEffectState::Unknown {
            return Self::Unknown;
        }
        Self::result_status(result)
    }
}

impl ToolExecutionStatus {
    /// 只描述原返回值。即使可确定调用失败，产品也必须另行保留未知效果。
    pub fn result_status(result: &ToolResult) -> Self {
        match result.failure.as_ref().map(|failure| failure.category) {
            Some(ToolFailureCategory::Timeout) => Self::TimedOut,
            Some(ToolFailureCategory::Cancelled) => Self::Cancelled,
            Some(
                ToolFailureCategory::InvalidArguments
                | ToolFailureCategory::Unavailable
                | ToolFailureCategory::Transient
                | ToolFailureCategory::Permanent
                | ToolFailureCategory::PartialSideEffect,
            ) => Self::Failed,
            None if result.success => Self::Succeeded,
            None => Self::Failed,
        }
    }
}

impl ToolExecutionStatus {
    pub fn is_orphan_terminal(self) -> bool {
        matches!(
            self,
            Self::Cancelled | Self::TimedOut | Self::Interrupted | Self::Unknown
        )
    }

    /// 持久回执的稳定状态值。
    pub fn as_token(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Interrupted => "interrupted",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionDetailChannel {
    Stdout,
    Stderr,
    Log,
    Result,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolExecutionDetailChunk {
    pub channel: ToolExecutionDetailChannel,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolExecutionDetailPage {
    pub chunks: Vec<ToolExecutionDetailChunk>,
    pub next_cursor: Option<String>,
    pub complete: bool,
}

/// 此次调用内的内容地址与原始字节数。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecutionContentRef {
    pub part: ToolExecutionMetadataPart,
    pub byte_length: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionMetadataPart {
    Invocation,
    ResultEnvelope,
    ResultData,
}

pub fn preview_args(args: &serde_json::Value) -> String {
    let serialized = serde_json::to_string(args).unwrap_or_default();
    if serialized.chars().count() <= TOOL_ARGS_PREVIEW_CHARS {
        serialized
    } else {
        format!(
            "{}...",
            serialized
                .chars()
                .take(TOOL_ARGS_PREVIEW_CHARS)
                .collect::<String>()
        )
    }
}

/// 结果描述调用是否成功，效果描述外部状态是否已被更改。错误返回也可能存在效果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolEffectState {
    Pending,
    Confirmed,
    NotApplied,
    Unknown,
}

impl ToolEffectState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Confirmed => "confirmed",
            Self::NotApplied => "not_applied",
            Self::Unknown => "unknown",
        }
    }
}

impl From<&ToolResult> for ToolEffectState {
    fn from(result: &ToolResult) -> Self {
        if result.success
            && result.failure.is_none()
            && result.effects.is_empty()
            && result
                .metadata
                .get("framework_result_source")
                .is_some_and(|source| source == "read_cache")
        {
            return Self::NotApplied;
        }
        match result.failure.as_ref().map(|failure| failure.side_effect) {
            Some(ToolSideEffect::Possible) => Self::Unknown,
            Some(ToolSideEffect::Confirmed) => Self::Confirmed,
            Some(ToolSideEffect::None) if result.effects.is_empty() => Self::NotApplied,
            Some(ToolSideEffect::None) => Self::Confirmed,
            None if result.success => Self::Confirmed,
            None => Self::Unknown,
        }
    }
}

/// 原始结果的不可变引用。正文按字段有序保存，读取描述符无需加载正文。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolResultDescriptor {
    pub envelope_bytes: u64,
    pub digest: String,
    pub output_bytes: u64,
    pub error_bytes: Option<u64>,
    pub data_present: bool,
    pub data_bytes: Option<u64>,
    pub data_from_output: bool,
    pub artifact: Option<super::artifact::ToolOutputArtifactRef>,
}

impl ToolResultDescriptor {
    pub fn for_result(
        result: &ToolResult,
        data_text: Option<&str>,
        envelope_bytes: u64,
    ) -> Result<Self> {
        Ok(Self {
            envelope_bytes,
            digest: result_digest(result)?,
            output_bytes: result.output.len() as u64,
            error_bytes: result.error.as_ref().map(|text| text.len() as u64),
            data_present: result.data.is_some(),
            data_bytes: data_text.map(|text| text.len() as u64),
            data_from_output: data_text == Some(result.output.as_str()),
            artifact: result.artifact.clone(),
        })
    }

    pub fn output_source(&self) -> (&'static str, u64) {
        if self.output_bytes == 0 {
            ("error", self.error_bytes.unwrap_or(0))
        } else {
            ("output", self.output_bytes)
        }
    }

    pub fn data_source(&self) -> Option<(&'static str, u64)> {
        let bytes = self.data_bytes?;
        Some((
            if self.data_from_output {
                "output"
            } else {
                "data"
            },
            bytes,
        ))
    }

    pub fn output_length(&self) -> u64 {
        self.artifact.as_ref().map_or_else(
            || self.output_source().1,
            |artifact| artifact.artifact_bytes,
        )
    }
}

/// 与公开序列化合同保持一致，model_content 只进入实时模型会话。
pub fn result_digest(result: &ToolResult) -> Result<String> {
    let bytes = crate::utils::canonical_json::canonical_json_bytes(result)
        .map_err(|error| ReactError::Other(error.to_string()))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

/// 严格按 UTF-8 边界分块，超大正文逐块借用，避免预先复制整个输出。
pub fn text_chunks(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let boundary = text.floor_char_boundary(INLINE_RESULT_CHUNK_BYTES.min(text.len()));
        let (part, tail) = text.split_at(boundary);
        text = tail;
        Some(part)
    })
}

#[derive(Debug, Default)]
struct PendingOutput {
    chunks: Vec<ToolExecutionDetailChunk>,
    bytes: usize,
}

/// 由宿主原写者共享的工具输出缓冲。提交回调必须把批次与其投影放进同一事务。
/// 回调失败留下原批次，下一次写入先尝试提交该批次，避免连续失败使内存无界增长。
#[derive(Default)]
pub struct ToolExecutionRuntime {
    pending: HashMap<String, PendingOutput>,
}

impl ToolExecutionRuntime {
    pub fn append<E>(
        &mut self,
        execution_id: &str,
        channel: ToolExecutionDetailChannel,
        text: &str,
        mut commit: impl FnMut(&[ToolExecutionDetailChunk], usize) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        for part in text_chunks(text) {
            if self.pending.get(execution_id).is_some_and(|batch| {
                batch.chunks.len() >= STREAM_BATCH_CHUNKS
                    || batch.bytes.saturating_add(part.len()) > STREAM_BATCH_BYTES
            }) {
                self.flush(execution_id, &mut commit)?;
            }
            let batch = self.pending.entry(execution_id.to_owned()).or_default();
            batch.chunks.push(ToolExecutionDetailChunk {
                channel: channel.clone(),
                text: part.to_owned(),
            });
            batch.bytes = batch.bytes.saturating_add(part.len());
            if batch.chunks.len() >= STREAM_BATCH_CHUNKS || batch.bytes >= STREAM_BATCH_BYTES {
                self.flush(execution_id, &mut commit)?;
            }
        }
        Ok(())
    }

    pub fn flush<E>(
        &mut self,
        execution_id: &str,
        commit: impl FnOnce(&[ToolExecutionDetailChunk], usize) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        if let Some(batch) = self.pending.get(execution_id) {
            commit(&batch.chunks, batch.bytes)?;
            self.pending.remove(execution_id);
        }
        Ok(())
    }

    pub fn pending_bytes(&self, execution_id: &str) -> u64 {
        self.pending
            .get(execution_id)
            .map_or(0, |batch| batch.bytes as u64)
    }

    pub fn pending_ids(&self) -> impl Iterator<Item = &str> {
        self.pending.keys().map(String::as_str)
    }

    /// 仅当已持久记录缺失的流捕获或执行已由用户删除时清除该执行的尾部。
    pub fn discard(&mut self, execution_id: &str) {
        self.pending.remove(execution_id);
    }
}

/// 分页地址绑定具体执行和字段。调用者必须再核对行内偏移、流偏移以及 UTF-8 边界。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolOutputCursor {
    pub position: u64,
    pub offset: usize,
    pub consumed: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolPageError {
    #[error("invalid detail cursor: {0}")]
    InvalidCursor(String),
    #[error("invalid tool output: {0}")]
    InvalidOutput(String),
}

impl ToolOutputCursor {
    fn source(execution_id: &str, field: &str) -> String {
        let mut digest = Sha256::new();
        digest.update((execution_id.len() as u64).to_be_bytes());
        digest.update(execution_id.as_bytes());
        digest.update(field.as_bytes());
        format!("chunks-v3:{:x}:", digest.finalize())
    }

    pub fn encode(self, execution_id: &str, field: &str) -> String {
        format!(
            "{}{}:{}:{}",
            Self::source(execution_id, field),
            self.position,
            self.offset,
            self.consumed
        )
    }

    pub fn parse(
        execution_id: &str,
        field: &str,
        cursor: Option<&str>,
    ) -> std::result::Result<Self, ToolPageError> {
        let Some(cursor) = cursor else {
            return Ok(Self::default());
        };
        let invalid = || ToolPageError::InvalidCursor(cursor.to_owned());
        let mut parts = cursor
            .strip_prefix(&Self::source(execution_id, field))
            .ok_or_else(invalid)?
            .split(':');
        let position = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or_else(invalid)?;
        let offset = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or_else(invalid)?;
        let consumed = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or_else(invalid)?;
        if parts.next().is_some() || offset >= INLINE_RESULT_CHUNK_BYTES || consumed < offset as u64
        {
            return Err(invalid());
        }
        Ok(Self {
            position,
            offset,
            consumed,
        })
    }
}

/// 向现有的文件校验器传递原始制品地址和游标。文件根的选择与备份路径映射由宿主决定。
pub struct ArtifactPageRequest<'a> {
    pub config: &'a super::artifact::ToolOutputArtifactConfig,
    pub artifact: &'a super::artifact::ToolOutputArtifactRef,
    pub cursor: Option<&'a str>,
    pub limit: usize,
}

impl ArtifactPageRequest<'_> {
    pub fn read<E>(
        &self,
        read_verified: impl FnOnce(
            &super::artifact::ToolOutputArtifactConfig,
            &super::artifact::ToolOutputArtifactRef,
            Option<&str>,
            usize,
        ) -> std::result::Result<(String, Option<String>, bool), E>,
    ) -> std::result::Result<ToolExecutionDetailPage, E> {
        let (content, next_cursor, complete) = read_verified(
            self.config,
            self.artifact,
            self.cursor,
            page_budget(self.limit),
        )?;
        Ok(ToolExecutionDetailPage {
            chunks: (!content.is_empty())
                .then_some(ToolExecutionDetailChunk {
                    channel: ToolExecutionDetailChannel::Log,
                    text: content,
                })
                .into_iter()
                .collect(),
            next_cursor,
            complete,
        })
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn explicit_failure_takes_precedence_over_the_legacy_success_flag() {
        let mut result = ToolResult::success("ok");
        assert_eq!(
            ToolExecutionStatus::result_status(&result),
            ToolExecutionStatus::Succeeded
        );
        result.success = false;
        assert_eq!(
            ToolExecutionStatus::result_status(&result),
            ToolExecutionStatus::Failed
        );
        for (category, expected) in [
            (ToolFailureCategory::Timeout, ToolExecutionStatus::TimedOut),
            (
                ToolFailureCategory::Cancelled,
                ToolExecutionStatus::Cancelled,
            ),
            (
                ToolFailureCategory::InvalidArguments,
                ToolExecutionStatus::Failed,
            ),
            (
                ToolFailureCategory::Unavailable,
                ToolExecutionStatus::Failed,
            ),
            (ToolFailureCategory::Transient, ToolExecutionStatus::Failed),
            (ToolFailureCategory::Permanent, ToolExecutionStatus::Failed),
            (
                ToolFailureCategory::PartialSideEffect,
                ToolExecutionStatus::Failed,
            ),
        ] {
            let mut failure = ToolResult::failure(category, "test");
            for success in [false, true] {
                failure.success = success;
                assert_eq!(ToolExecutionStatus::result_status(&failure), expected);
            }
        }
    }
}
