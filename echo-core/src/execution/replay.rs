//! 与存储无关的流地址、代次、追加位置和有界回放。这里不缓存、写入或重放任何事件。
//! 所有边界由原日志在同一快照中提供。序号只在该流、该代次内有意义。
use crate::error::{ReactError, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Stable identity of one journal generation.
///
/// Sequences are meaningful only inside this identity. File-backed journals
/// persist it in every physical batch frame so replacing or mixing journal
/// generations cannot make an unrelated checkpoint look current.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct JournalIdentity(String);

impl JournalIdentity {
    /// Allocate a new opaque journal-generation identity.
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    /// Validate and normalize a persisted journal-generation identity.
    pub fn parse(value: impl AsRef<str>) -> Result<Self> {
        let parsed = uuid::Uuid::parse_str(value.as_ref()).map_err(|error| {
            ReactError::Other(format!("journal identity is not a UUID: {error}"))
        })?;
        Ok(Self(parsed.to_string()))
    }

    /// Canonical textual representation of this identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for JournalIdentity {
    fn default() -> Self {
        Self::new()
    }
}

impl<'de> Deserialize<'de> for JournalIdentity {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for JournalIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// 同一宿主内的流地址。两个分量按原文编码，包含分隔符或 Unicode 时也能无损往返。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamAddress<'a> {
    scope: &'a str,
    channel: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StreamError {
    #[error("empty or invalid stream address")]
    Address,
    #[error("event belongs to another stream")]
    ForeignStream,
    #[error("stream generation changed")]
    Generation,
    #[error("expected head {expected}, observed {actual}")]
    StaleHead { expected: u64, actual: u64 },
    #[error("stream position overflowed u64")]
    Overflow,
    #[error("replay requires a positive event limit")]
    EmptyLimit,
    #[error("retained rows disagree with the original stream boundary")]
    Boundary,
    #[error("change position {tail} lies beyond authoritative head {head}")]
    BeyondHead { tail: u64, head: u64 },
    #[error("gap or out-of-order position in selected replay window")]
    Gap,
}

impl<'a> StreamAddress<'a> {
    pub fn new(scope: &'a str, channel: &'a str) -> std::result::Result<Self, StreamError> {
        if scope.trim().is_empty() || channel.trim().is_empty() {
            return Err(StreamError::Address);
        }
        Ok(Self { scope, channel })
    }

    pub fn encode(self) -> std::result::Result<String, StreamError> {
        serde_json::to_string(&(self.scope, self.channel)).map_err(|_| StreamError::Address)
    }

    pub fn decode(encoded: &str) -> std::result::Result<(String, String), StreamError> {
        let (scope, channel): (String, String) =
            serde_json::from_str(encoded).map_err(|_| StreamError::Address)?;
        if Self::canonical(&scope, &channel)? != encoded {
            return Err(StreamError::Address);
        }
        Ok((scope, channel))
    }

    fn canonical(scope: &str, channel: &str) -> std::result::Result<String, StreamError> {
        StreamAddress::new(scope, channel)?.encode()
    }

    pub fn require(self, scope: &str, channel: &str) -> std::result::Result<(), StreamError> {
        if self.scope != scope || self.channel != channel {
            return Err(StreamError::ForeignStream);
        }
        Ok(())
    }
}

impl JournalIdentity {
    /// 迟到的生产者不得创建已删除的代次，也不得自动改绑到后继代次。
    pub fn require_current(&self, current: Option<&Self>) -> std::result::Result<(), StreamError> {
        if current != Some(self) {
            return Err(StreamError::Generation);
        }
        Ok(())
    }

    /// 为一次追加校验代次、期望头和整个批次的可用序号。只返回位置，不改变状态。
    pub fn append_through(
        &self,
        expected_generation: Option<&str>,
        head: u64,
        expected_head: Option<u64>,
        count: u64,
    ) -> std::result::Result<u64, StreamError> {
        if expected_generation.is_some_and(|expected| expected != self.as_str()) {
            return Err(StreamError::Generation);
        }
        if let Some(expected) = expected_head
            && expected != head
        {
            return Err(StreamError::StaleHead {
                expected,
                actual: head,
            });
        }
        advance(head, count)
    }
}

pub fn advance(head: u64, count: u64) -> std::result::Result<u64, StreamError> {
    head.checked_add(count).ok_or(StreamError::Overflow)
}

/// 旧的数值读取接口不带代次。带代次读取时，缺失的客户端代次也参与比较。
#[derive(Debug, Clone, Copy)]
pub enum ReplayCursor<'a> {
    Position(u64),
    Bound {
        after: u64,
        generation: Option<&'a str>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamSnapshot {
    pub identity: Option<JournalIdentity>,
    pub head: u64,
    pub retained_floor: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayWindow {
    /// 查询区间为 (after, through]。当客户端已越过头部时返回空页。
    pub after: u64,
    pub through: u64,
    pub retained_earliest: Option<u64>,
    pub cursor_reset: bool,
    pub truncated: bool,
}

impl StreamSnapshot {
    /// 计算本次读取的上、下界。保留起点来自实际留存行，头部来自提交回执。
    pub fn select(
        &self,
        tail: Option<u64>,
        cursor: ReplayCursor<'_>,
        limit: usize,
    ) -> std::result::Result<ReplayWindow, StreamError> {
        if limit == 0 {
            return Err(StreamError::EmptyLimit);
        }
        if let Some(tail) = tail
            && tail > self.head
        {
            return Err(StreamError::BeyondHead {
                tail,
                head: self.head,
            });
        }
        if (self.head != 0 && self.identity.is_none())
            || match (self.retained_floor, tail) {
                (None, None) => false,
                (Some(floor), Some(end)) => floor == 0 || floor > end || end != self.head,
                _ => true,
            }
        {
            return Err(StreamError::Boundary);
        }
        let (after, reset) = match cursor {
            ReplayCursor::Position(after) => (after, false),
            ReplayCursor::Bound { after, generation } => {
                let reset = generation != self.identity.as_ref().map(JournalIdentity::as_str);
                (if reset { 0 } else { after }, reset)
            }
        };
        let floor_after = self
            .retained_floor
            .map_or(self.head, |first| first.saturating_sub(1));
        let cap = self
            .head
            .saturating_sub(u64::try_from(limit).unwrap_or(u64::MAX));
        let effective = after.max(floor_after).max(cap);
        Ok(ReplayWindow {
            after: effective,
            through: self.head,
            retained_earliest: if self.head == 0 {
                None
            } else {
                self.retained_floor.or_else(|| self.head.checked_add(1))
            },
            cursor_reset: reset,
            truncated: effective > after,
        })
    }
}

impl ReplayWindow {
    /// 在释放数据库快照前核对实际页。返回首条位置不能由 limit 或保留起点猜测。
    pub fn verify(
        &self,
        positions: impl IntoIterator<Item = u64>,
    ) -> std::result::Result<Option<u64>, StreamError> {
        let mut first = None;
        let mut previous = self.after;
        for position in positions {
            if previous.checked_add(1) != Some(position) || position > self.through {
                return Err(StreamError::Gap);
            }
            first.get_or_insert(position);
            previous = position;
        }
        if previous < self.through {
            return Err(StreamError::Gap);
        }
        Ok(first)
    }
}
