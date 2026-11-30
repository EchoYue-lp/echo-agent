//! 权限服务 (PermissionService)
//!
//! 统一的权限检查入口，整合：
//! - PermissionMode: 权限模式
//! - RuleRegistry: 规则注册表
//! - SessionApprovalCache: 会话级审批缓存
//! - DenialTracker: 连续拒绝升级
//! - Classifier: AI 分类器（auto 模式）
//! - PermissionRequestHandler: 权限请求处理
//!
//! ## 审批管线
//!
//! ```text
//! check() → check_with_permissions()
//!   0. 受保护路径检查 → 在所有权限模式之前拒绝，包括 Bypass
//!   1. BypassPermissions → Allow
//!   2. Plan 模式 → 按 permissions 过滤
//!   3. 规则匹配 → Allow/Deny/Ask
//!   4. 缓存检查 → 命中则 AutoApprove
//!   5. DenialTracker → 连续拒绝则升级
//!   6. 模式分发:
//!      - Auto → Classifier
//!      - Default → RequestHandler
//!   7. 结果后处理（拒绝跟踪、审计）
//! ```
//!
//! handler 改写输入时，先复检受保护路径，再签发 receipt 与缓存批准。
//! Agent 的 PermissionStage 同样检查 Hook 改写后的实际输入；PreToolUse 或
//! PermissionRequest 的 Allow 不能覆盖受保护路径拒绝。
//!
//! ## 使用示例
//!
//! ```rust,no_run
//! use async_trait::async_trait;
//! use echo_core::error::Result;
//! use echo_core::tools::permission::PermissionMode;
//! use echo_orchestration::human_loop::{
//!     PermissionRequest, PermissionRequestHandler, PermissionResponse, PermissionService,
//! };
//! use std::sync::Arc;
//!
//! struct AllowAllHandler;
//!
//! #[async_trait]
//! impl PermissionRequestHandler for AllowAllHandler {
//!     async fn handle(&self, _request: PermissionRequest) -> Result<PermissionResponse> {
//!         Ok(PermissionResponse::allowed())
//!     }
//! }
//!
//! # async fn example(handler: Arc<dyn PermissionRequestHandler>) -> Result<()> {
//! let service = PermissionService::new()
//!     .with_mode(PermissionMode::Auto)
//!     .with_request_handler(handler);
//!
//! let decision = service.check("Bash", &serde_json::json!({"command": "ls"})).await?;
//! # Ok(())
//! # }
//! # let handler: Arc<dyn PermissionRequestHandler> = Arc::new(AllowAllHandler);
//! # let _ = example(handler);
//! ```

use async_trait::async_trait;
use echo_core::tools::permission::{
    PermissionDecision, PermissionMode, PermissionRule, RuleBehavior, RuleMatcher, RuleRegistry,
    RuleSource, ToolApprovalReceipt, ToolPermission,
};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
use tokio::sync::RwLock;

use super::approval_cache::SessionApprovalCache;
use super::audit::{PermissionAuditEntry, PermissionAuditSink};
use super::classifier::{Classifier, ClassifierContext, DenialTracker};
use super::permission::{
    PermissionContext, PermissionRequest, PermissionRequestHandler, PermissionResponse,
    PermissionResponseDecision, PermissionUpdate, RiskLevel, SuggestedAction, Suggestion,
};
use super::policy::ApprovalScope;
use super::protected::{ProtectedPathChecker, ProtectedPathResult};
use echo_core::error::Result;

// ── 权限服务配置 ────────────────────────────────────────────────────────────────

/// 权限服务配置
#[derive(Debug, Clone)]
pub struct PermissionServiceConfig {
    /// 权限模式
    pub mode: PermissionMode,
    /// 最大连续拒绝次数（超过则升级为人工审批）
    pub max_consecutive_denials: u32,
    /// 是否禁止 BypassPermissions 模式（企业部署用）
    pub bypass_disabled: bool,
    /// 审批缓存 TTL（None = 永不过期，参考 Claude Code: 1h Max / 5min Pro）
    pub cache_ttl: Option<Duration>,
}

impl Default for PermissionServiceConfig {
    fn default() -> Self {
        Self {
            mode: PermissionMode::Default,
            max_consecutive_denials: DenialTracker::DEFAULT_MAX_CONSECUTIVE,
            bypass_disabled: false,
            cache_ttl: Some(Duration::from_secs(30 * 60)), // 默认 30 分钟
        }
    }
}

// ── 权限服务 ────────────────────────────────────────────────────────────────────

/// 拒绝历史属于调用携带的原 scope；None 保留独立嵌入的旧共享历史。
struct ScopedDenialTrackers {
    max_consecutive: u32,
    trackers: std::collections::HashMap<Option<String>, DenialTracker>,
}

impl ScopedDenialTrackers {
    fn new(max_consecutive: u32) -> Self {
        Self {
            max_consecutive,
            trackers: std::collections::HashMap::new(),
        }
    }

    fn for_scope(&mut self, scope_id: Option<&str>) -> &mut DenialTracker {
        let max_consecutive = self.max_consecutive;
        self.trackers
            .entry(scope_id.map(str::to_owned))
            .or_insert_with(|| DenialTracker::with_max_consecutive(max_consecutive))
    }
}

/// 权限服务 - 统一的权限检查入口
///
/// 审批管线：
/// 0. 受保护路径检查 → 在所有权限模式之前拒绝，包括 Bypass
/// 1. BypassPermissions → Allow
/// 2. Plan 模式 → 按 permissions 过滤
/// 3. 规则匹配 → Allow/Deny/Ask
/// 4. 缓存检查 → 命中则 AutoApprove
/// 5. DenialTracker → 连续拒绝则升级
/// 6. 模式分发 → Classifier / Handler
/// 7. 结果后处理（拒绝跟踪、审计）
///
/// handler 改写输入先复检受保护路径，再签发 receipt 与缓存批准。
pub struct PermissionService {
    /// 配置
    config: RwLock<PermissionServiceConfig>,
    /// Synchronously readable mode authority used by invocation hard gates.
    mode: AtomicU8,
    /// 规则注册表
    rules: RwLock<RuleRegistry>,
    /// 会话级审批缓存
    cache: SessionApprovalCache,
    /// 原调用 scope 的连续/累计拒绝历史；阈值政策仍由服务共用。
    denial_trackers: tokio::sync::Mutex<ScopedDenialTrackers>,
    /// Classifier（auto 模式）
    classifier: Option<Arc<dyn Classifier>>,
    /// 权限请求处理器（可原地替换，避免重建整个服务导致配置丢失）
    request_handler: Arc<std::sync::RwLock<Arc<dyn PermissionRequestHandler>>>,
    /// 受保护路径检查器
    protected_paths: ProtectedPathChecker,
    /// 审计 Sink（可选）
    audit_sink: Option<Arc<dyn PermissionAuditSink>>,
}

/// Atomic result of one permission check.
#[derive(Debug, Clone)]
pub struct PermissionCheck {
    pub decision: PermissionDecision,
    pub updated_input: Option<Value>,
    /// Receipt bound to the final effective input when the decision allows it.
    pub approval_receipt: Option<ToolApprovalReceipt>,
}

/// Immutable identity and environment snapshot for one permission decision.
#[derive(Debug, Clone, Default)]
pub struct PermissionInvocationContext {
    pub scope_id: Option<String>,
    pub request_id: Option<String>,
    pub session_id: Option<String>,
    pub agent_name: Option<String>,
    pub timeout: Option<Duration>,
    pub permission: PermissionContext,
    pub classifier: ClassifierContext,
}

impl PermissionCheck {
    fn from_decision(decision: PermissionDecision) -> Self {
        Self {
            decision,
            updated_input: None,
            approval_receipt: None,
        }
    }

    fn for_input(decision: PermissionDecision, tool_name: &str, input: &Value) -> Result<Self> {
        let approval_receipt = if matches!(decision, PermissionDecision::Allow) {
            Some(
                ToolApprovalReceipt::issue(tool_name, input).map_err(|error| {
                    echo_core::error::ReactError::Other(format!(
                        "failed to canonicalize approval input: {error}"
                    ))
                })?,
            )
        } else {
            None
        };
        Ok(Self {
            decision,
            updated_input: None,
            approval_receipt,
        })
    }
}

impl PermissionService {
    const fn mode_code(mode: PermissionMode) -> u8 {
        match mode {
            PermissionMode::Default => 0,
            PermissionMode::Plan => 1,
            PermissionMode::AcceptEdits => 2,
            PermissionMode::BypassPermissions => 3,
            PermissionMode::Auto => 4,
            PermissionMode::Bubble => 5,
            PermissionMode::DontAsk => 6,
            PermissionMode::StrictConfirm => 7,
        }
    }

    fn mode_from_code(code: u8) -> PermissionMode {
        match code {
            1 => PermissionMode::Plan,
            2 => PermissionMode::AcceptEdits,
            3 => PermissionMode::BypassPermissions,
            4 => PermissionMode::Auto,
            5 => PermissionMode::Bubble,
            6 => PermissionMode::DontAsk,
            7 => PermissionMode::StrictConfirm,
            _ => PermissionMode::Default,
        }
    }

    fn default_confirmation_required(permissions: &[ToolPermission]) -> bool {
        permissions.contains(&ToolPermission::Write)
            || permissions.contains(&ToolPermission::Execute)
            || permissions.contains(&ToolPermission::Network)
            || permissions.contains(&ToolPermission::Sensitive)
    }

    fn accept_edits_confirmation_required(permissions: &[ToolPermission]) -> bool {
        permissions.contains(&ToolPermission::Execute)
            || permissions.contains(&ToolPermission::Network)
            || permissions.contains(&ToolPermission::Sensitive)
    }

    fn strict_confirmation_required(permissions: &[ToolPermission]) -> bool {
        permissions.contains(&ToolPermission::Write)
            || permissions.contains(&ToolPermission::Execute)
            || permissions.contains(&ToolPermission::Network)
            || permissions.contains(&ToolPermission::Sensitive)
    }

    /// 创建新的权限服务
    pub fn new() -> Self {
        let config = PermissionServiceConfig::default();
        let max_denials = config.max_consecutive_denials;
        let cache = match config.cache_ttl {
            Some(ttl) => SessionApprovalCache::with_ttl(ttl),
            None => SessionApprovalCache::new(),
        };
        Self {
            config: RwLock::new(config),
            mode: AtomicU8::new(Self::mode_code(PermissionMode::Default)),
            rules: RwLock::new(RuleRegistry::new()),
            cache,
            denial_trackers: tokio::sync::Mutex::new(ScopedDenialTrackers::new(max_denials)),
            classifier: None,
            request_handler: Arc::new(std::sync::RwLock::new(Arc::new(
                NullPermissionRequestHandler,
            ))),
            protected_paths: ProtectedPathChecker::new(),
            audit_sink: None,
        }
    }

    /// 从 `HumanLoopProvider` 创建权限服务
    ///
    /// 便捷构造方法，自动将 Provider 适配为 `PermissionRequestHandler`。
    pub fn from_provider(provider: Arc<dyn super::HumanLoopProvider>) -> Self {
        let handler: Arc<dyn PermissionRequestHandler> = Arc::new(DynProviderHandler { provider });
        Self::new().with_request_handler(handler)
    }

    /// 设置权限模式
    pub fn with_mode(self, mode: PermissionMode) -> Self {
        self.mode.store(Self::mode_code(mode), Ordering::Release);
        if let Ok(mut config) = self.config.try_write() {
            config.mode = mode;
        }
        self
    }

    /// 设置 Classifier
    pub fn with_classifier(mut self, classifier: Arc<dyn Classifier>) -> Self {
        self.classifier = Some(classifier);
        self
    }

    /// 设置权限请求处理器
    pub fn with_request_handler(mut self, handler: Arc<dyn PermissionRequestHandler>) -> Self {
        self.request_handler = Arc::new(std::sync::RwLock::new(handler));
        self
    }

    /// 是否已配置真实的权限请求处理器（非 NullHandler）
    /// 使用 trait method 标记而非 type_name 字符串匹配
    fn has_real_handler(&self) -> bool {
        if let Ok(handler) = self.request_handler.read() {
            return !handler.is_null_handler();
        }
        true // lock poisoned — assume real handler
    }

    /// 原地替换权限请求处理器（provider），不重建整个 PermissionService。
    ///
    /// 这是 `set_human_loop_provider` 的正确底层调用：它保留了 mode、
    /// bypass_disabled、classifier、audit_sink、protected_paths、缓存等所有配置，
    /// 只替换 handler。避免了 `build_permission_service` 全量重建导致的状态丢失。
    pub fn replace_provider(&self, provider: Arc<dyn super::HumanLoopProvider>) {
        let handler: Arc<dyn PermissionRequestHandler> = Arc::new(DynProviderHandler { provider });
        if let Ok(mut guard) = self.request_handler.write() {
            *guard = handler;
        }
        // 切换 provider 时清除审批缓存——旧 provider 的审批不应延续到新 provider
        self.cache.clear();
    }

    /// Replace only the UI/provider transport and keep existing session approvals.
    ///
    /// desktop UI/Tauri installs a per-run provider before each message so concurrent
    /// conversations stay isolated. That provider swap is not a permission
    /// boundary and must not erase approvals such as "approve for this session".
    pub fn replace_provider_preserving_cache(&self, provider: Arc<dyn super::HumanLoopProvider>) {
        let handler: Arc<dyn PermissionRequestHandler> = Arc::new(DynProviderHandler { provider });
        if let Ok(mut guard) = self.request_handler.write() {
            *guard = handler;
        }
    }

    /// 设置最大连续拒绝次数
    pub fn with_max_consecutive_denials(mut self, max: u32) -> Self {
        if let Ok(mut config) = self.config.try_write() {
            config.max_consecutive_denials = max;
        }
        self.denial_trackers = tokio::sync::Mutex::new(ScopedDenialTrackers::new(max));
        self
    }

    /// 设置受保护路径检查器
    pub fn with_protected_paths(mut self, checker: ProtectedPathChecker) -> Self {
        self.protected_paths = checker;
        self
    }

    /// Return and audit a non-overridable denial for the effective tool input.
    /// Both normal policy and Hook approval use this single protected-path path.
    pub fn protected_path_decision(
        &self,
        tool_name: &str,
        tool_input: &Value,
    ) -> Option<PermissionDecision> {
        self.protected_path_decision_since(tool_name, tool_input, std::time::Instant::now())
    }

    fn protected_path_decision_since(
        &self,
        tool_name: &str,
        tool_input: &Value,
        pipeline_start: std::time::Instant,
    ) -> Option<PermissionDecision> {
        match self.protected_paths.check(tool_name, tool_input) {
            ProtectedPathResult::Protected {
                matched_pattern,
                path,
            } => {
                let decision = PermissionDecision::Deny {
                    reason: format!("受保护路径 '{}'（匹配规则 '{}'）", path, matched_pattern),
                };
                self.record_audit(
                    tool_name,
                    tool_input,
                    &decision,
                    "protected_path",
                    "protected_paths",
                    pipeline_start,
                    pipeline_start.elapsed(),
                );
                Some(decision)
            }
            ProtectedPathResult::Safe => None,
        }
    }

    /// 设置审计 Sink
    pub fn with_audit_sink(mut self, sink: Arc<dyn PermissionAuditSink>) -> Self {
        self.audit_sink = Some(sink);
        self
    }

    /// 添加规则
    pub async fn add_rule(&self, rule: PermissionRule) {
        let mut rules = self.rules.write().await;
        rules.add_rule(rule);
    }

    /// 批量添加规则
    pub async fn add_rules(&self, rules: Vec<PermissionRule>) {
        let mut registry = self.rules.write().await;
        registry.add_rules(rules);
    }

    /// Remove one exact rule while preserving unrelated session and policy rules.
    pub async fn remove_rule(&self, rule: &PermissionRule) -> bool {
        self.rules.write().await.remove_rule(rule)
    }

    /// 应用权限更新
    pub async fn apply_update(&self, update: PermissionUpdate) {
        match update {
            PermissionUpdate::AddRule {
                matcher,
                behavior,
                source,
            } => {
                let rule = Self::parse_rule(matcher, behavior, source);
                let mut rules = self.rules.write().await;
                rules.add_rule(rule);
            }
            PermissionUpdate::RemoveRule { matcher } => {
                let mut rules = self.rules.write().await;
                rules.remove_by_matcher(&matcher);
            }
            PermissionUpdate::SetMode { mode } => {
                self.set_mode(mode).await;
            }
        }
    }

    /// 批量应用更新
    pub async fn apply_updates(&self, updates: Vec<PermissionUpdate>) {
        for update in updates {
            self.apply_update(update).await;
        }
    }

    /// 设置权限模式
    pub async fn set_mode(&self, mode: PermissionMode) {
        self.mode.store(Self::mode_code(mode), Ordering::Release);
        self.config.write().await.mode = mode;
    }

    /// 同步设置权限模式（用于非 async 上下文，如 slash 命令回调）。
    ///
    /// 使用 `try_write()` 避免阻塞 — 在 agent 锁内调用时 PermissionService
    /// 不会有并发写入竞争，因此 `try_write` 几乎不会失败。
    pub fn set_mode_sync(&self, mode: PermissionMode) {
        self.mode.store(Self::mode_code(mode), Ordering::Release);
        if let Ok(mut cfg) = self.config.try_write() {
            cfg.mode = mode;
        }
    }

    /// 获取当前权限模式
    pub async fn mode(&self) -> PermissionMode {
        self.current_mode()
    }

    /// Return the current mode without awaiting the mutable config projection.
    pub fn current_mode(&self) -> PermissionMode {
        Self::mode_from_code(self.mode.load(Ordering::Acquire))
    }

    /// Pure, side-effect-free prediction used only to split tool batches into
    /// concurrent vs approval-serialized groups.
    ///
    /// This must never call the request handler: batch planning does not have
    /// the real tool arguments and must not show a human approval dialog.
    /// The execution path still calls [`Self::check_with_permissions`] with the real
    /// input before running the tool.
    pub async fn would_request_human_for_permissions(
        &self,
        tool_name: &str,
        permissions: &[ToolPermission],
    ) -> bool {
        let mode = self.current_mode();

        if matches!(
            mode,
            PermissionMode::BypassPermissions
                | PermissionMode::Auto
                | PermissionMode::DontAsk
                | PermissionMode::Plan
        ) {
            return false;
        }

        {
            let rules = self.rules.read().await;
            if let Some(behavior) = rules.check(tool_name, permissions) {
                return matches!(
                    behavior.to_decision(),
                    PermissionDecision::RequireApproval | PermissionDecision::Ask { .. }
                );
            }
        }

        match mode {
            PermissionMode::Default => Self::default_confirmation_required(permissions),
            PermissionMode::AcceptEdits => Self::accept_edits_confirmation_required(permissions),
            PermissionMode::StrictConfirm => Self::strict_confirmation_required(permissions),
            PermissionMode::Bubble => true,
            _ => false,
        }
    }

    /// 撤销某工具的会话级审批缓存
    pub fn revoke_cache(&self, scope_id: &str, tool_name: &str) {
        self.cache.revoke(scope_id, tool_name);
    }

    /// 检查会话级审批缓存是否覆盖一次具体的工具调用。
    ///
    /// 这是 `SessionApprovalCache` 的 service-owned 薄封装；权限匹配、TTL
    /// 和缓存范围仍由缓存本身决定，调用方不应复制这些规则。
    pub fn is_approved(&self, scope_id: &str, tool_name: &str, args: &Value) -> bool {
        self.cache.is_approved(scope_id, tool_name, args)
    }

    /// 记录一次会话级审批缓存。
    pub fn record_approval(
        &self,
        scope_id: &str,
        tool_name: &str,
        args: &Value,
        scope: ApprovalScope,
    ) {
        self.cache.record_approval(scope_id, tool_name, args, scope);
    }

    /// 清理已过期的会话级审批缓存，并返回移除条目数。
    pub fn cleanup_expired(&self) -> usize {
        self.cache.cleanup_expired()
    }

    /// 返回会话级审批缓存统计信息。
    pub fn stats(&self) -> super::approval_cache::CacheStats {
        self.cache.stats()
    }

    /// 清空所有审批缓存
    pub fn clear_cache(&self) {
        self.cache.clear();
    }

    /// 记录审计条目（fire-and-forget，不阻塞管线）
    #[allow(clippy::too_many_arguments)]
    fn record_audit(
        &self,
        tool_name: &str,
        tool_input: &Value,
        decision: &PermissionDecision,
        reason: &str,
        source: &str,
        pipeline_start: std::time::Instant,
        decision_duration: std::time::Duration,
    ) {
        if let Some(sink) = &self.audit_sink {
            let entry = PermissionAuditEntry::new(
                tool_name,
                tool_input,
                decision,
                reason,
                source,
                pipeline_start,
                decision_duration,
            );
            let sink = sink.clone();
            tokio::spawn(async move {
                sink.record(entry).await;
            });
        }
    }

    /// 统一权限检查入口
    pub async fn check(&self, tool_name: &str, tool_input: &Value) -> Result<PermissionDecision> {
        self.check_with_permissions(tool_name, tool_input, &[])
            .await
    }

    /// 带权限类型的检查
    ///
    /// 审批管线：
    /// 0. 受保护路径检查 → 在所有权限模式之前拒绝，包括 Bypass
    /// 1. BypassPermissions → Allow
    /// 2. Plan 模式 → 按 permissions 过滤
    /// 3. 规则匹配 → Allow/Deny/Ask
    /// 4. 缓存检查 → 命中则 AutoApprove
    /// 5. DenialTracker → 连续拒绝则升级
    /// 6. 模式分发（Classifier / Handler）
    /// 7. 结果后处理（拒绝跟踪、审计）
    ///
    /// handler 改写输入先复检受保护路径，再签发 receipt 与缓存批准。
    pub async fn check_with_permissions(
        &self,
        tool_name: &str,
        tool_input: &Value,
        permissions: &[ToolPermission],
    ) -> Result<PermissionDecision> {
        self.check_with_permissions_in_mode(tool_name, tool_input, permissions, None)
            .await
    }

    /// Check permissions with an optional call-scoped mode override.
    ///
    /// The override is not written into the service configuration, so
    /// concurrent tool calls cannot leak a hook-selected mode into each other.
    pub async fn check_with_permissions_in_mode(
        &self,
        tool_name: &str,
        tool_input: &Value,
        permissions: &[ToolPermission],
        mode_override: Option<PermissionMode>,
    ) -> Result<PermissionDecision> {
        Ok(self
            .check_with_permissions_result_in_mode(
                tool_name,
                tool_input,
                permissions,
                mode_override,
            )
            .await?
            .decision)
    }

    /// Check permissions and keep any user-updated input bound to this decision.
    pub async fn check_with_permissions_result_in_mode(
        &self,
        tool_name: &str,
        tool_input: &Value,
        permissions: &[ToolPermission],
        mode_override: Option<PermissionMode>,
    ) -> Result<PermissionCheck> {
        self.check_with_permissions_result_in_mode_and_context(
            tool_name,
            tool_input,
            permissions,
            mode_override,
            None,
        )
        .await
    }

    /// Require a fresh handler decision for this invocation, even when an allow
    /// rule, session approval or automatic mode would ordinarily allow it.
    ///
    /// Existing denials still apply. A missing real handler is an error, never
    /// an approval. The same handler post-processing rechecks rewritten input,
    /// records explicitly granted scope and issues the final-input receipt.
    /// Suggestions are descriptive custom responses, not inferred grants.
    /// Cancellation remains owned by the caller awaiting this operation.
    pub async fn request_approval_with_context(
        &self,
        tool_name: &str,
        tool_input: &Value,
        permissions: &[ToolPermission],
        mode_override: Option<PermissionMode>,
        invocation: Option<&PermissionInvocationContext>,
        suggestions: &[String],
    ) -> Result<PermissionCheck> {
        let start = std::time::Instant::now();
        if let Some(decision) = self.protected_path_decision_since(tool_name, tool_input, start) {
            return Ok(PermissionCheck::from_decision(decision));
        }
        let mode = mode_override.unwrap_or_else(|| self.current_mode());
        let mode_denial = if mode == PermissionMode::BypassPermissions
            && self.config.read().await.bypass_disabled
        {
            Some("BypassPermissions 模式已被管理员禁用")
        } else if mode == PermissionMode::Plan
            && permissions.iter().any(|permission| {
                matches!(
                    permission,
                    ToolPermission::Write | ToolPermission::Execute | ToolPermission::Sensitive
                )
            })
        {
            Some("Plan 模式不允许写入或执行操作")
        } else {
            None
        };
        let denial = if let Some(reason) = mode_denial {
            Some(PermissionDecision::Deny {
                reason: reason.into(),
            })
        } else {
            let decision = self
                .rules
                .read()
                .await
                .check(tool_name, permissions)
                .map(|behavior| behavior.to_decision());
            match decision {
                Some(decision) if decision.is_denied() => Some(decision),
                None if mode == PermissionMode::DontAsk => Some(Self::dont_ask_denial(tool_name)),
                _ => None,
            }
        };
        if let Some(decision) = denial {
            self.record_audit(
                tool_name,
                tool_input,
                &decision,
                "denied",
                "explicit_approval",
                start,
                start.elapsed(),
            );
            return Ok(PermissionCheck::from_decision(decision));
        }
        if !self.has_real_handler() {
            return Err(echo_core::error::ReactError::Other(format!(
                "Tool '{tool_name}' explicitly requires approval but no permission request handler is configured"
            )));
        }
        let (check, audited) = self
            .check_with_handler_and_suggestions(
                tool_name,
                tool_input,
                permissions,
                invocation,
                suggestions,
            )
            .await?;
        self.finish_check(
            tool_name,
            tool_input,
            check,
            audited,
            start,
            (
                "explicit_approval",
                invocation.and_then(|context| context.scope_id.as_deref()),
            ),
        )
        .await
    }

    /// Check permissions with invocation context for automatic classification.
    pub async fn check_with_permissions_result_in_mode_and_context(
        &self,
        tool_name: &str,
        tool_input: &Value,
        permissions: &[ToolPermission],
        mode_override: Option<PermissionMode>,
        invocation: Option<&PermissionInvocationContext>,
    ) -> Result<PermissionCheck> {
        let pipeline_start = std::time::Instant::now();
        // Snapshot configuration before touching rules, the denial tracker or
        // a user-provided handler. Holding the read guard across those awaits
        // would deadlock a concurrent `apply_update(SetMode)` (rules -> config)
        // or a re-entrant permission update from a HumanLoopProvider callback.
        let config = self.config.read().await.clone();
        let effective_mode = mode_override.unwrap_or_else(|| self.current_mode());
        let scope_id = invocation.and_then(|context| context.scope_id.as_deref());

        // 辅助闭包：审计 + 返回
        macro_rules! audit_return {
            ($decision:expr, $reason:expr, $source:expr) => {{
                let d = $decision;
                self.record_audit(
                    tool_name,
                    tool_input,
                    &d,
                    $reason,
                    $source,
                    pipeline_start,
                    pipeline_start.elapsed(),
                );
                return PermissionCheck::for_input(d, tool_name, tool_input);
            }};
        }

        // 0. 受保护路径检查（最高优先级，在任何权限模式之前）
        // 即使在 BypassPermissions 模式下，.git/.ssh/.env 等也必须被保护
        if let Some(decision) =
            self.protected_path_decision_since(tool_name, tool_input, pipeline_start)
        {
            return Ok(PermissionCheck::from_decision(decision));
        }

        // 1. Bypass 模式（可被管理员禁用）
        if effective_mode == PermissionMode::BypassPermissions {
            if config.bypass_disabled {
                audit_return!(
                    PermissionDecision::Deny {
                        reason: "BypassPermissions 模式已被管理员禁用".to_string(),
                    },
                    "bypass_disabled",
                    "bypass_mode"
                );
            }
            audit_return!(PermissionDecision::Allow, "bypass", "bypass_mode");
        }

        // 2. Plan 模式检查
        if effective_mode == PermissionMode::Plan {
            if permissions.contains(&ToolPermission::Write)
                || permissions.contains(&ToolPermission::Execute)
                || permissions.contains(&ToolPermission::Sensitive)
            {
                audit_return!(
                    PermissionDecision::Deny {
                        reason: "Plan 模式不允许写入或执行操作".to_string(),
                    },
                    "plan_mode",
                    "plan_mode"
                );
            }
            audit_return!(PermissionDecision::Allow, "plan_mode", "plan_mode");
        }

        // 4. 检查规则注册表
        let rule_decision = {
            let rules = self.rules.read().await;
            rules
                .check(tool_name, permissions)
                .map(|behavior| behavior.to_decision())
        };
        if let Some(decision) = rule_decision {
            if matches!(
                decision,
                PermissionDecision::RequireApproval | PermissionDecision::Ask { .. }
            ) && self.has_real_handler()
            {
                return self
                    .check_with_handler(tool_name, tool_input, permissions, invocation)
                    .await
                    .map(|(check, _)| check);
            }
            audit_return!(decision, "rule_match", "rules");
        }

        // 5. 缓存检查
        if scope_id.is_some_and(|scope_id| self.cache.is_approved(scope_id, tool_name, tool_input))
        {
            audit_return!(PermissionDecision::Allow, "cache_hit", "approval_cache");
        }

        // 6. DenialTracker 检查 — 连续拒绝过多则升级为人工审批
        {
            let mut trackers = self.denial_trackers.lock().await;
            if trackers.for_scope(scope_id).should_fallback() {
                drop(trackers);
                if self.has_real_handler() {
                    return self
                        .check_with_handler(tool_name, tool_input, permissions, invocation)
                        .await
                        .map(|(check, _)| check);
                }
                audit_return!(
                    PermissionDecision::RequireApproval,
                    "denial_tracker_fallback",
                    "denial_tracker"
                );
            }
        }

        // 5.5 未配置 handler 时直接返回 RequireApproval（而非静默拒绝）
        let needs_handler = match effective_mode {
            PermissionMode::Default => Self::default_confirmation_required(permissions),
            PermissionMode::AcceptEdits => Self::accept_edits_confirmation_required(permissions),
            PermissionMode::StrictConfirm => Self::strict_confirmation_required(permissions),
            _ => false,
        };
        if needs_handler && !self.has_real_handler() {
            audit_return!(
                PermissionDecision::RequireApproval,
                "no_handler",
                "handler_check"
            );
        }

        // 6. 模式分发
        let mut protected_path_audited = false;
        let check = match effective_mode {
            PermissionMode::Auto => {
                let decision = self
                    .check_with_classifier(
                        tool_name,
                        tool_input,
                        invocation
                            .map(|context| context.classifier.clone())
                            .unwrap_or_default(),
                    )
                    .await?;
                if matches!(
                    decision,
                    PermissionDecision::RequireApproval | PermissionDecision::Ask { .. }
                ) && self.has_real_handler()
                {
                    let (check, audited) = self
                        .check_with_handler(tool_name, tool_input, permissions, invocation)
                        .await?;
                    protected_path_audited = audited;
                    check
                } else {
                    PermissionCheck::for_input(decision, tool_name, tool_input)?
                }
            }
            PermissionMode::Default => {
                if Self::default_confirmation_required(permissions) {
                    let (check, audited) = self
                        .check_with_handler(tool_name, tool_input, permissions, invocation)
                        .await?;
                    protected_path_audited = audited;
                    check
                } else {
                    PermissionCheck::for_input(PermissionDecision::Allow, tool_name, tool_input)?
                }
            }
            PermissionMode::Plan => {
                // Plan 已在步骤 2 处理，此处不应到达
                PermissionCheck::for_input(PermissionDecision::Allow, tool_name, tool_input)?
            }
            PermissionMode::AcceptEdits => {
                if Self::accept_edits_confirmation_required(permissions) {
                    let (check, audited) = self
                        .check_with_handler(tool_name, tool_input, permissions, invocation)
                        .await?;
                    protected_path_audited = audited;
                    check
                } else {
                    PermissionCheck::for_input(PermissionDecision::Allow, tool_name, tool_input)?
                }
            }
            PermissionMode::StrictConfirm => {
                if Self::strict_confirmation_required(permissions) {
                    let (check, audited) = self
                        .check_with_handler(tool_name, tool_input, permissions, invocation)
                        .await?;
                    protected_path_audited = audited;
                    check
                } else {
                    PermissionCheck::for_input(PermissionDecision::Allow, tool_name, tool_input)?
                }
            }
            PermissionMode::DontAsk => {
                PermissionCheck::from_decision(Self::dont_ask_denial(tool_name))
            }
            PermissionMode::Bubble => {
                if self.has_real_handler() {
                    let (check, audited) = self
                        .check_with_handler(tool_name, tool_input, permissions, invocation)
                        .await?;
                    protected_path_audited = audited;
                    check
                } else {
                    PermissionCheck::from_decision(PermissionDecision::RequireApproval)
                }
            }
            PermissionMode::BypassPermissions => {
                // Bypass 已在步骤 1 处理，此处不应到达
                PermissionCheck::for_input(PermissionDecision::Allow, tool_name, tool_input)?
            }
        };
        self.finish_check(
            tool_name,
            tool_input,
            check,
            protected_path_audited,
            pipeline_start,
            ("mode_dispatch", scope_id),
        )
        .await
    }

    fn dont_ask_denial(tool_name: &str) -> PermissionDecision {
        PermissionDecision::Deny {
            reason: format!(
                "DontAsk 模式下工具 '{}' 未匹配任何允许规则，已静默拒绝",
                tool_name
            ),
        }
    }

    async fn finish_check(
        &self,
        tool_name: &str,
        tool_input: &Value,
        check: PermissionCheck,
        protected_path_audited: bool,
        pipeline_start: std::time::Instant,
        (source, scope_id): (&str, Option<&str>),
    ) -> Result<PermissionCheck> {
        let decision = &check.decision;

        // 7. 结果后处理
        match decision {
            PermissionDecision::Allow => {
                let mut trackers = self.denial_trackers.lock().await;
                trackers.for_scope(scope_id).reset();
            }
            PermissionDecision::Deny { .. } => {
                let mut trackers = self.denial_trackers.lock().await;
                trackers.for_scope(scope_id).record_denial();
            }
            _ => {}
        }

        // 8. 审计记录（最终决策）
        let reason = match decision {
            PermissionDecision::Allow => "allowed",
            PermissionDecision::Deny { .. } => "denied",
            PermissionDecision::RequireApproval => "require_approval",
            PermissionDecision::Ask { .. } => "ask",
        };
        if !protected_path_audited {
            self.record_audit(
                tool_name,
                tool_input,
                decision,
                reason,
                source,
                pipeline_start,
                pipeline_start.elapsed(),
            );
        }

        Ok(check)
    }

    /// 使用 Classifier 检查（Auto 模式）
    async fn check_with_classifier(
        &self,
        tool_name: &str,
        tool_input: &Value,
        context: ClassifierContext,
    ) -> Result<PermissionDecision> {
        if let Some(classifier) = &self.classifier {
            let result = classifier.classify(tool_name, tool_input, &context).await?;

            if result.confidence < 0.8 {
                Ok(PermissionDecision::RequireApproval)
            } else if result.should_block {
                Ok(PermissionDecision::Deny {
                    reason: result.reason,
                })
            } else {
                Ok(PermissionDecision::Allow)
            }
        } else {
            // 没有 Classifier，回退到用户确认
            Ok(PermissionDecision::RequireApproval)
        }
    }

    /// 使用 PermissionRequestHandler 检查
    async fn check_with_handler(
        &self,
        tool_name: &str,
        tool_input: &Value,
        permissions: &[ToolPermission],
        invocation: Option<&PermissionInvocationContext>,
    ) -> Result<(PermissionCheck, bool)> {
        self.check_with_handler_and_suggestions(tool_name, tool_input, permissions, invocation, &[])
            .await
    }

    async fn check_with_handler_and_suggestions(
        &self,
        tool_name: &str,
        tool_input: &Value,
        permissions: &[ToolPermission],
        invocation: Option<&PermissionInvocationContext>,
        suggestions: &[String],
    ) -> Result<(PermissionCheck, bool)> {
        let risk_level = RiskLevel::from_permissions(permissions);

        let mut request = PermissionRequest::new(tool_name, tool_input.clone())
            .with_permissions(permissions.to_vec())
            .with_risk_level(risk_level)
            .with_risk_based_suggestions();
        // Hook text carries advice, not a typed approval action. Keep the
        // standard approval choices and preserve each supplied label verbatim.
        request
            .suggestions
            .extend(suggestions.iter().map(|text| Suggestion {
                label: text.clone(),
                description: text.clone(),
                action: SuggestedAction::Custom {
                    response: text.clone(),
                },
                recommended: false,
                shortcut: None,
            }));
        if let Some(invocation) = invocation {
            request.context = invocation.permission.clone();
            request.request_id = invocation.request_id.clone();
            request.session_id = invocation.session_id.clone();
            request.agent_name = invocation.agent_name.clone();
            request.timeout = invocation.timeout;
        }

        // 通过 RwLock 读取当前 handler（支持运行时原地替换 provider）
        let handler = self
            .request_handler
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let response = handler.handle(request).await?;

        let updated_input = response.updated_input.clone();
        let final_input = updated_input.as_ref().unwrap_or(tool_input);
        if updated_input.is_some()
            && let Some(decision) = self.protected_path_decision(tool_name, final_input)
        {
            return Ok((PermissionCheck::from_decision(decision), true));
        }

        // 处理审批缓存。缓存范围是响应中的显式字段，不能从通用规则更新猜测。
        if let Some(scope_id) = invocation.and_then(|context| context.scope_id.as_deref())
            && matches!(response.decision, PermissionResponseDecision::Allowed)
        {
            self.cache.record_approval(
                scope_id,
                tool_name,
                final_input,
                response.approval_scope.unwrap_or(ApprovalScope::Once),
            );
        }

        // 处理规则更新
        if !response.rule_updates.is_empty() {
            self.apply_updates(response.rule_updates).await;
        }

        let decision = match response.decision {
            PermissionResponseDecision::Allowed => PermissionDecision::Allow,
            PermissionResponseDecision::Denied { reason } => PermissionDecision::Deny {
                reason: reason.unwrap_or_else(|| "用户拒绝".to_string()),
            },
            PermissionResponseDecision::NeedMoreInfo { question } => PermissionDecision::Ask {
                suggestions: vec![question],
            },
        };
        let final_check = if matches!(decision, PermissionDecision::Allow) {
            let effective_input = updated_input.as_ref().unwrap_or(tool_input);
            let approval_receipt =
                ToolApprovalReceipt::issue(tool_name, effective_input).map_err(|error| {
                    echo_core::error::ReactError::Other(format!(
                        "failed to canonicalize approval input: {error}"
                    ))
                })?;
            PermissionCheck {
                decision,
                updated_input,
                approval_receipt: Some(approval_receipt),
            }
        } else {
            PermissionCheck {
                decision,
                updated_input,
                approval_receipt: None,
            }
        };
        Ok((final_check, false))
    }

    /// 解析规则
    fn parse_rule(matcher: String, behavior: String, source: String) -> PermissionRule {
        let rule_matcher = RuleMatcher::Pattern { pattern: matcher };
        let rule_behavior = match behavior.as_str() {
            "allow" => RuleBehavior::Allow,
            "deny" => RuleBehavior::Deny {
                reason: "规则拒绝".to_string(),
            },
            "ask" => RuleBehavior::Ask {
                suggestions: vec!["允许".to_string(), "拒绝".to_string()],
            },
            _ => RuleBehavior::Allow,
        };
        let rule_source = match source.as_str() {
            "default" => RuleSource::Default,
            "local_settings" => RuleSource::LocalSettings,
            "project_settings" => RuleSource::ProjectSettings,
            "user_settings" => RuleSource::UserSettings,
            "managed" => RuleSource::Managed,
            "cli_arg" => RuleSource::CliArg,
            "session" => RuleSource::Session,
            "cliArg" => RuleSource::CliArg,
            "userSettings" => RuleSource::UserSettings,
            "projectSettings" => RuleSource::ProjectSettings,
            "localSettings" => RuleSource::LocalSettings,
            _ => RuleSource::Default,
        };

        PermissionRule {
            matcher: rule_matcher,
            behavior: rule_behavior,
            source: rule_source,
            description: None,
        }
    }

    /// 清空规则
    pub async fn clear_rules(&self) {
        let mut rules = self.rules.write().await;
        rules.clear();
    }

    /// 获取所有规则
    pub async fn all_rules(&self) -> Vec<PermissionRule> {
        let rules = self.rules.read().await;
        rules.all_rules().to_vec()
    }
}

impl Default for PermissionService {
    fn default() -> Self {
        Self::new()
    }
}

// ── Null Handler ────────────────────────────────────────────────────────────────

/// 空权限请求处理器（默认占位实现）
///
/// 不应该被直接调用 — `check_with_permissions` 会检测到此 handler 并短路返回
/// `RequireApproval`，避免静默拒绝所有工具调用。
struct NullPermissionRequestHandler;

#[async_trait]
impl PermissionRequestHandler for NullPermissionRequestHandler {
    async fn handle(&self, _request: PermissionRequest) -> Result<PermissionResponse> {
        // 不应到达此路径，但作为安全保障返回拒绝
        Ok(PermissionResponse::denied(Some(
            "没有配置权限请求处理器".to_string(),
        )))
    }

    fn is_null_handler(&self) -> bool {
        true
    }
}

// ── Dyn Provider Handler (桥接 dyn HumanLoopProvider) ─────────────────────────

/// 将 `dyn HumanLoopProvider` 桥接到 `PermissionRequestHandler`
///
/// 解决 `DefaultPermissionRequestHandler<P>` 无法直接接受 `dyn HumanLoopProvider` 的问题。
struct DynProviderHandler {
    provider: Arc<dyn super::HumanLoopProvider>,
}

#[async_trait]
impl PermissionRequestHandler for DynProviderHandler {
    async fn handle(&self, request: PermissionRequest) -> Result<PermissionResponse> {
        use super::HumanLoopResponse;

        let tool_name = request.tool_name.clone();
        let req = request.into_human_loop_request();

        let provider = super::invocation_provider().unwrap_or_else(|| self.provider.clone());
        match provider.request(req).await? {
            HumanLoopResponse::Approved => Ok(PermissionResponse::allowed()),
            HumanLoopResponse::ApprovedWithScope { scope } => {
                Ok(response_with_scope(&tool_name, scope))
            }
            HumanLoopResponse::ModifiedArgs { args, scope } => {
                // 保留用户修改的参数，传递给调用方
                let mut response = response_with_scope(&tool_name, scope);
                response.updated_input = Some(args);
                Ok(response)
            }
            HumanLoopResponse::Rejected { reason } => Ok(PermissionResponse::denied(reason)),
            HumanLoopResponse::Text(text) => Ok(PermissionResponse::allowed().with_feedback(text)),
            HumanLoopResponse::Timeout => {
                Ok(PermissionResponse::denied(Some("请求超时".to_string())))
            }
            HumanLoopResponse::Deferred => {
                Ok(PermissionResponse::denied(Some("审批被推迟".to_string())))
            }
            HumanLoopResponse::Selection { .. } => Ok(PermissionResponse::denied(Some(
                "收到意外的 Selection 响应".to_string(),
            ))),
        }
    }
}

fn response_with_scope(_tool_name: &str, scope: ApprovalScope) -> PermissionResponse {
    match scope {
        ApprovalScope::Once => PermissionResponse::allowed(),
        ApprovalScope::Session => PermissionResponse {
            decision: PermissionResponseDecision::Allowed,
            rule_updates: Vec::new(),
            feedback: None,
            updated_input: None,
            approval_scope: Some(ApprovalScope::Session),
        },
        ApprovalScope::SessionTool => PermissionResponse {
            decision: PermissionResponseDecision::Allowed,
            rule_updates: Vec::new(),
            feedback: None,
            updated_input: None,
            approval_scope: Some(ApprovalScope::SessionTool),
        },
    }
}

// ── 权限服务构建器 ──────────────────────────────────────────────────────────────

/// 权限服务构建器
pub struct PermissionServiceBuilder {
    config: PermissionServiceConfig,
    rules: RuleRegistry,
    classifier: Option<Arc<dyn Classifier>>,
    request_handler: Option<Arc<dyn PermissionRequestHandler>>,
    protected_paths: ProtectedPathChecker,
}

impl PermissionServiceBuilder {
    pub fn new() -> Self {
        Self {
            config: PermissionServiceConfig::default(),
            rules: RuleRegistry::new(),
            classifier: None,
            request_handler: None,
            protected_paths: ProtectedPathChecker::new(),
        }
    }

    pub fn mode(mut self, mode: PermissionMode) -> Self {
        self.config.mode = mode;
        self
    }

    pub fn max_consecutive_denials(mut self, max: u32) -> Self {
        self.config.max_consecutive_denials = max;
        self
    }

    pub fn rule(mut self, rule: PermissionRule) -> Self {
        self.rules.add_rule(rule);
        self
    }

    pub fn classifier(mut self, classifier: Arc<dyn Classifier>) -> Self {
        self.classifier = Some(classifier);
        self
    }

    pub fn request_handler(mut self, handler: Arc<dyn PermissionRequestHandler>) -> Self {
        self.request_handler = Some(handler);
        self
    }

    pub fn protected_paths(mut self, checker: ProtectedPathChecker) -> Self {
        self.protected_paths = checker;
        self
    }

    pub fn build(self) -> PermissionService {
        let max_denials = self.config.max_consecutive_denials;
        let mode = self.config.mode;
        PermissionService {
            config: RwLock::new(self.config),
            mode: AtomicU8::new(PermissionService::mode_code(mode)),
            rules: RwLock::new(self.rules),
            cache: SessionApprovalCache::new(),
            denial_trackers: tokio::sync::Mutex::new(ScopedDenialTrackers::new(max_denials)),
            classifier: self.classifier,
            request_handler: Arc::new(std::sync::RwLock::new(
                self.request_handler
                    .unwrap_or_else(|| Arc::new(NullPermissionRequestHandler)),
            )),
            protected_paths: self.protected_paths,
            audit_sink: None,
        }
    }
}

impl Default for PermissionServiceBuilder {
    fn default() -> Self {
        Self::new()
    }
}

// ── 单元测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use echo_core::error::Result as EchoResult;
    use futures::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn invocation(scope_id: &str) -> PermissionInvocationContext {
        PermissionInvocationContext {
            scope_id: Some(scope_id.to_string()),
            ..PermissionInvocationContext::default()
        }
    }

    struct CountingAllowHandler {
        count: Arc<AtomicUsize>,
        response: PermissionResponse,
    }

    struct EchoModifiedInputHandler;
    struct ProtectedModifiedInputHandler;

    struct AuditChannel(tokio::sync::mpsc::UnboundedSender<PermissionAuditEntry>);

    #[async_trait::async_trait]
    impl PermissionAuditSink for AuditChannel {
        async fn record(&self, entry: PermissionAuditEntry) {
            let _ = self.0.send(entry);
        }
    }

    #[async_trait::async_trait]
    impl PermissionRequestHandler for CountingAllowHandler {
        async fn handle(&self, _request: PermissionRequest) -> EchoResult<PermissionResponse> {
            self.count.fetch_add(1, Ordering::SeqCst);
            Ok(self.response.clone())
        }
    }

    #[async_trait::async_trait]
    impl PermissionRequestHandler for EchoModifiedInputHandler {
        async fn handle(&self, request: PermissionRequest) -> EchoResult<PermissionResponse> {
            tokio::task::yield_now().await;
            Ok(PermissionResponse {
                decision: PermissionResponseDecision::Allowed,
                rule_updates: Vec::new(),
                feedback: None,
                updated_input: Some(serde_json::json!({
                    "approved_for": request.tool_input.get("request_id").cloned()
                })),
                approval_scope: None,
            })
        }
    }

    #[async_trait::async_trait]
    impl PermissionRequestHandler for ProtectedModifiedInputHandler {
        async fn handle(&self, _request: PermissionRequest) -> EchoResult<PermissionResponse> {
            Ok(PermissionResponse {
                decision: PermissionResponseDecision::Allowed,
                rule_updates: Vec::new(),
                feedback: None,
                updated_input: Some(serde_json::json!({"path": ".git/config"})),
                approval_scope: Some(ApprovalScope::Session),
            })
        }
    }

    struct TestHumanLoopProvider;

    impl super::super::HumanLoopProvider for TestHumanLoopProvider {
        fn request(
            &self,
            _req: super::super::HumanLoopRequest,
        ) -> BoxFuture<'_, EchoResult<super::super::HumanLoopResponse>> {
            Box::pin(async { Ok(super::super::HumanLoopResponse::Approved) })
        }
    }

    #[tokio::test]
    async fn explicit_approval_preserves_context_and_descriptive_suggestions() -> EchoResult<()> {
        struct CaptureHandler(Arc<tokio::sync::Mutex<Option<PermissionRequest>>>);
        #[async_trait::async_trait]
        impl PermissionRequestHandler for CaptureHandler {
            async fn handle(&self, request: PermissionRequest) -> EchoResult<PermissionResponse> {
                *self.0.lock().await = Some(request);
                Ok(PermissionResponse::allowed())
            }
        }
        let captured = Arc::new(tokio::sync::Mutex::new(None));
        let service = PermissionService::new()
            .with_request_handler(Arc::new(CaptureHandler(captured.clone())));
        let mut context = invocation("context-scope");
        context.request_id = Some("request 中文".into());
        context.session_id = Some("session".into());
        context.agent_name = Some("agent".into());
        context.timeout = Some(Duration::from_secs(7));
        context.permission.working_directory = Some("/workspace/中文".into());
        context.permission.affected_files = vec!["a.txt".into()];
        context
            .permission
            .metadata
            .insert("origin".into(), Value::String("hook".into()));
        let labels = vec!["Always allow 中文".into(), "second 🔎".into()];
        service
            .request_approval_with_context(
                "Read",
                &serde_json::json!({}),
                &[ToolPermission::Read],
                None,
                Some(&context),
                &labels,
            )
            .await?;
        let request = captured.lock().await.take().ok_or_else(|| {
            echo_core::error::ReactError::Other("missing observed request".into())
        })?;
        assert_eq!(request.request_id, context.request_id);
        assert_eq!(request.session_id, context.session_id);
        assert_eq!(request.agent_name, context.agent_name);
        assert_eq!(request.timeout, context.timeout);
        assert_eq!(
            request.context.working_directory,
            context.permission.working_directory
        );
        assert_eq!(
            request.context.affected_files,
            context.permission.affected_files
        );
        assert_eq!(request.context.metadata, context.permission.metadata);
        let custom: Vec<_> = request
            .suggestions
            .iter()
            .filter_map(|s| match &s.action {
                SuggestedAction::Custom { response } => {
                    assert_eq!(&s.label, response);
                    Some(s.label.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(custom, labels);
        Ok(())
    }

    #[tokio::test]
    async fn explicit_approval_ignores_cached_grants_but_preserves_scope_writes() -> EchoResult<()>
    {
        let count = Arc::new(AtomicUsize::new(0));
        let service =
            PermissionService::new().with_request_handler(Arc::new(CountingAllowHandler {
                count: count.clone(),
                response: PermissionResponse {
                    decision: PermissionResponseDecision::Allowed,
                    rule_updates: Vec::new(),
                    feedback: None,
                    updated_input: None,
                    approval_scope: Some(ApprovalScope::SessionTool),
                },
            }));
        let context = invocation("explicit-scope");
        let input = serde_json::json!({"path": "notes.txt"});
        for _ in 0..2 {
            let check = service
                .request_approval_with_context(
                    "Read",
                    &input,
                    &[ToolPermission::Read],
                    None,
                    Some(&context),
                    &[],
                )
                .await?;
            assert!(check.decision.is_allowed());
            assert!(
                check
                    .approval_receipt
                    .as_ref()
                    .is_some_and(|r| r.matches("Read", &input))
            );
        }
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert!(service.is_approved("explicit-scope", "Read", &input));
        let ordinary = service
            .check_with_permissions_result_in_mode_and_context(
                "Read",
                &input,
                &[ToolPermission::Read],
                None,
                Some(&context),
            )
            .await?;
        assert!(ordinary.decision.is_allowed());
        assert_eq!(count.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn explicit_approval_without_real_handler_fails_only_the_explicit_path() -> EchoResult<()>
    {
        let service = PermissionService::new().with_mode(PermissionMode::BypassPermissions);
        let input = serde_json::json!({});
        assert!(
            service
                .request_approval_with_context(
                    "Read",
                    &input,
                    &[ToolPermission::Read],
                    None,
                    None,
                    &[],
                )
                .await
                .is_err()
        );
        assert!(
            service
                .check_with_permissions("Read", &input, &[ToolPermission::Read])
                .await?
                .is_allowed()
        );
        Ok(())
    }

    #[tokio::test]
    async fn explicit_approval_denials_precede_handler_and_cached_approval() -> EchoResult<()> {
        let count = Arc::new(AtomicUsize::new(0));
        let service = PermissionService::new()
            .with_mode(PermissionMode::BypassPermissions)
            .with_request_handler(Arc::new(CountingAllowHandler {
                count: count.clone(),
                response: PermissionResponse::allowed(),
            }));
        service
            .add_rule(PermissionRule::deny(
                RuleMatcher::Pattern {
                    pattern: "Write".into(),
                },
                "explicit policy denial".into(),
                RuleSource::Session,
            ))
            .await;
        let input = serde_json::json!({"path":"notes.txt"});
        service.record_approval("scope", "Write", &input, ApprovalScope::SessionTool);
        let context = invocation("scope");
        let check = service
            .request_approval_with_context(
                "Write",
                &input,
                &[ToolPermission::Write],
                None,
                Some(&context),
                &[],
            )
            .await?;
        assert!(check.decision.is_denied());
        assert!(check.approval_receipt.is_none());
        assert_eq!(count.load(Ordering::SeqCst), 0);
        // The explicit path does not reorder ordinary full-auto semantics.
        assert!(
            service
                .check_with_permissions("Write", &input, &[ToolPermission::Write])
                .await?
                .is_allowed()
        );
        Ok(())
    }

    #[tokio::test]
    async fn explicit_approval_dont_ask_preserves_unmatched_denial() -> EchoResult<()> {
        let count = Arc::new(AtomicUsize::new(0));
        let service = PermissionService::new()
            .with_mode(PermissionMode::DontAsk)
            .with_request_handler(Arc::new(CountingAllowHandler {
                count: count.clone(),
                response: PermissionResponse::allowed(),
            }));
        let input = serde_json::json!({});
        let denied = service
            .request_approval_with_context("Read", &input, &[ToolPermission::Read], None, None, &[])
            .await?;
        assert!(denied.decision.is_denied());
        assert!(denied.approval_receipt.is_none());
        assert_eq!(count.load(Ordering::SeqCst), 0);
        service
            .add_rule(PermissionRule::allow(
                RuleMatcher::Pattern {
                    pattern: "Read".into(),
                },
                RuleSource::Session,
            ))
            .await;
        let allowed = service
            .request_approval_with_context("Read", &input, &[ToolPermission::Read], None, None, &[])
            .await?;
        assert!(allowed.decision.is_allowed());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn explicit_approval_reuses_modified_input_protection_and_receipts() -> EchoResult<()> {
        let context = invocation("rewrite-scope");
        let input = serde_json::json!({"path":"notes.txt", "request_id":"unicode 中文"});
        let protected =
            PermissionService::new().with_request_handler(Arc::new(ProtectedModifiedInputHandler));
        let check = protected
            .request_approval_with_context(
                "Write",
                &input,
                &[ToolPermission::Write],
                None,
                Some(&context),
                &[],
            )
            .await?;
        assert!(check.decision.is_denied());
        assert!(check.approval_receipt.is_none());
        assert!(!protected.is_approved(
            "rewrite-scope",
            "Write",
            &serde_json::json!({"path":".git/config"})
        ));

        let service =
            PermissionService::new().with_request_handler(Arc::new(EchoModifiedInputHandler));
        let check = service
            .request_approval_with_context(
                "Write",
                &input,
                &[ToolPermission::Write],
                None,
                Some(&context),
                &[],
            )
            .await?;
        let updated = check
            .updated_input
            .as_ref()
            .ok_or_else(|| echo_core::error::ReactError::Other("missing rewritten input".into()))?;
        assert!(
            check
                .approval_receipt
                .as_ref()
                .is_some_and(|r| r.matches("Write", updated))
        );
        assert!(
            !check
                .approval_receipt
                .as_ref()
                .is_some_and(|r| r.matches("Write", &input))
        );
        Ok(())
    }

    #[tokio::test]
    async fn explicit_approval_need_more_info_is_not_a_grant() -> EchoResult<()> {
        let service =
            PermissionService::new().with_request_handler(Arc::new(CountingAllowHandler {
                count: Arc::new(AtomicUsize::new(0)),
                response: PermissionResponse {
                    decision: PermissionResponseDecision::NeedMoreInfo {
                        question: "clarify 中文".into(),
                    },
                    rule_updates: Vec::new(),
                    feedback: None,
                    updated_input: None,
                    approval_scope: None,
                },
            }));
        let input = serde_json::json!({});
        let check = service
            .request_approval_with_context(
                "Read",
                &input,
                &[ToolPermission::Read],
                None,
                Some(&invocation("scope")),
                &[],
            )
            .await?;
        assert!(matches!(check.decision, PermissionDecision::Ask { .. }));
        assert!(check.approval_receipt.is_none());
        assert!(!service.is_approved("scope", "Read", &input));
        Ok(())
    }

    #[tokio::test]
    async fn test_permission_service_new() {
        let service = PermissionService::new();
        assert_eq!(service.mode().await, PermissionMode::Default);
    }

    #[tokio::test]
    async fn test_permission_service_bypass() {
        let service = PermissionService::new();
        service.set_mode(PermissionMode::BypassPermissions).await;

        let decision = service.check("Bash", &serde_json::json!({})).await.unwrap();
        assert!(decision.is_allowed());
    }

    #[tokio::test]
    async fn test_permission_service_plan_mode() {
        let service = PermissionService::new();
        service.set_mode(PermissionMode::Plan).await;

        // 读操作应该允许
        let decision = service
            .check_with_permissions("Read", &serde_json::json!({}), &[ToolPermission::Read])
            .await
            .unwrap();
        assert!(decision.is_allowed());

        // 写操作应该拒绝
        let decision = service
            .check_with_permissions("Write", &serde_json::json!({}), &[ToolPermission::Write])
            .await
            .unwrap();
        assert!(decision.is_denied());
    }

    #[tokio::test]
    async fn call_scoped_mode_override_does_not_mutate_service_mode() -> EchoResult<()> {
        let service = PermissionService::new().with_mode(PermissionMode::Default);

        let decision = service
            .check_with_permissions_in_mode(
                "Write",
                &serde_json::json!({}),
                &[ToolPermission::Write],
                Some(PermissionMode::Plan),
            )
            .await?;

        assert!(decision.is_denied());
        assert_eq!(service.mode().await, PermissionMode::Default);
        Ok(())
    }

    #[tokio::test]
    async fn test_default_mode_allows_read_without_handler() -> EchoResult<()> {
        let service = PermissionService::new();
        service.set_mode(PermissionMode::Default).await;

        let decision = service
            .check_with_permissions("Read", &serde_json::json!({}), &[ToolPermission::Read])
            .await?;

        assert!(decision.is_allowed());
        Ok(())
    }

    #[tokio::test]
    async fn test_default_denials_do_not_change_another_conversation_read_policy() -> EchoResult<()>
    {
        let count = Arc::new(AtomicUsize::new(0));
        let service = PermissionService::new()
            .with_mode(PermissionMode::Default)
            .with_request_handler(Arc::new(CountingAllowHandler {
                count: count.clone(),
                response: PermissionResponse::denied(Some("conversation A execute denied".into())),
            }));
        let conversation_a = invocation("workspace-a:agent:conversation-a");
        let conversation_b = invocation("workspace-a:agent:conversation-b");

        let before = service
            .check_with_permissions_result_in_mode_and_context(
                "Read",
                &serde_json::json!({"path":"conversation-b-before.txt"}),
                &[ToolPermission::Read],
                None,
                Some(&conversation_b),
            )
            .await?;
        assert!(before.decision.is_allowed());
        assert_eq!(count.load(Ordering::SeqCst), 0);

        // Only actual public handler denials advance the original default threshold.
        for expected_calls in 1..=3 {
            let denied = service
                .check_with_permissions_result_in_mode_and_context(
                    "Bash",
                    &serde_json::json!({"command":format!("echo denied-{expected_calls}")}),
                    &[ToolPermission::Execute],
                    None,
                    Some(&conversation_a),
                )
                .await?;
            assert!(denied.decision.is_denied(), "{denied:?}");
            assert_eq!(count.load(Ordering::SeqCst), expected_calls);
        }

        let after = service
            .check_with_permissions_result_in_mode_and_context(
                "Read",
                &serde_json::json!({"path":"conversation-b-after.txt"}),
                &[ToolPermission::Read],
                None,
                Some(&conversation_b),
            )
            .await?;
        assert!(
            after.decision.is_allowed(),
            "another conversation's denials changed Default Read: {after:?}; handler calls={}",
            count.load(Ordering::SeqCst)
        );
        assert_eq!(count.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[tokio::test]
    async fn unscoped_denials_keep_legacy_fallback_separate_from_empty_scope() -> EchoResult<()> {
        let count = Arc::new(AtomicUsize::new(0));
        let service =
            PermissionService::new().with_request_handler(Arc::new(CountingAllowHandler {
                count: count.clone(),
                response: PermissionResponse::denied(Some("original unscoped denial".into())),
            }));
        let no_scope = PermissionInvocationContext::default();
        let empty_scope = invocation("");
        for expected_calls in 1..=3 {
            let context = if expected_calls == 2 {
                Some(&no_scope)
            } else {
                None
            };
            let denied = service
                .check_with_permissions_result_in_mode_and_context(
                    "Bash",
                    &serde_json::json!({"command":"original unscoped request"}),
                    &[ToolPermission::Execute],
                    None,
                    context,
                )
                .await?;
            assert!(denied.decision.is_denied());
            assert_eq!(count.load(Ordering::SeqCst), expected_calls);
        }
        let independent = service
            .check_with_permissions_result_in_mode_and_context(
                "Read",
                &serde_json::json!({"path":"explicit-empty-scope.txt"}),
                &[ToolPermission::Read],
                None,
                Some(&empty_scope),
            )
            .await?;
        assert!(independent.decision.is_allowed());
        assert_eq!(count.load(Ordering::SeqCst), 3);
        let legacy = service
            .check_with_permissions_result_in_mode(
                "Read",
                &serde_json::json!({"path":"legacy-scope.txt"}),
                &[ToolPermission::Read],
                None,
            )
            .await?;
        assert!(legacy.decision.is_denied());
        assert_eq!(count.load(Ordering::SeqCst), 4);
        Ok(())
    }

    #[tokio::test]
    async fn zero_denial_limit_applies_on_first_check_for_every_scope_and_constructor()
    -> EchoResult<()> {
        let count = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(CountingAllowHandler {
            count: count.clone(),
            response: PermissionResponse::denied(Some("original zero-limit fallback".into())),
        });
        let services = [
            PermissionService::new()
                .with_max_consecutive_denials(0)
                .with_request_handler(handler.clone()),
            PermissionServiceBuilder::new()
                .max_consecutive_denials(0)
                .request_handler(handler)
                .build(),
        ];
        let empty_scope = invocation("");
        let named_scope = invocation("workspace:agent:original-conversation");
        let mut expected_calls = 0;
        for service in services {
            for context in [None, Some(&empty_scope), Some(&named_scope)] {
                let denied = service
                    .check_with_permissions_result_in_mode_and_context(
                        "Read",
                        &serde_json::json!({"path":"first-zero-limit-read.txt"}),
                        &[ToolPermission::Read],
                        None,
                        context,
                    )
                    .await?;
                expected_calls += 1;
                assert!(denied.decision.is_denied());
                assert_eq!(count.load(Ordering::SeqCst), expected_calls);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn explicit_approval_denials_keep_the_original_conversation_history() -> EchoResult<()> {
        let count = Arc::new(AtomicUsize::new(0));
        let service =
            PermissionService::new().with_request_handler(Arc::new(CountingAllowHandler {
                count: count.clone(),
                response: PermissionResponse::denied(Some("original explicit refusal".into())),
            }));
        let original = invocation("workspace:agent:original-conversation");
        let other = invocation("workspace:agent:other-conversation");
        for expected_calls in 1..=3 {
            let denied = service
                .request_approval_with_context(
                    "Read",
                    &serde_json::json!({"path":"explicit-original-read.txt"}),
                    &[ToolPermission::Read],
                    None,
                    Some(&original),
                    &[],
                )
                .await?;
            assert!(denied.decision.is_denied());
            assert_eq!(count.load(Ordering::SeqCst), expected_calls);
        }
        let independent = service
            .check_with_permissions_result_in_mode_and_context(
                "Read",
                &serde_json::json!({"path":"other-conversation-read.txt"}),
                &[ToolPermission::Read],
                None,
                Some(&other),
            )
            .await?;
        assert!(independent.decision.is_allowed());
        assert_eq!(count.load(Ordering::SeqCst), 3);
        let original_fallback = service
            .check_with_permissions_result_in_mode_and_context(
                "Read",
                &serde_json::json!({"path":"original-next-run-read.txt"}),
                &[ToolPermission::Read],
                None,
                Some(&original),
            )
            .await?;
        assert!(original_fallback.decision.is_denied());
        assert_eq!(count.load(Ordering::SeqCst), 4);
        Ok(())
    }

    #[tokio::test]
    async fn test_default_mode_requires_handler_for_execute() -> EchoResult<()> {
        let service = PermissionService::new();
        service.set_mode(PermissionMode::Default).await;

        let decision = service
            .check_with_permissions("Bash", &serde_json::json!({}), &[ToolPermission::Execute])
            .await?;

        assert!(matches!(decision, PermissionDecision::RequireApproval));
        Ok(())
    }

    #[tokio::test]
    async fn test_batch_prediction_does_not_call_handler() -> EchoResult<()> {
        let count = Arc::new(AtomicUsize::new(0));
        let service =
            PermissionService::new().with_request_handler(Arc::new(CountingAllowHandler {
                count: count.clone(),
                response: PermissionResponse::allowed(),
            }));
        service.set_mode(PermissionMode::Default).await;

        let needs_human = service
            .would_request_human_for_permissions("Bash", &[ToolPermission::Execute])
            .await;

        assert!(needs_human);
        assert_eq!(
            count.load(Ordering::SeqCst),
            0,
            "batch prediction must not show approval UI"
        );
        Ok(())
    }

    #[tokio::test]
    async fn modified_input_is_returned_with_its_permission_decision() -> EchoResult<()> {
        let service = PermissionService::new()
            .with_request_handler(Arc::new(EchoModifiedInputHandler))
            .with_mode(PermissionMode::StrictConfirm);

        let check = service
            .check_with_permissions_result_in_mode(
                "Bash",
                &serde_json::json!({"request_id": "one"}),
                &[ToolPermission::Execute],
                None,
            )
            .await?;

        assert!(check.decision.is_allowed());
        assert_eq!(
            check.updated_input,
            Some(serde_json::json!({"approved_for": "one"}))
        );
        let receipt = check.approval_receipt.as_ref().ok_or_else(|| {
            echo_core::error::ReactError::Other("approval receipt missing".into())
        })?;
        assert!(receipt.matches("Bash", &serde_json::json!({"approved_for": "one"})));
        assert!(!receipt.matches("Bash", &serde_json::json!({"request_id": "one"})));
        Ok(())
    }

    #[tokio::test]
    async fn modified_input_is_rechecked_for_protected_paths() -> EchoResult<()> {
        let service = PermissionService::new()
            .with_request_handler(Arc::new(ProtectedModifiedInputHandler))
            .with_mode(PermissionMode::StrictConfirm);

        let check = service
            .check_with_permissions_result_in_mode_and_context(
                "Write",
                &serde_json::json!({"path": "notes.txt"}),
                &[ToolPermission::Write],
                None,
                Some(&invocation("agent-a:conversation-a")),
            )
            .await?;

        assert!(check.decision.is_denied());
        assert!(check.updated_input.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn handler_rewrite_protected_path_audits_effective_input_once() -> EchoResult<()> {
        let (audit_tx, mut audit_rx) = tokio::sync::mpsc::unbounded_channel();
        let service = PermissionService::new()
            .with_request_handler(Arc::new(ProtectedModifiedInputHandler))
            .with_audit_sink(Arc::new(AuditChannel(audit_tx)))
            .with_mode(PermissionMode::StrictConfirm);
        let original = serde_json::json!({"path": "notes.txt"});
        let rewritten = serde_json::json!({"path": ".git/config"});

        let check = service
            .check_with_permissions_result_in_mode_and_context(
                "Write",
                &original,
                &[ToolPermission::Write],
                None,
                Some(&invocation("agent-a:conversation-a")),
            )
            .await?;
        assert!(check.decision.is_denied());
        assert!(check.updated_input.is_none());

        let audit = tokio::time::timeout(Duration::from_secs(1), audit_rx.recv())
            .await
            .map_err(|_| {
                echo_core::error::ReactError::Other("protected-path audit missing".to_string())
            })?
            .ok_or_else(|| {
                echo_core::error::ReactError::Other("audit channel closed".to_string())
            })?;
        let expected = PermissionAuditEntry::new(
            "Write",
            &rewritten,
            &check.decision,
            "protected_path",
            "protected_paths",
            std::time::Instant::now(),
            Duration::ZERO,
        );
        assert_eq!(audit.args_hash, expected.args_hash);
        assert_eq!(audit.reason, expected.reason);
        assert_eq!(audit.source, expected.source);
        assert_eq!(audit.decision, "deny");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), audit_rx.recv())
                .await
                .is_err(),
            "handler rewrite produced duplicate audit records"
        );
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_modified_inputs_remain_call_scoped() -> EchoResult<()> {
        let service = PermissionService::new()
            .with_request_handler(Arc::new(EchoModifiedInputHandler))
            .with_mode(PermissionMode::StrictConfirm);
        let first_input = serde_json::json!({"request_id": "first"});
        let second_input = serde_json::json!({"request_id": "second"});
        let first = service.check_with_permissions_result_in_mode(
            "Bash",
            &first_input,
            &[ToolPermission::Execute],
            None,
        );
        let second = service.check_with_permissions_result_in_mode(
            "Bash",
            &second_input,
            &[ToolPermission::Execute],
            None,
        );

        let (first, second) = tokio::join!(first, second);
        assert_eq!(
            first?.updated_input,
            Some(serde_json::json!({"approved_for": "first"}))
        );
        assert_eq!(
            second?.updated_input,
            Some(serde_json::json!({"approved_for": "second"}))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_accept_edits_allows_read_and_write_without_handler() -> EchoResult<()> {
        let service = PermissionService::new();
        service.set_mode(PermissionMode::AcceptEdits).await;

        let read = service
            .check_with_permissions("Read", &serde_json::json!({}), &[ToolPermission::Read])
            .await?;
        let write = service
            .check_with_permissions("Write", &serde_json::json!({}), &[ToolPermission::Write])
            .await?;

        assert!(read.is_allowed());
        assert!(write.is_allowed());
        Ok(())
    }

    #[tokio::test]
    async fn test_accept_edits_still_requires_handler_for_execute() -> EchoResult<()> {
        let service = PermissionService::new();
        service.set_mode(PermissionMode::AcceptEdits).await;

        let decision = service
            .check_with_permissions("Bash", &serde_json::json!({}), &[ToolPermission::Execute])
            .await?;

        assert!(matches!(decision, PermissionDecision::RequireApproval));
        Ok(())
    }

    #[tokio::test]
    async fn test_strict_confirm_allows_read_without_handler() {
        let service = PermissionService::new();
        service.set_mode(PermissionMode::StrictConfirm).await;

        let decision = service
            .check_with_permissions("Read", &serde_json::json!({}), &[ToolPermission::Read])
            .await
            .unwrap();

        assert!(decision.is_allowed());
    }

    #[tokio::test]
    async fn test_strict_confirm_write_uses_handler_and_session_scope() {
        let count = Arc::new(AtomicUsize::new(0));
        let service =
            PermissionService::new().with_request_handler(Arc::new(CountingAllowHandler {
                count: count.clone(),
                response: PermissionResponse {
                    decision: PermissionResponseDecision::Allowed,
                    rule_updates: Vec::new(),
                    feedback: None,
                    updated_input: None,
                    approval_scope: Some(ApprovalScope::SessionTool),
                },
            }));
        service.set_mode(PermissionMode::StrictConfirm).await;

        let first_input = serde_json::json!({"path": "first"});
        let decision = service
            .check_with_permissions_result_in_mode_and_context(
                "Write",
                &first_input,
                &[ToolPermission::Write],
                None,
                Some(&invocation("agent-a:conversation-a")),
            )
            .await
            .unwrap();
        assert!(decision.decision.is_allowed());
        assert_eq!(count.load(Ordering::SeqCst), 1);

        let decision = service
            .check_with_permissions_result_in_mode_and_context(
                "Write",
                &serde_json::json!({"path": "second"}),
                &[ToolPermission::Write],
                None,
                Some(&invocation("agent-a:conversation-a")),
            )
            .await
            .unwrap();
        assert!(decision.decision.is_allowed());
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "session tool approval should use the explicit cache scope"
        );
    }

    #[tokio::test]
    async fn test_provider_transport_swap_preserves_session_approval_cache() {
        let count = Arc::new(AtomicUsize::new(0));
        let service =
            PermissionService::new().with_request_handler(Arc::new(CountingAllowHandler {
                count: count.clone(),
                response: PermissionResponse {
                    decision: PermissionResponseDecision::Allowed,
                    rule_updates: Vec::new(),
                    feedback: None,
                    updated_input: None,
                    approval_scope: Some(ApprovalScope::SessionTool),
                },
            }));
        service.set_mode(PermissionMode::StrictConfirm).await;

        let decision = service
            .check_with_permissions_result_in_mode_and_context(
                "Bash",
                &serde_json::json!({}),
                &[ToolPermission::Execute],
                None,
                Some(&invocation("agent-a:conversation-a")),
            )
            .await
            .unwrap();
        assert!(decision.decision.is_allowed());
        assert_eq!(count.load(Ordering::SeqCst), 1);

        service.replace_provider_preserving_cache(Arc::new(TestHumanLoopProvider));

        let decision = service
            .check_with_permissions_result_in_mode_and_context(
                "Bash",
                &serde_json::json!({"command": "pwd"}),
                &[ToolPermission::Execute],
                None,
                Some(&invocation("agent-a:conversation-a")),
            )
            .await
            .unwrap();
        assert!(decision.decision.is_allowed());
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "desktop UI provider transport swaps must not erase session approvals"
        );
    }

    #[tokio::test]
    async fn test_permission_service_add_rule() {
        let service = PermissionService::new();

        service
            .add_rule(PermissionRule::allow(
                RuleMatcher::Pattern {
                    pattern: "Read".to_string(),
                },
                RuleSource::UserSettings,
            ))
            .await;

        let rules = service.all_rules().await;
        assert_eq!(rules.len(), 1);
    }

    #[tokio::test]
    async fn test_permission_service_apply_update() {
        let service = PermissionService::new();

        let update = PermissionUpdate::add_session_rule("Read".to_string());
        service.apply_update(update).await;

        let rules = service.all_rules().await;
        assert_eq!(rules.len(), 1);
    }

    #[tokio::test]
    async fn test_permission_service_builder() {
        let service = PermissionServiceBuilder::new()
            .mode(PermissionMode::Auto)
            .max_consecutive_denials(5)
            .build();

        assert_eq!(service.mode().await, PermissionMode::Auto);
    }

    #[tokio::test]
    async fn test_permission_service_default_handler() {
        let service = PermissionService::new();

        // 没有配置 handler，应该返回 RequireApproval（而非静默拒绝）
        let decision = service
            .check_with_permissions("Bash", &serde_json::json!({}), &[ToolPermission::Execute])
            .await
            .unwrap();

        assert!(matches!(decision, PermissionDecision::RequireApproval));
    }

    #[test]
    fn test_parse_rule() {
        let rule = PermissionService::parse_rule(
            "Bash".to_string(),
            "allow".to_string(),
            "session".to_string(),
        );

        assert!(matches!(rule.behavior, RuleBehavior::Allow));
        assert!(matches!(rule.source, RuleSource::Session));
    }
}
