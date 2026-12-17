//! Cron task definition and persistence.

use chrono::{DateTime, FixedOffset, Local, Utc};
use cron::Schedule;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use tokio::sync::Mutex;
use tracing::debug;

// ── CronTask ───────────────────────────────────────────────────────

const DEFAULT_TIMEZONE: &str = "local";
const MIN_FIXED_OFFSET_SECONDS: i32 = -12 * 3600;
const MAX_FIXED_OFFSET_SECONDS: i32 = 14 * 3600;

fn default_timezone() -> String {
    DEFAULT_TIMEZONE.to_string()
}

/// A scheduled task that fires according to a cron expression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronTask {
    /// Unique identifier.
    pub id: String,
    /// Store-owned immutable identity for this definition generation.
    ///
    /// `CronTaskStore::add` always replaces this value so removing and adding
    /// an exact task clone cannot resurrect callbacks from the prior
    /// definition. Legacy records without this field use `created_at` until
    /// they are re-added. New unpersisted tasks leave this empty until
    /// `CronTaskStore::add` assigns the canonical value.
    #[serde(default)]
    pub definition_id: String,
    /// Human-readable name.
    pub name: String,
    /// 5-field cron expression: `min hour dom month dow`.
    ///
    /// The weekday field uses standard cron semantics: `0` and `7` are Sunday,
    /// `1` is Monday through `6` Saturday. Lists, ranges, steps and English
    /// names are normalized into the `cron` crate's numbering (`1 = Sunday`
    /// through `7 = Saturday`) before validation or `next_run` evaluation. A
    /// 6-field (`sec min hour dom month dow`) or 7-field (`... year`) cron-crate
    /// expression is normalized through the same weekday rules.
    pub cron_expr: String,
    /// Timezone in which `cron_expr` is evaluated.
    ///
    /// Accepted syntax: `"local"` (the default, local system timezone with DST
    /// handled by `chrono::Local`), `"UTC"`/`"Z"` case-insensitively, or a fixed
    /// offset `±HH:MM` (`HH` 00–14, `MM` 00–59) optionally prefixed with
    /// `UTC` (`UTC±HH:MM`). Offsets must stay within `-12:00..=+14:00`.
    /// IANA timezone names such as `Asia/Shanghai` are rejected.
    #[serde(default = "default_timezone")]
    pub timezone: String,
    /// The prompt or command to execute when fired.
    pub prompt: String,
    /// Host-owned metadata stored verbatim by the framework.
    ///
    /// The framework never interprets this value; hosts use it for policy such
    /// as workspace or notification targets. Legacy records omit it (`None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    /// Whether the task is active.
    pub status: CronTaskStatus,
    /// Durable revision incremented by every status control operation.
    ///
    /// Scheduled occurrences capture this token so disable followed by enable
    /// cannot admit work selected before either control committed.
    #[serde(default)]
    pub control_revision: u64,
    /// ISO 8601 timestamp of the last execution.
    pub last_run_at: Option<String>,
    /// Truncated result from the last execution (first 500 chars).
    pub last_result: Option<String>,
    /// ISO 8601 timestamp of creation.
    pub created_at: String,
}

/// Whether a cron task is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CronTaskStatus {
    /// Task fires on schedule.
    Enabled,
    /// Task is paused.
    Disabled,
}

/// Editable definition fields. Status and execution summaries have separate owners.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronTaskEdit {
    pub name: String,
    pub cron_expr: String,
    pub prompt: String,
    /// New timezone; `None` keeps the current task timezone.
    #[serde(default)]
    pub timezone: Option<String>,
    /// New host metadata; `None` keeps the current metadata.
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
}

/// An edit never permits a blind retry after an ambiguous backend outcome.
#[derive(Debug)]
#[non_exhaustive]
pub enum SchedulerEditError {
    InvalidCron,
    InvalidTimezone,
    NotFound,
    DefinitionConflict,
    RevisionExhausted,
    Closed,
    AuthorityUnavailable(echo_core::error::ReactError),
    NotCommitted(echo_core::error::ReactError),
    CommitOutcomeUnknown(echo_core::error::ReactError),
}

impl std::fmt::Display for SchedulerEditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidCron => f.write_str("invalid cron expression"),
            Self::InvalidTimezone => f.write_str("invalid timezone"),
            Self::NotFound => f.write_str("cron task not found"),
            Self::DefinitionConflict => f.write_str("cron task definition changed"),
            Self::RevisionExhausted => f.write_str("cron task control revision exhausted"),
            Self::Closed => f.write_str("scheduler is closed"),
            Self::AuthorityUnavailable(error) => write!(f, "cron authority unavailable: {error}"),
            Self::NotCommitted(error) => write!(f, "cron edit was not committed: {error}"),
            Self::CommitOutcomeUnknown(error) => write!(
                f,
                "cron edit outcome unknown; do not retry blindly: {error}"
            ),
        }
    }
}

impl std::error::Error for SchedulerEditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AuthorityUnavailable(error)
            | Self::NotCommitted(error)
            | Self::CommitOutcomeUnknown(error) => Some(error),
            _ => None,
        }
    }
}

pub(super) enum LastRunUpdate {
    Applied(Box<CronTask>),
    Superseded,
}

impl CronTask {
    /// Create a new enabled cron task.
    pub fn new(name: &str, cron_expr: &str, prompt: &str) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            definition_id: String::new(),
            name: name.to_string(),
            cron_expr: cron_expr.to_string(),
            timezone: default_timezone(),
            prompt: prompt.to_string(),
            metadata: None,
            status: CronTaskStatus::Enabled,
            control_revision: 0,
            last_run_at: None,
            last_result: None,
            created_at: echo_core::utils::time::now_local().to_rfc3339(),
        }
    }

    /// Calculate the next fire time after now in the task's timezone.
    ///
    /// Returns `None` if the cron expression or timezone is invalid or has no
    /// future occurrences.
    pub fn next_run(&self) -> Option<DateTime<Utc>> {
        self.next_run_after(&Utc::now())
    }

    /// Calculate the first fire time strictly after a caller-supplied boundary.
    ///
    /// The cron expression is evaluated in the task's timezone; the returned
    /// instant is always UTC.
    pub fn next_run_after(&self, after: &DateTime<Utc>) -> Option<DateTime<Utc>> {
        let expression = normalize_cron_expression(&self.cron_expr)?;
        let schedule = Schedule::from_str(&expression).ok()?;
        parse_timezone(&self.timezone)?.next_after(&schedule, after)
    }

    /// Validate the cron expression, including standard weekday semantics.
    pub fn validate_cron(&self) -> bool {
        normalize_cron_expression(&self.cron_expr)
            .is_some_and(|expression| Schedule::from_str(&expression).is_ok())
    }

    /// Validate the task timezone.
    ///
    /// Accepted syntax: `"local"`, `"UTC"`/`"Z"` (case-insensitive), or a fixed
    /// offset `±HH:MM` (optionally `UTC±HH:MM`) within `-12:00..=+14:00`.
    /// IANA names are rejected.
    pub fn validate_timezone(&self) -> bool {
        parse_timezone(&self.timezone).is_some()
    }

    pub(crate) fn same_definition(&self, other: &Self) -> bool {
        if self.id != other.id {
            return false;
        }
        if self.definition_id.is_empty() || other.definition_id.is_empty() {
            return self.definition_id.is_empty()
                && other.definition_id.is_empty()
                && self.created_at == other.created_at;
        }
        self.definition_id == other.definition_id
    }
}

/// Parsed task timezone used for cron evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskTimezone {
    Local,
    Utc,
    Fixed(FixedOffset),
}

impl TaskTimezone {
    fn next_after(&self, schedule: &Schedule, after: &DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Self::Local => {
                let local_after = after.with_timezone(&Local);
                schedule
                    .after(&local_after)
                    .next()
                    .map(|next| next.with_timezone(&Utc))
            }
            Self::Utc => schedule.after(after).next(),
            Self::Fixed(offset) => {
                let offset_after = after.with_timezone(offset);
                schedule
                    .after(&offset_after)
                    .next()
                    .map(|next| next.with_timezone(&Utc))
            }
        }
    }
}

fn parse_timezone(value: &str) -> Option<TaskTimezone> {
    if value == DEFAULT_TIMEZONE {
        return Some(TaskTimezone::Local);
    }
    if value.eq_ignore_ascii_case("utc") || value.eq_ignore_ascii_case("z") {
        return Some(TaskTimezone::Utc);
    }
    parse_fixed_offset_value(value).map(TaskTimezone::Fixed)
}

fn parse_fixed_offset_value(value: &str) -> Option<FixedOffset> {
    let candidate = value
        .get(..3)
        .filter(|prefix| prefix.eq_ignore_ascii_case("utc"))
        .and_then(|_| value.get(3..))
        .unwrap_or(value);
    parse_fixed_offset(candidate)
}

fn parse_fixed_offset(value: &str) -> Option<FixedOffset> {
    let sign = match value.as_bytes().first() {
        Some(b'+') => 1,
        Some(b'-') => -1,
        _ => return None,
    };
    let rest = value.get(1..)?;
    let (hours_text, minutes_text) = rest.split_once(':')?;
    if hours_text.len() != 2 || minutes_text.len() != 2 {
        return None;
    }
    if !hours_text.bytes().all(|byte| byte.is_ascii_digit())
        || !minutes_text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let hours = hours_text.parse::<i32>().ok()?;
    let minutes = minutes_text.parse::<i32>().ok()?;
    if minutes > 59 {
        return None;
    }
    let seconds = sign
        * (hours
            .checked_mul(3600)?
            .checked_add(minutes.checked_mul(60)?)?);
    if !(MIN_FIXED_OFFSET_SECONDS..=MAX_FIXED_OFFSET_SECONDS).contains(&seconds) {
        return None;
    }
    FixedOffset::east_opt(seconds)
}

/// Normalize a cron expression into the 7-field form expected by the `cron`
/// crate, rewriting the weekday field from standard cron numbering
/// (`0`/`7` = Sunday, `1` = Monday ... `6` = Saturday) to the crate's
/// `1 = Sunday ... 7 = Saturday` ordinal set.
fn normalize_cron_expression(expression: &str) -> Option<String> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    match fields.as_slice() {
        [minute, hour, day_of_month, month, day_of_week] => {
            let day_of_week = normalize_day_of_week(day_of_week)?;
            Some(format!(
                "0 {minute} {hour} {day_of_month} {month} {day_of_week} *"
            ))
        }
        [second, minute, hour, day_of_month, month, day_of_week] => {
            let day_of_week = normalize_day_of_week(day_of_week)?;
            Some(format!(
                "{second} {minute} {hour} {day_of_month} {month} {day_of_week} *"
            ))
        }
        [second, minute, hour, day_of_month, month, day_of_week, year] => {
            let day_of_week = normalize_day_of_week(day_of_week)?;
            Some(format!(
                "{second} {minute} {hour} {day_of_month} {month} {day_of_week} {year}"
            ))
        }
        _ => None,
    }
}

/// Expand the weekday field into a canonical sorted cron ordinal set.
///
/// `*`, `?`, single days, comma lists, ranges and steps are accepted. Numeric
/// days use `0`/`7` = Sunday and `1` = Monday ... `6` = Saturday; English
/// three-letter names and full names are case-insensitive. The returned set
/// uses the `cron` crate's numbering: Sunday = 1, Monday = 2 ... Saturday = 7.
fn normalize_day_of_week(field: &str) -> Option<String> {
    let mut selected = [false; 7];
    for item in field.split(',') {
        if item.is_empty() {
            return None;
        }
        let (base, step) = match item.split_once('/') {
            Some((base, step)) => (base, Some(parse_step(step)?)),
            None => (item, None),
        };
        let (first, last) = parse_day_range(base, step.is_some())?;
        let step = step.unwrap_or(1);
        let mut day = first;
        while day <= last {
            // Day 7 is the standard Sunday alias; day 0 is also Sunday.
            let ordinal = if day == 7 { 1 } else { day + 1 };
            let slot = selected.get_mut(usize::try_from(ordinal).ok()?.checked_sub(1)?)?;
            *slot = true;
            let Some(next) = day.checked_add(step) else {
                break;
            };
            day = next;
        }
    }
    let mut normalized = String::new();
    for (index, is_selected) in selected.iter().enumerate() {
        if *is_selected {
            if !normalized.is_empty() {
                normalized.push(',');
            }
            normalized.push_str(&(index + 1).to_string());
        }
    }
    (!normalized.is_empty()).then_some(normalized)
}

fn parse_day_range(base: &str, has_step: bool) -> Option<(u32, u32)> {
    if base == "*" || base == "?" {
        // Standard weekday ranges cover 0..=7 so `*/2` is Sun/Tue/Thu/Sat and
        // a single-day step extends through day 7.
        return Some((0, 7));
    }
    if let Some((start, end)) = base.split_once('-') {
        let start = parse_day_value(start)?;
        let end = parse_day_value(end)?;
        return (start <= end).then_some((start, end));
    }
    let value = parse_day_value(base)?;
    if has_step {
        Some((value, 7))
    } else {
        Some((value, value))
    }
}

fn parse_day_value(text: &str) -> Option<u32> {
    match text.to_ascii_lowercase().as_str() {
        "sun" | "sunday" => Some(0),
        "mon" | "monday" => Some(1),
        "tue" | "tuesday" => Some(2),
        "wed" | "wednesday" => Some(3),
        "thu" | "thursday" => Some(4),
        "fri" | "friday" => Some(5),
        "sat" | "saturday" => Some(6),
        _ => {
            let value = parse_u32(text)?;
            (value <= 7).then_some(value)
        }
    }
}

fn parse_step(text: &str) -> Option<u32> {
    let value = parse_u32(text)?;
    (value > 0).then_some(value)
}

fn parse_u32(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u32>().ok()
}

// ── CronTaskStore ──────────────────────────────────────────────────

/// Persistent store for cron task definitions.
///
/// Supports two backends:
/// 1. **Store trait** (SQLite/InMemory) — recommended
/// 2. **File-based** — legacy JSON file fallback
///
/// Store-backed instances may supply a stable authority anchor with
/// [`Self::with_path`] to share mutation ownership with other handles.
/// Occurrence persistence is independently injected into the runner.
/// A live runner owns definition writes; direct writes through this store or
/// another handle for the same path or Store backend return an error until the
/// runner is gone.
#[derive(Clone)]
pub struct CronTaskStore {
    backend: Option<Arc<dyn echo_core::memory::Store>>,
    backend_mutation_owner: Option<Arc<StdMutex<Weak<()>>>>,
    path: PathBuf,
    mutation_lock: Arc<Mutex<()>>,
    health: Arc<CronTaskStoreHealth>,
}

struct CronTaskStoreHealth {
    poison: StdMutex<Option<String>>,
    mutation_owner: StdMutex<Weak<()>>,
    #[cfg(test)]
    file_after_replace_fault: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    file_reconcile_read_fault: Arc<std::sync::atomic::AtomicBool>,
}

impl CronTaskStoreHealth {
    fn new() -> Self {
        Self {
            poison: StdMutex::new(None),
            mutation_owner: StdMutex::new(Weak::new()),
            #[cfg(test)]
            file_after_replace_fault: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(test)]
            file_reconcile_read_fault: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

#[derive(Clone)]
pub(super) struct SchedulerMutationOwner(Arc<()>);

const STORE_NAMESPACE: &[&str] = &["scheduler", "cron_tasks"];
const STORE_KEY: &str = "all_cron_tasks";

fn cron_store_mutation_lock() -> Arc<Mutex<()>> {
    static LOCK: OnceLock<Arc<Mutex<()>>> = OnceLock::new();
    Arc::clone(LOCK.get_or_init(|| Arc::new(Mutex::new(()))))
}

fn cron_store_health_registry() -> &'static StdMutex<HashMap<PathBuf, Weak<CronTaskStoreHealth>>> {
    static REGISTRY: OnceLock<StdMutex<HashMap<PathBuf, Weak<CronTaskStoreHealth>>>> =
        OnceLock::new();
    REGISTRY.get_or_init(|| StdMutex::new(HashMap::new()))
}

type BackendOwnerRegistry = Vec<(Weak<dyn echo_core::memory::Store>, Weak<StdMutex<Weak<()>>>)>;

fn cron_backend_owner(backend: &Arc<dyn echo_core::memory::Store>) -> Arc<StdMutex<Weak<()>>> {
    static REGISTRY: OnceLock<StdMutex<BackendOwnerRegistry>> = OnceLock::new();
    let mut registry = REGISTRY
        .get_or_init(|| StdMutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    registry.retain(|(store, owner)| store.strong_count() > 0 && owner.strong_count() > 0);
    let key = Arc::downgrade(backend);
    if let Some(owner) = registry
        .iter()
        .find(|(store, _)| Weak::ptr_eq(store, &key))
        .and_then(|(_, owner)| owner.upgrade())
    {
        return owner;
    }
    let owner = Arc::new(StdMutex::new(Weak::new()));
    registry.push((key, Arc::downgrade(&owner)));
    owner
}

fn cron_store_health_key(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let Some(file_name) = absolute.file_name().map(|name| name.to_os_string()) else {
        return absolute;
    };
    let Some(parent) = absolute.parent() else {
        return absolute;
    };
    let mut cursor = parent.to_path_buf();
    let mut missing = Vec::new();
    loop {
        match std::fs::canonicalize(&cursor) {
            Ok(mut canonical) => {
                for component in missing.into_iter().rev() {
                    canonical.push(component);
                }
                canonical.push(&file_name);
                return canonical;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(component) = cursor.file_name().map(|name| name.to_os_string()) else {
                    return absolute;
                };
                missing.push(component);
                let Some(next) = cursor.parent() else {
                    return absolute;
                };
                cursor = next.to_path_buf();
            }
            Err(_) => return absolute,
        }
    }
}

fn cron_store_health(path: &Path) -> Arc<CronTaskStoreHealth> {
    let key = cron_store_health_key(path);
    let mut registry = cron_store_health_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    registry.retain(|_, health| health.strong_count() > 0);
    if let Some(health) = registry.get(&key).and_then(Weak::upgrade) {
        return health;
    }
    let health = Arc::new(CronTaskStoreHealth::new());
    registry.insert(key, Arc::downgrade(&health));
    health
}

impl CronTaskStore {
    /// Create a file-based store (default: `~/.echo-agent/scheduler/tasks.json`).
    pub fn new() -> Self {
        let path = default_task_path();
        Self {
            backend: None,
            backend_mutation_owner: None,
            health: cron_store_health(&path),
            path,
            mutation_lock: cron_store_mutation_lock(),
        }
    }

    /// Create a Store-backed store with automatic migration from file.
    pub async fn with_store(
        store: Arc<dyn echo_core::memory::Store>,
    ) -> echo_core::error::Result<Self> {
        let store = Self::from_store(store);
        store.migrate_from_file().await?;
        Ok(store)
    }

    /// Bind an explicitly supplied backend without reading or adopting files.
    /// Hosts that only accept a fresh storage format use this constructor.
    pub fn from_store(store: Arc<dyn echo_core::memory::Store>) -> Self {
        let backend_mutation_owner = cron_backend_owner(&store);
        Self {
            backend: Some(store),
            backend_mutation_owner: Some(backend_mutation_owner),
            path: PathBuf::new(),
            mutation_lock: cron_store_mutation_lock(),
            health: Arc::new(CronTaskStoreHealth::new()),
        }
    }

    /// Set a file definition path, or a shared authority anchor for a backend.
    ///
    /// Store-backed instances never read or write this path; it only joins
    /// their mutation ownership and health with other handles of that authority.
    pub fn with_path(mut self, path: PathBuf) -> Self {
        self.health = cron_store_health(&path);
        self.path = path;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_backend_path_for_test(
        backend: Arc<dyn echo_core::memory::Store>,
        path: PathBuf,
    ) -> Self {
        let backend_mutation_owner = cron_backend_owner(&backend);
        Self {
            backend: Some(backend),
            backend_mutation_owner: Some(backend_mutation_owner),
            health: cron_store_health(&path),
            path,
            mutation_lock: cron_store_mutation_lock(),
        }
    }

    #[cfg(test)]
    pub(crate) fn inject_file_after_replace_fault(&self) {
        self.health
            .file_after_replace_fault
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn inject_file_after_replace_reconcile_read_fault(&self) {
        self.health
            .file_after_replace_fault
            .store(true, std::sync::atomic::Ordering::Release);
        self.health
            .file_reconcile_read_fault
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Load all cron tasks.
    pub async fn load_all(&self) -> echo_core::error::Result<Vec<CronTask>> {
        self.check_authority()?;
        self.load_all_unchecked().await
    }

    /// Claim the definition writer before the runner copies its initial view.
    pub(super) async fn claim_runner(
        &self,
    ) -> echo_core::error::Result<(SchedulerMutationOwner, Vec<CronTask>)> {
        let _guard = self.mutation_lock.lock().await;
        self.check_mutation_owner(None)?;
        let tasks = self.load_all().await?;
        let owner = SchedulerMutationOwner(Arc::new(()));
        *self
            .health
            .mutation_owner
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Arc::downgrade(&owner.0);
        if let Some(backend_owner) = &self.backend_mutation_owner {
            *backend_owner
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Arc::downgrade(&owner.0);
        }
        Ok((owner, tasks))
    }

    fn check_mutation_owner(
        &self,
        owner: Option<&SchedulerMutationOwner>,
    ) -> echo_core::error::Result<()> {
        let path_active = self
            .health
            .mutation_owner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .upgrade();
        let backend_active = self
            .backend_mutation_owner
            .as_ref()
            .and_then(|backend_owner| {
                backend_owner
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .upgrade()
            });
        let matches = |active: Option<Arc<()>>| match (active, owner) {
            (None, None) => true,
            (Some(active), Some(owner)) => Arc::ptr_eq(&active, &owner.0),
            _ => false,
        };
        if matches(path_active)
            && (self.backend_mutation_owner.is_none() || matches(backend_active))
        {
            Ok(())
        } else {
            Err(echo_core::error::ReactError::Other(
                "Cron task definitions have a live SchedulerRunner mutation owner; use its management API"
                    .into(),
            ))
        }
    }

    async fn load_all_unchecked(&self) -> echo_core::error::Result<Vec<CronTask>> {
        if let Some(ref backend) = self.backend {
            let item = backend.get(STORE_NAMESPACE, STORE_KEY).await?;
            match item {
                Some(store_item) => {
                    // Value is stored as serde_json::Value — extract the string
                    let json_str = match &store_item.value {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    let tasks: Vec<CronTask> = serde_json::from_str(&json_str).map_err(|e| {
                        echo_core::error::ReactError::Other(format!(
                            "Failed to deserialize cron tasks: {e}"
                        ))
                    })?;
                    validate_task_ids(&tasks)?;
                    Ok(tasks)
                }
                None => Ok(vec![]),
            }
        } else {
            self.load_from_file()
        }
    }

    /// Save all cron tasks.
    async fn save_all_unlocked(&self, tasks: &[CronTask]) -> echo_core::error::Result<()> {
        self.check_authority()?;
        validate_task_ids(tasks)?;
        let json = serde_json::to_string_pretty(tasks).map_err(|e| {
            echo_core::error::ReactError::Other(format!("Failed to serialize cron tasks: {e}"))
        })?;

        if let Some(ref backend) = self.backend {
            if let Err(error) = backend
                .put(STORE_NAMESPACE, STORE_KEY, serde_json::Value::String(json))
                .await
            {
                if matches!(
                    &error,
                    echo_core::error::ReactError::Memory(memory)
                        if matches!(
                            memory.as_ref(),
                            echo_core::error::MemoryError::TransientNoCommit(_)
                        )
                ) {
                    return Err(error);
                }
                return Err(self.poison_authority(format!(
                    "Store backend mutation returned an uncertain result: {error}"
                )));
            }
        } else {
            self.save_to_file(&json)?;
        }
        Ok(())
    }

    /// Add a task as a fresh definition incarnation and persist it.
    ///
    /// The store replaces caller-supplied `definition_id` and returns the exact
    /// committed definition so callers can update projections without a second
    /// fallible backend read.
    ///
    /// Invalid cron expressions (including standard weekday fields) and
    /// timezones are rejected before any write.
    pub async fn add(&self, task: CronTask) -> echo_core::error::Result<CronTask> {
        self.add_inner(task, None).await
    }

    pub(super) async fn add_owned(
        &self,
        task: CronTask,
        owner: &SchedulerMutationOwner,
    ) -> echo_core::error::Result<CronTask> {
        self.add_inner(task, Some(owner)).await
    }

    async fn add_inner(
        &self,
        mut task: CronTask,
        owner: Option<&SchedulerMutationOwner>,
    ) -> echo_core::error::Result<CronTask> {
        unique_id(&task.id)?;
        if !task.validate_cron() {
            return Err(echo_core::error::ReactError::Other(format!(
                "Invalid cron expression '{}': expected a 5-, 6- or 7-field cron expression with standard weekdays (0/7=Sunday, 1=Monday..6=Saturday)",
                task.cron_expr
            )));
        }
        if !task.validate_timezone() {
            return Err(echo_core::error::ReactError::Other(format!(
                "Invalid timezone '{}': expected 'local', UTC/Z or a fixed offset ±HH:MM (optionally UTC-prefixed) within -12:00..+14:00",
                task.timezone
            )));
        }
        let _guard = self.mutation_lock.lock().await;
        self.check_mutation_owner(owner)?;
        let mut tasks = self.load_all().await?;
        if tasks.iter().any(|existing| existing.id == task.id) {
            return Err(echo_core::error::ReactError::Other(format!(
                "Cron task ID '{}' already exists",
                task.id
            )));
        }
        task.definition_id = uuid::Uuid::new_v4().to_string();
        tasks.push(task.clone());
        self.save_all_unlocked(&tasks).await?;
        Ok(task)
    }

    /// Edit a standalone store. A live runner's existing permit excludes this path.
    pub async fn edit(
        &self,
        expected: &CronTask,
        edit: CronTaskEdit,
    ) -> Result<CronTask, SchedulerEditError> {
        self.edit_inner(expected, edit, None).await
    }

    pub(super) async fn edit_owned(
        &self,
        expected: &CronTask,
        edit: CronTaskEdit,
        owner: &SchedulerMutationOwner,
    ) -> Result<CronTask, SchedulerEditError> {
        self.edit_inner(expected, edit, Some(owner)).await
    }

    async fn edit_inner(
        &self,
        expected: &CronTask,
        edit: CronTaskEdit,
        owner: Option<&SchedulerMutationOwner>,
    ) -> Result<CronTask, SchedulerEditError> {
        let _guard = self.mutation_lock.lock().await;
        self.check_mutation_owner(owner)
            .map_err(SchedulerEditError::AuthorityUnavailable)?;
        self.check_authority()
            .map_err(SchedulerEditError::AuthorityUnavailable)?;
        let mut tasks = self
            .load_all()
            .await
            .map_err(SchedulerEditError::NotCommitted)?;
        let current = tasks
            .iter_mut()
            .find(|task| task.id == expected.id)
            .ok_or(SchedulerEditError::NotFound)?;
        if !current.same_definition(expected) {
            return Err(SchedulerEditError::DefinitionConflict);
        }
        let mut updated = current.clone();
        updated.name = edit.name;
        updated.cron_expr = edit.cron_expr;
        updated.prompt = edit.prompt;
        if let Some(timezone) = edit.timezone {
            updated.timezone = timezone;
        }
        if let Some(metadata) = edit.metadata {
            updated.metadata = Some(metadata);
        }
        if !updated.validate_cron() {
            return Err(SchedulerEditError::InvalidCron);
        }
        if !updated.validate_timezone() {
            return Err(SchedulerEditError::InvalidTimezone);
        }
        if updated == *current {
            return Ok(current.clone());
        }
        updated.control_revision = current
            .control_revision
            .checked_add(1)
            .ok_or(SchedulerEditError::RevisionExhausted)?;
        updated.definition_id = uuid::Uuid::new_v4().to_string();
        updated.last_run_at = None;
        updated.last_result = None;
        *current = updated.clone();
        self.save_all_unlocked(&tasks).await.map_err(|error| {
            if self.is_authority_poisoned() {
                SchedulerEditError::CommitOutcomeUnknown(error)
            } else {
                SchedulerEditError::NotCommitted(error)
            }
        })?;
        Ok(updated)
    }

    /// Remove a task by ID and persist. Returns true if found.
    pub async fn remove(&self, id: &str) -> echo_core::error::Result<bool> {
        Ok(self.remove_with_snapshot(id, None).await?.is_some())
    }

    /// Return the exact committed definition set to update an in-memory view.
    pub(super) async fn remove_with_snapshot(
        &self,
        id: &str,
        owner: Option<&SchedulerMutationOwner>,
    ) -> echo_core::error::Result<Option<Vec<CronTask>>> {
        let id = unique_id(id)?;
        let _guard = self.mutation_lock.lock().await;
        self.check_mutation_owner(owner)?;
        let mut tasks = self.load_all().await?;
        let before = tasks.len();
        tasks.retain(|task| task.id != id);
        let removed = tasks.len() < before;
        if removed {
            self.save_all_unlocked(&tasks).await?;
        }
        Ok(removed.then_some(tasks))
    }

    /// Remove exactly one task by its complete ID and persist.
    pub async fn remove_exact(&self, id: &str) -> echo_core::error::Result<bool> {
        self.remove(id).await
    }

    /// Update the status of a task by ID and persist.
    pub async fn set_status(
        &self,
        id: &str,
        status: CronTaskStatus,
    ) -> echo_core::error::Result<bool> {
        Ok(self
            .set_status_with_snapshot(id, status, None)
            .await?
            .is_some())
    }

    pub(super) async fn set_status_with_snapshot(
        &self,
        id: &str,
        status: CronTaskStatus,
        owner: Option<&SchedulerMutationOwner>,
    ) -> echo_core::error::Result<Option<Vec<CronTask>>> {
        let id = unique_id(id)?;
        let _guard = self.mutation_lock.lock().await;
        self.check_mutation_owner(owner)?;
        let mut tasks = self.load_all().await?;
        let mut found = false;
        for task in &mut tasks {
            if task.id == id {
                let next_revision = task.control_revision.checked_add(1).ok_or_else(|| {
                    echo_core::error::ReactError::Other(format!(
                        "Cron task '{id}' control revision is exhausted"
                    ))
                })?;
                task.status = status;
                task.control_revision = next_revision;
                found = true;
                break;
            }
        }
        if found {
            self.save_all_unlocked(&tasks).await?;
        }
        Ok(found.then_some(tasks))
    }

    /// Update last_run info after a task fires.
    pub async fn update_last_run(&self, id: &str, result: &str) -> echo_core::error::Result<()> {
        let id = unique_id(id)?;
        let task = self.get(id).await?.ok_or_else(|| {
            echo_core::error::ReactError::Other(format!("Cron task '{id}' not found"))
        })?;
        match self.update_last_run_for_task(&task, result, None).await? {
            LastRunUpdate::Applied(_) => Ok(()),
            LastRunUpdate::Superseded => Err(echo_core::error::ReactError::Other(format!(
                "Cron task '{id}' definition is no longer current"
            ))),
        }
    }

    /// Update last-run information only for the captured task definition.
    ///
    /// The store-owned `definition_id` prevents a callback from an older
    /// definition from updating a task that was removed and recreated with the
    /// same public ID. Legacy records use `created_at` as their identity.
    pub(super) async fn update_last_run_for_task(
        &self,
        expected: &CronTask,
        result: &str,
        owner: Option<&SchedulerMutationOwner>,
    ) -> echo_core::error::Result<LastRunUpdate> {
        unique_id(&expected.id)?;
        let _guard = self.mutation_lock.lock().await;
        self.check_mutation_owner(owner)?;
        let mut tasks = self.load_all().await?;
        let updated = tasks.iter_mut().find_map(|task| {
            if task.same_definition(expected) {
                task.last_run_at = Some(echo_core::utils::time::now_local().to_rfc3339());
                task.last_result = Some(result.chars().take(500).collect());
                Some(task.clone())
            } else {
                None
            }
        });
        let Some(updated) = updated else {
            return Ok(LastRunUpdate::Superseded);
        };
        self.save_all_unlocked(&tasks).await?;
        Ok(LastRunUpdate::Applied(Box::new(updated)))
    }

    /// Get a task by its unique ID.
    pub async fn get(&self, id: &str) -> echo_core::error::Result<Option<CronTask>> {
        let id = unique_id(id)?;
        let tasks = self.load_all().await?;
        Ok(tasks.into_iter().find(|task| task.id == id))
    }

    // ── Private helpers ────────────────────────────────────────────

    pub(crate) fn check_authority(&self) -> echo_core::error::Result<()> {
        let poison = self
            .health
            .poison
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(reason) = poison.as_ref() {
            return Err(echo_core::error::ReactError::Other(format!(
                "Cron task definition authority is poisoned: {reason}; recover the backend and reload before executing callbacks"
            )));
        }
        Ok(())
    }

    pub(crate) fn is_authority_poisoned(&self) -> bool {
        self.health
            .poison
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    }

    pub(crate) async fn recover_authority(&self) -> echo_core::error::Result<Vec<CronTask>> {
        let _guard = self.mutation_lock.lock().await;
        let tasks = self.load_all_unchecked().await?;
        *self
            .health
            .poison
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        Ok(tasks)
    }

    fn poison_authority(&self, reason: String) -> echo_core::error::ReactError {
        *self
            .health
            .poison
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(reason.clone());
        echo_core::error::ReactError::Other(format!(
            "Cron task definition authority became ambiguous: {reason}; recover the backend and reload before executing callbacks"
        ))
    }

    fn load_from_file(&self) -> echo_core::error::Result<Vec<CronTask>> {
        if !self.path.exists() {
            return Ok(vec![]);
        }
        let content = std::fs::read_to_string(&self.path).map_err(|e| {
            echo_core::error::ReactError::Other(format!("Failed to read cron tasks file: {e}"))
        })?;
        if content.trim().is_empty() {
            return Ok(vec![]);
        }
        let tasks: Vec<CronTask> = serde_json::from_str(&content).map_err(|e| {
            echo_core::error::ReactError::Other(format!("Failed to parse cron tasks: {e}"))
        })?;
        validate_task_ids(&tasks)?;
        Ok(tasks)
    }

    fn save_to_file(&self, json: &str) -> echo_core::error::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                echo_core::error::ReactError::Other(format!(
                    "Failed to create scheduler directory: {e}"
                ))
            })?;
        }
        let prior_bytes = match std::fs::read(&self.path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(echo_core::error::ReactError::Other(format!(
                    "Failed to read prior cron tasks file: {error}"
                )));
            }
        };
        let candidate = json.as_bytes();
        let write_result = echo_core::utils::fs::atomic_write(&self.path, candidate);
        #[cfg(test)]
        let write_result = match write_result {
            Ok(())
                if self
                    .health
                    .file_after_replace_fault
                    .swap(false, std::sync::atomic::Ordering::AcqRel) =>
            {
                Err(std::io::Error::other(
                    "injected parent-directory sync failure after visible replace",
                ))
            }
            result => result,
        };
        match write_result {
            Ok(()) => Ok(()),
            Err(write_error) => {
                #[cfg(test)]
                let observed = if self
                    .health
                    .file_reconcile_read_fault
                    .swap(false, std::sync::atomic::Ordering::AcqRel)
                {
                    Err(std::io::Error::other(
                        "injected reconciliation read failure after visible replace",
                    ))
                } else {
                    std::fs::read(&self.path)
                };
                #[cfg(not(test))]
                let observed = std::fs::read(&self.path);
                match observed {
                Ok(observed) if observed == candidate => {
                    tracing::warn!(
                        path = %self.path.display(),
                        error = %write_error,
                        "Cron task candidate is visible despite a degraded durability result"
                    );
                    Ok(())
                }
                Ok(observed) if prior_bytes.as_ref() == Some(&observed) => {
                    Err(echo_core::error::ReactError::Other(format!(
                        "Failed to write cron tasks file: {write_error}"
                    )))
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound && prior_bytes.is_none() =>
                {
                    Err(echo_core::error::ReactError::Other(format!(
                        "Failed to write cron tasks file: {write_error}"
                    )))
                }
                    Ok(observed) => Err(self.poison_authority(format!(
                        "persistence failed ({write_error}) and disk contains {} unreconciled bytes",
                        observed.len()
                    ))),
                    Err(error) => Err(self.poison_authority(format!(
                        "persistence failed ({write_error}) and disk reconciliation failed ({error})"
                    ))),
                }
            }
        }
    }

    async fn migrate_from_file(&self) -> echo_core::error::Result<()> {
        self.migrate_from_path(&default_task_path()).await
    }

    pub(super) async fn migrate_from_path(
        &self,
        legacy_path: &Path,
    ) -> echo_core::error::Result<()> {
        let _guard = self.mutation_lock.lock().await;
        self.check_mutation_owner(None)?;
        let Some(backend) = self.backend.as_ref() else {
            return Ok(());
        };
        if !legacy_path.exists() {
            return Ok(());
        }

        // A present destination is already authoritative, even when it stores
        // an empty list.  Never replace it with a legacy snapshot.
        if backend.get(STORE_NAMESPACE, STORE_KEY).await?.is_some() {
            let _ = self.load_all().await?;
            debug!("Scheduler store already contains cron tasks; preserving legacy file");
            return Ok(());
        }

        let source_health = cron_store_health(legacy_path);
        if source_health
            .mutation_owner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .upgrade()
            .is_some()
        {
            return Err(echo_core::error::ReactError::Other(
                "Cron task migration source has a live SchedulerRunner mutation owner".into(),
            ));
        }
        debug!("Migrating cron tasks from file to Store backend");
        let content = std::fs::read_to_string(legacy_path).map_err(|error| {
            echo_core::error::ReactError::Other(format!(
                "Failed to read legacy cron tasks: {error}"
            ))
        })?;
        if content.trim().is_empty() {
            return Ok(());
        }
        let tasks: Vec<CronTask> = serde_json::from_str(&content).map_err(|error| {
            echo_core::error::ReactError::Other(format!(
                "Failed to parse legacy cron tasks: {error}"
            ))
        })?;
        validate_task_ids(&tasks)?;
        self.save_all_unlocked(&tasks).await?;
        // Remove legacy file after successful migration
        let _ = std::fs::remove_file(legacy_path);
        debug!(
            "Migrated {} cron tasks and removed legacy file",
            tasks.len()
        );
        Ok(())
    }
}

fn unique_id(id: &str) -> echo_core::error::Result<&str> {
    if id.trim().is_empty() {
        return Err(echo_core::error::ReactError::Other(
            "Cron task ID cannot be empty".into(),
        ));
    }
    Ok(id)
}

fn default_task_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".echo-agent/scheduler/tasks.json")
}

fn validate_task_ids(tasks: &[CronTask]) -> echo_core::error::Result<()> {
    let mut seen = HashSet::with_capacity(tasks.len());
    for task in tasks {
        unique_id(&task.id)?;
        if !seen.insert(task.id.as_str()) {
            return Err(echo_core::error::ReactError::Other(format!(
                "Duplicate cron task ID '{}'",
                task.id
            )));
        }
    }
    Ok(())
}

impl Default for CronTaskStore {
    fn default() -> Self {
        Self::new()
    }
}

// ── Tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cron_task_creation() {
        let task = CronTask::new("test", "*/5 * * * *", "Hello");
        assert_eq!(task.name, "test");
        assert!(task.definition_id.is_empty());
        assert_eq!(task.timezone, "local");
        assert!(task.metadata.is_none());
        assert_eq!(task.status, CronTaskStatus::Enabled);
        assert_eq!(task.control_revision, 0);
        assert!(task.validate_cron());
        assert!(task.validate_timezone());
    }

    #[test]
    fn legacy_task_defaults_control_revision_to_zero() -> Result<(), String> {
        let task: CronTask = serde_json::from_value(serde_json::json!({
            "id": "legacy",
            "name": "legacy",
            "cron_expr": "*/5 * * * *",
            "prompt": "run",
            "status": "enabled",
            "last_run_at": null,
            "last_result": null,
            "created_at": "2026-01-01T00:00:00Z"
        }))
        .map_err(|error| error.to_string())?;
        assert!(task.definition_id.is_empty());
        assert_eq!(task.control_revision, 0);
        assert_eq!(task.timezone, "local");
        assert!(task.metadata.is_none());
        Ok(())
    }

    #[test]
    fn definition_path_keys_shared_poison_authority() {
        let root = std::env::temp_dir().join(format!(
            "echo-scheduler-poison-identity-{}",
            uuid::Uuid::new_v4()
        ));
        let path_a = root.join("a.json");
        let path_b = root.join("b.json");
        let base = CronTaskStore::new();
        let store_a = base.clone().with_path(path_a.clone());
        let same_a = store_a.clone().with_path(path_a);
        let store_b = base.with_path(path_b);

        let _ = store_a.poison_authority("injected ambiguity".to_string());
        assert!(store_a.check_authority().is_err());
        assert!(same_a.check_authority().is_err());
        assert!(store_b.check_authority().is_ok());
    }

    #[test]
    fn independently_configured_clones_share_same_path_poison() {
        let root = std::env::temp_dir().join(format!(
            "echo-scheduler-shared-poison-{}",
            uuid::Uuid::new_v4()
        ));
        let path = root.join("tasks.json");
        let base = CronTaskStore::new();
        let first = base.clone().with_path(path.clone());
        let second = base.with_path(path);

        let _ = first.poison_authority("injected ambiguity".to_string());
        assert!(first.check_authority().is_err());
        assert!(second.check_authority().is_err());
    }

    #[test]
    fn health_key_is_stable_before_and_after_parent_creation() -> Result<(), String> {
        let root = std::env::temp_dir().join(format!(
            "echo-scheduler-health-key-{}",
            uuid::Uuid::new_v4()
        ));
        let parent = root.join("nested");
        let path = parent.join("tasks.json");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let before = CronTaskStore::new().with_path(path.clone());
        std::fs::create_dir_all(&parent).map_err(|error| error.to_string())?;
        let after = CronTaskStore::new().with_path(path);

        let _ = before.poison_authority("injected ambiguity".to_string());
        assert!(after.check_authority().is_err());
        std::fs::remove_dir_all(root).map_err(|error| error.to_string())?;
        Ok(())
    }

    #[test]
    fn health_registry_prunes_dead_path_entries() {
        let root = std::env::temp_dir().join(format!(
            "echo-scheduler-health-prune-{}",
            uuid::Uuid::new_v4()
        ));
        let stale_path = root.join("stale.json");
        let stale_key = cron_store_health_key(&stale_path);
        let stale = cron_store_health(&stale_path);
        drop(stale);

        let live = cron_store_health(&root.join("live.json"));
        let registry = cron_store_health_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert!(!registry.contains_key(&stale_key));
        drop(registry);
        drop(live);
    }

    #[tokio::test]
    async fn status_controls_increment_the_durable_revision() -> Result<(), String> {
        let temp = std::env::temp_dir().join(format!(
            "echo-scheduler-control-revision-{}",
            uuid::Uuid::new_v4()
        ));
        let store = CronTaskStore::new().with_path(temp.join("tasks.json"));
        let task = CronTask::new("controlled", "*/5 * * * *", "run");
        let task_id = task.id.clone();
        store.add(task).await.map_err(|error| error.to_string())?;
        assert!(
            store
                .set_status(&task_id, CronTaskStatus::Disabled)
                .await
                .map_err(|error| error.to_string())?
        );
        assert!(
            store
                .set_status(&task_id, CronTaskStatus::Enabled)
                .await
                .map_err(|error| error.to_string())?
        );
        let current = store
            .get(&task_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "controlled task missing".to_string())?;
        assert_eq!(current.control_revision, 2);
        std::fs::remove_dir_all(&temp).map_err(|error| error.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn add_replaces_an_exact_clones_definition_incarnation() -> Result<(), String> {
        let temp = std::env::temp_dir().join(format!(
            "echo-scheduler-definition-incarnation-{}",
            uuid::Uuid::new_v4()
        ));
        let store = CronTaskStore::new().with_path(temp.join("tasks.json"));
        let task = CronTask::new("incarnation", "*/5 * * * *", "run");
        let task_id = task.id.clone();
        store.add(task).await.map_err(|error| error.to_string())?;
        let first = store
            .get(&task_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "first definition missing".to_string())?;
        assert!(!first.definition_id.is_empty());
        assert!(
            store
                .remove_exact(&task_id)
                .await
                .map_err(|error| error.to_string())?
        );
        store
            .add(first.clone())
            .await
            .map_err(|error| error.to_string())?;
        let second = store
            .get(&task_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "second definition missing".to_string())?;
        assert_ne!(first.definition_id, second.definition_id);
        assert!(!first.same_definition(&second));
        std::fs::remove_dir_all(&temp).map_err(|error| error.to_string())?;
        Ok(())
    }

    #[test]
    fn test_cron_task_next_run() {
        let task = CronTask::new("test", "0 12 * * *", "Noon task");
        let next = task.next_run();
        assert!(next.is_some());
    }

    #[test]
    fn test_cron_task_invalid_expr() {
        let task = CronTask::new("bad", "not a cron", "test");
        assert!(!task.validate_cron());
        assert!(task.next_run().is_none());
    }

    fn utc(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
    ) -> Result<DateTime<Utc>, String> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .ok_or_else(|| format!("invalid test timestamp {year}-{month}-{day} {hour}:{minute}"))
    }

    fn task_in(name: &str, expression: &str, timezone: &str) -> CronTask {
        let mut task = CronTask::new(name, expression, "run");
        task.timezone = timezone.to_string();
        task
    }

    #[test]
    fn weekday_field_normalizes_into_cron_ordinals() {
        assert_eq!(
            normalize_cron_expression("0 9 * * 1").as_deref(),
            Some("0 0 9 * * 2 *")
        );
        assert_eq!(
            normalize_cron_expression("0 9 * * 0").as_deref(),
            Some("0 0 9 * * 1 *")
        );
        assert_eq!(
            normalize_cron_expression("0 9 * * 7").as_deref(),
            Some("0 0 9 * * 1 *")
        );
        assert_eq!(
            normalize_cron_expression("0 9 * * 1-5").as_deref(),
            Some("0 0 9 * * 2,3,4,5,6 *")
        );
        assert_eq!(
            normalize_cron_expression("0 9 * * */2").as_deref(),
            Some("0 0 9 * * 1,3,5,7 *")
        );
        assert_eq!(
            normalize_cron_expression("0 9 * * MON-FRI").as_deref(),
            Some("0 0 9 * * 2,3,4,5,6 *")
        );
        assert_eq!(
            normalize_cron_expression("0 9 * * SUN").as_deref(),
            Some("0 0 9 * * 1 *")
        );
        assert_eq!(
            normalize_cron_expression("0 0 9 14 12 1 2026").as_deref(),
            Some("0 0 9 14 12 2 2026")
        );
        assert_eq!(normalize_cron_expression("0 9 * *"), None);
        assert_eq!(normalize_cron_expression("0 9 * * 8"), None);
        assert_eq!(normalize_cron_expression("0 9 * * 1-8"), None);
        assert_eq!(normalize_cron_expression("0 9 * * FUNDAY"), None);
    }

    #[test]
    fn cron_weekday_standard_semantics_match_weekdays() -> Result<(), String> {
        let monday = task_in("monday", "0 9 * * 1", "UTC");
        assert_eq!(
            monday.next_run_after(&utc(2026, 12, 13, 0, 0)?),
            Some(utc(2026, 12, 14, 9, 0)?),
            "1 must mean Monday, not Sunday"
        );

        let sunday_zero = task_in("sunday-zero", "0 9 * * 0", "UTC");
        let sunday_seven = task_in("sunday-seven", "0 9 * * 7", "UTC");
        let after_sunday = utc(2026, 12, 13, 10, 0)?;
        assert_eq!(
            sunday_zero.next_run_after(&after_sunday),
            Some(utc(2026, 12, 20, 9, 0)?)
        );
        assert_eq!(
            sunday_seven.next_run_after(&after_sunday),
            sunday_zero.next_run_after(&after_sunday)
        );

        let weekdays = task_in("weekdays", "0 9 * * 1-5", "UTC");
        assert_eq!(
            weekdays.next_run_after(&utc(2026, 12, 18, 10, 0)?),
            Some(utc(2026, 12, 21, 9, 0)?),
            "1-5 must be Monday through Friday"
        );
        assert_eq!(
            weekdays.next_run_after(&utc(2026, 12, 13, 0, 0)?),
            Some(utc(2026, 12, 14, 9, 0)?)
        );

        let every_other_day = task_in("every-other", "0 9 * * */2", "UTC");
        assert_eq!(
            every_other_day.next_run_after(&utc(2026, 12, 13, 10, 0)?),
            Some(utc(2026, 12, 15, 9, 0)?),
            "*/2 selects Sunday, Tuesday, Thursday and Saturday"
        );
        assert_eq!(
            every_other_day.next_run_after(&utc(2026, 12, 17, 10, 0)?),
            Some(utc(2026, 12, 19, 9, 0)?)
        );
        assert_eq!(
            every_other_day.next_run_after(&utc(2026, 12, 19, 10, 0)?),
            Some(utc(2026, 12, 20, 9, 0)?)
        );

        let named = task_in("named", "0 9 * * MON-FRI", "UTC");
        assert_eq!(
            named.next_run_after(&utc(2026, 12, 18, 10, 0)?),
            Some(utc(2026, 12, 21, 9, 0)?)
        );
        let full_name = task_in("full", "0 9 * * monday", "UTC");
        assert_eq!(
            full_name.next_run_after(&utc(2026, 12, 13, 0, 0)?),
            Some(utc(2026, 12, 14, 9, 0)?)
        );
        let weekend = task_in("weekend", "0 9 * * SAT,SUN", "UTC");
        assert_eq!(
            weekend.next_run_after(&utc(2026, 12, 18, 10, 0)?),
            Some(utc(2026, 12, 19, 9, 0)?)
        );
        Ok(())
    }

    #[test]
    fn cron_validation_accepts_standard_weekday_forms_and_rejects_invalid_ones() {
        for expression in [
            "0 9 * * 1",
            "0 9 * * 0",
            "0 9 * * 7",
            "0 9 * * 1-5",
            "0 9 * * 1-5/2",
            "0 9 * * */2",
            "0 9 * * MON-FRI",
            "0 9 * * sun,sat",
            "0 9 * * Monday",
            "0 0 9 14 12 1 2026",
        ] {
            let task = CronTask::new("valid", expression, "run");
            assert!(task.validate_cron(), "{expression} must be accepted");
        }
        for expression in [
            "0 9 * * 8",
            "0 9 * * 1-8",
            "0 9 * * 8-1",
            "0 9 * * FRI-MON",
            "0 9 * * 7-0",
            "0 9 * * FUNDAY",
            "0 9 * * 1,,2",
            "0 9 * * */0",
            "0 9 * *",
            "0 9 * * 1 extra",
        ] {
            let task = CronTask::new("invalid", expression, "run");
            assert!(!task.validate_cron(), "{expression} must be rejected");
            assert!(task.next_run_after(&Utc::now()).is_none());
        }
    }

    #[test]
    fn seven_field_single_shot_task_normalizes_weekday_and_timezone() -> Result<(), String> {
        let monday_single = task_in("single-monday", "0 0 9 14 12 1 2026", "UTC");
        assert_eq!(
            monday_single.next_run_after(&utc(2026, 12, 13, 0, 0)?),
            Some(utc(2026, 12, 14, 9, 0)?),
            "7-field weekday 1 must mean Monday"
        );
        assert_eq!(
            monday_single.next_run_after(&utc(2026, 12, 14, 10, 0)?),
            None,
            "a single-shot year has no occurrence after its slot"
        );
        let timed_single = task_in("single-seconds", "15 0 9 14 12 1 2026", "UTC");
        assert_eq!(
            timed_single.next_run_after(&utc(2026, 12, 13, 0, 0)?),
            Some(
                DateTime::parse_from_rfc3339("2026-12-14T09:00:15Z")
                    .map_err(|error| error.to_string())?
                    .with_timezone(&Utc)
            ),
            "7-field expressions keep their explicit seconds field"
        );
        let wrong_weekday = task_in("single-sunday", "0 0 9 14 12 0 2026", "UTC");
        assert_eq!(
            wrong_weekday.next_run_after(&utc(2026, 12, 13, 0, 0)?),
            None,
            "2026-12-14 is Monday, so a Sunday-only single shot must not fire"
        );
        let mut offset_single = monday_single.clone();
        offset_single.timezone = "+08:00".to_string();
        assert_eq!(
            offset_single.next_run_after(&utc(2026, 12, 13, 0, 0)?),
            Some(utc(2026, 12, 14, 1, 0)?),
            "09:00 at +08:00 is 01:00 UTC"
        );
        Ok(())
    }

    #[test]
    fn timezone_validation_accepts_supported_forms_and_rejects_iana_names() {
        for timezone in [
            "local",
            "UTC",
            "utc",
            "Z",
            "z",
            "+00:00",
            "-00:00",
            "+08:00",
            "-05:30",
            "-12:00",
            "+14:00",
            "UTC+08:00",
            "utc-05:30",
        ] {
            let mut task = CronTask::new("tz", "0 9 * * *", "run");
            task.timezone = timezone.to_string();
            assert!(task.validate_timezone(), "{timezone} must be accepted");
        }
        for timezone in [
            "",
            "Local",
            "LOCAL",
            "Asia/Shanghai",
            "America/New_York",
            "Etc/UTC",
            "GMT",
            "UTC+8",
            "UTC+0800",
            "08:00",
            "+8:00",
            "+0800",
            "+05:60",
            "+14:01",
            "-12:01",
            "+15:00",
            "-13:00",
            "+ 08:00",
            "+08:00:00",
        ] {
            let mut task = CronTask::new("tz", "0 9 * * *", "run");
            task.timezone = timezone.to_string();
            assert!(!task.validate_timezone(), "{timezone} must be rejected");
            assert!(task.next_run_after(&Utc::now()).is_none());
        }
    }

    #[test]
    fn next_run_uses_task_timezone_and_returns_utc() -> Result<(), String> {
        let mut utc_task = CronTask::new("utc", "0 9 * * *", "run");
        utc_task.timezone = "UTC".to_string();
        assert_eq!(
            utc_task.next_run_after(&utc(2026, 12, 15, 8, 0)?),
            Some(utc(2026, 12, 15, 9, 0)?)
        );
        assert_eq!(
            utc_task.next_run_after(&utc(2026, 12, 15, 9, 0)?),
            Some(utc(2026, 12, 16, 9, 0)?),
            "next_run_after is strictly after the boundary"
        );

        let mut lowercase_z = CronTask::new("z", "0 9 * * *", "run");
        lowercase_z.timezone = "z".to_string();
        assert_eq!(
            lowercase_z.next_run_after(&utc(2026, 12, 15, 8, 0)?),
            Some(utc(2026, 12, 15, 9, 0)?)
        );

        let mut east = CronTask::new("east", "0 9 * * *", "run");
        east.timezone = "+08:00".to_string();
        assert_eq!(
            east.next_run_after(&utc(2026, 12, 15, 0, 30)?),
            Some(utc(2026, 12, 15, 1, 0)?)
        );
        assert_eq!(
            east.next_run_after(&utc(2026, 12, 15, 1, 30)?),
            Some(utc(2026, 12, 16, 1, 0)?)
        );
        let mut utc_prefixed_east = CronTask::new("utc-prefixed", "0 9 * * *", "run");
        utc_prefixed_east.timezone = "UTC+08:00".to_string();
        assert_eq!(
            utc_prefixed_east.next_run_after(&utc(2026, 12, 15, 0, 30)?),
            Some(utc(2026, 12, 15, 1, 0)?)
        );

        let mut west = CronTask::new("west", "0 22 * * *", "run");
        west.timezone = "-05:00".to_string();
        assert_eq!(
            west.next_run_after(&utc(2026, 12, 15, 2, 0)?),
            Some(utc(2026, 12, 15, 3, 0)?),
            "22:00 at -05:00 is 03:00 UTC the next day"
        );
        Ok(())
    }

    #[test]
    fn metadata_is_serialized_verbatim_and_defaulted_for_legacy_records() -> Result<(), String> {
        let task = CronTask::new("metadata", "0 9 * * *", "run");
        let value = serde_json::to_value(&task).map_err(|error| error.to_string())?;
        assert_eq!(
            value.get("timezone").and_then(serde_json::Value::as_str),
            Some("local")
        );
        assert!(
            value.get("metadata").is_none(),
            "absent metadata must not be serialized"
        );

        let mut with_metadata = task;
        with_metadata.timezone = "UTC".to_string();
        with_metadata.metadata = Some(serde_json::json!({
            "workspace_id": "ws-1",
            "notification": {"route": "im", "quiet": true}
        }));
        let encoded = serde_json::to_value(&with_metadata).map_err(|error| error.to_string())?;
        assert_eq!(
            encoded.get("metadata"),
            with_metadata.metadata.as_ref(),
            "the framework stores host metadata without interpretation"
        );
        let decoded: CronTask =
            serde_json::from_value(encoded).map_err(|error| error.to_string())?;
        assert_eq!(decoded.timezone, "UTC");
        assert_eq!(decoded.metadata, with_metadata.metadata);

        let edit: CronTaskEdit = serde_json::from_value(serde_json::json!({
            "name": "edit",
            "cron_expr": "0 9 * * 1",
            "prompt": "run"
        }))
        .map_err(|error| error.to_string())?;
        assert!(edit.timezone.is_none());
        assert!(edit.metadata.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn add_rejects_invalid_cron_and_timezone_before_writing() -> Result<(), String> {
        let temp = std::env::temp_dir().join(format!(
            "echo-scheduler-add-validation-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&temp).map_err(|error| error.to_string())?;
        let path = temp.join("cron-tasks.json");
        let store = CronTaskStore::new().with_path(path.clone());

        let invalid_cron = CronTask::new("bad-cron", "0 9 * * 8", "run");
        assert!(store.add(invalid_cron).await.is_err());
        let invalid_weekday = CronTask::new("bad-weekday", "0 9 * * FUNDAY", "run");
        assert!(store.add(invalid_weekday).await.is_err());
        let mut invalid_timezone = CronTask::new("bad-timezone", "0 9 * * 1", "run");
        invalid_timezone.timezone = "Asia/Shanghai".to_string();
        assert!(store.add(invalid_timezone).await.is_err());
        let mut invalid_offset = CronTask::new("bad-offset", "0 9 * * 1", "run");
        invalid_offset.timezone = "+14:01".to_string();
        assert!(store.add(invalid_offset).await.is_err());

        assert!(
            !path.exists(),
            "rejected tasks must not create the definitions file"
        );
        assert!(
            store
                .load_all()
                .await
                .map_err(|error| error.to_string())?
                .is_empty()
        );

        let mut valid = CronTask::new("valid", "0 9 * * MON-FRI", "run");
        valid.timezone = "+08:00".to_string();
        valid.metadata = Some(serde_json::json!({"workspace_id": "ws-1"}));
        let stored = store
            .add(valid.clone())
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(stored.timezone, "+08:00");
        assert_eq!(stored.metadata, valid.metadata);
        let loaded = store.load_all().await.map_err(|error| error.to_string())?;
        assert_eq!(loaded.len(), 1);
        assert_eq!(
            loaded.first().map(|task| task.timezone.as_str()),
            Some("+08:00")
        );
        std::fs::remove_dir_all(&temp).map_err(|error| error.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn remove_exact_does_not_remove_tasks_with_the_same_prefix() -> Result<(), String> {
        let temp = std::env::temp_dir().join(format!(
            "echo-scheduler-remove-exact-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&temp).map_err(|error| error.to_string())?;
        let store = CronTaskStore::new().with_path(temp.join("cron-tasks.json"));
        let mut exact = CronTask::new("exact", "*/5 * * * *", "exact");
        exact.id = "plugin-monitor".to_string();
        let mut prefixed = CronTask::new("prefixed", "*/5 * * * *", "prefixed");
        prefixed.id = "plugin-monitor-longer".to_string();
        store.add(exact).await.map_err(|error| error.to_string())?;
        store
            .add(prefixed)
            .await
            .map_err(|error| error.to_string())?;

        assert!(
            store
                .remove_exact("plugin-monitor")
                .await
                .map_err(|error| error.to_string())?
        );
        let remaining = store.load_all().await.map_err(|error| error.to_string())?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(
            remaining.first().map(|task| task.id.as_str()),
            Some("plugin-monitor-longer")
        );
        std::fs::remove_dir_all(&temp).map_err(|error| error.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn independent_file_store_instances_do_not_lose_concurrent_adds() -> Result<(), String> {
        let temp = std::env::temp_dir().join(format!(
            "echo-scheduler-concurrent-add-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&temp).map_err(|error| error.to_string())?;
        let path = temp.join("cron-tasks.json");
        let first = CronTaskStore::new().with_path(path.clone());
        let second = CronTaskStore::new().with_path(path);

        let (first_result, second_result) = tokio::join!(
            first.add(CronTask::new("first", "*/5 * * * *", "first")),
            second.add(CronTask::new("second", "*/5 * * * *", "second")),
        );
        first_result.map_err(|error| error.to_string())?;
        second_result.map_err(|error| error.to_string())?;

        let tasks = first.load_all().await.map_err(|error| error.to_string())?;
        assert_eq!(tasks.len(), 2);
        assert!(tasks.iter().any(|task| task.name == "first"));
        assert!(tasks.iter().any(|task| task.name == "second"));
        std::fs::remove_dir_all(&temp).map_err(|error| error.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn add_rejects_duplicate_task_ids() -> Result<(), String> {
        let temp = std::env::temp_dir().join(format!(
            "echo-scheduler-duplicate-id-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&temp).map_err(|error| error.to_string())?;
        let store = CronTaskStore::new().with_path(temp.join("cron-tasks.json"));
        let first = CronTask::new("first", "*/5 * * * *", "first");
        let mut duplicate = CronTask::new("second", "*/5 * * * *", "second");
        duplicate.id = first.id.clone();
        store.add(first).await.map_err(|error| error.to_string())?;
        assert!(store.add(duplicate).await.is_err());
        assert_eq!(
            store
                .load_all()
                .await
                .map_err(|error| error.to_string())?
                .len(),
            1
        );
        std::fs::remove_dir_all(&temp).map_err(|error| error.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn load_rejects_duplicate_task_ids_in_persisted_file() -> Result<(), String> {
        let temp = std::env::temp_dir().join(format!(
            "echo-scheduler-duplicate-file-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&temp).map_err(|error| error.to_string())?;
        let path = temp.join("cron-tasks.json");
        let mut first = CronTask::new("first", "*/5 * * * *", "first");
        let mut duplicate = CronTask::new("second", "*/5 * * * *", "second");
        duplicate.id = first.id.clone();
        first.created_at = "2026-01-01T00:00:00Z".to_string();
        duplicate.created_at = "2026-01-01T00:00:01Z".to_string();
        let payload =
            serde_json::to_string(&vec![first, duplicate]).map_err(|error| error.to_string())?;
        std::fs::write(&path, payload).map_err(|error| error.to_string())?;
        let store = CronTaskStore::new().with_path(path);
        assert!(store.load_all().await.is_err());
        std::fs::remove_dir_all(&temp).map_err(|error| error.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod management_edit_tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn edit(name: &str) -> CronTaskEdit {
        CronTaskEdit {
            name: name.into(),
            cron_expr: "*/5 * * * *".into(),
            prompt: "更新 中文 👋".into(),
            timezone: None,
            metadata: None,
        }
    }

    #[tokio::test]
    async fn edit_cas_preserves_current_status_and_is_noop_without_changes() -> TestResult {
        let root = tempfile::tempdir()?;
        let path = root.path().join("tasks.json");
        let store = CronTaskStore::new().with_path(path.clone());
        let expected = store
            .add(CronTask::new("old", "*/5 * * * *", "old"))
            .await?;
        store
            .set_status(&expected.id, CronTaskStatus::Disabled)
            .await?;
        store
            .update_last_run(&expected.id, "latest old summary")
            .await?;
        let updated = store.edit(&expected, edit("新定义")).await?;
        assert_eq!(updated.id, expected.id);
        assert_eq!(updated.created_at, expected.created_at);
        assert_eq!(updated.status, CronTaskStatus::Disabled);
        assert_eq!(updated.control_revision, 2);
        assert_ne!(updated.definition_id, expected.definition_id);
        assert_eq!(updated.last_result, None);
        assert_eq!(updated.last_run_at, None);
        let bytes = std::fs::read(&path)?;
        let noop = store.edit(&updated, edit("新定义")).await?;
        assert_eq!(noop, updated);
        assert_eq!(std::fs::read(&path)?, bytes);
        assert!(matches!(
            store.edit(&expected, edit("stale")).await,
            Err(SchedulerEditError::DefinitionConflict)
        ));
        assert_eq!(std::fs::read(&path)?, bytes);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_and_exhausted_edits_do_not_write_partial_definitions() -> TestResult {
        let root = tempfile::tempdir()?;
        let path = root.path().join("tasks.json");
        let store = CronTaskStore::new().with_path(path.clone());
        let mut task = CronTask::new("max", "*/5 * * * *", "old");
        task.control_revision = u64::MAX;
        let expected = store.add(task).await?;
        let bytes = std::fs::read(&path)?;
        assert!(matches!(
            store.edit(&expected, edit("changed")).await,
            Err(SchedulerEditError::RevisionExhausted)
        ));
        let mut invalid = edit("invalid");
        invalid.cron_expr = "not a cron".into();
        assert!(matches!(
            store.edit(&expected, invalid).await,
            Err(SchedulerEditError::InvalidCron)
        ));
        assert_eq!(std::fs::read(&path)?, bytes);
        assert_eq!(store.get(&expected.id).await?, Some(expected));
        Ok(())
    }

    #[tokio::test]
    async fn legacy_definition_cas_uses_creation_identity_without_copying_status() -> TestResult {
        let root = tempfile::tempdir()?;
        let path = root.path().join("tasks.json");
        let expected = CronTask::new("legacy", "*/5 * * * *", "old");
        let mut current = expected.clone();
        current.status = CronTaskStatus::Disabled;
        current.control_revision = 9;
        std::fs::write(&path, serde_json::to_vec(&[current])?)?;
        let store = CronTaskStore::new().with_path(path);
        let updated = store.edit(&expected, edit("legacy changed")).await?;
        assert_eq!(updated.created_at, expected.created_at);
        assert_eq!(updated.status, CronTaskStatus::Disabled);
        assert_eq!(updated.control_revision, 10);
        assert!(!updated.definition_id.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn unknown_edit_commit_retains_poison_and_forbids_blind_retry() -> TestResult {
        let root = tempfile::tempdir()?;
        let store = CronTaskStore::new().with_path(root.path().join("tasks.json"));
        let expected = store
            .add(CronTask::new("old", "*/5 * * * *", "old"))
            .await?;
        store.inject_file_after_replace_reconcile_read_fault();
        assert!(matches!(
            store.edit(&expected, edit("maybe committed")).await,
            Err(SchedulerEditError::CommitOutcomeUnknown(_))
        ));
        assert!(store.is_authority_poisoned());
        assert!(matches!(
            store.edit(&expected, edit("must not retry")).await,
            Err(SchedulerEditError::AuthorityUnavailable(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn edit_applies_optional_timezone_and_metadata_and_validates_them() -> TestResult {
        let root = tempfile::tempdir()?;
        let path = root.path().join("tasks.json");
        let store = CronTaskStore::new().with_path(path.clone());
        let mut task = CronTask::new("editable", "0 9 * * 1", "old");
        task.timezone = "UTC".into();
        task.metadata = Some(serde_json::json!({"workspace_id": "ws-1"}));
        let expected = store.add(task).await?;

        // `None` keeps the existing timezone and host metadata.
        let preserved = store
            .edit(
                &expected,
                CronTaskEdit {
                    name: "renamed".into(),
                    cron_expr: "0 9 * * 1-5".into(),
                    prompt: "new".into(),
                    timezone: None,
                    metadata: None,
                },
            )
            .await?;
        assert_eq!(preserved.timezone, "UTC");
        assert_eq!(
            preserved.metadata,
            Some(serde_json::json!({"workspace_id": "ws-1"}))
        );
        assert_ne!(preserved.definition_id, expected.definition_id);

        // `Some` applies the new values; framework metadata stays opaque.
        let replaced_metadata = serde_json::json!({
            "workspace_id": "ws-2",
            "notification": {"channel": "im"}
        });
        let updated = store
            .edit(
                &preserved,
                CronTaskEdit {
                    name: "renamed".into(),
                    cron_expr: "0 9 * * 1-5".into(),
                    prompt: "new".into(),
                    timezone: Some("+08:00".into()),
                    metadata: Some(replaced_metadata.clone()),
                },
            )
            .await?;
        assert_eq!(updated.timezone, "+08:00");
        assert_eq!(updated.metadata, Some(replaced_metadata));

        let bytes = std::fs::read(&path)?;
        let noop = store
            .edit(
                &updated,
                CronTaskEdit {
                    name: "renamed".into(),
                    cron_expr: "0 9 * * 1-5".into(),
                    prompt: "new".into(),
                    timezone: None,
                    metadata: None,
                },
            )
            .await?;
        assert_eq!(noop, updated);
        assert_eq!(std::fs::read(&path)?, bytes);

        let invalid_timezone = store
            .edit(
                &updated,
                CronTaskEdit {
                    name: "bad timezone".into(),
                    cron_expr: "0 9 * * 1-5".into(),
                    prompt: "new".into(),
                    timezone: Some("Asia/Shanghai".into()),
                    metadata: None,
                },
            )
            .await;
        assert!(matches!(
            invalid_timezone,
            Err(SchedulerEditError::InvalidTimezone)
        ));
        assert_eq!(std::fs::read(&path)?, bytes);

        let invalid_weekday = store
            .edit(
                &updated,
                CronTaskEdit {
                    name: "bad weekday".into(),
                    cron_expr: "0 9 * * 8".into(),
                    prompt: "new".into(),
                    timezone: None,
                    metadata: None,
                },
            )
            .await;
        assert!(matches!(
            invalid_weekday,
            Err(SchedulerEditError::InvalidCron)
        ));
        assert_eq!(std::fs::read(&path)?, bytes);
        assert_eq!(store.get(&updated.id).await?, Some(updated));
        Ok(())
    }
}
