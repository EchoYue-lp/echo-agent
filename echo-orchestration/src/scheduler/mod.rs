//! Task scheduler — cron-based and interval-based task scheduling.
//!
//! Provides [`CronTask`] definitions, [`CronTaskStore`] for persistence,
//! and [`SchedulerRunner`] for periodic execution.
//!
//! Cron weekdays use standard cron numbering (`0`/`7` = Sunday, `1` = Monday)
//! and are normalized before the internal cron parser sees them. A task may
//! select a `local`, `UTC`/`Z` or fixed `±HH:MM` timezone; `next_run` evaluates
//! the expression in that timezone and returns UTC. `CronTask::metadata` is
//! opaque host data that the framework stores without interpreting it.
//! With the `sqlite` feature, [`SqliteScheduleStore`] implements
//! [`ScheduleStore`] on the shared `echo_state` SQLite foundation.
//!
//! # Example
//!
//! ```rust,ignore
//! use echo_orchestration::scheduler::{
//!     CronTask, CronTaskStore, OccurrenceFireFn, SchedulerRunner,
//! };
//! use std::sync::Arc;
//! use tokio_util::sync::CancellationToken;
//!
//! let store = CronTaskStore::new();
//! store.add(CronTask::new("daily-report", "0 9 * * *", "Generate daily report")).await?;
//!
//! let cancel = CancellationToken::new();
//! let fire: OccurrenceFireFn = Arc::new(|invocation| {
//!     Box::pin(async move {
//!         // Use occurrence_id as the idempotency key for external effects.
//!         println!("Firing: {}", invocation.occurrence_id);
//!         Ok(format!("Executed: {}", invocation.task.name))
//!     })
//! });
//! let runner = SchedulerRunner::new_with_occurrence_context(store, cancel, fire).await?;
//! runner.spawn();
//! ```

mod cron_task;
#[cfg(feature = "sqlite")]
mod definition_sqlite;
mod runner;
#[cfg(feature = "sqlite")]
mod schedule_sqlite;
mod schedule_store;
mod timezone;

pub use cron_task::{
    CronTask, CronTaskEdit, CronTaskStatus, CronTaskStore, LastRunUpdate, SchedulerEditError,
};
#[cfg(feature = "sqlite")]
pub use definition_sqlite::{
    DefinitionChange, DefinitionError, DefinitionReceipt, ExpectedDefinition, HOST_SNAPSHOT_FIELD,
    HostChange, ScheduleAdmissionHost, SqliteDefinitionStore,
};
pub use runner::{
    FireFn, OccurrenceFireFn, SCHEDULER_HISTORY_DEFAULT_LIMIT, SCHEDULER_HISTORY_MAX_LIMIT,
    SchedulerCommitOutcome, SchedulerHandle, SchedulerHistoryCursor, SchedulerHistoryEvent,
    SchedulerHistoryPage, SchedulerHistoryReadError, SchedulerHistoryRecord, SchedulerInvocation,
    SchedulerManualCause, SchedulerManualError, SchedulerManualReceipt, SchedulerOccurrenceRef,
    SchedulerOccurrenceSnapshot, SchedulerRunner, SchedulerSettlementRecord, SchedulerStoreFailure,
    SchedulerTrigger,
};
#[cfg(feature = "sqlite")]
pub use schedule_sqlite::{
    SCHEDULE_DDL, SqliteScheduleStore, SqliteScheduleTables, ensure_schedule_schema,
    open_schedule_store,
};
pub use schedule_store::{
    InMemoryScheduleStore, ScheduleAdmission, ScheduleClaim, ScheduleConfig, ScheduleOccurrence,
    ScheduleOccurrenceDraft, ScheduleOccurrenceRecord, ScheduleOccurrenceStatus,
    ScheduleSettlement, ScheduleStore, ScheduleStoreError, definition_generation,
    scheduled_occurrence_id,
};
pub use timezone::{
    DEFAULT_TIMEZONE, PreviewError, ScheduleInput, ScheduleKind, SchedulePreview, TaskTimezone,
    preview,
};
