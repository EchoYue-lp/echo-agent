//! 通用执行身份和持久回执。进程代次只用于区分旧执行者，不能代替宿主的独占准入。

mod lifecycle;
pub mod replay;
pub use lifecycle::*;

use crate::error::Result;
use crate::tools::cell::CommandCellSnapshot;
use std::sync::{Arc, OnceLock};

/// 业务提供的 Agent 调用号只在原作用域内唯一。长度前缀保留冒号、Unicode 和嵌套层级。
pub fn agent_execution_id(scope_id: &str, local_id: &str) -> String {
    format!("agent:{}:{scope_id}:{local_id}", scope_id.len())
}

/// 同一进程内关闭并重开数据库也不更换代次。
pub fn process_epoch() -> &'static str {
    static EPOCH: OnceLock<String> = OnceLock::new();
    EPOCH.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionKind {
    Model,
    Tool,
    CommandCell,
    Subagent,
}

impl ExecutionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Tool => "tool",
            Self::CommandCell => "command_cell",
            Self::Subagent => "subagent",
        }
    }

    pub const fn owner_kind(self) -> &'static str {
        match self {
            Self::Model => "agent",
            Self::Tool => "process",
            Self::CommandCell => "command_cell",
            Self::Subagent => "subagent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalStatus {
    Settled,
    Cancelled,
    /// 外部效果或物理收尾未知。禁止以此为重发依据。
    Unknown,
}

impl TerminalStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Settled => "settled",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionStatus {
    Admitted,
    Running,
    Terminal(TerminalStatus),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionAdmission {
    pub execution_id: String,
    pub scope_id: String,
    pub parent_execution_id: Option<String>,
    pub kind: ExecutionKind,
    /// 宿主提供的不透明引用，不含原始参数或产品数据。
    pub payload_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionOwner {
    pub lease_id: String,
    pub producer_epoch: String,
}

/// 只有成功接纳才产生此凭证。投影回执不包含租约凭证。
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionLease {
    pub execution_id: String,
    pub scope_id: String,
    pub kind: ExecutionKind,
    pub owner: ExecutionOwner,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionReceipt {
    pub execution_id: String,
    pub scope_id: String,
    pub producer_epoch: String,
    pub status: ExecutionStatus,
    pub terminal_reason: Option<String>,
    pub revision: u64,
    pub cancel_requested: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionSettlement {
    pub status: TerminalStatus,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelReceipt {
    pub receipt: ExecutionReceipt,
    pub newly_requested: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputCursor {
    pub execution_id: String,
    pub stream_id: String,
    pub position: u64,
    pub byte_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputChunk<'a> {
    pub cursor: &'a OutputCursor,
    pub bytes: &'a [u8],
    pub is_terminal: bool,
}

/// 同一流的一页原始字节。只有持久化的 terminal 标记证明流结束。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputPage {
    pub bytes: Vec<u8>,
    pub next: OutputCursor,
    pub is_terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionRecovery {
    pub previous: ExecutionStatus,
    pub receipt: ExecutionReceipt,
}

/// 全部写入需要原执行租约。取消只记录请求，结算必须来自原物理执行者。
pub trait ExecutionStore: Send + Sync {
    fn admit(&self, request: ExecutionAdmission) -> Result<ExecutionLease>;
    fn mark_started(&self, lease: &ExecutionLease) -> Result<ExecutionReceipt>;
    fn append_output(&self, lease: &ExecutionLease, chunk: OutputChunk<'_>)
    -> Result<OutputCursor>;
    fn request_cancel(&self, lease: &ExecutionLease) -> Result<CancelReceipt>;
    fn settle(
        &self,
        lease: &ExecutionLease,
        settlement: ExecutionSettlement,
    ) -> Result<ExecutionReceipt>;
    fn receipt(&self, execution_id: &str) -> Result<Option<ExecutionReceipt>>;
    /// 仅在宿主已取得对应作用域的独占恢复资格后调用。
    fn reconcile_after_restart(&self, scope_id: &str) -> Result<Vec<ExecutionRecovery>>;
}

/// 写入执行者原终态的有界回执。保留与进程返回码不同的 Unix 信号。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandCellCompletion {
    pub snapshot: CommandCellSnapshot,
    pub output_excerpt: String,
    pub signal: Option<i32>,
}

#[derive(Debug)]
pub enum CommandCellRecovery {
    Active,
    OwnerLost(TerminalStatus),
    Finished(Box<CommandCellCompletion>),
}

/// 原命令管理器的持久化端口。宿主不参与进程或管道的状态判断。
pub trait CommandCellPersistence: Send + Sync {
    fn prepare_cell(&self, cell_id: &str, parent: Option<&str>) -> Result<ExecutionLease>;
    fn start_cell(&self, lease: &ExecutionLease) -> Result<()>;
    fn cancel_cell(&self, lease: &ExecutionLease) -> Result<()>;
    fn finish_cell(&self, lease: &ExecutionLease, snapshot: &CommandCellSnapshot) -> Result<()> {
        self.finish_observed(
            lease,
            &CommandCellCompletion {
                snapshot: snapshot.clone(),
                output_excerpt: String::new(),
                signal: None,
            },
        )
    }
    fn finish_observed(
        &self,
        lease: &ExecutionLease,
        receipt: &CommandCellCompletion,
    ) -> Result<()>;
}

/// 单次调用捕获的执行端口。它只允许在宿主原始作用域中建立模型尝试。
#[derive(Clone)]
pub struct ExecutionScope {
    scope_id: String,
    store: Arc<dyn ExecutionStore>,
}

impl ExecutionScope {
    pub fn new(scope_id: String, store: Arc<dyn ExecutionStore>) -> Self {
        Self { scope_id, store }
    }

    /// 排队阶段只接纳身份。拿到物理配额后由原模型客户端开闸。
    pub async fn admit_model(
        self,
        attempt_id: String,
        parent_execution_id: Option<String>,
        cancel: Option<crate::agent::CancellationToken>,
    ) -> Result<ModelAttempt> {
        tokio::task::spawn_blocking(move || {
            let lease = self.store.admit(ExecutionAdmission {
                execution_id: attempt_id,
                parent_execution_id: parent_execution_id
                    .as_deref()
                    .map(|id| agent_execution_id(&self.scope_id, id)),
                scope_id: self.scope_id,
                kind: ExecutionKind::Model,
                payload_ref: None,
            })?;
            Ok(ModelAttempt {
                store: self.store,
                lease: Some(lease),
                cancel,
                started: false,
            })
        })
        .await
        .map_err(|e| crate::error::ReactError::Other(format!("model admission task: {e}")))?
    }
}

/// 原模型调用的持久化租约。没有读到物理结束时不能提交成功。
#[must_use]
pub struct ModelAttempt {
    store: Arc<dyn ExecutionStore>,
    lease: Option<ExecutionLease>,
    cancel: Option<crate::agent::CancellationToken>,
    started: bool,
}

impl ModelAttempt {
    pub(crate) fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(crate::agent::CancellationToken::is_cancelled)
    }

    // 唯一允许发请求的位置。排队取消、开闸失败和开闸期间被丢弃均未调用提供商。
    pub(crate) async fn start(&mut self) -> Result<()> {
        let check = || {
            if self.cancelled() {
                Err(crate::error::ReactError::Agent(Box::new(
                    crate::error::AgentError::Cancelled("model admission".into()),
                )))
            } else {
                Ok(())
            }
        };
        check()?;
        let lease = self
            .lease
            .clone()
            .ok_or_else(|| crate::error::ReactError::Other("model lease missing".into()))?;
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.mark_started(&lease))
            .await
            .map_err(|e| crate::error::ReactError::Other(format!("model start task: {e}")))??;
        check()?;
        self.started = true;
        Ok(())
    }

    fn complete(
        &mut self,
        status: TerminalStatus,
        reason: &str,
        cancel_requested: bool,
    ) -> Result<()> {
        if let Some(lease) = &self.lease {
            if cancel_requested {
                self.store.request_cancel(lease)?;
            }
            self.store.settle(
                lease,
                ExecutionSettlement {
                    status,
                    reason: reason.to_owned(),
                },
            )?;
            self.lease = None;
        }
        Ok(())
    }

    /// 确认返回或物理 EOF。取消与未排空的流走独立的未知路径。
    pub(crate) async fn finish(
        mut self,
        status: TerminalStatus,
        reason: &'static str,
        cancel_requested: bool,
    ) -> Result<()> {
        tokio::task::spawn_blocking(move || self.complete(status, reason, cancel_requested))
            .await
            .map_err(|e| crate::error::ReactError::Other(format!("model settlement task: {e}")))?
    }
}

impl Drop for ModelAttempt {
    fn drop(&mut self) {
        let cancelled = self.cancelled();
        let (status, reason) = match (self.started, cancelled) {
            (false, _) => (TerminalStatus::Cancelled, "not_started"),
            (true, true) => (TerminalStatus::Unknown, "cancelled_before_eof"),
            (true, false) => (TerminalStatus::Unknown, "model_owner_lost"),
        };
        if self.lease.is_some()
            && let Err(failure) = self.complete(status, reason, cancelled)
        {
            // 析构时没有可等待的宿主。原行留作下次独占恢复，不能宣称收尾成功。
            tracing::error!(%failure, "could not record lost model owner");
        }
    }
}
