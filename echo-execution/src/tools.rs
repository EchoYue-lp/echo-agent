//! Tool system core — `ToolManager` and tool trait re-exports.
//!
//! The [`ToolManager`] handles registration, execution, concurrency control,
//! and timeout/retry for all tools in an agent session.
//! Uses `DashMap` internally so it can be shared via `Arc`.

use dashmap::DashMap;
use echo_core::error::{AgentError, ReactError, Result, ToolError};
use echo_core::llm::types::ToolDefinition;
use echo_core::sandbox::SandboxExecutor;
use echo_core::tokenizer::{HeuristicTokenizer, Tokenizer};
use echo_core::tools::{ToolAccess, ToolCapabilities};
use parking_lot::RwLock;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const TOOL_RESULT_CACHE_TTL: Duration = Duration::from_secs(60);
const TOOL_RESULT_CACHE_CAPACITY: usize = 256;
const MAX_TOOL_RETRY_DELAY_MS: u64 = 30_000;

fn cancelled_error(tool_name: &str) -> ReactError {
    ReactError::Agent(Box::new(AgentError::Cancelled(format!(
        "tool '{tool_name}'"
    ))))
}

fn reject_cancelled(ctx: &ToolContext, tool_name: &str) -> Result<()> {
    if ctx
        .cancel
        .as_ref()
        .is_some_and(|cancel| cancel.is_cancelled())
    {
        Err(cancelled_error(tool_name))
    } else {
        Ok(())
    }
}

async fn admit_host_tool_effect(
    context: &ToolContext,
    tool: &dyn Tool,
    parameters: &ToolParameters,
    admission: Option<&ToolAdmissionFn<'_>>,
    attempt: u32,
    timeout: Option<Duration>,
) -> Result<(Option<Box<ToolContext>>, Option<Duration>)> {
    reject_cancelled(context, tool.name())?;
    if let Some(check) = admission {
        check(tool)?;
    }
    let mut guarded = None;
    let mut remaining = timeout;
    if let Some(scope) = context.tool_execution_scope.as_ref() {
        let args = serde_json::to_value(parameters)?;
        let direct;
        let invocation = if let Some(invocation) = context.canonical_invocation.as_deref() {
            if invocation.name != tool.name() || invocation.args != args {
                return Err(ToolError::AccessDenied {
                    path: tool.name().to_string(),
                    reason: "Final tool invocation differs from the selected physical attempt"
                        .into(),
                }
                .into());
            }
            invocation
        } else {
            // Direct standalone ToolManager consumers have no pipeline
            // rewrites; their actual selected name/parameters are canonical.
            direct = echo_core::agent::ToolInvocation {
                requested_name: tool.name().to_string(),
                requested_args: args.clone(),
                name: tool.name().to_string(),
                args,
                rewrites: Vec::new(),
            };
            &direct
        };
        // 许可等待仍在副作用边界之前。即使调用方要求排空已启动的生产者，
        // 此时也必须能撤回等待，不能提早发布 before_effect。
        let attempt = usize::try_from(attempt)
            .map_err(|_| ReactError::Other("tool attempt number overflow".into()))?;
        let started = tokio::time::Instant::now();
        let mut acquire = scope.acquire_effect(context, invocation, attempt, tool.capabilities());
        // 默认实现同步返回 None，保留旧宿主的检查次数和执行时限。
        let (result, waited) = match futures::poll!(&mut acquire) {
            std::task::Poll::Ready(result) => (result, false),
            std::task::Poll::Pending => {
                let wait = cancel_aware(acquire, context, tool.name(), false);
                let result = match timeout {
                    Some(limit) => {
                        tokio::time::timeout(limit.saturating_sub(started.elapsed()), wait)
                            .await
                            .map_err(|_| ToolError::Timeout(tool.name().to_owned()))?
                    }
                    None => wait.await,
                };
                (result, true)
            }
        };
        reject_cancelled(context, tool.name())?;
        let guard = result?;
        let recheck = waited || guard.is_some();
        if recheck && let Some(check) = admission {
            check(tool)?;
        }
        if let Some(guard) = guard {
            // 只对选择了资源许可的宿主构造本次尝试的上下文。原上下文用于
            // 委派作用域和超时观察，不能让新许可泄漏到下一次重试或缓存。
            let mut active = Box::new(context.clone());
            active.resource_guards.push(guard);
            guarded = Some(active);
        }
        let context = guarded.as_deref().unwrap_or(context);
        reject_cancelled(context, tool.name())?;
        // 同一轮轮询中许可和计时器可能同时就绪。进入持久化前复核期限。
        if recheck && timeout.is_some_and(|limit| started.elapsed() >= limit) {
            return Err(ToolError::Timeout(tool.name().to_owned()).into());
        }
        scope.before_effect(context, invocation).await?;
        // The asynchronous host operation may outlive a cancellation or
        // policy change. Recheck both before the lazy tool future is polled.
        reject_cancelled(context, tool.name())?;
        if let Some(check) = admission {
            check(tool)?;
        }
        // 普通调用不能因为等过一次许可而得到第二个完整超时窗口。
        // 流式调用已由外层计时覆盖从准入到原 EOF 的全部过程。
        if recheck && let Some(limit) = timeout {
            let left = limit.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(ToolError::Timeout(tool.name().to_owned()).into());
            }
            remaining = Some(left);
        }
    }
    reject_cancelled(context, tool.name())?;
    Ok((guarded, remaining))
}

async fn acquire_permit(
    semaphore: &Arc<Semaphore>,
    ctx: &ToolContext,
    tool_name: &str,
) -> Result<OwnedSemaphorePermit> {
    let acquire = Arc::clone(semaphore).acquire_owned();
    if let Some(cancel) = ctx.cancel.as_ref() {
        tokio::select! {
            _ = cancel.cancelled() => Err(cancelled_error(tool_name)),
            permit = acquire => permit.map_err(|error| ToolError::ExecutionFailed {
                tool: tool_name.to_string(),
                message: format!("Concurrency limit error: {error}"),
            }.into()),
        }
    } else {
        acquire.await.map_err(|error| {
            ToolError::ExecutionFailed {
                tool: tool_name.to_string(),
                message: format!("Concurrency limit error: {error}"),
            }
            .into()
        })
    }
}

async fn wait_retry_delay(duration: Duration, ctx: &ToolContext, tool_name: &str) -> Result<()> {
    if let Some(cancel) = ctx.cancel.as_ref() {
        tokio::select! {
            _ = cancel.cancelled() => Err(cancelled_error(tool_name)),
            _ = tokio::time::sleep(duration) => Ok(()),
        }
    } else {
        tokio::time::sleep(duration).await;
        Ok(())
    }
}

async fn cancel_aware<T>(
    future: impl std::future::Future<Output = Result<T>>,
    ctx: &ToolContext,
    tool_name: &str,
    drain_started: bool,
) -> Result<T> {
    if drain_started {
        return future.await;
    }
    if let Some(cancel) = ctx.cancel.as_ref() {
        tokio::select! {
            _ = cancel.cancelled() => Err(cancelled_error(tool_name)),
            result = future => result,
        }
    } else {
        future.await
    }
}

// Only canonical started/draining calls use this helper. Their configured
// deadline requests cooperative cancellation; it never drops the original
// execution or its permit. Ordinary bounded ToolManager calls stay unchanged.
async fn await_started_execution(
    execution: impl std::future::Future<Output = Result<ToolResult>>,
    ctx: &ToolContext,
    timeout: Option<Duration>,
    tool_name: &str,
    completed: Option<&std::sync::atomic::AtomicBool>,
) -> Result<ToolResult> {
    let Some(timeout) = timeout else {
        return execution.await;
    };
    let mut execution = Box::pin(execution);
    let cancelled = async {
        match ctx.cancel.as_ref() {
            Some(cancel) => cancel.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        result = &mut execution => result,
        _ = cancelled => execution.await,
        _ = tokio::time::sleep(timeout) => {
            // Already-observed business or delivery knowledge remains first;
            // waiting for original finally/EOF cannot rewrite it as timeout.
            let completed_first = completed.is_some_and(|completed| completed.load(Ordering::Acquire));
            if let Some(cancel) = ctx.cancel.as_ref() { cancel.cancel(); }
            match execution.await {
                Err(error @ ReactError::ExecutionNotSettled { .. }) => Err(error),
                result if completed_first => result,
                // A successful result that arrived *after* the caller's budget
                // expired is still observed knowledge: for a background launch
                // it is the accepted cell receipt. Downgrading it to Timeout
                // would report "not created" about a cell the supervisor owns.
                Ok(result) if tool_name == "shell" && result.success && result.data.as_ref().is_some_and(|data| {
                    serde_json::from_value::<echo_core::tools::cell::CommandCellLaunchReceipt>(data.clone())
                        .is_ok_and(|receipt| !receipt.cell_id.is_empty() && receipt.deadline > receipt.accepted_at)
                }) => Ok(result),
                _ => Err(ToolError::Timeout(tool_name.to_string()).into()),
            }
        }
    }
}

async fn scope_tool_execution<'a>(
    ctx: &'a ToolContext,
    future: impl std::future::Future<Output = Result<ToolResult>> + Send + 'a,
) -> Result<ToolResult> {
    let Some(scope) = ctx.delegation_scope.as_ref() else {
        return future.await;
    };
    let runtime = ctx.external_run_context();
    let mut result = None;
    let scoped = scope
        .scope_execution(
            &runtime,
            Box::pin(async {
                result = Some(future.await);
                Ok(())
            }),
        )
        .await;
    match (result, scoped) {
        (Some(Err(original)), _) => Err(original),
        (Some(Ok(value)), Ok(())) => Ok(value),
        (_, Err(error)) => Err(error),
        (None, Ok(())) => Err(ReactError::Other(
            "host tool scope did not poll the original execution".into(),
        )),
    }
}

fn started_execution_context(ctx: &ToolContext, drain_started: bool) -> Option<ToolContext> {
    drain_started.then(|| {
        let mut child = ctx.clone();
        // An individual Tool timeout must not cancel the parent/sibling scope.
        child.cancel = Some(Arc::new(
            ctx.cancel
                .as_ref()
                .map(|cancel| cancel.child_token())
                .unwrap_or_default(),
        ));
        child
    })
}

// This is a resource projection inside the existing manager, not another
// quota or execution registry. The original read/write semaphore is unchanged.
struct StartedToolResources {
    permit: Option<OwnedSemaphorePermit>,
    projection: Option<echo_core::agent::admission::KeyedExecutionLease>,
    guards: Vec<echo_core::tools::InvocationResourceGuard>,
    unsettled: bool,
}

impl StartedToolResources {
    fn new(
        permit: Option<OwnedSemaphorePermit>,
        authority: &Arc<echo_core::agent::admission::KeyedExecutionAdmission>,
        ctx: &ToolContext,
        drain_started: bool,
    ) -> Result<Self> {
        let projection = if drain_started {
            Some(
                authority
                    .issue(format!("tool-physical:{}", uuid::Uuid::new_v4()))
                    .map_err(|error| ReactError::Other(error.to_string()))?,
            )
        } else {
            None
        };
        Ok(Self {
            permit,
            projection,
            guards: if drain_started {
                ctx.resource_guards.clone()
            } else {
                Vec::new()
            },
            unsettled: false,
        })
    }

    fn start(&mut self, context: &ToolContext) {
        if self.projection.is_some() {
            // 只补本次新增的许可，原 invocation guards 始终归原 manager 持有。
            self.guards.extend(
                context
                    .resource_guards
                    .iter()
                    .skip(self.guards.len())
                    .cloned(),
            );
            self.unsettled = true;
        }
    }

    fn finish(&mut self, original: &ToolContext, result: &Result<ToolResult>) {
        self.unsettled = self.projection.is_some()
            && matches!(result, Err(ReactError::ExecutionNotSettled { .. }));
        if !self.unsettled {
            // 重试等待期间不占用前一次尝试的宿主资源。
            self.guards.truncate(original.resource_guards.len());
        }
    }
}

impl Drop for StartedToolResources {
    fn drop(&mut self) {
        if self.unsettled
            && let Some(projection) = self.projection.take()
        {
            projection.retain_unknown_with_resources(Some(Box::new((
                self.permit.take(),
                std::mem::take(&mut self.guards),
            ))));
        }
    }
}

pub use echo_core::tools::{
    ScriptExecutionProfile, ScriptExecutionProfileResolver, Tool, ToolContext, ToolExecutionConfig,
    ToolFailure, ToolFailureCategory, ToolOutputChannel, ToolParameters, ToolRecoveryAction,
    ToolRegistrar, ToolResult, ToolResultContent, ToolRiskLevel, ToolRunner, ToolSideEffect,
    ToolStreamEvent,
};

/// Caller-owned policy evaluated immediately before each physical Tool attempt.
pub type ToolAdmissionFn<'a> = dyn Fn(&dyn Tool) -> Result<()> + Send + Sync + 'a;

fn retry_delay_ms(configured_ms: u64, retry_after_ms: Option<u64>, attempt: u32) -> u64 {
    use std::hash::{Hash, Hasher};

    let exponent = attempt.saturating_sub(1).min(5);
    let base = configured_ms
        .saturating_mul(1_u64 << exponent)
        .max(retry_after_ms.unwrap_or(0))
        .min(MAX_TOOL_RETRY_DELAY_MS);
    if base == 0 {
        return 0;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    attempt.hash(&mut hasher);
    configured_ms.hash(&mut hasher);
    if let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        elapsed.as_nanos().hash(&mut hasher);
    }
    let jitter_cap = base.saturating_div(4).max(1);
    base.saturating_add(hasher.finish() % jitter_cap)
        .min(MAX_TOOL_RETRY_DELAY_MS)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ToolResultCacheKey {
    tool_name: String,
    parameters_json: String,
    working_dir: std::path::PathBuf,
    conversation_id: Option<String>,
    run_id: Option<String>,
    turn_id: Option<String>,
    message_id: Option<String>,
    execution_id: Option<String>,
    output_artifacts: Option<ToolOutputArtifactCacheScope>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ToolOutputArtifactCacheScope {
    root_dir: std::path::PathBuf,
    retention: String,
    threshold_bytes: usize,
    max_age_secs: Option<u64>,
}

fn result_cache_key(
    tool_name: &str,
    parameters: &ToolParameters,
    ctx: &ToolContext,
) -> Option<ToolResultCacheKey> {
    let params_json = echo_core::utils::canonical_json::canonical_json_bytes(parameters)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())?;
    let process_working_dir = std::env::current_dir().ok()?;
    let working_dir = match ctx.working_dir.as_ref() {
        Some(path) if path.is_absolute() => path.clone(),
        Some(path) => process_working_dir.join(path),
        None => process_working_dir.clone(),
    };
    let output_artifacts = ctx.output_artifacts.as_ref().map(|config| {
        let root_dir = if config.root_dir.is_absolute() {
            config.root_dir.clone()
        } else {
            process_working_dir.join(&config.root_dir)
        };
        ToolOutputArtifactCacheScope {
            root_dir,
            retention: config.retention.clone(),
            threshold_bytes: config.threshold_bytes,
            max_age_secs: config.max_age_secs,
        }
    });
    Some(ToolResultCacheKey {
        tool_name: tool_name.to_string(),
        parameters_json: params_json,
        working_dir,
        conversation_id: ctx.conversation_id.clone(),
        run_id: ctx.run_id.clone(),
        turn_id: ctx.turn_id.clone(),
        message_id: ctx.message_id.clone(),
        execution_id: ctx.execution_id.clone(),
        output_artifacts,
    })
}

fn validate_schema(tool: &dyn Tool) -> Result<()> {
    jsonschema::validator_for(&tool.parameters()).map_err(|error| {
        ReactError::Config(Box::new(echo_core::error::ConfigError::ConfigFileError(
            format!("tool '{}' has an invalid JSON Schema: {error}", tool.name()),
        )))
    })?;
    Ok(())
}

fn validate_parameters_against_schema(tool: &dyn Tool, parameters: &ToolParameters) -> Result<()> {
    let schema = tool.parameters();
    let validator = jsonschema::validator_for(&schema).map_err(|error| {
        ReactError::Config(Box::new(echo_core::error::ConfigError::ConfigFileError(
            format!("tool '{}' has an invalid JSON Schema: {error}", tool.name()),
        )))
    })?;
    let instance = serde_json::Value::Object(
        parameters
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    );
    if let Err(error) = validator.validate(&instance) {
        return Err(ToolError::InvalidParameter {
            name: tool.name().to_string(),
            message: error.to_string(),
        }
        .into());
    }
    Ok(())
}

/// Validate a tool's own schema and custom input rules before invoking it.
///
/// Direct adapters share the same validation as [`ToolManager`] without
/// installing another registry or changing execution, retries, or cancellation.
pub async fn validate_tool_input(tool: &dyn Tool, parameters: &ToolParameters) -> Result<()> {
    validate_parameters_against_schema(tool, parameters)?;
    tool.validate_parameters(parameters).await
}

impl ToolRegistrar for ToolManager {
    fn register(&mut self, tool: Box<dyn Tool>) {
        ToolManager::register(self, tool);
    }
}

type CachedToolDefinitions = Option<((u64, u64), Vec<ToolDefinition>)>;

/// 工具管理器 — thread-safe tool registry and executor.
pub struct ToolManager {
    // Reuse the canonical keyed resource mechanism to retain original permits
    // and invocation guards on typed unknown/unwind, with no second limit.
    started_resources: Arc<echo_core::agent::admission::KeyedExecutionAdmission>,
    tools: DashMap<String, Arc<dyn Tool>>,
    shared_catalog: Option<SharedToolCatalog>,
    registration_lock: parking_lot::Mutex<()>,
    #[cfg(test)]
    registration_observer: Option<Arc<dyn Fn(RegistrationObservation) + Send + Sync>>,
    config: ToolExecutionConfig,
    native_execution_admission:
        Arc<RwLock<Option<Arc<dyn echo_core::tools::NativeExecutionResourceAdmission>>>>,
    /// Write/execute semaphore (limits concurrent write/execute tools).
    semaphore: Option<Arc<Semaphore>>,
    /// Read semaphore (higher limit for concurrent read-only tools).
    read_semaphore: Option<Arc<Semaphore>>,
    /// Cached tool definitions: `(version, definitions)`.
    /// Invalidated by bumping `definitions_version`; rebuilt lazily on next access.
    /// Uses `parking_lot::RwLock` which does not poison on panic.
    cached_definitions: RwLock<CachedToolDefinitions>,
    /// Monotonically increasing version counter. On register/unregister the
    /// version is bumped so that the next read rebuilds from the live tool set.
    definitions_version: AtomicU64,
    /// Context-scoped cache for successful read-only tool results.
    result_cache: Arc<RwLock<HashMap<ToolResultCacheKey, (ToolResult, std::time::Instant)>>>,
    /// Every non-read call invalidates at entry and exit. A read may publish
    /// its result only if this epoch is unchanged since its cache lookup.
    result_cache_epoch: Arc<AtomicU64>,
    budget_metrics: Arc<ToolBudgetMetrics>,
}

struct SharedToolCatalog {
    manager: Arc<ToolManager>,
    original: std::sync::Weak<dyn Tool>,
    local: Arc<dyn Tool>,
}

impl SharedToolCatalog {
    fn select(&self, tool: Arc<dyn Tool>) -> Arc<dyn Tool> {
        if self.original.ptr_eq(&Arc::downgrade(&tool)) {
            self.local.clone()
        } else {
            tool
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
enum RegistrationObservation {
    Published,
    Selection { contended: bool },
}

struct ResultCacheInvalidationGuard<'a> {
    manager: &'a ToolManager,
}

impl Drop for ResultCacheInvalidationGuard<'_> {
    fn drop(&mut self) {
        self.manager.invalidate_result_cache();
    }
}

/// Deterministic size accounting for the tool definitions sent to an LLM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolSchemaStats {
    pub tool_count: usize,
    pub schema_bytes: usize,
    pub estimated_tokens: usize,
}

/// Content-free aggregate metrics for schema and tool-output budgets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolBudgetMetricsSnapshot {
    pub schema_requests: u64,
    pub schema_bytes: u64,
    pub schema_estimated_tokens: u64,
    pub activated_tool_observations: u64,
    pub tool_searches: u64,
    pub tool_search_matches: u64,
    pub tool_search_misses: u64,
    pub tool_selection_failures: u64,
    pub tool_results: u64,
    pub successful_tool_results: u64,
    pub visible_result_bytes: u64,
    pub spilled_payload_bytes: u64,
    pub tool_duration_ms: u64,
    pub artifact_reads: u64,
    pub paginated_results: u64,
    pub pagination_continuations: u64,
}

#[derive(Default)]
struct ToolBudgetMetrics {
    schema_requests: AtomicU64,
    schema_bytes: AtomicU64,
    schema_estimated_tokens: AtomicU64,
    activated_tool_observations: AtomicU64,
    tool_searches: AtomicU64,
    tool_search_matches: AtomicU64,
    tool_search_misses: AtomicU64,
    tool_selection_failures: AtomicU64,
    tool_results: AtomicU64,
    successful_tool_results: AtomicU64,
    visible_result_bytes: AtomicU64,
    spilled_payload_bytes: AtomicU64,
    tool_duration_ms: AtomicU64,
    artifact_reads: AtomicU64,
    paginated_results: AtomicU64,
    pagination_continuations: AtomicU64,
}

/// Catalog search that activates full schemas inside one invocation.
pub struct ToolSearchTool {
    manager: std::sync::Weak<ToolManager>,
}

impl ToolSearchTool {
    pub fn new(manager: std::sync::Weak<ToolManager>) -> Self {
        Self { manager }
    }
}

impl Tool for ToolSearchTool {
    fn name(&self) -> &str {
        "tool_search"
    }

    fn description(&self) -> &str {
        "Find and activate additional tools by capability or exact name. Matching tool schemas become available on the next model turn."
    }

    fn risk_level(&self) -> ToolRiskLevel {
        // Activation mutates invocation-local visibility, so this must bypass
        // the read-only result cache even though it has no external side effect.
        ToolRiskLevel::Standard
    }

    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities {
            access: ToolAccess::ReadOnly,
            risk: ToolRiskLevel::Standard,
            permissions: Vec::new(),
        }
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Capability or exact tool name to find"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 10,
                    "description": "Maximum tools to activate (default: 5)"
                }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    fn execute_with_context<'a>(
        &'a self,
        parameters: ToolParameters,
        ctx: &'a ToolContext,
    ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
        Box::pin(async move {
            let query = parameters
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| ToolError::MissingParameter("query".to_string()))?;
            let limit = parameters
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(5)
                .clamp(1, 10);
            let Some(manager) = self.manager.upgrade() else {
                return Ok(ToolResult::error("Tool catalog is no longer available"));
            };
            let query_lower = query.to_lowercase();
            let query_terms = query_lower.split_whitespace().collect::<Vec<_>>();
            let mut matches = manager
                .get_openai_tools()
                .into_iter()
                .filter(|definition| definition.function.name != self.name())
                .filter(|definition| {
                    ctx.tool_visibility
                        .as_ref()
                        .is_none_or(|visibility| visibility.is_eligible(&definition.function.name))
                })
                .filter_map(|definition| {
                    let definition = if ctx.tool_access == Some(ToolAccess::ReadOnly) {
                        // 名称上界不代表同名新实现仍只读。能力与描述取同一实际工具，
                        // 避免本地热替换后把写工具误报为可激活。
                        let tool = manager.get_tool(&definition.function.name)?;
                        if !tool.capabilities().is_read_only() {
                            return None;
                        }
                        ToolDefinition::from_tool(tool.as_ref())
                    } else {
                        definition
                    };
                    let name_lower = definition.function.name.to_lowercase();
                    let description_lower = definition.function.description.to_lowercase();
                    let score = if name_lower == query_lower {
                        Some(0_u8)
                    } else if name_lower.starts_with(&query_lower) {
                        Some(1)
                    } else if name_lower.contains(&query_lower) {
                        Some(2)
                    } else if query_terms
                        .iter()
                        .all(|term| name_lower.contains(term) || description_lower.contains(term))
                    {
                        Some(3)
                    } else {
                        None
                    }?;
                    Some((score, definition))
                })
                .collect::<Vec<_>>();
            matches.sort_by(|left, right| {
                left.0
                    .cmp(&right.0)
                    .then_with(|| left.1.function.name.cmp(&right.1.function.name))
            });
            let total_matches = matches.len();
            matches.truncate(limit);
            let names = matches
                .iter()
                .map(|(_, definition)| definition.function.name.clone())
                .collect::<Vec<_>>();
            let activated = ctx
                .tool_visibility
                .as_ref()
                .map(|visibility| visibility.activate(names.clone()))
                .unwrap_or_default();
            manager.record_tool_search(total_matches, activated.len());

            if matches.is_empty() {
                return Ok(ToolResult::success(format!(
                    "No eligible tools matched '{query}'. Try a concrete capability or tool name."
                )));
            }

            let lines = matches
                .iter()
                .map(|(_, definition)| {
                    let preview = definition
                        .function
                        .description
                        .chars()
                        .take(160)
                        .collect::<String>();
                    format!("- {}: {preview}", definition.function.name)
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut result = ToolResult::success(format!(
                "Activated tool schemas for the next turn:\n{lines}"
            ))
            .with_truncated(total_matches > limit);
            result
                .metadata
                .insert("matched_tools".to_string(), names.join(","));
            result
                .metadata
                .insert("activated_tools".to_string(), activated.join(","));
            result
                .metadata
                .insert("total_known".to_string(), "true".to_string());
            result
                .metadata
                .insert("total_matches".to_string(), total_matches.to_string());
            Ok(result)
        })
    }
}

impl ToolManager {
    pub fn get_openai_tools(&self) -> Vec<ToolDefinition> {
        let catalog = self.catalog_owner();
        let current_version = catalog.definitions_version.load(Ordering::Acquire);
        let dynamic_version = catalog.tools.iter().fold(0_u64, |revision, entry| {
            revision.wrapping_add(self.select_tool(entry.value().clone()).schema_revision())
        });
        let cache_key = (current_version, dynamic_version);
        if let Some(ref cached) = *self.cached_definitions.read()
            && cached.0 == cache_key
        {
            return cached.1.clone();
        }
        // Version mismatch or cache empty — rebuild.
        let definitions = self.get_tool_definitions();
        *self.cached_definitions.write() = Some((cache_key, definitions.clone()));
        definitions
    }

    /// Measure the complete registered tool schema using the framework tokenizer.
    pub fn schema_stats(&self) -> std::result::Result<ToolSchemaStats, serde_json::Error> {
        Self::schema_stats_for(&self.get_openai_tools())
    }

    /// Measure an invocation-filtered subset without creating another registry.
    pub fn schema_stats_for(
        definitions: &[ToolDefinition],
    ) -> std::result::Result<ToolSchemaStats, serde_json::Error> {
        let mut definitions = definitions.to_vec();
        definitions.sort_by(|left, right| left.function.name.cmp(&right.function.name));
        let serialized = serde_json::to_string(&definitions)?;
        Ok(ToolSchemaStats {
            tool_count: definitions.len(),
            schema_bytes: serialized.len(),
            estimated_tokens: HeuristicTokenizer.count_tokens(&serialized),
        })
    }

    pub fn record_schema_stats(&self, stats: &ToolSchemaStats) {
        self.budget_metrics
            .schema_requests
            .fetch_add(1, Ordering::Relaxed);
        add_usize(&self.budget_metrics.schema_bytes, stats.schema_bytes);
        add_usize(
            &self.budget_metrics.schema_estimated_tokens,
            stats.estimated_tokens,
        );
        add_usize(
            &self.budget_metrics.activated_tool_observations,
            stats.tool_count,
        );
    }

    pub fn record_tool_search(&self, matched: usize, activated: usize) {
        self.budget_metrics
            .tool_searches
            .fetch_add(1, Ordering::Relaxed);
        add_usize(&self.budget_metrics.tool_search_matches, matched);
        if matched == 0 || activated == 0 {
            self.budget_metrics
                .tool_search_misses
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_tool_selection_failure(&self) {
        self.budget_metrics
            .tool_selection_failures
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_tool_result(
        &self,
        tool_name: &str,
        result: &ToolResult,
        visible_bytes: usize,
        duration_ms: u64,
    ) {
        self.budget_metrics
            .tool_results
            .fetch_add(1, Ordering::Relaxed);
        if result.success {
            self.budget_metrics
                .successful_tool_results
                .fetch_add(1, Ordering::Relaxed);
        }
        add_usize(&self.budget_metrics.visible_result_bytes, visible_bytes);
        let spilled_bytes = result
            .artifact
            .as_ref()
            .map(|artifact| artifact.payload_bytes)
            .unwrap_or(0);
        self.budget_metrics
            .spilled_payload_bytes
            .fetch_add(spilled_bytes, Ordering::Relaxed);
        self.budget_metrics
            .tool_duration_ms
            .fetch_add(duration_ms, Ordering::Relaxed);
        let paginated = result.metadata.contains_key("page.returned");
        if tool_name == "read_artifact" && result.success {
            self.budget_metrics
                .artifact_reads
                .fetch_add(1, Ordering::Relaxed);
        }
        if paginated {
            self.budget_metrics
                .paginated_results
                .fetch_add(1, Ordering::Relaxed);
            if result
                .metadata
                .get("page.truncated")
                .is_some_and(|value| value == "true")
            {
                self.budget_metrics
                    .pagination_continuations
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        tracing::info!(
            target: "echo_agent::tool_budget",
            tool = tool_name,
            success = result.success,
            visible_bytes,
            spilled_payload_bytes = spilled_bytes,
            duration_ms,
            paginated,
            artifact_sha256 = result
                .artifact
                .as_ref()
                .map(|artifact| artifact.sha256.as_str())
                .unwrap_or(""),
            "tool result budget"
        );
    }

    pub fn budget_metrics(&self) -> ToolBudgetMetricsSnapshot {
        ToolBudgetMetricsSnapshot {
            schema_requests: self.budget_metrics.schema_requests.load(Ordering::Relaxed),
            schema_bytes: self.budget_metrics.schema_bytes.load(Ordering::Relaxed),
            schema_estimated_tokens: self
                .budget_metrics
                .schema_estimated_tokens
                .load(Ordering::Relaxed),
            activated_tool_observations: self
                .budget_metrics
                .activated_tool_observations
                .load(Ordering::Relaxed),
            tool_searches: self.budget_metrics.tool_searches.load(Ordering::Relaxed),
            tool_search_matches: self
                .budget_metrics
                .tool_search_matches
                .load(Ordering::Relaxed),
            tool_search_misses: self
                .budget_metrics
                .tool_search_misses
                .load(Ordering::Relaxed),
            tool_selection_failures: self
                .budget_metrics
                .tool_selection_failures
                .load(Ordering::Relaxed),
            tool_results: self.budget_metrics.tool_results.load(Ordering::Relaxed),
            successful_tool_results: self
                .budget_metrics
                .successful_tool_results
                .load(Ordering::Relaxed),
            visible_result_bytes: self
                .budget_metrics
                .visible_result_bytes
                .load(Ordering::Relaxed),
            spilled_payload_bytes: self
                .budget_metrics
                .spilled_payload_bytes
                .load(Ordering::Relaxed),
            tool_duration_ms: self.budget_metrics.tool_duration_ms.load(Ordering::Relaxed),
            artifact_reads: self.budget_metrics.artifact_reads.load(Ordering::Relaxed),
            paginated_results: self
                .budget_metrics
                .paginated_results
                .load(Ordering::Relaxed),
            pagination_continuations: self
                .budget_metrics
                .pagination_continuations
                .load(Ordering::Relaxed),
        }
    }

    fn invalidate_cache(&self) {
        if let Some(shared) = self.shared_catalog.as_ref() {
            shared.manager.invalidate_cache();
            return;
        }
        self.definitions_version.fetch_add(1, Ordering::Release);
        self.invalidate_result_cache();
        // No need to clear cached_definitions — version mismatch will trigger
        // a lazy rebuild on the next access.
    }

    /// Force the cached tool definitions to be rebuilt on the next read.
    ///
    /// This is useful when a tool's JSON schema depends on external runtime
    /// metadata while the registered tool set itself has not changed.
    pub fn invalidate_definition_cache(&self) {
        self.invalidate_cache();
    }
}

impl Default for ToolManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolManager {
    pub fn new() -> Self {
        Self {
            started_resources: Arc::new(
                echo_core::agent::admission::KeyedExecutionAdmission::default(),
            ),
            tools: DashMap::new(),
            shared_catalog: None,
            registration_lock: parking_lot::Mutex::new(()),
            #[cfg(test)]
            registration_observer: None,
            semaphore: None,
            read_semaphore: None,
            config: ToolExecutionConfig::default(),
            native_execution_admission: Arc::new(RwLock::new(None)),
            cached_definitions: RwLock::new(None),
            definitions_version: AtomicU64::new(0),
            result_cache: Arc::new(RwLock::new(HashMap::new())),
            result_cache_epoch: Arc::new(AtomicU64::new(0)),
            budget_metrics: Arc::new(ToolBudgetMetrics::default()),
        }
    }

    pub fn new_with_config(config: ToolExecutionConfig) -> Self {
        let semaphore = config
            .max_concurrency
            .map(|n| Arc::new(Semaphore::new(n.max(1))));
        let read_semaphore = config
            .max_read_concurrency
            .map(|n| Arc::new(Semaphore::new(n.max(1))));
        Self {
            started_resources: Arc::new(
                echo_core::agent::admission::KeyedExecutionAdmission::default(),
            ),
            tools: DashMap::new(),
            shared_catalog: None,
            registration_lock: parking_lot::Mutex::new(()),
            #[cfg(test)]
            registration_observer: None,
            semaphore,
            read_semaphore,
            config,
            native_execution_admission: Arc::new(RwLock::new(None)),
            cached_definitions: RwLock::new(None),
            definitions_version: AtomicU64::new(0),
            result_cache: Arc::new(RwLock::new(HashMap::new())),
            result_cache_epoch: Arc::new(AtomicU64::new(0)),
            budget_metrics: Arc::new(ToolBudgetMetrics::default()),
        }
    }

    /// 捕获同一执行 owner 的工具视图。注册表可局部重绑上下文工具；物理
    /// 配额、UNKNOWN保活、原生准入与缓存失效权威仍与原 manager 共用。
    pub fn fork_execution_view(&self) -> Self {
        let catalog = self.catalog_owner();
        let _registration = catalog.registration_lock.lock();
        let mut view = Self::new_with_config(self.config.clone());
        for tool in catalog.tools.iter() {
            view.tools.insert(
                tool.key().clone(),
                self.select_tool(Arc::clone(tool.value())),
            );
        }
        view.started_resources = Arc::clone(&self.started_resources);
        view.semaphore = self.semaphore.clone();
        view.read_semaphore = self.read_semaphore.clone();
        *view.native_execution_admission.write() = self.native_execution_admission.read().clone();
        view.result_cache = Arc::clone(&self.result_cache);
        view.result_cache_epoch = Arc::clone(&self.result_cache_epoch);
        view.budget_metrics = Arc::clone(&self.budget_metrics);
        view
    }

    /// Share live registrations and execution limits, with one Agent-owned
    /// implementation selected only while the exact shared registration is live.
    #[doc(hidden)]
    pub fn with_local_registration(
        self: &Arc<Self>,
        original: Arc<dyn Tool>,
        local: Arc<dyn Tool>,
    ) -> Self {
        let mut view = Self::new_with_config(self.config.clone());
        view.started_resources = self.started_resources.clone();
        view.semaphore = self.semaphore.clone();
        view.read_semaphore = self.read_semaphore.clone();
        view.native_execution_admission = self.native_execution_admission.clone();
        view.result_cache = self.result_cache.clone();
        view.result_cache_epoch = self.result_cache_epoch.clone();
        view.budget_metrics = self.budget_metrics.clone();
        view.shared_catalog = Some(SharedToolCatalog {
            manager: self.clone(),
            original: Arc::downgrade(&original),
            local,
        });
        view
    }

    fn catalog_owner(&self) -> &Self {
        match self.shared_catalog.as_ref() {
            Some(shared) => shared.manager.catalog_owner(),
            None => self,
        }
    }

    fn select_tool(&self, tool: Arc<dyn Tool>) -> Arc<dyn Tool> {
        match self.shared_catalog.as_ref() {
            Some(shared) => shared.select(shared.manager.select_tool(tool)),
            None => tool,
        }
    }

    /// 安装宿主原生资源能力；共享 manager 重复安装只替换引用，不包装工具。
    ///
    /// 在运行前配置；已有 attempt 保留自己的引用。执行器还须兑现独立的物理保有合同，
    /// 未支持后端会在 workload 创建前明确失败。
    ///
    /// ```rust
    /// # use std::sync::Arc;
    /// # use echo_core::tools::NativeExecutionResourceAdmission;
    /// # fn configure(provider: Arc<dyn NativeExecutionResourceAdmission>) {
    /// let manager = echo_execution::tools::ToolManager::new();
    /// manager.set_native_execution_admission(Some(provider));
    /// # }
    /// ```
    pub fn set_native_execution_admission(
        &self,
        provider: Option<Arc<dyn echo_core::tools::NativeExecutionResourceAdmission>>,
    ) {
        *self.native_execution_admission.write() = provider;
    }

    pub fn max_concurrency(&self) -> Option<usize> {
        self.config.max_concurrency
    }

    /// Register a tool (takes `&self` via DashMap interior mutability).
    pub fn register(&self, tool: Box<dyn Tool>) {
        if let Err(error) = self.try_register(tool) {
            tracing::error!(%error, "Tool registration rejected");
        }
    }

    pub fn register_tools(&self, tools: Vec<Box<dyn Tool>>) {
        if let Err(error) = self.try_register_tools(tools) {
            tracing::error!(%error, "Tool batch registration rejected");
        }
    }

    /// Register one tool without replacing an existing canonical name.
    pub fn try_register(&self, tool: Box<dyn Tool>) -> Result<()> {
        if let Some(shared) = self.shared_catalog.as_ref() {
            return shared.manager.try_register(tool);
        }
        validate_schema(tool.as_ref())?;
        let _registration = self.registration_lock.lock();
        let name = tool.name().to_string();
        match self.tools.entry(name.clone()) {
            dashmap::mapref::entry::Entry::Occupied(_) => Err(ReactError::Config(Box::new(
                echo_core::error::ConfigError::ConfigFileError(format!(
                    "tool '{name}' is already registered; use explicit replacement"
                )),
            ))),
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(Arc::from(tool));
                self.invalidate_cache();
                Ok(())
            }
        }
    }

    /// Atomically register a batch, rejecting internal or existing collisions.
    pub fn try_register_tools(&self, tools: Vec<Box<dyn Tool>>) -> Result<()> {
        if let Some(shared) = self.shared_catalog.as_ref() {
            return shared.manager.try_register_tools(tools);
        }
        let _registration = self.registration_lock.lock();
        let mut names = std::collections::HashSet::with_capacity(tools.len());
        for tool in &tools {
            validate_schema(tool.as_ref())?;
            let name = tool.name();
            if !names.insert(name.to_string()) {
                return Err(ReactError::Config(Box::new(
                    echo_core::error::ConfigError::ConfigFileError(format!(
                        "tool batch contains duplicate name '{name}'"
                    )),
                )));
            }
            if self.tools.contains_key(name) {
                return Err(ReactError::Config(Box::new(
                    echo_core::error::ConfigError::ConfigFileError(format!(
                        "tool '{name}' is already registered; use explicit replacement"
                    )),
                )));
            }
        }
        for tool in tools {
            self.tools.insert(tool.name().to_string(), Arc::from(tool));
        }
        self.invalidate_cache();
        Ok(())
    }

    /// Explicitly replace a tool and return the displaced implementation.
    pub fn replace(&self, tool: Box<dyn Tool>) -> Option<Arc<dyn Tool>> {
        if let Some(shared) = self.shared_catalog.as_ref() {
            return shared.manager.replace(tool).map(|tool| shared.select(tool));
        }
        let _registration = self.registration_lock.lock();
        let old = self.tools.insert(tool.name().to_string(), Arc::from(tool));
        #[cfg(test)]
        self.observe_registration(RegistrationObservation::Published);
        self.invalidate_cache();
        old
    }

    pub fn unregister(&self, tool_name: &str) -> Option<Arc<dyn Tool>> {
        if let Some(shared) = self.shared_catalog.as_ref() {
            return shared
                .manager
                .unregister(tool_name)
                .map(|tool| shared.select(tool));
        }
        let _registration = self.registration_lock.lock();
        let tool = self.tools.remove(tool_name).map(|(_, v)| v);
        if tool.is_some() {
            self.invalidate_cache();
        }
        tool
    }

    pub fn list_tools(&self) -> Vec<String> {
        let mut tools: Vec<String> = self
            .catalog_owner()
            .tools
            .iter()
            .map(|e| e.key().clone())
            .collect();
        tools.sort();
        tools
    }

    /// Inject a sandbox executor into all registered tools that support it.
    ///
    /// Iterates the [`DashMap`], calling
    /// [`Tool::set_sandbox`] on each tool. Tools that override the method
    /// (currently `ShellTool` and `RunCodeTool`) accept the executor;
    /// all others ignore it via the default `false` implementation.
    ///
    /// Called by the agent builder at setup time after selecting a sandbox manager.
    pub fn apply_sandbox(&self, sandbox: Arc<dyn SandboxExecutor>) {
        for entry in &self.catalog_owner().tools {
            entry.value().set_sandbox(sandbox.clone());
        }
    }

    /// Inject a lazy persisted-script runtime resolver into supporting tools.
    pub fn apply_script_execution_profile_resolver(
        &self,
        resolver: Arc<dyn ScriptExecutionProfileResolver>,
    ) {
        for entry in &self.catalog_owner().tools {
            entry
                .value()
                .set_script_execution_profile_resolver(resolver.clone());
        }
    }

    /// Get an owned handle to the current tool generation.
    ///
    /// The DashMap reference is released before this method returns, so callers
    /// may hold the handle across `.await` without blocking registry mutation.
    pub fn get_tool(&self, tool_name: &str) -> Option<Arc<dyn Tool>> {
        self.catalog_owner()
            .tools
            .get(tool_name)
            .map(|entry| self.select_tool(Arc::clone(entry.value())))
    }

    #[cfg(test)]
    fn observe_registration(&self, observation: RegistrationObservation) {
        if let Some(observer) = &self.registration_observer {
            observer(observation);
        }
    }

    // 与所有registry mutation共用原锁，避免工具已发布但cache epoch尚未更新。
    // owned Arc和epoch只在此同步配对；返回前释放锁，任何validator/permit/执行均在锁外。
    fn get_tool_with_cache_epoch(&self, tool_name: &str) -> Result<(Arc<dyn Tool>, u64)> {
        if let Some(shared) = self.shared_catalog.as_ref() {
            let (tool, epoch) = shared.manager.get_tool_with_cache_epoch(tool_name)?;
            return Ok((shared.select(tool), epoch));
        }
        #[cfg(test)]
        if self.registration_lock.is_locked() {
            self.observe_registration(RegistrationObservation::Selection { contended: true });
        }
        let _registration = self.registration_lock.lock();
        let epoch = self.result_cache_epoch.load(Ordering::Acquire);
        let tool = self
            .get_tool(tool_name)
            .ok_or_else(|| ToolError::NotFound(tool_name.to_string()))?;
        Ok((tool, epoch))
    }

    pub fn get_tool_definitions(&self) -> Vec<ToolDefinition> {
        let mut definitions: Vec<ToolDefinition> = self
            .catalog_owner()
            .tools
            .iter()
            .map(|entry| {
                ToolDefinition::from_tool(self.select_tool(entry.value().clone()).as_ref())
            })
            .collect();
        definitions.sort_by(|a, b| a.function.name.cmp(&b.function.name));
        definitions
    }

    /// Return names of tools whose rich results the configured model cannot consume.
    pub fn incompatible_tool_names(
        &self,
        available: &[echo_core::llm::ModelInputModality],
    ) -> std::collections::HashSet<String> {
        self.catalog_owner()
            .tools
            .iter()
            .filter(|entry| {
                !self
                    .select_tool(entry.value().clone())
                    .required_input_modalities_owned()
                    .iter()
                    .all(|required| available.contains(required))
            })
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Return tool schemas compatible with an explicit model capability contract.
    pub fn get_tool_definitions_for_modalities(
        &self,
        available: &[echo_core::llm::ModelInputModality],
    ) -> Vec<ToolDefinition> {
        let incompatible = self.incompatible_tool_names(available);
        self.get_tool_definitions()
            .into_iter()
            .filter(|definition| !incompatible.contains(&definition.function.name))
            .collect()
    }

    /// 执行工具
    ///
    /// 支持并发控制、超时和重试。等价于以空 [`ToolContext`] 调用
    /// [`Self::execute_tool_with_context`]（向后兼容）。
    pub async fn execute_tool(
        &self,
        tool_name: &str,
        parameters: ToolParameters,
    ) -> Result<ToolResult> {
        self.execute_tool_inner(tool_name, parameters, &ToolContext::default(), false, None)
            .await
    }

    /// 带运行时上下文执行工具。
    ///
    /// [`ToolManager`] 本身不持有任何 `ToolContext` 状态 —— `ctx` 由调用方
    /// （ExecuteStage）每次传入，从 per-agent 的 config 构造。这保证了
    /// 跨会话共享同一个 `ToolManager`（如 AgentPool 的 pooled agent）也
    /// 不会串会话：每个 agent 的 `working_dir` 只跟随它自己的 ctx。
    pub async fn execute_tool_with_context(
        &self,
        tool_name: &str,
        parameters: ToolParameters,
        ctx: &ToolContext,
    ) -> Result<ToolResult> {
        self.execute_tool_inner(tool_name, parameters, ctx, false, None)
            .await
    }

    /// Execute while preserving a bounded caller-owned drain window after start.
    ///
    /// Cancellation still rejects a call while it waits for a concurrency
    /// permit or retry delay. Once the tool future starts, this method does not
    /// race-drop it. The tool continues to receive `ctx.cancel` for cooperative
    /// shutdown. A configured execution timeout signals that same child scope
    /// and records the timeout cause, but retains the original future/permit
    /// until physical closure. Only outer observation may expire.
    pub async fn execute_tool_with_context_draining_started(
        &self,
        tool_name: &str,
        parameters: ToolParameters,
        ctx: &ToolContext,
    ) -> Result<ToolResult> {
        self.execute_tool_inner(tool_name, parameters, ctx, true, None)
            .await
    }

    /// Execute with a caller-owned admission check at every physical attempt.
    /// The check runs after validation, permit acquisition, and retry delay,
    /// immediately before the selected tool implementation is called.
    pub async fn execute_tool_with_context_draining_started_checked(
        &self,
        tool_name: &str,
        parameters: ToolParameters,
        ctx: &ToolContext,
        expected_tool: &Arc<dyn Tool>,
        admission: &ToolAdmissionFn<'_>,
    ) -> Result<ToolResult> {
        self.execute_tool_inner(
            tool_name,
            parameters,
            ctx,
            true,
            Some((admission, expected_tool)),
        )
        .await
    }

    /// Shared body of [`Self::execute_tool`] / [`Self::execute_tool_with_context`]:
    /// 并发控制、超时、重试、结果缓存，最终通过
    /// [`Tool::execute_with_context`] 路由到具体工具。
    async fn execute_tool_inner(
        &self,
        tool_name: &str,
        parameters: ToolParameters,
        ctx: &ToolContext,
        drain_started: bool,
        checked: Option<(&ToolAdmissionFn<'_>, &Arc<dyn Tool>)>,
    ) -> Result<ToolResult> {
        let admission = checked.map(|(admission, _)| admission);
        let expected_tool = checked.map(|(_, tool)| tool);
        let (tool, observed_result_cache_epoch) = self.get_tool_with_cache_epoch(tool_name)?;
        #[cfg(test)]
        self.observe_registration(RegistrationObservation::Selection { contended: false });
        // 本地热替换也不能把A的许可用于B；在validator/cache/效果前绑定原owned实例。
        if expected_tool.is_some_and(|expected| !Arc::ptr_eq(expected, &tool)) {
            return Err(ToolError::AccessDenied {
                path: tool_name.to_string(),
                reason: "Tool implementation changed after permission; submit a new invocation"
                    .into(),
            }
            .into());
        }
        validate_tool_input(tool.as_ref(), &parameters).await?;
        reject_cancelled(ctx, tool_name)?;

        // 并发控制：获取信号量许可（读/写分离）
        let is_read = tool.risk_level() == ToolRiskLevel::ReadOnly;

        // A write can invalidate every cached read, even when the write later
        // fails: tools may have partially applied an external side effect.
        let (cache_key, read_cache_epoch, _write_cache_guard) = if is_read {
            (
                tool.cache_read_result()
                    .then(|| result_cache_key(tool_name, &parameters, ctx))
                    .flatten(),
                Some(observed_result_cache_epoch),
                None,
            )
        } else {
            (None, None, Some(self.begin_result_cache_invalidation()))
        };
        if let Some(cache_key) = cache_key.as_ref()
            && let Some(result) = self.cached_result(cache_key, observed_result_cache_epoch)
        {
            tracing::debug!("Tool result cache hit: {tool_name}");
            return Ok(result);
        }

        let _permit = if tool.is_execution_supervisor() {
            None
        } else if is_read {
            if let Some(sem) = &self.read_semaphore {
                Some(acquire_permit(sem, ctx, tool_name).await?)
            } else {
                None
            }
        } else {
            if let Some(sem) = &self.semaphore {
                Some(acquire_permit(sem, ctx, tool_name).await?)
            } else {
                None
            }
        };

        reject_cancelled(ctx, tool_name)?;
        let mut physical =
            StartedToolResources::new(_permit, &self.started_resources, ctx, drain_started)?;

        let max_retries = if self.config.retry_on_fail {
            self.config.max_retries
        } else {
            0
        };

        let mut last_err: Option<echo_core::error::ReactError> = None;
        let mut next_retry_after_ms = None;

        for attempt in 0..=max_retries {
            if attempt > 0 {
                let delay_ms = retry_delay_ms(
                    self.config.retry_delay_ms,
                    next_retry_after_ms.take(),
                    attempt,
                );
                wait_retry_delay(Duration::from_millis(delay_ms), ctx, tool_name).await?;
            }

            let mut attempt_context =
                started_execution_context(ctx, drain_started).unwrap_or_else(|| ctx.clone());
            if let Some(provider) = self.native_execution_admission.read().clone() {
                attempt_context.native_execution_admission = Some(provider);
            }
            let attempt_context = &attempt_context;
            let timeout = (self.config.timeout_ms > 0 && !tool.manages_own_timeout())
                .then(|| Duration::from_millis(self.config.timeout_ms));
            let execution = async {
                let (guarded, timeout) = admit_host_tool_effect(
                    attempt_context,
                    tool.as_ref(),
                    &parameters,
                    admission,
                    attempt,
                    timeout,
                )
                .await?;
                let attempt_context = guarded.as_deref().unwrap_or(attempt_context);
                physical.start(attempt_context);
                if drain_started {
                    return await_started_execution(
                        tool.execute_with_context(parameters.clone(), attempt_context),
                        attempt_context,
                        timeout,
                        tool_name,
                        None,
                    )
                    .await;
                }
                if let Some(timeout) = timeout {
                    match tokio::time::timeout(
                        timeout,
                        tool.execute_with_context(parameters.clone(), attempt_context),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(_) => Err(ToolError::Timeout(tool_name.to_string()).into()),
                    }
                } else {
                    tool.execute_with_context(parameters.clone(), attempt_context)
                        .await
                }
            };
            let result = scope_tool_execution(attempt_context, async {
                cancel_aware(execution, ctx, tool_name, drain_started).await
            })
            .await;
            physical.finish(ctx, &result);

            match result {
                Ok(result) if result.success => {
                    if let (Some(cache_key), Some(expected_epoch)) =
                        (cache_key.as_ref(), read_cache_epoch)
                    {
                        self.store_cached_result(cache_key.clone(), result.clone(), expected_epoch);
                    }
                    return Ok(result);
                }
                Ok(result)
                    if attempt < max_retries
                        && result.failure.as_ref().is_some_and(|failure| {
                            failure.allows_automatic_retry()
                                && failure
                                    .retry_after_ms
                                    .is_none_or(|delay| delay <= MAX_TOOL_RETRY_DELAY_MS)
                        }) =>
                {
                    next_retry_after_ms = result
                        .failure
                        .as_ref()
                        .and_then(|failure| failure.retry_after_ms);
                }
                Ok(result) => return Ok(result),
                Err(error @ ReactError::ExecutionNotSettled { .. }) => return Err(error),
                Err(error) if attempt < max_retries => {
                    let failure = ToolFailure::from_error(&error, !is_read);
                    if failure.allows_automatic_retry()
                        && failure
                            .retry_after_ms
                            .is_none_or(|delay| delay <= MAX_TOOL_RETRY_DELAY_MS)
                    {
                        next_retry_after_ms = failure.retry_after_ms;
                        last_err = Some(error);
                    } else {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }

        Err(last_err.unwrap_or_else(|| ToolError::NotFound(tool_name.to_string()).into()))
    }

    /// Validate tool parameters asynchronously.
    ///
    /// This is the preferred method — it works correctly inside a Tokio runtime.
    pub async fn validate_tool_parameters_async(
        &self,
        tool_name: &str,
        parameters: &ToolParameters,
    ) -> Result<()> {
        let tool = self
            .get_tool(tool_name)
            .ok_or_else(|| ToolError::NotFound(tool_name.to_string()))?;
        validate_tool_input(tool.as_ref(), parameters).await
    }

    /// Whether the named tool supports streaming execution via [`Tool::execute_stream`].
    ///
    /// Returns `false` for unknown tools (they don't exist).
    pub fn supports_streaming(&self, tool_name: &str) -> bool {
        match self.get_tool(tool_name) {
            Some(tool) => tool.supports_streaming(),
            None => false,
        }
    }

    /// Execute a tool while forwarding incremental events with backpressure.
    ///
    /// The concurrency permit and per-attempt timeout cover the complete
    /// stream lifetime. Attempts are retried only until the first output chunk
    /// has been delivered to the caller.
    pub async fn execute_tool_stream_with_context(
        &self,
        tool_name: &str,
        parameters: ToolParameters,
        ctx: &ToolContext,
        event_tx: Option<tokio::sync::mpsc::Sender<ToolStreamEvent>>,
    ) -> Result<ToolResult> {
        self.execute_tool_stream_with_context_inner(
            tool_name, parameters, ctx, event_tx, false, None,
        )
        .await
    }

    /// Streaming counterpart of
    /// [`Self::execute_tool_with_context_draining_started`].
    pub async fn execute_tool_stream_with_context_draining_started(
        &self,
        tool_name: &str,
        parameters: ToolParameters,
        ctx: &ToolContext,
        event_tx: Option<tokio::sync::mpsc::Sender<ToolStreamEvent>>,
    ) -> Result<ToolResult> {
        self.execute_tool_stream_with_context_inner(
            tool_name, parameters, ctx, event_tx, true, None,
        )
        .await
    }

    /// Streaming counterpart of the checked draining execution path.
    pub async fn execute_tool_stream_with_context_draining_started_checked(
        &self,
        tool_name: &str,
        parameters: ToolParameters,
        ctx: &ToolContext,
        event_tx: Option<tokio::sync::mpsc::Sender<ToolStreamEvent>>,
        expected_tool: &Arc<dyn Tool>,
        admission: &ToolAdmissionFn<'_>,
    ) -> Result<ToolResult> {
        self.execute_tool_stream_with_context_inner(
            tool_name,
            parameters,
            ctx,
            event_tx,
            true,
            Some((admission, expected_tool)),
        )
        .await
    }

    async fn execute_tool_stream_with_context_inner(
        &self,
        tool_name: &str,
        parameters: ToolParameters,
        ctx: &ToolContext,
        event_tx: Option<tokio::sync::mpsc::Sender<ToolStreamEvent>>,
        drain_started: bool,
        checked: Option<(&ToolAdmissionFn<'_>, &Arc<dyn Tool>)>,
    ) -> Result<ToolResult> {
        let admission = checked.map(|(admission, _)| admission);
        let expected_tool = checked.map(|(_, tool)| tool);
        let (tool, observed_result_cache_epoch) = self.get_tool_with_cache_epoch(tool_name)?;
        #[cfg(test)]
        self.observe_registration(RegistrationObservation::Selection { contended: false });
        // 本地热替换也不能把A的许可用于B；在validator/cache/效果前绑定原owned实例。
        if expected_tool.is_some_and(|expected| !Arc::ptr_eq(expected, &tool)) {
            return Err(ToolError::AccessDenied {
                path: tool_name.to_string(),
                reason: "Tool implementation changed after permission; submit a new invocation"
                    .into(),
            }
            .into());
        }
        validate_tool_input(tool.as_ref(), &parameters).await?;
        reject_cancelled(ctx, tool_name)?;

        let is_read = tool.risk_level() == ToolRiskLevel::ReadOnly;

        let (cache_key, read_cache_epoch, _write_cache_guard) = if is_read {
            (
                tool.cache_read_result()
                    .then(|| result_cache_key(tool_name, &parameters, ctx))
                    .flatten(),
                Some(observed_result_cache_epoch),
                None,
            )
        } else {
            (None, None, Some(self.begin_result_cache_invalidation()))
        };
        if let Some(cache_key) = cache_key.as_ref()
            && let Some(result) = self.cached_result(cache_key, observed_result_cache_epoch)
        {
            tracing::debug!("Tool result cache hit: {tool_name}");
            return Ok(result);
        }

        let _permit = if tool.is_execution_supervisor() {
            None
        } else if is_read {
            if let Some(sem) = &self.read_semaphore {
                Some(acquire_permit(sem, ctx, tool_name).await?)
            } else {
                None
            }
        } else {
            if let Some(sem) = &self.semaphore {
                Some(acquire_permit(sem, ctx, tool_name).await?)
            } else {
                None
            }
        };

        reject_cancelled(ctx, tool_name)?;
        let mut physical =
            StartedToolResources::new(_permit, &self.started_resources, ctx, drain_started)?;

        let max_retries = if self.config.retry_on_fail {
            self.config.max_retries
        } else {
            0
        };
        let mut last_err: Option<echo_core::error::ReactError> = None;
        let mut next_retry_after_ms = None;

        for attempt in 0..=max_retries {
            if attempt > 0 {
                let delay_ms = retry_delay_ms(
                    self.config.retry_delay_ms,
                    next_retry_after_ms.take(),
                    attempt,
                );
                wait_retry_delay(Duration::from_millis(delay_ms), ctx, tool_name).await?;
            }

            let mut output_forwarded = false;
            let completed = std::sync::atomic::AtomicBool::new(false);
            let mut attempt_context =
                started_execution_context(ctx, drain_started).unwrap_or_else(|| ctx.clone());
            if let Some(provider) = self.native_execution_admission.read().clone() {
                attempt_context.native_execution_admission = Some(provider);
            }
            let attempt_context = &attempt_context;
            let timeout = (self.config.timeout_ms > 0 && !tool.manages_own_timeout())
                .then(|| Duration::from_millis(self.config.timeout_ms));
            let consume_stream = async {
                use futures::StreamExt;

                let (guarded, _) = admit_host_tool_effect(
                    attempt_context,
                    tool.as_ref(),
                    &parameters,
                    admission,
                    attempt,
                    timeout,
                )
                .await?;
                let attempt_context = guarded.as_deref().unwrap_or(attempt_context);
                physical.start(attempt_context);

                let mut stream = tool
                    .execute_stream_with_context(parameters.clone(), attempt_context)
                    .await?;
                let mut terminal_result = None;
                let mut delivery_failure = None;
                while let Some(event) = stream.next().await {
                    if terminal_result.is_some() {
                        continue;
                    }
                    match event {
                        ToolStreamEvent::Complete(result) => {
                            if !drain_started {
                                return Ok(result);
                            }
                            terminal_result = Some(result);
                            completed.store(true, Ordering::Release);
                        }
                        ToolStreamEvent::Output { channel, chunk } => {
                            output_forwarded = true;
                            if let Some(scope) = attempt_context.tool_execution_scope.as_ref()
                                && let Err(error) =
                                    scope.stream_output(attempt_context, channel, &chunk).await
                            {
                                tracing::warn!(
                                    tool = %tool_name,
                                    call_id = ?attempt_context.call_id,
                                    error = %error,
                                    "tool output persistence observer failed; continuing the physical stream"
                                );
                            }
                            if let Some(tx) = event_tx.as_ref()
                                && delivery_failure.is_none()
                                && tx
                                    .send(ToolStreamEvent::Output { channel, chunk })
                                    .await
                                    .is_err()
                            {
                                let error: ReactError = ToolError::ExecutionFailed {
                                    tool: tool_name.to_string(),
                                    message: "Tool stream receiver closed".into(),
                                }
                                .into();
                                if !drain_started {
                                    return Err(error);
                                }
                                delivery_failure = Some(error);
                                completed.store(true, Ordering::Release);
                                if let Some(cancel) = attempt_context.cancel.as_ref() {
                                    cancel.cancel();
                                }
                            }
                        }
                        event @ ToolStreamEvent::Progress { .. } => {
                            if let Some(tx) = event_tx.as_ref()
                                && delivery_failure.is_none()
                                && tx.send(event).await.is_err()
                            {
                                let error: ReactError = ToolError::ExecutionFailed {
                                    tool: tool_name.to_string(),
                                    message: "Tool stream receiver closed".into(),
                                }
                                .into();
                                if !drain_started {
                                    return Err(error);
                                }
                                delivery_failure = Some(error);
                                completed.store(true, Ordering::Release);
                                if let Some(cancel) = attempt_context.cancel.as_ref() {
                                    cancel.cancel();
                                }
                            }
                        }
                    }
                }
                if let Some(error) = delivery_failure {
                    return Err(error);
                }
                terminal_result.ok_or_else(|| {
                    ToolError::ExecutionFailed {
                        tool: tool_name.to_string(),
                        message: "Tool stream ended without a Complete event".into(),
                    }
                    .into()
                })
            };

            let execution = async {
                if drain_started {
                    return await_started_execution(
                        consume_stream,
                        attempt_context,
                        timeout,
                        tool_name,
                        Some(&completed),
                    )
                    .await;
                }
                if let Some(timeout) = timeout {
                    match tokio::time::timeout(timeout, consume_stream).await {
                        Ok(result) => result,
                        Err(_) => Err(ToolError::Timeout(tool_name.to_string()).into()),
                    }
                } else {
                    consume_stream.await
                }
            };
            let result = scope_tool_execution(attempt_context, async {
                cancel_aware(execution, ctx, tool_name, drain_started).await
            })
            .await;
            physical.finish(ctx, &result);

            match result {
                Ok(result) if result.success => {
                    if let (Some(cache_key), Some(expected_epoch)) =
                        (cache_key.as_ref(), read_cache_epoch)
                    {
                        self.store_cached_result(cache_key.clone(), result.clone(), expected_epoch);
                    }
                    return Ok(result);
                }
                Ok(result)
                    if attempt < max_retries
                        && !output_forwarded
                        && result.failure.as_ref().is_some_and(|failure| {
                            failure.allows_automatic_retry()
                                && failure
                                    .retry_after_ms
                                    .is_none_or(|delay| delay <= MAX_TOOL_RETRY_DELAY_MS)
                        }) =>
                {
                    next_retry_after_ms = result
                        .failure
                        .as_ref()
                        .and_then(|failure| failure.retry_after_ms);
                }
                Ok(result) => return Ok(result),
                Err(error @ ReactError::ExecutionNotSettled { .. }) => return Err(error),
                Err(error) if attempt < max_retries && !output_forwarded => {
                    let failure = ToolFailure::from_error(&error, !is_read);
                    if failure.allows_automatic_retry()
                        && failure
                            .retry_after_ms
                            .is_none_or(|delay| delay <= MAX_TOOL_RETRY_DELAY_MS)
                    {
                        next_retry_after_ms = failure.retry_after_ms;
                        last_err = Some(error);
                    } else {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }

        Err(last_err.unwrap_or_else(|| {
            ToolError::ExecutionFailed {
                tool: tool_name.to_string(),
                message: "Tool stream execution failed without an error".into(),
            }
            .into()
        }))
    }

    fn begin_result_cache_invalidation(&self) -> ResultCacheInvalidationGuard<'_> {
        self.invalidate_result_cache();
        ResultCacheInvalidationGuard { manager: self }
    }

    fn invalidate_result_cache(&self) {
        let mut cache = self.result_cache.write();
        self.result_cache_epoch.fetch_add(1, Ordering::AcqRel);
        cache.clear();
    }

    fn cached_result(&self, key: &ToolResultCacheKey, expected_epoch: u64) -> Option<ToolResult> {
        let mut cache = self.result_cache.write();
        // 与invalidate/store共用原临界区；已选中A不能读到后来B代的完整effects。
        if self.result_cache_epoch.load(Ordering::Acquire) != expected_epoch {
            return None;
        }
        cache.retain(|_, (_, created)| created.elapsed() < TOOL_RESULT_CACHE_TTL);
        cache.get(key).map(|(result, _)| {
            let mut cached = result.clone();
            cached.metadata.insert(
                "framework_result_source".to_string(),
                "read_cache".to_string(),
            );
            cached
        })
    }

    fn store_cached_result(
        &self,
        key: ToolResultCacheKey,
        result: ToolResult,
        expected_epoch: u64,
    ) {
        let mut cache = self.result_cache.write();
        if self.result_cache_epoch.load(Ordering::Acquire) != expected_epoch {
            return;
        }
        cache.retain(|_, (_, created)| created.elapsed() < TOOL_RESULT_CACHE_TTL);
        if cache.len() >= TOOL_RESULT_CACHE_CAPACITY
            && let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, (_, created))| *created)
                .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest);
        }
        cache.insert(key, (result, std::time::Instant::now()));
    }
}

fn add_usize(counter: &AtomicU64, value: usize) {
    counter.fetch_add(u64::try_from(value).unwrap_or(u64::MAX), Ordering::Relaxed);
}

#[cfg(test)]
mod execute_with_context_tests {
    use super::*;
    use echo_core::tools::artifact::ToolOutputArtifactRef;
    use echo_core::tools::{
        InvocationResourceGuard, Tool, ToolContext, ToolOutputChannel, ToolParameters, ToolResult,
        ToolStreamEvent,
    };
    use futures::Stream;
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn native_provider_uses_the_final_manager_and_original_attempt_timer() -> Result<()> {
        struct NativeWaitTool(Arc<AtomicBool>);
        impl Tool for NativeWaitTool {
            fn name(&self) -> &str {
                "native_wait"
            }
            fn description(&self) -> &str {
                "controlled native admission wait"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type":"object","properties":{}})
            }
            fn execute(
                &self,
                _parameters: ToolParameters,
            ) -> futures::future::BoxFuture<'_, Result<ToolResult>> {
                Box::pin(async {
                    Err(ReactError::Other(
                        "native context entry was bypassed".to_string(),
                    ))
                })
            }
            fn execute_with_context<'a>(
                &'a self,
                _parameters: ToolParameters,
                context: &'a ToolContext,
            ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
                Box::pin(async move {
                    self.0.store(
                        context.native_execution_admission.is_some() && context.cancel.is_some(),
                        AtomicOrdering::SeqCst,
                    );
                    let mut command = echo_core::sandbox::SandboxCommand::program("echo", vec![])
                        .with_timeout(Duration::from_secs(5));
                    echo_core::tools::native_execution::admit_native_execution(
                        context,
                        &mut command,
                        self.name(),
                    )
                    .await?;
                    Ok(ToolResult::success("unexpected native admission"))
                })
            }
        }
        struct Provider(Arc<Semaphore>);
        impl echo_core::tools::NativeExecutionResourceAdmission for Provider {
            fn admit<'a>(
                &'a self,
                _cancel: &'a tokio_util::sync::CancellationToken,
                _deadline: std::time::Instant,
            ) -> futures::future::BoxFuture<
                'a,
                std::result::Result<
                    InvocationResourceGuard,
                    echo_core::tools::NativeExecutionAdmissionError,
                >,
            > {
                Box::pin(async move {
                    let _permit = self
                        .0
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| echo_core::tools::NativeExecutionAdmissionError::Closed)?;
                    // 故意在交回 guard 前停住；原 manager 取消必须撤回这一等待并释放原 permit。
                    std::future::pending().await
                })
            }
        }
        for streaming in [false, true] {
            let capacity = Arc::new(Semaphore::new(1));
            let seen = Arc::new(AtomicBool::new(false));
            let manager = ToolManager::new_with_config(ToolExecutionConfig {
                timeout_ms: 20,
                retry_on_fail: false,
                max_retries: 0,
                retry_delay_ms: 0,
                max_concurrency: Some(1),
                max_read_concurrency: None,
            });
            manager.try_register(Box::new(NativeWaitTool(seen.clone())))?;
            let provider: Arc<dyn echo_core::tools::NativeExecutionResourceAdmission> =
                Arc::new(Provider(capacity.clone()));
            manager.set_native_execution_admission(Some(provider.clone()));
            manager.set_native_execution_admission(Some(provider));
            let input = ToolContext::default();
            let result = if streaming {
                manager
                    .execute_tool_stream_with_context_draining_started(
                        "native_wait",
                        ToolParameters::new(),
                        &input,
                        None,
                    )
                    .await
            } else {
                manager
                    .execute_tool_with_context_draining_started(
                        "native_wait",
                        ToolParameters::new(),
                        &input,
                    )
                    .await
            };
            assert!(
                matches!(result, Err(ReactError::Tool(error)) if matches!(*error, ToolError::Timeout(_)))
            );
            assert!(seen.load(AtomicOrdering::SeqCst));
            assert!(input.native_execution_admission.is_none());
            assert!(input.cancel.is_none());
            assert_eq!(capacity.available_permits(), 1);
            assert_eq!(
                manager
                    .semaphore
                    .as_ref()
                    .map(|semaphore| semaphore.available_permits()),
                Some(1)
            );
        }
        Ok(())
    }

    /// Records the `ToolContext` it was called with, so we can verify
    /// `execute_tool_with_context` actually forwards the caller-supplied ctx.
    struct CtxCapturingTool {
        captured: Arc<Mutex<Option<ToolContext>>>,
    }

    struct NamedTool {
        name: &'static str,
    }

    struct AdmissionCountingTool {
        calls: Arc<AtomicUsize>,
    }

    struct ReadCountingTool {
        calls: Arc<AtomicUsize>,
        output: &'static str,
    }

    struct CoordinatedReadTool {
        value: Arc<AtomicUsize>,
        calls: Arc<AtomicUsize>,
        started: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    struct UpdatingWriteTool {
        value: Arc<AtomicUsize>,
    }

    struct ArtifactScopeReadTool {
        calls: Arc<AtomicUsize>,
    }

    struct ImageInputTool;

    struct DelayedStreamingTool;

    struct InternallyTimedTool;

    struct SpawnRetainingTool {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        settled: Arc<tokio::sync::Notify>,
    }

    // 对每次实际尝试使用容量为一的原始 semaphore。等待期间不提交 started。
    struct EffectScope {
        capacity: Arc<Semaphore>,
        waiting: tokio::sync::Notify,
        attempts: Mutex<Vec<usize>>,
        capabilities: Mutex<Vec<ToolCapabilities>>,
        starts: AtomicUsize,
    }

    impl EffectScope {
        fn new(slots: usize) -> Arc<Self> {
            Arc::new(Self {
                capacity: Arc::new(Semaphore::new(slots)),
                waiting: tokio::sync::Notify::new(),
                attempts: Mutex::new(Vec::new()),
                capabilities: Mutex::new(Vec::new()),
                starts: AtomicUsize::new(0),
            })
        }

        fn context(self: &Arc<Self>) -> ToolContext {
            ToolContext {
                call_id: Some("original".into()),
                tool_execution_scope: Some(self.clone()),
                cancel: Some(Arc::new(tokio_util::sync::CancellationToken::new())),
                ..Default::default()
            }
        }
    }

    impl echo_core::tools::ToolExecutionScope for EffectScope {
        fn acquire_effect<'a>(
            &'a self,
            ctx: &'a ToolContext,
            invocation: &'a echo_core::agent::ToolInvocation,
            attempt: usize,
            capabilities: ToolCapabilities,
        ) -> futures::future::BoxFuture<'a, Result<Option<InvocationResourceGuard>>> {
            Box::pin(async move {
                assert!(
                    !ctx.resource_guards
                        .iter()
                        .any(|g| g.retains::<OwnedSemaphorePermit>())
                );
                if let Some(expected) = ctx.canonical_invocation.as_deref() {
                    assert_eq!(expected, invocation);
                    assert_eq!(invocation.requested_name, "original-alias");
                }
                self.attempts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(attempt);
                self.capabilities
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(capabilities);
                self.waiting.notify_one();
                let permit = self
                    .capacity
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| ReactError::Other("effect admission closed".into()))?;
                Ok(Some(InvocationResourceGuard::new_identified(
                    permit, attempt,
                )))
            })
        }

        fn before_effect<'a>(
            &'a self,
            ctx: &'a ToolContext,
            _: &'a echo_core::agent::ToolInvocation,
        ) -> futures::future::BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                let attempt = self.starts.fetch_add(1, AtomicOrdering::SeqCst);
                assert!(
                    ctx.resource_guards
                        .last()
                        .is_some_and(|g| g.matches_identity(&attempt))
                );
                assert_eq!(self.capacity.available_permits(), 0);
                Ok(())
            })
        }

        fn scope<'a>(
            &'a self,
            _: &'a ToolContext,
            future: futures::future::BoxFuture<'a, Result<ToolResult>>,
        ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
            future
        }
    }

    #[tokio::test]
    async fn effect_admission_uses_selected_instance_capabilities() -> Result<()> {
        use echo_core::tools::permission::ToolPermission;

        struct Probe(ToolCapabilities);

        impl Tool for Probe {
            fn name(&self) -> &str {
                "capability_probe"
            }

            fn description(&self) -> &str {
                "Report which instance executed"
            }

            fn parameters(&self) -> Value {
                json!({"type":"object","properties":{"access":{"type":"string"}}})
            }

            fn capabilities(&self) -> ToolCapabilities {
                self.0.clone()
            }

            fn execute<'a>(
                &'a self,
                _: ToolParameters,
            ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
                Box::pin(async move {
                    Ok(ToolResult::success(if self.0.is_read_only() {
                        "read"
                    } else {
                        "write"
                    }))
                })
            }
        }

        // 与 ToolSearchTool 一样，访问类型可以是只读而风险等级仍为 Standard。
        // 两个实现收到完全相同的请求，按名称、默认 risk_level() 或参数猜测均无法区分。
        let read = ToolCapabilities {
            access: ToolAccess::ReadOnly,
            risk: ToolRiskLevel::Standard,
            permissions: vec![ToolPermission::Read],
        };
        let write = ToolCapabilities::mutating(
            ToolRiskLevel::Dangerous,
            vec![ToolPermission::Write, ToolPermission::Network],
        );
        for stream in [false, true] {
            for (expected, replacement, result_text) in
                [(&read, &write, "read"), (&write, &read, "write")]
            {
                let manager = ToolManager::new();
                let host = EffectScope::new(1);
                let name = "capability_probe";
                manager.try_register(Box::new(Probe(expected.clone())))?;
                let selected = manager
                    .get_tool(name)
                    .ok_or_else(|| ToolError::NotFound(name.into()))?;
                let params = ToolParameters::from([("access".into(), json!("read_only"))]);
                let ctx = ToolContext {
                    canonical_invocation: Some(Arc::new(echo_core::agent::ToolInvocation {
                        requested_name: "original-alias".into(),
                        requested_args: json!({"access":"mutating"}),
                        name: name.into(),
                        args: serde_json::to_value(&params)?,
                        rewrites: vec![echo_core::agent::ToolInvocationRewrite::Approval],
                    })),
                    ..host.context()
                };
                // 选择完成后、申请宿主许可前替换注册项，检测按名称二次查找。
                let replaced = AtomicBool::new(false);
                let check = |_: &dyn Tool| {
                    if !replaced.swap(true, AtomicOrdering::SeqCst) {
                        let prior = manager.replace(Box::new(Probe(replacement.clone())));
                        assert!(prior.is_some_and(|tool| Arc::ptr_eq(&tool, &selected)));
                    }
                    Ok(())
                };
                let result = if stream {
                    manager
                        .execute_tool_stream_with_context_draining_started_checked(
                            name, params, &ctx, None, &selected, &check,
                        )
                        .await?
                } else {
                    manager
                        .execute_tool_with_context_draining_started_checked(
                            name, params, &ctx, &selected, &check,
                        )
                        .await?
                };
                assert!(replaced.load(AtomicOrdering::SeqCst));
                assert!(result.success);
                assert_eq!(result.output, result_text);
                assert_eq!(
                    host.capabilities
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_slice(),
                    std::slice::from_ref(expected)
                );
                assert_eq!(host.starts.load(AtomicOrdering::SeqCst), 1);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn effect_wait_cancellation_deadline_closure_and_revocation_precede_start() -> Result<()>
    {
        for stream in [false, true] {
            for reason in ["cancel", "deadline", "closed", "revoked"] {
                let host = EffectScope::new(0);
                let ctx = host.context();
                let manager = ToolManager::new_with_config(ToolExecutionConfig {
                    max_concurrency: Some(1),
                    retry_on_fail: false,
                    timeout_ms: if reason == "deadline" { 50 } else { 0 },
                    ..Default::default()
                });
                let calls = Arc::new(AtomicUsize::new(0));
                manager.try_register(Box::new(AdmissionCountingTool {
                    calls: calls.clone(),
                }))?;
                let name = "admission_target";
                let tool = manager
                    .get_tool(name)
                    .ok_or_else(|| ToolError::NotFound(name.into()))?;
                let revoked = AtomicBool::new(false);
                let check = |_: &dyn Tool| {
                    if revoked.load(AtomicOrdering::SeqCst) {
                        Err(ReactError::Other("policy revoked".into()))
                    } else {
                        Ok(())
                    }
                };
                let run = async {
                    if stream {
                        manager
                            .execute_tool_stream_with_context_draining_started_checked(
                                name,
                                ToolParameters::new(),
                                &ctx,
                                None,
                                &tool,
                                &check,
                            )
                            .await
                    } else {
                        manager
                            .execute_tool_with_context_draining_started_checked(
                                name,
                                ToolParameters::new(),
                                &ctx,
                                &tool,
                                &check,
                            )
                            .await
                    }
                };
                tokio::pin!(run);
                tokio::select! {
                    _ = host.waiting.notified() => {}
                    _ = &mut run => return Err(ReactError::Other("tool skipped permission wait".into())),
                }
                assert_eq!(
                    manager.semaphore.as_ref().map(|s| s.available_permits()),
                    Some(0)
                );
                assert_eq!(host.starts.load(AtomicOrdering::SeqCst), 0);
                match reason {
                    "cancel" => ctx
                        .cancel
                        .as_ref()
                        .ok_or_else(|| ReactError::Other("missing cancel".into()))?
                        .cancel(),
                    "closed" => host.capacity.close(),
                    "revoked" => {
                        revoked.store(true, AtomicOrdering::SeqCst);
                        host.capacity.add_permits(1);
                    }
                    _ => {}
                }
                let result = tokio::time::timeout(Duration::from_secs(2), run)
                    .await
                    .map_err(|_| {
                        ReactError::Other(format!("effect wait did not end for {reason}"))
                    })?;
                match reason {
                    "cancel" => assert!(
                        matches!(result, Err(ReactError::Agent(e)) if matches!(*e, AgentError::Cancelled(_)))
                    ),
                    "deadline" => assert!(
                        matches!(result, Err(ReactError::Tool(e)) if matches!(*e, ToolError::Timeout(_)))
                    ),
                    "closed" => assert!(
                        matches!(result, Err(ReactError::Other(s)) if s == "effect admission closed")
                    ),
                    _ => assert!(
                        matches!(result, Err(ReactError::Other(s)) if s == "policy revoked")
                    ),
                }
                assert_eq!(host.starts.load(AtomicOrdering::SeqCst), 0);
                assert_eq!(calls.load(AtomicOrdering::SeqCst), 0);
                assert_eq!(
                    host.capacity.available_permits(),
                    usize::from(reason == "revoked")
                );
                assert_eq!(
                    manager.semaphore.as_ref().map(|s| s.available_permits()),
                    Some(1)
                );
            }
        }
        Ok(())
    }

    async fn execute_effect(
        manager: &ToolManager,
        name: &str,
        ctx: &ToolContext,
        stream: bool,
    ) -> Result<ToolResult> {
        if stream {
            manager
                .execute_tool_stream_with_context_draining_started(
                    name,
                    ToolParameters::new(),
                    ctx,
                    None,
                )
                .await
        } else {
            manager
                .execute_tool_with_context_draining_started(name, ToolParameters::new(), ctx)
                .await
        }
    }

    #[tokio::test]
    async fn effect_permit_reacquires_for_retry_and_skips_cache_hit() -> Result<()> {
        for stream in [false, true] {
            for cached in [false, true] {
                let host = EffectScope::new(1);
                let calls = Arc::new(AtomicUsize::new(0));
                let manager = ToolManager::new_with_config(ToolExecutionConfig {
                    timeout_ms: 0,
                    retry_on_fail: true,
                    max_retries: 1,
                    retry_delay_ms: 1,
                    ..Default::default()
                });
                let name = if cached {
                    manager.try_register(Box::new(ReadCountingTool {
                        calls: calls.clone(),
                        output: "cached",
                    }))?;
                    "read_counting"
                } else {
                    manager.try_register(Box::new(RetryOnceTool {
                        calls: calls.clone(),
                    }))?;
                    "retry_once"
                };
                let ctx = ToolContext {
                    canonical_invocation: Some(Arc::new(echo_core::agent::ToolInvocation {
                        name: name.into(),
                        args: json!({}),
                        requested_name: "original-alias".into(),
                        requested_args: json!({"old":true}),
                        rewrites: vec![echo_core::agent::ToolInvocationRewrite::Approval],
                    })),
                    ..host.context()
                };
                let result = tokio::time::timeout(
                    Duration::from_secs(2),
                    execute_effect(&manager, name, &ctx, stream),
                )
                .await
                .map_err(|_| ReactError::Other("previous attempt held the only slot".into()))??;
                assert!(result.success);
                if cached {
                    assert!(execute_effect(&manager, name, &ctx, stream).await?.success);
                }
                let expected = if cached { vec![0] } else { vec![0, 1] };
                assert_eq!(
                    *host.attempts.lock().unwrap_or_else(|e| e.into_inner()),
                    expected
                );
                assert_eq!(calls.load(AtomicOrdering::SeqCst), expected.len());
                assert_eq!(host.starts.load(AtomicOrdering::SeqCst), expected.len());
                assert!(ctx.resource_guards.is_empty());
                assert_eq!(host.capacity.available_permits(), 1);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn effect_permit_follows_original_tool_context_clones() -> Result<()> {
        for stream in [false, true] {
            let host = EffectScope::new(1);
            let manager = ToolManager::new();
            let captured = Arc::new(Mutex::new(None));
            manager.try_register(Box::new(CtxCapturingTool {
                captured: captured.clone(),
            }))?;
            let mut ctx = host.context();
            ctx.resource_guards
                .push(InvocationResourceGuard::new("original"));
            assert!(
                execute_effect(&manager, "capture", &ctx, stream)
                    .await?
                    .success
            );
            let actual = captured
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .ok_or_else(|| ReactError::Other("no producer context".into()))?;
            assert_eq!(actual.call_id, ctx.call_id);
            assert_eq!(ctx.resource_guards.len(), 1);
            assert_eq!(actual.resource_guards.len(), 2);
            assert!(
                actual
                    .resource_guards
                    .last()
                    .is_some_and(|g| g.matches_identity(&0_usize))
            );
            assert_eq!(host.capacity.available_permits(), 0);
            drop(actual);
            assert_eq!(host.capacity.available_permits(), 1);
        }
        Ok(())
    }

    struct GuardDropCounter(Arc<AtomicUsize>);

    impl Drop for GuardDropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, AtomicOrdering::SeqCst);
        }
    }

    struct PendingTool {
        name: &'static str,
        started: Arc<tokio::sync::Notify>,
    }

    struct PermitHoldingTool {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        finished: Arc<AtomicBool>,
    }

    struct CompletingAfterCancellationTool {
        started: Arc<tokio::sync::Notify>,
        finished: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
    }

    type PhysicalCleanupJoin = futures::future::Shared<
        futures::future::BoxFuture<'static, std::result::Result<(), String>>,
    >;

    struct PhysicalCleanupTool {
        streaming: bool,
        observe_unknown: bool,
        emit_output: bool,
        terminal: ToolResult,
        started: Arc<tokio::sync::Notify>,
        complete_emitted: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        cancellation_observed: Arc<AtomicBool>,
        source_drops: Arc<AtomicUsize>,
        producer: Arc<Mutex<Option<PhysicalCleanupJoin>>>,
        effect: PathBuf,
    }

    impl PhysicalCleanupTool {
        fn start_producer(&self, ctx: &ToolContext) -> PhysicalCleanupJoin {
            use futures::FutureExt;
            let started = self.started.clone();
            let release = self.release.clone();
            let cancellation_observed = self.cancellation_observed.clone();
            let cancel = ctx.cancel.clone();
            let effect = self.effect.clone();
            let resources = ctx.resource_guards.clone();
            let producer = tokio::spawn(async move {
                let _resources = resources;
                tokio::fs::write(&effect, b"producer-entered")
                    .await
                    .map_err(|error| error.to_string())?;
                started.notify_one();
                let cancellation = async {
                    match cancel {
                        Some(cancel) => cancel.cancelled().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = cancellation => {
                        cancellation_observed.store(true, AtomicOrdering::SeqCst);
                        release.notified().await;
                    }
                    _ = release.notified() => {}
                }
                tokio::fs::write(&effect, b"producer-physically-closed")
                    .await
                    .map_err(|error| error.to_string())?;
                Ok::<(), String>(())
            });
            // The Tool future/stream and the test join the same original task.
            // Even a broken early manager return leaves a recoverable join for
            // mandatory test cleanup before any regression assertion fires.
            let joined = async move { producer.await.map_err(|error| error.to_string())? }
                .boxed()
                .shared();
            *self
                .producer
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(joined.clone());
            joined
        }
    }

    impl Tool for PhysicalCleanupTool {
        fn name(&self) -> &str {
            "physical_cleanup"
        }
        fn description(&self) -> &str {
            "retains a real effect producer through cleanup"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        fn supports_streaming(&self) -> bool {
            self.streaming
        }
        fn execute_with_context<'a>(
            &'a self,
            _params: ToolParameters,
            ctx: &'a ToolContext,
        ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
            Box::pin(async move {
                let _source = GuardDropCounter(self.source_drops.clone());
                let original = self.start_producer(ctx);
                if self.observe_unknown {
                    return Err(ReactError::ExecutionNotSettled {
                        run_id: "original-tool-run".to_string(),
                        execution_id: Some("original-tool-execution".to_string()),
                    });
                }
                original.await.map_err(ReactError::Other)?;
                Ok(ToolResult::success("physical cleanup finished"))
            })
        }
        fn execute_stream_with_context<'a>(
            &'a self,
            _params: ToolParameters,
            ctx: &ToolContext,
        ) -> futures::future::BoxFuture<
            'a,
            Result<Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>>,
        > {
            use futures::StreamExt;
            let ctx = ctx.clone();
            Box::pin(async move {
                let producer = self.start_producer(&ctx);
                let complete = self.complete_emitted.clone();
                let terminal = self.terminal.clone();
                let emit_output = self.emit_output;
                let state = (0_u8, producer, GuardDropCounter(self.source_drops.clone()));
                let stream = futures::stream::unfold(state, move |(phase, producer, source)| {
                    let complete = complete.clone();
                    let terminal = terminal.clone();
                    async move {
                        if phase == 0 && emit_output {
                            Some((
                                ToolStreamEvent::Output {
                                    channel: ToolOutputChannel::Stdout,
                                    chunk: "owned physical progress".to_string(),
                                },
                                (1, producer, source),
                            ))
                        } else if phase <= 1 {
                            complete.notify_one();
                            Some((ToolStreamEvent::Complete(terminal), (2, producer, source)))
                        } else {
                            let _ = producer.await;
                            None
                        }
                    }
                });
                Ok(stream.boxed())
            })
        }
    }

    fn physical_cleanup_directory() -> std::io::Result<PathBuf> {
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target"));
        let path = target
            .join("physical-cleanup-tests")
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&path)?;
        Ok(path)
    }

    async fn finish_physical_cleanup(
        release: &tokio::sync::Notify,
        producer: &Mutex<Option<PhysicalCleanupJoin>>,
    ) -> Result<()> {
        // Always release and join before asserting the captured early-return
        // facts. A red counter must not leave its effect producer running.
        release.notify_one();
        let original = producer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| ReactError::Other("physical producer was not launched".to_string()))?;
        tokio::time::timeout(Duration::from_secs(2), original)
            .await
            .map_err(|_| ReactError::Other("released physical producer did not join".to_string()))?
            .map_err(ReactError::Other)
    }

    async fn join_released_manager(
        execution: &mut tokio::task::JoinHandle<Result<ToolResult>>,
        early: Option<std::result::Result<Result<ToolResult>, tokio::task::JoinError>>,
    ) -> Result<Result<ToolResult>> {
        let joined = match early {
            Some(joined) => joined,
            None => match tokio::time::timeout(Duration::from_secs(2), &mut *execution).await {
                Ok(joined) => joined,
                Err(_) => {
                    // The physical producer has already been released/joined.
                    // Bound a broken manager's test cleanup without aborting
                    // the original effect task or masking its early return.
                    execution.abort();
                    let _ = execution.await;
                    return Err(ReactError::Other(
                        "manager did not finish after physical join".to_string(),
                    ));
                }
            },
        };
        joined.map_err(|error| ReactError::Other(error.to_string()))
    }

    #[tokio::test]
    async fn accepted_background_receipt_survives_observer_timeout() -> Result<()> {
        let ctx = ToolContext {
            cancel: Some(Arc::new(tokio_util::sync::CancellationToken::new())),
            ..Default::default()
        };
        let receipt: echo_core::tools::cell::CommandCellLaunchReceipt = serde_json::from_value(json!({
            "cell_id": "accepted-original-cell", "accepted_at": "2026-11-07T00:00:00Z", "deadline": "2026-11-07T00:00:10Z"
        })).map_err(|e| ReactError::Other(e.to_string()))?;
        let result = await_started_execution(
            async {
                tokio::time::sleep(Duration::from_millis(30)).await;
                Ok(ToolResult::success_json(
                    serde_json::to_value(&receipt).map_err(|e| ReactError::Other(e.to_string()))?,
                ))
            },
            &ctx,
            Some(Duration::from_millis(1)),
            "shell",
            None,
        )
        .await?;
        assert!(result.success);
        assert_eq!(
            result.data.and_then(|data| serde_json::from_value::<
                echo_core::tools::cell::CommandCellLaunchReceipt,
            >(data)
            .ok()),
            Some(receipt)
        );
        Ok(())
    }

    #[tokio::test]
    async fn draining_started_timeout_retains_original_producer_future_and_permit_until_join()
    -> Result<()> {
        let directory = physical_cleanup_directory()?;
        let effect = directory.join("effect.txt");
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let signalled = Arc::new(AtomicBool::new(false));
        let source_drops = Arc::new(AtomicUsize::new(0));
        let producer = Arc::new(Mutex::new(None));
        let manager = Arc::new(ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 20,
            retry_on_fail: false,
            max_retries: 0,
            retry_delay_ms: 0,
            max_concurrency: Some(1),
            max_read_concurrency: None,
        }));
        manager.try_register(Box::new(PhysicalCleanupTool {
            streaming: false,
            observe_unknown: false,
            emit_output: false,
            terminal: ToolResult::success("physical cleanup finished"),
            started: started.clone(),
            complete_emitted: Arc::new(tokio::sync::Notify::new()),
            release: release.clone(),
            cancellation_observed: signalled.clone(),
            source_drops: source_drops.clone(),
            producer: producer.clone(),
            effect: effect.clone(),
        }))?;
        let parent = Arc::new(tokio_util::sync::CancellationToken::new());
        let host = EffectScope::new(1);
        let ctx = ToolContext {
            tool_execution_scope: Some(host.clone()),
            cancel: Some(parent.clone()),
            ..Default::default()
        };
        let execution_manager = manager.clone();
        let mut execution = tokio::spawn(async move {
            execution_manager
                .execute_tool_with_context_draining_started(
                    "physical_cleanup",
                    ToolParameters::new(),
                    &ctx,
                )
                .await
        });
        let start = tokio::time::timeout(Duration::from_secs(2), started.notified()).await;
        let early = tokio::time::timeout(Duration::from_millis(100), &mut execution)
            .await
            .ok();
        let returned_while_held = early.is_some();
        let permit_while_held = manager
            .semaphore
            .as_ref()
            .map(|permit| permit.available_permits());
        let host_available_while_held = host.capacity.available_permits();
        let drops_while_held = source_drops.load(AtomicOrdering::SeqCst);
        let signal_while_held = signalled.load(AtomicOrdering::SeqCst);
        let parent_cancelled = parent.is_cancelled();
        let effect_while_held = tokio::fs::read(&effect).await;
        let cleanup = finish_physical_cleanup(&release, &producer).await;
        let result = join_released_manager(&mut execution, early).await;
        let final_effect = tokio::fs::read(&effect).await;
        let removal = tokio::fs::remove_dir_all(&directory).await;
        eprintln!(
            "PHYSICAL_TOOL_BOUNDARY {}",
            json!({
                "early_return": returned_while_held,
                "permit_while_held": permit_while_held,
                "source_drops_while_held": drops_while_held,
                "effect_while_held": effect_while_held.as_ref().ok().map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
                "effect_after_release": final_effect.as_ref().ok().map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
                "original_producer_joined": cleanup.is_ok(),
            })
        );
        cleanup?;
        removal?;
        assert!(start.is_ok());
        assert!(
            !returned_while_held,
            "manager returned while original producer was held"
        );
        assert_eq!(permit_while_held, Some(0));
        assert_eq!(drops_while_held, 0);
        assert_eq!(host.starts.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(host_available_while_held, 0);
        assert_eq!(host.capacity.available_permits(), 1);
        assert!(
            signal_while_held,
            "configured timeout must signal original attempt cleanup"
        );
        assert!(
            !parent_cancelled,
            "one attempt timeout must not cancel its caller scope"
        );
        assert_eq!(effect_while_held?, b"producer-entered");
        assert_eq!(final_effect?, b"producer-physically-closed");
        let error = result?.err().ok_or_else(|| {
            ReactError::Other("configured timeout lost its original cause".to_string())
        })?;
        assert!(
            matches!(error, ReactError::Tool(inner) if matches!(inner.as_ref(), ToolError::Timeout(name) if name == "physical_cleanup"))
        );
        assert_eq!(source_drops.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(
            manager
                .semaphore
                .as_ref()
                .map(|permit| permit.available_permits()),
            Some(1)
        );
        Ok(())
    }

    #[tokio::test]
    async fn draining_started_stream_complete_retains_original_stream_through_physical_eof()
    -> Result<()> {
        let directory = physical_cleanup_directory()?;
        let effect = directory.join("effect.txt");
        let started = Arc::new(tokio::sync::Notify::new());
        let complete = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let source_drops = Arc::new(AtomicUsize::new(0));
        let producer = Arc::new(Mutex::new(None));
        let manager = Arc::new(ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 20,
            retry_on_fail: false,
            max_retries: 0,
            retry_delay_ms: 0,
            max_concurrency: Some(1),
            max_read_concurrency: None,
        }));
        let expected_result = ToolResult::success("logical complete")
            .with_data(json!({"detail": "原结果", "sequence": 1}))
            .with_meta("producer", "original");
        manager.try_register(Box::new(PhysicalCleanupTool {
            streaming: true,
            observe_unknown: false,
            emit_output: false,
            terminal: expected_result.clone(),
            started: started.clone(),
            complete_emitted: complete.clone(),
            release: release.clone(),
            cancellation_observed: Arc::new(AtomicBool::new(false)),
            source_drops: source_drops.clone(),
            producer: producer.clone(),
            effect: effect.clone(),
        }))?;
        let parent = Arc::new(tokio_util::sync::CancellationToken::new());
        let host = EffectScope::new(1);
        let ctx = ToolContext {
            tool_execution_scope: Some(host.clone()),
            cancel: Some(parent.clone()),
            ..Default::default()
        };
        let execution_manager = manager.clone();
        let mut execution = tokio::spawn(async move {
            execution_manager
                .execute_tool_stream_with_context_draining_started(
                    "physical_cleanup",
                    ToolParameters::new(),
                    &ctx,
                    None,
                )
                .await
        });
        let start = tokio::time::timeout(Duration::from_secs(2), started.notified()).await;
        let complete_seen = tokio::time::timeout(Duration::from_secs(2), complete.notified()).await;
        let early = tokio::time::timeout(Duration::from_millis(50), &mut execution)
            .await
            .ok();
        // The original Complete preceded both the configured deadline and this
        // later caller cancellation. Neither may rewrite its business payload.
        parent.cancel();
        let late = if early.is_none() {
            tokio::time::timeout(Duration::from_millis(10), &mut execution)
                .await
                .ok()
        } else {
            None
        };
        let early = early.or(late);
        let returned_while_held = early.is_some();
        let permit_while_held = manager
            .semaphore
            .as_ref()
            .map(|permit| permit.available_permits());
        let host_available_while_held = host.capacity.available_permits();
        let drops_while_held = source_drops.load(AtomicOrdering::SeqCst);
        let effect_while_held = tokio::fs::read(&effect).await;
        let cleanup = finish_physical_cleanup(&release, &producer).await;
        let result = join_released_manager(&mut execution, early).await;
        let final_effect = tokio::fs::read(&effect).await;
        let removal = tokio::fs::remove_dir_all(&directory).await;
        eprintln!(
            "PHYSICAL_TOOL_BOUNDARY {}",
            json!({
                "early_return": returned_while_held,
                "permit_while_held": permit_while_held,
                "source_drops_while_held": drops_while_held,
                "effect_while_held": effect_while_held.as_ref().ok().map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
                "effect_after_release": final_effect.as_ref().ok().map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
                "original_producer_joined": cleanup.is_ok(),
            })
        );
        cleanup?;
        removal?;
        assert!(start.is_ok());
        assert!(
            complete_seen.is_ok(),
            "original source must actually emit Complete"
        );
        assert!(
            !returned_while_held,
            "logical Complete is not original producer EOF"
        );
        assert_eq!(permit_while_held, Some(0));
        assert_eq!(drops_while_held, 0);
        assert_eq!(host.starts.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(host_available_while_held, 0);
        assert_eq!(host.capacity.available_permits(), 1);
        assert_eq!(effect_while_held?, b"producer-entered");
        assert_eq!(final_effect?, b"producer-physically-closed");
        let result = result??;
        assert!(result.success);
        assert_eq!(
            serde_json::to_value(&result)?,
            serde_json::to_value(&expected_result)?
        );
        assert_eq!(source_drops.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(
            manager
                .semaphore
                .as_ref()
                .map(|permit| permit.available_permits()),
            Some(1)
        );
        Ok(())
    }

    #[tokio::test]
    async fn draining_started_observation_retains_original_permit_and_resources() -> Result<()> {
        let directory = physical_cleanup_directory()?;
        let effect = directory.join("unknown-effect.txt");
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let producer = Arc::new(Mutex::new(None));
        let resources_dropped = Arc::new(AtomicUsize::new(0));
        let manager = Arc::new(ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 0,
            retry_on_fail: false,
            max_retries: 0,
            retry_delay_ms: 0,
            max_concurrency: Some(1),
            max_read_concurrency: None,
        }));
        manager.try_register(Box::new(PhysicalCleanupTool {
            streaming: false,
            observe_unknown: true,
            emit_output: false,
            terminal: ToolResult::success("not a receipt"),
            started: started.clone(),
            complete_emitted: Arc::new(tokio::sync::Notify::new()),
            release: release.clone(),
            cancellation_observed: Arc::new(AtomicBool::new(false)),
            source_drops: Arc::new(AtomicUsize::new(0)),
            producer: producer.clone(),
            effect: effect.clone(),
        }))?;
        let host = EffectScope::new(1);
        let ctx = ToolContext {
            tool_execution_scope: Some(host.clone()),
            resource_guards: vec![InvocationResourceGuard::new(GuardDropCounter(
                resources_dropped.clone(),
            ))],
            ..Default::default()
        };
        let result = manager
            .execute_tool_with_context_draining_started(
                "physical_cleanup",
                ToolParameters::new(),
                &ctx,
            )
            .await;
        drop(ctx);
        let entered = tokio::time::timeout(Duration::from_secs(2), started.notified()).await;
        let permit_while_held = manager
            .semaphore
            .as_ref()
            .map(|permit| permit.available_permits());
        let effect_while_held = tokio::fs::read(&effect).await;
        let cleanup = finish_physical_cleanup(&release, &producer).await;
        let final_effect = tokio::fs::read(&effect).await;
        let host_available_after_producer_join = host.capacity.available_permits();
        let resources_before_authority_drop = resources_dropped.load(AtomicOrdering::SeqCst);
        drop(manager);
        let resources_after_authority_drop = resources_dropped.load(AtomicOrdering::SeqCst);
        let removal = tokio::fs::remove_dir_all(&directory).await;
        eprintln!(
            "PHYSICAL_TOOL_UNKNOWN {}",
            json!({
                "permit_while_held": permit_while_held,
                "effect_while_held": effect_while_held.as_ref().ok().map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
                "original_producer_joined": cleanup.is_ok(),
                "resources_before_authority_drop": resources_before_authority_drop,
            })
        );
        cleanup?;
        removal?;
        assert!(entered.is_ok());
        assert!(
            matches!(result, Err(ReactError::ExecutionNotSettled { run_id, execution_id })
            if run_id == "original-tool-run" && execution_id.as_deref() == Some("original-tool-execution"))
        );
        assert_eq!(effect_while_held?, b"producer-entered");
        assert_eq!(final_effect?, b"producer-physically-closed");
        assert_eq!(
            permit_while_held,
            Some(0),
            "observation return is not original producer closure"
        );
        assert_eq!(
            resources_before_authority_drop, 0,
            "no closure receipt has reached the original manager authority"
        );
        assert_eq!(resources_after_authority_drop, 1);
        assert_eq!(host.starts.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(host_available_after_producer_join, 0);
        assert_eq!(host.capacity.available_permits(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn draining_started_closed_output_retains_original_stream_until_physical_join()
    -> Result<()> {
        let directory = physical_cleanup_directory()?;
        let effect = directory.join("effect.txt");
        let started = Arc::new(tokio::sync::Notify::new());
        let complete = Arc::new(tokio::sync::Notify::new());
        let signalled = Arc::new(AtomicBool::new(false));
        let release = Arc::new(tokio::sync::Notify::new());
        let source_drops = Arc::new(AtomicUsize::new(0));
        let producer = Arc::new(Mutex::new(None));
        let manager = Arc::new(ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 0,
            retry_on_fail: false,
            max_retries: 0,
            retry_delay_ms: 0,
            max_concurrency: Some(1),
            max_read_concurrency: None,
        }));
        let expected_result = ToolResult::success("logical complete")
            .with_data(json!({"detail": "原结果", "sequence": 1}))
            .with_meta("producer", "original");
        manager.try_register(Box::new(PhysicalCleanupTool {
            streaming: true,
            observe_unknown: false,
            emit_output: true,
            terminal: expected_result.clone(),
            started: started.clone(),
            complete_emitted: complete.clone(),
            release: release.clone(),
            cancellation_observed: signalled.clone(),
            source_drops: source_drops.clone(),
            producer: producer.clone(),
            effect: effect.clone(),
        }))?;
        let parent = Arc::new(tokio_util::sync::CancellationToken::new());
        let host = EffectScope::new(1);
        let ctx = ToolContext {
            tool_execution_scope: Some(host.clone()),
            cancel: Some(parent.clone()),
            ..Default::default()
        };
        let (events, receiver) = tokio::sync::mpsc::channel(1);
        drop(receiver);
        let execution_manager = manager.clone();
        let mut execution = tokio::spawn(async move {
            execution_manager
                .execute_tool_stream_with_context_draining_started(
                    "physical_cleanup",
                    ToolParameters::new(),
                    &ctx,
                    Some(events),
                )
                .await
        });
        let start = tokio::time::timeout(Duration::from_secs(2), started.notified()).await;
        let early = tokio::time::timeout(Duration::from_millis(50), &mut execution)
            .await
            .ok();
        let returned_while_held = early.is_some();
        let permit_while_held = manager
            .semaphore
            .as_ref()
            .map(|permit| permit.available_permits());
        let host_available_while_held = host.capacity.available_permits();
        let drops_while_held = source_drops.load(AtomicOrdering::SeqCst);
        let effect_while_held = tokio::fs::read(&effect).await;
        let cleanup = finish_physical_cleanup(&release, &producer).await;
        let result = join_released_manager(&mut execution, early).await;
        let final_effect = tokio::fs::read(&effect).await;
        let removal = tokio::fs::remove_dir_all(&directory).await;
        eprintln!(
            "PHYSICAL_TOOL_BOUNDARY {}",
            json!({
                "early_return": returned_while_held,
                "permit_while_held": permit_while_held,
                "source_drops_while_held": drops_while_held,
                "effect_while_held": effect_while_held.as_ref().ok().map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
                "effect_after_release": final_effect.as_ref().ok().map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
                "original_producer_joined": cleanup.is_ok(),
            })
        );
        cleanup?;
        removal?;
        assert!(start.is_ok());
        assert!(
            !returned_while_held,
            "closed output observer is not original producer EOF"
        );
        assert_eq!(permit_while_held, Some(0));
        assert_eq!(drops_while_held, 0);
        assert_eq!(host.starts.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(host_available_while_held, 0);
        assert_eq!(host.capacity.available_permits(), 1);
        assert_eq!(effect_while_held?, b"producer-entered");
        assert_eq!(final_effect?, b"producer-physically-closed");
        assert!(!parent.is_cancelled());
        assert!(signalled.load(AtomicOrdering::SeqCst));
        let error = result?.err().ok_or_else(|| {
            ReactError::Other("closed output lost its original delivery error".to_string())
        })?;
        assert!(
            matches!(error, ReactError::Tool(error) if matches!(error.as_ref(), ToolError::ExecutionFailed { tool, message }
            if tool == "physical_cleanup" && message == "Tool stream receiver closed"))
        );
        assert_eq!(source_drops.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(
            manager
                .semaphore
                .as_ref()
                .map(|permit| permit.available_permits()),
            Some(1)
        );
        Ok(())
    }

    struct TimedOutTool {
        active: Arc<AtomicUsize>,
    }

    struct ActiveExecution(Arc<AtomicUsize>);

    impl Drop for ActiveExecution {
        fn drop(&mut self) {
            self.0.fetch_sub(1, AtomicOrdering::SeqCst);
        }
    }

    impl Tool for TimedOutTool {
        fn name(&self) -> &str {
            "timed_out"
        }

        fn description(&self) -> &str {
            "remains pending until the manager deadline"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _params: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                self.active.fetch_add(1, AtomicOrdering::SeqCst);
                let _active = ActiveExecution(Arc::clone(&self.active));
                std::future::pending::<()>().await;
                Ok(ToolResult::success("unreachable"))
            })
        }
    }

    impl Tool for PendingTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "waits until cancelled"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _params: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                self.started.notify_one();
                std::future::pending::<()>().await;
                Ok(ToolResult::success("unreachable"))
            })
        }
    }

    impl Tool for PermitHoldingTool {
        fn name(&self) -> &str {
            "permit_holder"
        }

        fn description(&self) -> &str {
            "holds the only execution permit until released"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _params: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                self.started.notify_one();
                self.release.notified().await;
                self.finished.store(true, AtomicOrdering::SeqCst);
                Ok(ToolResult::success("released"))
            })
        }
    }

    impl Tool for CompletingAfterCancellationTool {
        fn name(&self) -> &str {
            "completing_after_cancellation"
        }

        fn description(&self) -> &str {
            "reaches a terminal safe point after cancellation"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _params: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                self.started.notify_one();
                tokio::time::sleep(Duration::from_millis(25)).await;
                self.finished.store(true, AtomicOrdering::SeqCst);
                Ok(ToolResult::success("completed"))
            })
        }
    }

    struct SchemaTool {
        calls: Arc<AtomicUsize>,
    }

    impl Tool for SchemaTool {
        fn name(&self) -> &str {
            "schema_tool"
        }

        fn description(&self) -> &str {
            "schema validation fixture"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "required": ["count"],
                "additionalProperties": false,
                "properties": {
                    "count": {"type": "integer", "minimum": 1, "maximum": 3}
                }
            })
        }

        fn execute<'a>(
            &'a self,
            _params: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(ToolResult::success("executed"))
            })
        }
    }

    struct InvalidSchemaTool;

    impl Tool for InvalidSchemaTool {
        fn name(&self) -> &str {
            "invalid_schema"
        }

        fn description(&self) -> &str {
            "invalid schema fixture"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": 7})
        }

        fn execute<'a>(
            &'a self,
            _params: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async { Ok(ToolResult::success("unreachable")) })
        }
    }

    struct CustomValidationTool {
        validations: Arc<AtomicUsize>,
        calls: Arc<AtomicUsize>,
    }

    impl Tool for CustomValidationTool {
        fn name(&self) -> &str {
            "custom_validation"
        }

        fn description(&self) -> &str {
            "custom parameter validation fixture"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _params: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(ToolResult::success("executed"))
            })
        }

        fn validate_parameters<'a>(
            &'a self,
            _params: &'a ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<()>> {
            Box::pin(async move {
                self.validations.fetch_add(1, AtomicOrdering::SeqCst);
                Err(ToolError::InvalidParameter {
                    name: self.name().to_string(),
                    message: "custom validation rejected parameters".to_string(),
                }
                .into())
            })
        }
    }

    impl Tool for InternallyTimedTool {
        fn name(&self) -> &str {
            "internally_timed"
        }

        fn description(&self) -> &str {
            "long-running tool with its own deadline"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _params: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(25)).await;
                Ok(ToolResult::success("completed under internal deadline"))
            })
        }

        fn exempt_from_batch_timeout(&self) -> bool {
            true
        }
    }

    struct RetryOnceTool {
        calls: Arc<AtomicUsize>,
    }

    impl Tool for RetryOnceTool {
        fn name(&self) -> &str {
            "retry_once"
        }

        fn description(&self) -> &str {
            "returns one transient failure, then succeeds"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _params: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                let call = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                if call == 0 {
                    return Ok(ToolResult::error("temporary outage").with_failure(
                        ToolFailure::new(ToolFailureCategory::Transient).retryable(),
                    ));
                }
                Ok(ToolResult::success("recovered"))
            })
        }
    }

    struct InvalidArgumentsTool {
        calls: Arc<AtomicUsize>,
    }

    impl Tool for InvalidArgumentsTool {
        fn name(&self) -> &str {
            "invalid_arguments"
        }

        fn description(&self) -> &str {
            "always rejects the arguments"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _params: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(ToolResult::failure(
                    ToolFailureCategory::InvalidArguments,
                    "missing query",
                ))
            })
        }
    }

    struct OutputThenTransientFailureTool {
        calls: Arc<AtomicUsize>,
    }

    impl Tool for OutputThenTransientFailureTool {
        fn name(&self) -> &str {
            "output_then_fail"
        }

        fn description(&self) -> &str {
            "emits output before a transient failure"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _params: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async { Ok(ToolResult::success("unused")) })
        }

        fn execute_stream_with_context<'a>(
            &'a self,
            _params: ToolParameters,
            _ctx: &ToolContext,
        ) -> futures::future::BoxFuture<
            'a,
            echo_core::error::Result<Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>>,
        > {
            Box::pin(async move {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                let failure = ToolResult::error("temporary outage")
                    .with_failure(ToolFailure::new(ToolFailureCategory::Transient).retryable());
                Ok(Box::pin(futures::stream::iter(vec![
                    ToolStreamEvent::Output {
                        channel: ToolOutputChannel::Stdout,
                        chunk: "partial".to_string(),
                    },
                    ToolStreamEvent::Complete(failure),
                ]))
                    as Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send>>)
            })
        }

        fn supports_streaming(&self) -> bool {
            true
        }
    }

    impl Tool for DelayedStreamingTool {
        fn name(&self) -> &str {
            "delayed_stream"
        }

        fn description(&self) -> &str {
            "emits output before completing"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _p: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async { Ok(ToolResult::success("done")) })
        }

        fn execute_stream_with_context<'a>(
            &'a self,
            _params: ToolParameters,
            _ctx: &ToolContext,
        ) -> futures::future::BoxFuture<
            'a,
            echo_core::error::Result<Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>>,
        > {
            Box::pin(async {
                let events = futures::stream::unfold(0_u8, |state| async move {
                    match state {
                        0 => Some((
                            ToolStreamEvent::Output {
                                channel: ToolOutputChannel::Stdout,
                                chunk: "first".into(),
                            },
                            1,
                        )),
                        1 => {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            Some((ToolStreamEvent::Complete(ToolResult::success("done")), 2))
                        }
                        _ => None,
                    }
                });
                Ok(Box::pin(events) as Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>)
            })
        }

        fn supports_streaming(&self) -> bool {
            true
        }
    }

    impl Tool for NamedTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "test tool"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _p: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async { Ok(ToolResult::success("ok")) })
        }
    }

    impl Tool for AdmissionCountingTool {
        fn name(&self) -> &str {
            "admission_target"
        }

        fn description(&self) -> &str {
            "counts executions after admission"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _params: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(ToolResult::success("executed"))
            })
        }
    }

    impl Tool for ReadCountingTool {
        fn name(&self) -> &str {
            "read_counting"
        }

        fn description(&self) -> &str {
            "read-only cache fixture"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn risk_level(&self) -> ToolRiskLevel {
            ToolRiskLevel::ReadOnly
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(ToolResult::success(self.output))
            })
        }
    }

    impl Tool for CoordinatedReadTool {
        fn name(&self) -> &str {
            "coordinated_read"
        }

        fn description(&self) -> &str {
            "captures a value before a coordinated write"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn risk_level(&self) -> ToolRiskLevel {
            ToolRiskLevel::ReadOnly
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                let captured = self.value.load(AtomicOrdering::SeqCst);
                let call = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                if call == 0 {
                    if let Some(started) = self.started.lock().await.take() {
                        let _ = started.send(());
                    }
                    if let Some(release) = self.release.lock().await.take() {
                        release.await.map_err(|_| ToolError::ExecutionFailed {
                            tool: self.name().to_string(),
                            message: "coordinated read release channel closed".to_string(),
                        })?;
                    }
                }
                Ok(ToolResult::success(captured.to_string()))
            })
        }
    }

    impl Tool for UpdatingWriteTool {
        fn name(&self) -> &str {
            "update_value"
        }

        fn description(&self) -> &str {
            "updates the value read by the coordinated tool"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                self.value.store(1, AtomicOrdering::SeqCst);
                Ok(ToolResult::success("updated"))
            })
        }
    }

    impl Tool for ArtifactScopeReadTool {
        fn name(&self) -> &str {
            "artifact_scope_read"
        }

        fn description(&self) -> &str {
            "returns the configured artifact root"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn risk_level(&self) -> ToolRiskLevel {
            ToolRiskLevel::ReadOnly
        }

        fn execute_with_context<'a>(
            &'a self,
            _parameters: ToolParameters,
            ctx: &'a ToolContext,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async move {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                let output = ctx
                    .output_artifacts
                    .as_ref()
                    .map(|config| config.root_dir.display().to_string())
                    .unwrap_or_else(|| "none".to_string());
                Ok(ToolResult::success(output))
            })
        }
    }

    impl Tool for ImageInputTool {
        fn name(&self) -> &str {
            "image_input"
        }

        fn description(&self) -> &str {
            "requires an image-capable model"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn required_input_modalities(&self) -> &'static [echo_core::llm::ModelInputModality] {
            &[echo_core::llm::ModelInputModality::Image]
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async { Ok(ToolResult::success("ok")) })
        }
    }

    impl Tool for SpawnRetainingTool {
        fn name(&self) -> &str {
            "spawn_retaining"
        }

        fn description(&self) -> &str {
            "retains invocation resources across a tool-owned spawn"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            Box::pin(async {
                Err(ToolError::ExecutionFailed {
                    tool: "spawn_retaining".to_string(),
                    message: "ToolContext is required".to_string(),
                }
                .into())
            })
        }

        fn execute_with_context<'a>(
            &'a self,
            _parameters: ToolParameters,
            context: &'a ToolContext,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            let resource_guards = context.resource_guards.clone();
            let started = Arc::clone(&self.started);
            let release = Arc::clone(&self.release);
            let settled = Arc::clone(&self.settled);
            Box::pin(async move {
                let task = tokio::spawn(async move {
                    let retained = resource_guards;
                    started.notify_one();
                    release.notified().await;
                    drop(retained);
                    settled.notify_one();
                });
                std::mem::drop(task);
                futures::future::pending::<echo_core::error::Result<ToolResult>>().await
            })
        }
    }

    impl Tool for CtxCapturingTool {
        fn name(&self) -> &str {
            "capture"
        }
        fn description(&self) -> &str {
            "captures the ctx passed to execute_with_context"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn execute<'a>(
            &'a self,
            _p: ToolParameters,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            unreachable!("should route through execute_with_context")
        }
        fn execute_with_context<'a>(
            &'a self,
            _p: ToolParameters,
            ctx: &'a ToolContext,
        ) -> futures::future::BoxFuture<'a, echo_core::error::Result<ToolResult>> {
            let cap = self.captured.clone();
            Box::pin(async move {
                *cap.lock().unwrap() = Some(ctx.clone());
                Ok(ToolResult::success("ok"))
            })
        }
    }

    #[tokio::test]
    async fn test_execute_tool_with_context_forwards_ctx() {
        let tm = ToolManager::new();
        let captured = Arc::new(Mutex::new(None));
        let drops = Arc::new(AtomicUsize::new(0));
        tm.register(Box::new(CtxCapturingTool {
            captured: captured.clone(),
        }));

        let ctx = ToolContext {
            working_dir: Some(PathBuf::from("/wt/x")),
            conversation_id: Some("c".into()),
            run_id: Some("r".into()),
            resource_guards: vec![InvocationResourceGuard::new(GuardDropCounter(Arc::clone(
                &drops,
            )))],
            ..Default::default()
        };
        let result = tm
            .execute_tool_with_context("capture", ToolParameters::new(), &ctx)
            .await;
        assert!(result.is_ok());

        drop(ctx);
        assert_eq!(drops.load(AtomicOrdering::SeqCst), 0);
        let got = captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
            .unwrap_or_default();
        assert_eq!(
            got.working_dir.as_deref(),
            Some(std::path::Path::new("/wt/x"))
        );
        assert_eq!(got.conversation_id.as_deref(), Some("c"));
        assert_eq!(got.run_id.as_deref(), Some("r"));
        assert_eq!(got.resource_guards.len(), 1);
        drop(got);
        assert_eq!(drops.load(AtomicOrdering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tool_owned_spawn_retains_guards_after_caller_abort() -> echo_core::error::Result<()> {
        let host = EffectScope::new(1);
        let manager = Arc::new(ToolManager::new());
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let settled = Arc::new(tokio::sync::Notify::new());
        let drops = Arc::new(AtomicUsize::new(0));
        manager.register(Box::new(SpawnRetainingTool {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            settled: Arc::clone(&settled),
        }));
        let context = ToolContext {
            tool_execution_scope: Some(host.clone()),
            resource_guards: vec![InvocationResourceGuard::new(GuardDropCounter(Arc::clone(
                &drops,
            )))],
            ..ToolContext::default()
        };
        let task_manager = Arc::clone(&manager);
        let caller = tokio::spawn(async move {
            task_manager
                .execute_tool_with_context("spawn_retaining", ToolParameters::new(), &context)
                .await
        });

        tokio::time::timeout(Duration::from_secs(1), started.notified())
            .await
            .map_err(|_| ToolError::Timeout("spawn_retaining start".to_string()))?;
        caller.abort();
        let _ = caller.await;
        assert_eq!(drops.load(AtomicOrdering::SeqCst), 0);
        let available_after_abort = host.capacity.available_permits();

        release.notify_one();
        tokio::time::timeout(Duration::from_secs(1), settled.notified())
            .await
            .map_err(|_| ToolError::Timeout("spawn_retaining settlement".to_string()))?;
        assert_eq!(drops.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(host.starts.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(available_after_abort, 0);
        assert_eq!(host.capacity.available_permits(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn blocking_closure_retains_guards_after_context_drop() -> echo_core::error::Result<()> {
        let drops = Arc::new(AtomicUsize::new(0));
        let context = ToolContext {
            resource_guards: vec![InvocationResourceGuard::new(GuardDropCounter(Arc::clone(
                &drops,
            )))],
            ..ToolContext::default()
        };
        let retained = context.resource_guards.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let closure = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.blocking_recv();
            drop(retained);
        });

        drop(context);
        started_rx.await.map_err(|_| ToolError::ExecutionFailed {
            tool: "blocking_guard_test".to_string(),
            message: "blocking closure did not start".to_string(),
        })?;
        assert_eq!(drops.load(AtomicOrdering::SeqCst), 0);
        release_tx
            .send(())
            .map_err(|_| ToolError::ExecutionFailed {
                tool: "blocking_guard_test".to_string(),
                message: "blocking closure release channel closed".to_string(),
            })?;
        closure.await.map_err(|error| ToolError::ExecutionFailed {
            tool: "blocking_guard_test".to_string(),
            message: format!("blocking closure failed: {error}"),
        })?;
        assert_eq!(drops.load(AtomicOrdering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn streaming_output_is_forwarded_before_execution_completes() {
        let manager = Arc::new(ToolManager::new());
        manager.register(Box::new(DelayedStreamingTool));
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(4);
        let task_manager = Arc::clone(&manager);

        let handle = tokio::spawn(async move {
            task_manager
                .execute_tool_stream_with_context(
                    "delayed_stream",
                    ToolParameters::new(),
                    &ToolContext::default(),
                    Some(event_tx),
                )
                .await
        });

        let event = tokio::time::timeout(Duration::from_millis(50), event_rx.recv())
            .await
            .expect("first output should arrive promptly")
            .expect("stream channel should remain open");
        assert!(matches!(
            event,
            ToolStreamEvent::Output {
                channel: ToolOutputChannel::Stdout,
                ref chunk,
            } if chunk == "first"
        ));
        assert!(!handle.is_finished());

        let result = handle
            .await
            .expect("streaming task should join")
            .expect("streaming tool should complete");
        assert_eq!(result.output, "done");
    }

    #[tokio::test]
    async fn internally_timed_tool_bypasses_ordinary_execution_timeout()
    -> echo_core::error::Result<()> {
        let manager = ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 1,
            retry_on_fail: false,
            max_retries: 0,
            retry_delay_ms: 0,
            max_concurrency: None,
            max_read_concurrency: None,
        });
        manager.register(Box::new(InternallyTimedTool));

        let result = manager
            .execute_tool("internally_timed", ToolParameters::new())
            .await?;

        assert!(result.success);
        assert_eq!(result.output, "completed under internal deadline");
        Ok(())
    }

    #[tokio::test]
    async fn q_flt_v04_tool_timeout_has_one_typed_outcome_and_no_live_future()
    -> echo_core::error::Result<()> {
        let active = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 5,
            retry_on_fail: false,
            max_retries: 0,
            retry_delay_ms: 0,
            max_concurrency: None,
            max_read_concurrency: None,
        });
        manager.register(Box::new(TimedOutTool {
            active: Arc::clone(&active),
        }));

        let error = manager
            .execute_tool("timed_out", ToolParameters::new())
            .await
            .err()
            .ok_or_else(|| {
                echo_core::error::ReactError::Other(
                    "pending tool unexpectedly completed".to_string(),
                )
            })?;

        assert!(matches!(
            &error,
            echo_core::error::ReactError::Tool(inner)
                if matches!(inner.as_ref(), echo_core::error::ToolError::Timeout(name) if name == "timed_out")
        ));
        assert_eq!(active.load(AtomicOrdering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn internally_timed_tool_stream_bypasses_ordinary_execution_timeout()
    -> echo_core::error::Result<()> {
        let manager = ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 1,
            retry_on_fail: false,
            max_retries: 0,
            retry_delay_ms: 0,
            max_concurrency: None,
            max_read_concurrency: None,
        });
        manager.register(Box::new(InternallyTimedTool));

        let result = manager
            .execute_tool_stream_with_context(
                "internally_timed",
                ToolParameters::new(),
                &ToolContext::default(),
                None,
            )
            .await?;

        assert!(result.success);
        assert_eq!(result.output, "completed under internal deadline");
        Ok(())
    }

    #[test]
    fn budget_metrics_store_only_content_free_aggregates() {
        let manager = ToolManager::new();
        manager.record_schema_stats(&ToolSchemaStats {
            tool_count: 3,
            schema_bytes: 120,
            estimated_tokens: 30,
        });
        manager.record_tool_search(2, 1);
        manager.record_tool_selection_failure();
        let mut result = ToolResult::success("sensitive output is not retained");
        result
            .metadata
            .insert("page.returned".to_string(), "2".to_string());
        result
            .metadata
            .insert("page.truncated".to_string(), "true".to_string());
        result.artifact = Some(ToolOutputArtifactRef {
            path: PathBuf::from("/tmp/content-free-tool-artifact"),
            artifact_bytes: 4096,
            payload_bytes: 4096,
            sha256: "0".repeat(64),
            retention: "test".to_string(),
        });
        manager.record_tool_result("read_artifact", &result, 128, 25);

        assert_eq!(
            manager.budget_metrics(),
            ToolBudgetMetricsSnapshot {
                schema_requests: 1,
                schema_bytes: 120,
                schema_estimated_tokens: 30,
                activated_tool_observations: 3,
                tool_searches: 1,
                tool_search_matches: 2,
                tool_search_misses: 0,
                tool_selection_failures: 1,
                tool_results: 1,
                successful_tool_results: 1,
                visible_result_bytes: 128,
                spilled_payload_bytes: 4096,
                tool_duration_ms: 25,
                artifact_reads: 1,
                paginated_results: 1,
                pagination_continuations: 1,
            }
        );
    }

    #[tokio::test]
    async fn retries_only_explicit_transient_failures() -> echo_core::error::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 0,
            retry_on_fail: true,
            max_retries: 2,
            retry_delay_ms: 0,
            max_concurrency: None,
            max_read_concurrency: None,
        });
        manager.register(Box::new(RetryOnceTool {
            calls: Arc::clone(&calls),
        }));

        let result = manager
            .execute_tool("retry_once", ToolParameters::new())
            .await?;

        assert!(result.success);
        assert_eq!(result.output, "recovered");
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn read_results_are_cached_and_write_results_invalidate_cache()
    -> echo_core::error::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new();
        manager.register(Box::new(ReadCountingTool {
            calls: Arc::clone(&calls),
            output: "cached",
        }));
        manager.register(Box::new(NamedTool { name: "write" }));

        let params = ToolParameters::new();
        manager
            .execute_tool("read_counting", params.clone())
            .await?;
        manager
            .execute_tool("read_counting", params.clone())
            .await?;
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);

        manager.execute_tool("write", ToolParameters::new()).await?;
        manager.execute_tool("read_counting", params).await?;
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn read_cache_is_scoped_by_workspace() -> echo_core::error::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new();
        manager.register(Box::new(ReadCountingTool {
            calls: Arc::clone(&calls),
            output: "scoped",
        }));
        let context_a = ToolContext {
            working_dir: Some(PathBuf::from("/workspace/a")),
            conversation_id: Some("conversation".to_string()),
            run_id: Some("run-a".to_string()),
            ..ToolContext::default()
        };
        let context_b = ToolContext {
            working_dir: Some(PathBuf::from("/workspace/b")),
            conversation_id: Some("conversation".to_string()),
            run_id: Some("run-a".to_string()),
            ..ToolContext::default()
        };

        manager
            .execute_tool_with_context("read_counting", ToolParameters::new(), &context_a)
            .await?;
        manager
            .execute_tool_with_context("read_counting", ToolParameters::new(), &context_b)
            .await?;
        manager
            .execute_tool_with_context("read_counting", ToolParameters::new(), &context_a)
            .await?;

        assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn read_cache_is_scoped_by_run_execution_and_message() -> echo_core::error::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new();
        manager.register(Box::new(ReadCountingTool {
            calls: Arc::clone(&calls),
            output: "scoped",
        }));
        let base = ToolContext {
            working_dir: Some(PathBuf::from("/workspace/shared")),
            conversation_id: Some("conversation".to_string()),
            run_id: Some("run-a".to_string()),
            turn_id: Some("turn".to_string()),
            message_id: Some("message-a".to_string()),
            execution_id: Some("execution-a".to_string()),
            ..ToolContext::default()
        };
        let mut different_run = base.clone();
        different_run.run_id = Some("run-b".to_string());
        let mut different_execution = different_run.clone();
        different_execution.execution_id = Some("execution-b".to_string());
        let mut different_message = different_execution.clone();
        different_message.message_id = Some("message-b".to_string());

        for context in [
            &base,
            &different_run,
            &different_execution,
            &different_message,
        ] {
            manager
                .execute_tool_with_context("read_counting", ToolParameters::new(), context)
                .await?;
        }
        manager
            .execute_tool_with_context("read_counting", ToolParameters::new(), &base)
            .await?;

        assert_eq!(calls.load(AtomicOrdering::SeqCst), 4);
        Ok(())
    }

    #[tokio::test]
    async fn read_cache_is_scoped_by_artifact_configuration() -> echo_core::error::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new();
        manager.register(Box::new(ArtifactScopeReadTool {
            calls: Arc::clone(&calls),
        }));
        let process_working_dir =
            std::env::current_dir().map_err(|error| ToolError::ExecutionFailed {
                tool: "artifact_scope_read".to_string(),
                message: format!("failed to resolve test working directory: {error}"),
            })?;
        let logical_working_dir = process_working_dir.join("cache-test-workspace");
        let base = ToolContext {
            working_dir: Some(logical_working_dir.clone()),
            conversation_id: Some("conversation".to_string()),
            run_id: Some("run".to_string()),
            output_artifacts: Some(
                echo_core::tools::artifact::ToolOutputArtifactConfig::new(
                    "artifacts-a",
                    "temporary",
                )
                .threshold_bytes(16)
                .max_age_secs(Some(60)),
            ),
            ..ToolContext::default()
        };
        let mut different_root = base.clone();
        different_root.output_artifacts = Some(
            echo_core::tools::artifact::ToolOutputArtifactConfig::new("artifacts-b", "temporary")
                .threshold_bytes(16)
                .max_age_secs(Some(60)),
        );
        let mut different_threshold = base.clone();
        different_threshold.output_artifacts = Some(
            echo_core::tools::artifact::ToolOutputArtifactConfig::new("artifacts-a", "temporary")
                .threshold_bytes(32)
                .max_age_secs(Some(60)),
        );
        let mut working_dir_absolute_root = base.clone();
        let absolute_root = logical_working_dir.join("artifacts-a");
        working_dir_absolute_root.output_artifacts = Some(
            echo_core::tools::artifact::ToolOutputArtifactConfig::new(
                absolute_root.clone(),
                "temporary",
            )
            .threshold_bytes(16)
            .max_age_secs(Some(60)),
        );

        let first = manager
            .execute_tool_with_context("artifact_scope_read", ToolParameters::new(), &base)
            .await?;
        let second = manager
            .execute_tool_with_context(
                "artifact_scope_read",
                ToolParameters::new(),
                &different_root,
            )
            .await?;
        manager
            .execute_tool_with_context(
                "artifact_scope_read",
                ToolParameters::new(),
                &different_threshold,
            )
            .await?;
        let absolute = manager
            .execute_tool_with_context(
                "artifact_scope_read",
                ToolParameters::new(),
                &working_dir_absolute_root,
            )
            .await?;
        manager
            .execute_tool_with_context("artifact_scope_read", ToolParameters::new(), &base)
            .await?;

        assert_eq!(first.output, "artifacts-a");
        assert_eq!(second.output, "artifacts-b");
        assert_eq!(absolute.output, absolute_root.display().to_string());
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 4);
        Ok(())
    }

    #[tokio::test]
    async fn replacing_a_read_tool_invalidates_its_cached_generation()
    -> echo_core::error::Result<()> {
        let old_calls = Arc::new(AtomicUsize::new(0));
        let new_calls = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new();
        manager.register(Box::new(ReadCountingTool {
            calls: Arc::clone(&old_calls),
            output: "old",
        }));
        let old = manager
            .execute_tool("read_counting", ToolParameters::new())
            .await?;
        let replaced = manager.replace(Box::new(ReadCountingTool {
            calls: Arc::clone(&new_calls),
            output: "new",
        }));
        assert!(replaced.is_some());

        let new = manager
            .execute_tool("read_counting", ToolParameters::new())
            .await?;

        assert_eq!(old.output, "old");
        assert_eq!(new.output, "new");
        assert_eq!(old_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(new_calls.load(AtomicOrdering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replacing_a_read_tool_fences_its_inflight_generation() -> echo_core::error::Result<()>
    {
        let old_value = Arc::new(AtomicUsize::new(0));
        let old_calls = Arc::new(AtomicUsize::new(0));
        let new_value = Arc::new(AtomicUsize::new(1));
        let new_calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let manager = Arc::new(ToolManager::new());
        manager.register(Box::new(CoordinatedReadTool {
            value: old_value,
            calls: Arc::clone(&old_calls),
            started: tokio::sync::Mutex::new(Some(started_tx)),
            release: tokio::sync::Mutex::new(Some(release_rx)),
        }));

        let read_manager = Arc::clone(&manager);
        let old_read = tokio::spawn(async move {
            read_manager
                .execute_tool("coordinated_read", ToolParameters::new())
                .await
        });
        started_rx.await.map_err(|_| ToolError::ExecutionFailed {
            tool: "coordinated_read".to_string(),
            message: "old read did not start".to_string(),
        })?;
        let replaced = manager.replace(Box::new(CoordinatedReadTool {
            value: new_value,
            calls: Arc::clone(&new_calls),
            started: tokio::sync::Mutex::new(None),
            release: tokio::sync::Mutex::new(None),
        }));
        assert!(replaced.is_some());
        release_tx
            .send(())
            .map_err(|_| ToolError::ExecutionFailed {
                tool: "coordinated_read".to_string(),
                message: "old read release receiver closed".to_string(),
            })?;
        let stale = old_read
            .await
            .map_err(|error| ToolError::ExecutionFailed {
                tool: "coordinated_read".to_string(),
                message: format!("old read task failed: {error}"),
            })??;
        assert_eq!(stale.output, "0");

        let current = manager
            .execute_tool("coordinated_read", ToolParameters::new())
            .await?;
        assert_eq!(current.output, "1");
        assert_eq!(old_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(new_calls.load(AtomicOrdering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unregistering_a_read_tool_does_not_wait_for_its_inflight_generation()
    -> echo_core::error::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let manager = Arc::new(ToolManager::new());
        manager.register(Box::new(CoordinatedReadTool {
            value: Arc::new(AtomicUsize::new(0)),
            calls: Arc::clone(&calls),
            started: tokio::sync::Mutex::new(Some(started_tx)),
            release: tokio::sync::Mutex::new(Some(release_rx)),
        }));

        let read_manager = Arc::clone(&manager);
        let old_read = tokio::spawn(async move {
            read_manager
                .execute_tool("coordinated_read", ToolParameters::new())
                .await
        });
        started_rx.await.map_err(|_| ToolError::ExecutionFailed {
            tool: "coordinated_read".to_string(),
            message: "old read did not start".to_string(),
        })?;

        let removed = manager.unregister("coordinated_read");
        assert!(removed.is_some());
        assert!(manager.get_tool("coordinated_read").is_none());
        release_tx
            .send(())
            .map_err(|_| ToolError::ExecutionFailed {
                tool: "coordinated_read".to_string(),
                message: "old read release receiver closed".to_string(),
            })?;
        let old = old_read
            .await
            .map_err(|error| ToolError::ExecutionFailed {
                tool: "coordinated_read".to_string(),
                message: format!("old read task failed: {error}"),
            })??;

        assert_eq!(old.output, "0");
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn write_prevents_inflight_read_from_republishing_stale_cache()
    -> echo_core::error::Result<()> {
        let value = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let manager = Arc::new(ToolManager::new());
        manager.register(Box::new(CoordinatedReadTool {
            value: Arc::clone(&value),
            calls: Arc::clone(&calls),
            started: tokio::sync::Mutex::new(Some(started_tx)),
            release: tokio::sync::Mutex::new(Some(release_rx)),
        }));
        manager.register(Box::new(UpdatingWriteTool {
            value: Arc::clone(&value),
        }));

        let read_manager = Arc::clone(&manager);
        let first_read = tokio::spawn(async move {
            read_manager
                .execute_tool("coordinated_read", ToolParameters::new())
                .await
        });
        started_rx.await.map_err(|_| ToolError::ExecutionFailed {
            tool: "coordinated_read".to_string(),
            message: "coordinated read did not start".to_string(),
        })?;
        manager
            .execute_tool("update_value", ToolParameters::new())
            .await?;
        release_tx
            .send(())
            .map_err(|_| ToolError::ExecutionFailed {
                tool: "coordinated_read".to_string(),
                message: "coordinated read release receiver closed".to_string(),
            })?;
        let stale = first_read
            .await
            .map_err(|error| ToolError::ExecutionFailed {
                tool: "coordinated_read".to_string(),
                message: format!("coordinated read task failed: {error}"),
            })??;
        assert_eq!(stale.output, "0");

        let refreshed = manager
            .execute_tool("coordinated_read", ToolParameters::new())
            .await?;
        assert_eq!(refreshed.output, "1");
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn read_result_cache_has_a_bounded_capacity() -> echo_core::error::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new();
        manager.register(Box::new(ReadCountingTool {
            calls: Arc::clone(&calls),
            output: "cached",
        }));

        for value in 0..=TOOL_RESULT_CACHE_CAPACITY {
            let mut params = ToolParameters::new();
            params.insert("value".to_string(), serde_json::json!(value));
            manager.execute_tool("read_counting", params).await?;
        }
        assert_eq!(
            calls.load(AtomicOrdering::SeqCst),
            TOOL_RESULT_CACHE_CAPACITY + 1
        );

        let mut first = ToolParameters::new();
        first.insert("value".to_string(), serde_json::json!(0));
        manager.execute_tool("read_counting", first).await?;
        assert_eq!(
            calls.load(AtomicOrdering::SeqCst),
            TOOL_RESULT_CACHE_CAPACITY + 2
        );
        Ok(())
    }

    #[tokio::test]
    async fn invalid_arguments_are_not_retried() -> echo_core::error::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 0,
            retry_on_fail: true,
            max_retries: 2,
            retry_delay_ms: 0,
            max_concurrency: None,
            max_read_concurrency: None,
        });
        manager.register(Box::new(InvalidArgumentsTool {
            calls: Arc::clone(&calls),
        }));

        let result = manager
            .execute_tool("invalid_arguments", ToolParameters::new())
            .await?;

        assert!(!result.success);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(
            result.failure.map(|failure| failure.category),
            Some(ToolFailureCategory::InvalidArguments)
        );
        Ok(())
    }

    #[tokio::test]
    async fn schema_validation_prevents_execution() -> echo_core::error::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new();
        manager.try_register(Box::new(SchemaTool {
            calls: Arc::clone(&calls),
        }))?;

        for parameters in [
            ToolParameters::new(),
            ToolParameters::from([("count".to_string(), serde_json::json!(4))]),
            ToolParameters::from([
                ("count".to_string(), serde_json::json!(2)),
                ("unknown".to_string(), serde_json::json!(true)),
            ]),
        ] {
            assert!(
                manager
                    .execute_tool("schema_tool", parameters)
                    .await
                    .is_err()
            );
        }
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0);

        let valid = ToolParameters::from([("count".to_string(), serde_json::json!(2))]);
        assert!(manager.execute_tool("schema_tool", valid).await?.success);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn streaming_schema_validation_prevents_execution() -> echo_core::error::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new();
        manager.try_register(Box::new(SchemaTool {
            calls: Arc::clone(&calls),
        }))?;

        let error = manager
            .execute_tool_stream_with_context(
                "schema_tool",
                ToolParameters::new(),
                &ToolContext::default(),
                None,
            )
            .await
            .err()
            .ok_or_else(|| ToolError::InvalidParameter {
                name: "schema_tool".to_string(),
                message: "invalid streaming parameters reached execution".to_string(),
            })?;

        assert!(matches!(
            &error,
            ReactError::Tool(error)
                if matches!(error.as_ref(), ToolError::InvalidParameter { .. })
        ));
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn streaming_custom_validation_prevents_execution() -> echo_core::error::Result<()> {
        let validations = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new();
        manager.try_register(Box::new(CustomValidationTool {
            validations: Arc::clone(&validations),
            calls: Arc::clone(&calls),
        }))?;

        let error = manager
            .execute_tool_stream_with_context(
                "custom_validation",
                ToolParameters::new(),
                &ToolContext::default(),
                None,
            )
            .await
            .err()
            .ok_or_else(|| ToolError::InvalidParameter {
                name: "custom_validation".to_string(),
                message: "custom streaming validation was skipped".to_string(),
            })?;

        assert!(matches!(
            &error,
            ReactError::Tool(error)
                if matches!(error.as_ref(), ToolError::InvalidParameter { .. })
        ));
        assert_eq!(validations.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0);
        Ok(())
    }

    #[test]
    fn invalid_schema_and_duplicate_registration_are_rejected_atomically()
    -> echo_core::error::Result<()> {
        let manager = ToolManager::new();
        assert!(manager.try_register(Box::new(InvalidSchemaTool)).is_err());
        manager.try_register(Box::new(NamedTool { name: "stable" }))?;
        assert!(
            manager
                .try_register(Box::new(NamedTool { name: "stable" }))
                .is_err()
        );
        assert!(
            manager
                .try_register_tools(vec![
                    Box::new(NamedTool { name: "new" }),
                    Box::new(NamedTool { name: "stable" }),
                ])
                .is_err()
        );
        assert!(!manager.list_tools().iter().any(|name| name == "new"));
        assert_eq!(manager.list_tools(), vec!["stable"]);
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_stops_running_and_queued_tools() -> echo_core::error::Result<()> {
        let manager = Arc::new(ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 0,
            retry_on_fail: false,
            max_retries: 0,
            retry_delay_ms: 0,
            max_concurrency: Some(1),
            max_read_concurrency: None,
        }));
        let first_started = Arc::new(tokio::sync::Notify::new());
        manager.try_register(Box::new(PendingTool {
            name: "pending_first",
            started: Arc::clone(&first_started),
        }))?;
        manager.try_register(Box::new(PendingTool {
            name: "pending_second",
            started: Arc::new(tokio::sync::Notify::new()),
        }))?;

        let first_cancel = Arc::new(tokio_util::sync::CancellationToken::new());
        let first_ctx = ToolContext {
            cancel: Some(Arc::clone(&first_cancel)),
            ..ToolContext::default()
        };
        let first_manager = Arc::clone(&manager);
        let first = tokio::spawn(async move {
            first_manager
                .execute_tool_with_context("pending_first", ToolParameters::new(), &first_ctx)
                .await
        });
        first_started.notified().await;

        let queued_cancel = Arc::new(tokio_util::sync::CancellationToken::new());
        let queued_ctx = ToolContext {
            cancel: Some(Arc::clone(&queued_cancel)),
            ..ToolContext::default()
        };
        let queued_manager = Arc::clone(&manager);
        let queued = tokio::spawn(async move {
            queued_manager
                .execute_tool_with_context("pending_second", ToolParameters::new(), &queued_ctx)
                .await
        });
        queued_cancel.cancel();
        let queued_result = queued.await.map_err(|error| {
            ReactError::Other(format!("queued tool task failed to join: {error}"))
        })?;
        assert!(queued_result.is_err());

        first_cancel.cancel();
        let first_result = first.await.map_err(|error| {
            ReactError::Other(format!("running tool task failed to join: {error}"))
        })?;
        assert!(first_result.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn checked_admission_runs_after_permit_and_can_reject_before_effect()
    -> echo_core::error::Result<()> {
        let manager = Arc::new(ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 0,
            retry_on_fail: false,
            max_retries: 0,
            retry_delay_ms: 0,
            max_concurrency: Some(1),
            max_read_concurrency: None,
        }));
        let holder_started = Arc::new(tokio::sync::Notify::new());
        let holder_release = Arc::new(tokio::sync::Notify::new());
        let holder_finished = Arc::new(AtomicBool::new(false));
        manager.try_register(Box::new(PermitHoldingTool {
            started: Arc::clone(&holder_started),
            release: Arc::clone(&holder_release),
            finished: Arc::clone(&holder_finished),
        }))?;
        let target_calls = Arc::new(AtomicUsize::new(0));
        manager.try_register(Box::new(AdmissionCountingTool {
            calls: Arc::clone(&target_calls),
        }))?;

        let holder_manager = Arc::clone(&manager);
        let holder = tokio::spawn(async move {
            holder_manager
                .execute_tool_with_context_draining_started(
                    "permit_holder",
                    ToolParameters::new(),
                    &ToolContext::default(),
                )
                .await
        });
        holder_started.notified().await;

        let admission_manager = Arc::clone(&manager);
        let admission_finished = Arc::clone(&holder_finished);
        let admission_tool = admission_manager
            .get_tool("admission_target")
            .ok_or_else(|| ToolError::NotFound("admission_target".into()))?;
        let target = tokio::spawn(async move {
            let admission = move |_tool: &dyn Tool| -> Result<()> {
                if !admission_finished.load(AtomicOrdering::SeqCst) {
                    return Err(ToolError::ExecutionFailed {
                        tool: "admission_target".to_string(),
                        message: "admission ran before the permit holder settled".to_string(),
                    }
                    .into());
                }
                Err(ToolError::ExecutionFailed {
                    tool: "admission_target".to_string(),
                    message: "admission revoked before effect".to_string(),
                }
                .into())
            };
            admission_manager
                .execute_tool_with_context_draining_started_checked(
                    "admission_target",
                    ToolParameters::new(),
                    &ToolContext::default(),
                    &admission_tool,
                    &admission,
                )
                .await
        });

        tokio::task::yield_now().await;
        holder_release.notify_one();
        holder.await.map_err(|error| ToolError::ExecutionFailed {
            tool: "permit_holder".to_string(),
            message: format!("permit holder task failed: {error}"),
        })??;
        assert!(
            target
                .await
                .map_err(|error| ToolError::ExecutionFailed {
                    tool: "admission_target".to_string(),
                    message: format!("admission target task failed: {error}"),
                })?
                .is_err()
        );
        assert_eq!(target_calls.load(AtomicOrdering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn draining_started_tool_reaches_terminal_safe_point() -> echo_core::error::Result<()> {
        let manager = Arc::new(ToolManager::new());
        let started = Arc::new(tokio::sync::Notify::new());
        let finished = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        manager.try_register(Box::new(CompletingAfterCancellationTool {
            started: Arc::clone(&started),
            finished: Arc::clone(&finished),
            calls: Arc::clone(&calls),
        }))?;

        let cancel = Arc::new(tokio_util::sync::CancellationToken::new());
        let ctx = ToolContext {
            cancel: Some(Arc::clone(&cancel)),
            ..ToolContext::default()
        };
        let execution_manager = Arc::clone(&manager);
        let execution = tokio::spawn(async move {
            execution_manager
                .execute_tool_with_context_draining_started(
                    "completing_after_cancellation",
                    ToolParameters::new(),
                    &ctx,
                )
                .await
        });

        started.notified().await;
        cancel.cancel();
        let result = execution.await.map_err(|error| {
            ReactError::Other(format!("draining tool task failed to join: {error}"))
        })??;
        assert!(result.success);
        assert!(finished.load(AtomicOrdering::SeqCst));
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);

        let cancelled_before_start = Arc::new(tokio_util::sync::CancellationToken::new());
        cancelled_before_start.cancel();
        let cancelled_ctx = ToolContext {
            cancel: Some(cancelled_before_start),
            ..ToolContext::default()
        };
        assert!(
            manager
                .execute_tool_with_context_draining_started(
                    "completing_after_cancellation",
                    ToolParameters::new(),
                    &cancelled_ctx,
                )
                .await
                .is_err()
        );
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_stops_retry_delay_and_stream_wait() -> echo_core::error::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = Arc::new(ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 0,
            retry_on_fail: true,
            max_retries: 2,
            retry_delay_ms: 30_000,
            max_concurrency: None,
            max_read_concurrency: None,
        }));
        manager.try_register(Box::new(RetryOnceTool {
            calls: Arc::clone(&calls),
        }))?;
        manager.try_register(Box::new(DelayedStreamingTool))?;

        let retry_cancel = Arc::new(tokio_util::sync::CancellationToken::new());
        let retry_ctx = ToolContext {
            cancel: Some(Arc::clone(&retry_cancel)),
            ..ToolContext::default()
        };
        let retry_manager = Arc::clone(&manager);
        let retry = tokio::spawn(async move {
            retry_manager
                .execute_tool_with_context("retry_once", ToolParameters::new(), &retry_ctx)
                .await
        });
        while calls.load(AtomicOrdering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        retry_cancel.cancel();
        assert!(
            retry
                .await
                .map_err(|error| ReactError::Other(format!("retry task failed: {error}")))?
                .is_err()
        );
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);

        let stream_cancel = Arc::new(tokio_util::sync::CancellationToken::new());
        let stream_ctx = ToolContext {
            cancel: Some(Arc::clone(&stream_cancel)),
            ..ToolContext::default()
        };
        let stream_manager = Arc::clone(&manager);
        let stream = tokio::spawn(async move {
            stream_manager
                .execute_tool_stream_with_context(
                    "delayed_stream",
                    ToolParameters::new(),
                    &stream_ctx,
                    None,
                )
                .await
        });
        tokio::task::yield_now().await;
        stream_cancel.cancel();
        assert!(
            stream
                .await
                .map_err(|error| ReactError::Other(format!("stream task failed: {error}")))?
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn streaming_output_prevents_automatic_retry() -> echo_core::error::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 0,
            retry_on_fail: true,
            max_retries: 2,
            retry_delay_ms: 0,
            max_concurrency: None,
            max_read_concurrency: None,
        });
        manager.register(Box::new(OutputThenTransientFailureTool {
            calls: Arc::clone(&calls),
        }));
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(4);

        let result = manager
            .execute_tool_stream_with_context(
                "output_then_fail",
                ToolParameters::new(),
                &ToolContext::default(),
                Some(event_tx),
            )
            .await?;
        let event = event_rx.recv().await;

        assert!(matches!(event, Some(ToolStreamEvent::Output { .. })));
        assert!(!result.success);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn test_tool_lists_are_deterministically_sorted() {
        let tm = ToolManager::new();
        tm.register(Box::new(NamedTool { name: "zeta" }));
        tm.register(Box::new(NamedTool { name: "alpha" }));
        tm.register(Box::new(NamedTool { name: "middle" }));

        assert_eq!(tm.list_tools(), vec!["alpha", "middle", "zeta"]);

        let definition_names: Vec<String> = tm
            .get_tool_definitions()
            .into_iter()
            .map(|definition| definition.function.name)
            .collect();
        assert_eq!(definition_names, vec!["alpha", "middle", "zeta"]);

        let openai_names: Vec<String> = tm
            .get_openai_tools()
            .into_iter()
            .map(|definition| definition.function.name)
            .collect();
        assert_eq!(openai_names, vec!["alpha", "middle", "zeta"]);

        let stats = tm.schema_stats().unwrap_or(ToolSchemaStats {
            tool_count: 0,
            schema_bytes: 0,
            estimated_tokens: 0,
        });
        assert_eq!(stats.tool_count, 3);
        assert!(stats.schema_bytes > 0);
        assert!(stats.estimated_tokens > 0);

        let mut reversed = tm.get_openai_tools();
        reversed.reverse();
        assert_eq!(ToolManager::schema_stats_for(&reversed).ok(), Some(stats));
    }

    #[test]
    fn tool_definitions_respect_model_input_modalities() {
        let manager = ToolManager::new();
        manager.register(Box::new(NamedTool { name: "text_input" }));
        manager.register(Box::new(ImageInputTool));

        let text_only = manager
            .get_tool_definitions_for_modalities(&[echo_core::llm::ModelInputModality::Text]);
        assert_eq!(
            text_only
                .iter()
                .map(|definition| definition.function.name.as_str())
                .collect::<Vec<_>>(),
            vec!["text_input"]
        );

        let multimodal = manager.get_tool_definitions_for_modalities(&[
            echo_core::llm::ModelInputModality::Text,
            echo_core::llm::ModelInputModality::Image,
        ]);
        assert_eq!(multimodal.len(), 2);
    }

    #[tokio::test]
    async fn tool_search_activates_only_eligible_matches() -> echo_core::error::Result<()> {
        let manager = Arc::new(ToolManager::new());
        manager.register(Box::new(NamedTool { name: "git_status" }));
        manager.register(Box::new(NamedTool { name: "git_commit" }));
        manager.register(Box::new(ToolSearchTool::new(Arc::downgrade(&manager))));
        let visibility = Arc::new(echo_core::tools::ToolVisibilityState::new(
            ["git_status".to_string(), "tool_search".to_string()]
                .into_iter()
                .collect(),
            ["tool_search".to_string()].into_iter().collect(),
        ));
        let context = ToolContext {
            tool_visibility: Some(Arc::clone(&visibility)),
            ..ToolContext::default()
        };

        let result = manager
            .execute_tool_with_context(
                "tool_search",
                ToolParameters::from([(
                    "query".to_string(),
                    serde_json::Value::String("git".to_string()),
                )]),
                &context,
            )
            .await?;

        assert!(result.success);
        assert!(visibility.is_visible("git_status"));
        assert!(!visibility.is_visible("git_commit"));
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_tool_passes_default_ctx() {
        // The legacy execute_tool must still work: it routes through the same
        // inner path with a default (all-None) ctx.
        let tm = ToolManager::new();
        let captured = Arc::new(Mutex::new(None));
        tm.register(Box::new(CtxCapturingTool {
            captured: captured.clone(),
        }));

        tm.execute_tool("capture", ToolParameters::new())
            .await
            .unwrap();

        let got = captured.lock().unwrap().clone().expect("ctx not captured");
        assert!(got.working_dir.is_none());
        assert!(got.conversation_id.is_none());
        assert!(got.run_id.is_none());
    }

    /// P0 regression (review P0): two "agents" sharing the SAME ToolManager
    /// must NOT cross-contaminate each other's working_dir. The ToolManager
    /// holds no cwd state — each call supplies its own ctx, so concurrent or
    /// interleaved calls with different ctxs stay isolated.
    ///
    /// This simulates the AgentPool pattern where pooled agents share one
    /// ToolManager via Arc. If ToolManager ever started caching working_dir,
    /// this test would catch it.
    #[tokio::test]
    async fn test_shared_tool_manager_does_not_cross_contaminate_cwd() {
        use std::path::Path;

        // One shared ToolManager (mirrors AgentPool's shared Arc<ToolManager>).
        let tm = ToolManager::new();
        // Single capture slot is overwritten each call — so we run the two
        // "sessions" strictly sequentially and assert after each, which is
        // enough to prove the ctx comes from the caller, not ToolManager state.
        let captured = Arc::new(Mutex::new(None));
        tm.register(Box::new(CtxCapturingTool {
            captured: captured.clone(),
        }));

        // "Session A" binds worktree /wt/a.
        let ctx_a = ToolContext {
            working_dir: Some(PathBuf::from("/wt/a")),
            conversation_id: Some("conv-a".into()),
            run_id: Some("run-a".into()),
            ..Default::default()
        };
        tm.execute_tool_with_context("capture", ToolParameters::new(), &ctx_a)
            .await
            .unwrap();
        let got_a = captured
            .lock()
            .unwrap()
            .clone()
            .expect("A: ctx not captured");
        assert_eq!(got_a.working_dir.as_deref(), Some(Path::new("/wt/a")));
        assert_eq!(got_a.conversation_id.as_deref(), Some("conv-a"));

        // "Session B" binds worktree /wt/b on the SAME ToolManager.
        let ctx_b = ToolContext {
            working_dir: Some(PathBuf::from("/wt/b")),
            conversation_id: Some("conv-b".into()),
            run_id: Some("run-b".into()),
            ..Default::default()
        };
        tm.execute_tool_with_context("capture", ToolParameters::new(), &ctx_b)
            .await
            .unwrap();
        let got_b = captured
            .lock()
            .unwrap()
            .clone()
            .expect("B: ctx not captured");
        assert_eq!(got_b.working_dir.as_deref(), Some(Path::new("/wt/b")));
        assert_eq!(got_b.conversation_id.as_deref(), Some("conv-b"));

        // Session A re-runs and must still get /wt/a, proving B's call did not
        // mutate any shared ToolManager state.
        tm.execute_tool_with_context("capture", ToolParameters::new(), &ctx_a)
            .await
            .unwrap();
        let got_a2 = captured
            .lock()
            .unwrap()
            .clone()
            .expect("A2: ctx not captured");
        assert_eq!(
            got_a2.working_dir.as_deref(),
            Some(Path::new("/wt/a")),
            "session A must still see /wt/a after session B used the same ToolManager"
        );
    }
    // 插入echo_execution原execute_with_context_tests；只观察当前Manager，无全局hook。
    struct PublicationReadTool {
        path: PathBuf,
        calls: Arc<AtomicUsize>,
    }

    impl Tool for PublicationReadTool {
        fn name(&self) -> &str {
            "publication_read"
        }
        fn description(&self) -> &str {
            "read bytes from the selected source"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object"})
        }
        fn risk_level(&self) -> ToolRiskLevel {
            ToolRiskLevel::ReadOnly
        }
        fn execute<'a>(
            &'a self,
            _: ToolParameters,
        ) -> futures::future::BoxFuture<'a, Result<ToolResult>> {
            Box::pin(async move {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                let bytes = std::fs::read_to_string(&self.path)?;
                Ok(
                    ToolResult::success(bytes).with_effect(
                        echo_core::tools::ToolEffect::FileRead {
                            path: "same-source-path/x".into(),
                        },
                    ),
                )
            })
        }
    }

    struct PublicationTestFiles(PathBuf);
    impl Drop for PublicationTestFiles {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn publication_test_error(error: impl std::fmt::Display) -> ReactError {
        ToolError::ExecutionFailed {
            tool: "publication_read".into(),
            message: error.to_string(),
        }
        .into()
    }

    async fn cache_publication_keeps_result_source(streaming: bool) -> Result<()> {
        let fixture_root = std::env::var_os("EKO_CONSUMER_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".echo-semantic/local/fixtures")
            });
        let files = PublicationTestFiles(fixture_root.join(uuid::Uuid::new_v4().to_string()));
        std::fs::create_dir_all(&files.0)?;
        let a_path = files.0.join("A");
        let b_path = files.0.join("B");
        std::fs::write(&a_path, b"actual-A")?;
        std::fs::write(&b_path, b"actual-B")?;
        let a_calls = Arc::new(AtomicUsize::new(0));
        let b_calls = Arc::new(AtomicUsize::new(0));
        let mut manager = ToolManager::new();
        manager.try_register(Box::new(PublicationReadTool {
            path: a_path.clone(),
            calls: a_calls.clone(),
        }))?;
        let seeded = manager
            .execute_tool_with_context(
                "publication_read",
                ToolParameters::new(),
                &ToolContext::default(),
            )
            .await?;
        assert_eq!(seeded.output, "actual-A");
        assert_eq!(a_calls.load(AtomicOrdering::SeqCst), 1);

        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let observer_timed_out = Arc::new(AtomicBool::new(false));
        let timeout_observed = observer_timed_out.clone();
        manager.registration_observer = Some(Arc::new(move |event| {
            let _ = event_tx.send(event);
            if matches!(event, RegistrationObservation::Published) {
                // 即使fixture失败也释放mutation；不把超时当正常调度，不遗留producer。
                if release_rx
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .is_err()
                {
                    timeout_observed.store(true, AtomicOrdering::SeqCst);
                }
            }
        }));
        let manager = Arc::new(manager);
        let replacing = manager.clone();
        let replacement_calls = b_calls.clone();
        let replacement = std::thread::spawn(move || {
            replacing.replace(Box::new(PublicationReadTool {
                path: b_path,
                calls: replacement_calls,
            }))
        });
        let published = event_rx.recv_timeout(std::time::Duration::from_secs(2));
        // 公共owned lookup可在publication窗口看到B；checked调用必须自行获得一致代次。
        let expected = manager
            .get_tool("publication_read")
            .ok_or_else(|| ToolError::NotFound("publication_read".into()))?;
        let reading = manager.clone();
        let checked_tool = expected.clone();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(ReactError::from)
                .and_then(|runtime| {
                    runtime.block_on(async {
                        let admission = |_: &dyn Tool| Ok(());
                        if streaming {
                            reading
                                .execute_tool_stream_with_context_draining_started_checked(
                                    "publication_read",
                                    ToolParameters::new(),
                                    &ToolContext::default(),
                                    None,
                                    &checked_tool,
                                    &admission,
                                )
                                .await
                        } else {
                            reading
                                .execute_tool_with_context_draining_started_checked(
                                    "publication_read",
                                    ToolParameters::new(),
                                    &ToolContext::default(),
                                    &checked_tool,
                                    &admission,
                                )
                                .await
                        }
                    })
                });
            let _ = result_tx.send(result);
        });
        let selection = event_rx.recv_timeout(std::time::Duration::from_secs(2));
        // before在旧epoch选中B后可立即取得旧A缓存；after在原注册锁处观察争用。
        // 两者仅决定何时释放barrier；最终断言始终核真实内容、effects和物理读取。
        let result_before_release = if matches!(
            selection,
            Ok(RegistrationObservation::Selection { contended: false })
        ) {
            Some(result_rx.recv_timeout(std::time::Duration::from_secs(2)))
        } else {
            None
        };
        let release_sent = release_tx.send(());
        let result = match result_before_release {
            Some(result) => result,
            None => result_rx.recv_timeout(std::time::Duration::from_secs(2)),
        };
        let reader_join = reader.join();
        let replacement_join = replacement.join();
        assert!(matches!(published, Ok(RegistrationObservation::Published)));
        assert!(matches!(
            selection,
            Ok(RegistrationObservation::Selection { .. })
        ));
        assert!(release_sent.is_ok() && reader_join.is_ok() && replacement_join.is_ok());
        assert!(
            !observer_timed_out.load(AtomicOrdering::SeqCst),
            "fixture publication barrier timed out"
        );
        let result = result.map_err(publication_test_error)??;
        assert_eq!(
            result.output, "actual-B",
            "published B returned old A cache under its own source"
        );
        assert_eq!(
            b_calls.load(AtomicOrdering::SeqCst),
            1,
            "B must physically read its source"
        );
        assert_eq!(a_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(
            result.effects,
            vec![echo_core::tools::ToolEffect::FileRead {
                path: "same-source-path/x".into()
            }]
        );
        let cached_b = manager
            .execute_tool_with_context(
                "publication_read",
                ToolParameters::new(),
                &ToolContext::default(),
            )
            .await?;
        assert_eq!(cached_b.output, "actual-B");
        assert_eq!(cached_b.effects, result.effects);
        assert_eq!(
            b_calls.load(AtomicOrdering::SeqCst),
            1,
            "new B generation must retain its own valid cache"
        );
        assert_eq!(std::fs::read(a_path)?, b"actual-A");
        Ok(())
    }

    #[tokio::test]
    async fn cache_publication_source_is_bound_nonstream() -> Result<()> {
        cache_publication_keeps_result_source(false).await
    }

    #[tokio::test]
    async fn cache_publication_source_is_bound_stream() -> Result<()> {
        cache_publication_keeps_result_source(true).await
    }
}

#[cfg(test)]
mod remote_failure_retry_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    struct RemoteRetryTool {
        as_result: bool,
        hint: u64,
        calls: Arc<AtomicUsize>,
    }

    impl Tool for RemoteRetryTool {
        fn name(&self) -> &str {
            "remote_retry_fixture"
        }
        fn description(&self) -> &str {
            "one typed remote failure then success"
        }
        fn parameters(&self) -> Value {
            json!({"type":"object"})
        }
        fn risk_level(&self) -> ToolRiskLevel {
            ToolRiskLevel::ReadOnly
        }
        fn capabilities(&self) -> ToolCapabilities {
            ToolCapabilities::read_only(Vec::new())
        }
        fn execute(
            &self,
            _parameters: ToolParameters,
        ) -> futures::future::BoxFuture<'_, Result<ToolResult>> {
            Box::pin(async move {
                if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
                    return Ok(ToolResult::success("done"));
                }
                let failure = ToolFailure::new(echo_core::tools::ToolFailureCategory::Transient)
                    .with_retry_after(self.hint);
                if self.as_result {
                    Ok(ToolResult::error("remote failure").with_failure(failure))
                } else {
                    Err(ToolError::RemoteFailure {
                        tool: self.name().to_string(),
                        message: "remote failure".to_string(),
                        http_status: Some(429),
                        failure: Box::new(failure),
                    }
                    .into())
                }
            })
        }
    }

    fn manager(as_result: bool, hint: u64) -> (ToolManager, Arc<AtomicUsize>) {
        let manager = ToolManager::new_with_config(ToolExecutionConfig {
            timeout_ms: 0,
            retry_on_fail: true,
            max_retries: 1,
            retry_delay_ms: 0,
            max_concurrency: None,
            max_read_concurrency: None,
        });
        let calls = Arc::new(AtomicUsize::new(0));
        manager.register(Box::new(RemoteRetryTool {
            as_result,
            hint,
            calls: Arc::clone(&calls),
        }));
        (manager, calls)
    }

    #[tokio::test]
    async fn typed_results_and_errors_both_retain_retry_lower_bound() -> Result<()> {
        for as_result in [false, true] {
            for streaming in [false, true] {
                let (manager, calls) = manager(as_result, 30);
                let start = Instant::now();
                let result = if streaming {
                    manager
                        .execute_tool_stream_with_context(
                            "remote_retry_fixture",
                            ToolParameters::new(),
                            &ToolContext::default(),
                            None,
                        )
                        .await?
                } else {
                    manager
                        .execute_tool("remote_retry_fixture", ToolParameters::new())
                        .await?
                };
                assert!(result.success);
                assert_eq!(calls.load(Ordering::SeqCst), 2);
                assert!(start.elapsed() >= Duration::from_millis(30));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn retry_hint_above_existing_cap_returns_without_early_replay() -> Result<()> {
        for as_result in [false, true] {
            for streaming in [false, true] {
                let (manager, calls) = manager(as_result, 30_001);
                let execution = async {
                    if streaming {
                        manager
                            .execute_tool_stream_with_context(
                                "remote_retry_fixture",
                                ToolParameters::new(),
                                &ToolContext::default(),
                                None,
                            )
                            .await
                    } else {
                        manager
                            .execute_tool("remote_retry_fixture", ToolParameters::new())
                            .await
                    }
                };
                let outcome = tokio::time::timeout(Duration::from_millis(100), execution)
                    .await
                    .map_err(|_| {
                        ReactError::Other(
                            "manager attempted an unfulfillable bounded retry".to_string(),
                        )
                    })?;
                let failure = match outcome {
                    Ok(result) => result
                        .failure
                        .ok_or_else(|| ReactError::Other("failure lost".to_string()))?,
                    Err(error) => ToolFailure::from_error(&error, false),
                };
                assert_eq!(failure.retry_after_ms, Some(30_001));
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn remote_retry_wait_can_be_cancelled_without_another_attempt() -> Result<()> {
        let (manager, calls) = manager(false, 1_000);
        let cancellation = Arc::new(echo_core::agent::CancellationToken::new());
        let context = ToolContext {
            cancel: Some(Arc::clone(&cancellation)),
            ..ToolContext::default()
        };
        let execution = tokio::spawn(async move {
            manager
                .execute_tool_with_context("remote_retry_fixture", ToolParameters::new(), &context)
                .await
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| ReactError::Other("first remote attempt did not start".to_string()))?;
        cancellation.cancel();
        let outcome = execution
            .await
            .map_err(|error| ReactError::Other(error.to_string()))?;
        assert!(
            matches!(outcome, Err(ReactError::Agent(ref error)) if matches!(error.as_ref(), AgentError::Cancelled(_)))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        Ok(())
    }
}

#[cfg(test)]
mod execution_view_tests {
    use super::*;
    #[test]
    fn execution_view_reuses_physical_quota_and_cache_invalidation_owner() {
        let original = ToolManager::new_with_config(ToolExecutionConfig {
            max_concurrency: Some(1),
            max_read_concurrency: Some(2),
            ..Default::default()
        });
        let view = original.fork_execution_view();
        assert!(
            original
                .semaphore
                .as_ref()
                .zip(view.semaphore.as_ref())
                .is_some_and(|(original, view)| Arc::ptr_eq(original, view))
        );
        assert!(
            original
                .read_semaphore
                .as_ref()
                .zip(view.read_semaphore.as_ref())
                .is_some_and(|(original, view)| Arc::ptr_eq(original, view))
        );
        assert!(Arc::ptr_eq(
            &original.started_resources,
            &view.started_resources
        ));
        assert!(Arc::ptr_eq(&original.result_cache, &view.result_cache));
        original.result_cache_epoch.fetch_add(1, Ordering::SeqCst);
        assert_eq!(view.result_cache_epoch.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod invocation_scope_tests {
    use super::*;
    use echo_core::tools::{DelegationScope, ExternalRunContext};
    use futures::future::BoxFuture;
    tokio::task_local! { static ACTUAL_TOOL_SCOPE: (); }
    struct Scope;
    impl DelegationScope for Scope {
        fn admit<'a>(
            &'a self,
            _: &'a Value,
            _: &'a ExternalRunContext,
        ) -> BoxFuture<'a, Result<Arc<dyn DelegationScope>>> {
            Box::pin(async { Ok(Arc::new(Self) as Arc<dyn DelegationScope>) })
        }
        fn scope_execution<'a>(
            &'a self,
            _: &'a ExternalRunContext,
            future: BoxFuture<'a, Result<()>>,
        ) -> BoxFuture<'a, Result<()>> {
            Box::pin(async { ACTUAL_TOOL_SCOPE.scope((), future).await })
        }
    }
    struct ScopedTool;
    impl Tool for ScopedTool {
        fn name(&self) -> &str {
            "scoped_creation_probe"
        }
        fn description(&self) -> &str {
            "checks scope at the original eager Tool method boundary"
        }
        fn parameters(&self) -> Value {
            json!({"type":"object","properties":{}})
        }
        fn execute(&self, _: ToolParameters) -> BoxFuture<'_, Result<ToolResult>> {
            Box::pin(async { Err(ReactError::Other("invocation context required".into())) })
        }
        fn execute_with_context<'a>(
            &'a self,
            _: ToolParameters,
            _: &'a ToolContext,
        ) -> BoxFuture<'a, Result<ToolResult>> {
            let created_in_scope = ACTUAL_TOOL_SCOPE.try_with(|_| ()).is_ok();
            Box::pin(async move {
                if !created_in_scope || ACTUAL_TOOL_SCOPE.try_with(|_| ()).is_err() {
                    return Err(ReactError::Other(
                        "tool future was created or polled outside its original invocation scope"
                            .into(),
                    ));
                }
                Ok(ToolResult::success("original scope"))
            })
        }
    }
    #[tokio::test]
    async fn owned_tool_entry_reinstalls_invocation_scope_before_eager_creation_for_both_paths()
    -> Result<()> {
        for streaming in [false, true] {
            let manager = Arc::new(ToolManager::new());
            manager.register(Box::new(ScopedTool));
            let result = tokio::spawn(async move {
                assert!(ACTUAL_TOOL_SCOPE.try_with(|_| ()).is_err());
                let ctx = ToolContext {
                    delegation_scope: Some(Arc::new(Scope)),
                    ..Default::default()
                };
                if streaming {
                    manager
                        .execute_tool_stream_with_context_draining_started(
                            "scoped_creation_probe",
                            ToolParameters::new(),
                            &ctx,
                            None,
                        )
                        .await
                } else {
                    manager
                        .execute_tool_with_context_draining_started(
                            "scoped_creation_probe",
                            ToolParameters::new(),
                            &ctx,
                        )
                        .await
                }
            })
            .await
            .map_err(|error| ReactError::Other(error.to_string()))??;
            assert!(result.success, "{}", result.output);
            assert_eq!(result.output, "original scope");
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tool_before_effect_tests.rs"]
mod tool_before_effect_tests;
