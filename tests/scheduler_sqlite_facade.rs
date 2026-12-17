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
