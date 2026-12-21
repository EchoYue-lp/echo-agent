#![cfg(feature = "sqlite")]

use echo_agent::scheduler::{
    SCHEDULE_DDL, SqliteScheduleStore, ensure_schedule_schema, open_schedule_store,
};
use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};

#[test]
fn sqlite_schedule_store_is_re_exported_through_the_scheduler_facade()
-> Result<(), Box<dyn std::error::Error>> {
    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "scheduler-facade-test",
        Some("workspace"),
    )?;
    ensure_schedule_schema(&database)?;
    assert!(SCHEDULE_DDL.contains("echo_agent_schedule"));
    assert!(SCHEDULE_DDL.contains("echo_agent_schedule_occurrence"));
    let store: SqliteScheduleStore =
        open_schedule_store(&database, "workspace")?.with_authoritative_definitions();
    assert_eq!(store.scope_id(), "workspace");
    assert_eq!(store.database().database_id(), database.database_id());
    Ok(())
}

use echo_agent::agent::CancellationToken;
use echo_agent::scheduler::{
    CronTask, CronTaskEdit, CronTaskStatus, DefinitionChange, DefinitionError, ExpectedDefinition,
    HOST_SNAPSHOT_FIELD, HostChange, ScheduleAdmissionHost, ScheduleInput, ScheduleOccurrenceDraft,
    SchedulerInvocation, SchedulerRunner, preview,
};
use std::sync::{Arc, Mutex};

struct SnapshotHost;

impl ScheduleAdmissionHost for SnapshotHost {
    fn snapshot(
        &self,
        _transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
        _scope: &str,
        draft: &ScheduleOccurrenceDraft,
    ) -> Result<Option<serde_json::Value>, DefinitionError> {
        Ok(Some(serde_json::json!({
            "binding_revision": 8,
            "task_id": draft.schedule_id,
        })))
    }
}

#[tokio::test]
async fn independent_consumer_uses_typed_preview_and_versioned_definition_transaction()
-> Result<(), Box<dyn std::error::Error>> {
    // Typed preview is reachable through the echo_agent scheduler facade.
    let now =
        chrono::DateTime::parse_from_rfc3339("2026-12-18T00:00:00Z")?.with_timezone(&chrono::Utc);
    let cron_preview = preview(ScheduleInput::Cron("0 9 * * 1"), "UTC", now)?;
    assert_eq!(
        cron_preview.next_utc.to_rfc3339(),
        "2026-12-21T09:00:00+00:00"
    );
    assert_eq!(cron_preview.offset_seconds, 0);
    let interval = preview(ScheduleInput::EveryMinutes(30), "UTC", now)?;
    assert_eq!(interval.cron_expr, "*/30 * * * *");
    assert!(matches!(
        preview(ScheduleInput::EveryMinutes(90), "UTC", now),
        Err(echo_agent::scheduler::PreviewError::UnsupportedInterval { minutes: 90 })
    ));

    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "scheduler-consumer",
        Some("workspace"),
    )?;
    let store = open_schedule_store(&database, "workspace")?;
    let fire: echo_agent::scheduler::OccurrenceFireFn =
        Arc::new(|_invocation| Box::pin(async { Ok("done".to_string()) }));
    let runner = SchedulerRunner::new_with_sqlite_definitions(
        store,
        CancellationToken::new(),
        fire,
        Some(Arc::new(SnapshotHost)),
    )
    .await?;
    let cancel = CancellationToken::new();

    let mut task = CronTask::new("consumer task", "0 9 * * *", "first prompt");
    task.id = "consumer-task".to_string();
    task.status = CronTaskStatus::Disabled;
    let created = runner
        .compare_and_apply(DefinitionChange::Create(task), cancel.clone(), {
            |_tx, _scope, before, proposed| {
                assert!(before.is_none());
                assert!(proposed.is_some());
                Ok((HostChange::Unchanged, ()))
            }
        })
        .await?
        .current
        .ok_or("create returned no current task")?;

    let updated = runner
        .compare_and_apply(
            DefinitionChange::Update {
                expected: ExpectedDefinition::from_task(&created),
                edit: Some(CronTaskEdit {
                    name: "consumer task".into(),
                    cron_expr: "0 9 * * *".into(),
                    prompt: "second prompt".into(),
                    timezone: None,
                    metadata: None,
                }),
                status: Some(CronTaskStatus::Enabled),
            },
            cancel,
            |_tx, _scope, _before, _proposed| Ok((HostChange::Unchanged, ())),
        )
        .await?
        .current
        .ok_or("update returned no current task")?;
    assert_eq!(updated.control_revision, 1);
    assert_ne!(updated.definition_id, created.definition_id);
    assert_eq!(runner.list_tasks().await.len(), 1);
    assert_eq!(runner.list_tasks().await[0].prompt, "second prompt");
    Ok(())
}

#[tokio::test]
async fn independent_consumer_observes_host_snapshot_through_the_callback_invocation()
-> Result<(), Box<dyn std::error::Error>> {
    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "scheduler-consumer-snapshot",
        Some("workspace"),
    )?;
    let seen: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
    let seen_for_fire = Arc::clone(&seen);
    let fire: echo_agent::scheduler::OccurrenceFireFn =
        Arc::new(move |invocation: SchedulerInvocation| {
            let snapshot = invocation.host_snapshot().cloned();
            let seen = Arc::clone(&seen_for_fire);
            Box::pin(async move {
                if let Ok(mut guard) = seen.lock() {
                    *guard = snapshot;
                }
                Ok("done".to_string())
            })
        });
    let runner = SchedulerRunner::new_with_sqlite_definitions(
        open_schedule_store(&database, "workspace")?,
        CancellationToken::new(),
        fire,
        Some(Arc::new(SnapshotHost)),
    )
    .await?;
    let cancel = CancellationToken::new();
    let mut task = CronTask::new("snapshot task", "0 9 * * *", "prompt");
    task.id = "snapshot-task".to_string();
    task.status = CronTaskStatus::Enabled;
    let created = runner
        .compare_and_apply(
            DefinitionChange::Create(task),
            cancel,
            |_tx, _scope, _, _| Ok((HostChange::Unchanged, ())),
        )
        .await?
        .current
        .ok_or("create returned no current task")?;
    let receipt = runner
        .run_once_if_current(ExpectedDefinition::from_task(&created))
        .await?;
    assert_eq!(receipt.result, "done");
    let snapshot = seen
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .ok_or("callback did not observe the host snapshot")?;
    assert_eq!(
        snapshot.get("binding_revision"),
        Some(&serde_json::json!(8))
    );
    assert_eq!(
        snapshot.get("task_id"),
        Some(&serde_json::json!("snapshot-task"))
    );
    assert!(snapshot.get(HOST_SNAPSHOT_FIELD).is_none());
    Ok(())
}
