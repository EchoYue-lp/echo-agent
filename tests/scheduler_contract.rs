//! Independent default-configuration consumer for the scheduler seam.
//!
//! Compiled without the `sqlite` feature as well as with it: the typed preview
//! contract, the timezone parser and the legacy `CronTask` API must all be
//! usable from the bare `echo_agent` facade (no `echo-agent-cli`, no SQLite).

use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use echo_agent::scheduler::{
    CronTask, PreviewError, ScheduleInput, ScheduleKind, TaskTimezone, preview,
};

fn utc(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Result<DateTime<Utc>, Box<dyn std::error::Error>> {
    Utc.with_ymd_and_hms(year, month, day, hour, minute, second)
        .single()
        .ok_or_else(|| "invalid fixed test instant".into())
}

#[test]
fn typed_preview_is_available_in_the_default_configuration()
-> Result<(), Box<dyn std::error::Error>> {
    let now = utc(2026, 12, 18, 0, 0, 0)?;

    let monday = preview(ScheduleInput::Cron("0 9 * * 1"), "UTC", now)?;
    assert_eq!(monday.kind, ScheduleKind::Cron);
    assert_eq!(monday.kind.as_str(), "cron");
    assert_eq!(monday.cron_expr, "0 9 * * 1");
    assert_eq!(monday.next_utc, utc(2026, 12, 21, 9, 0, 0)?);
    assert_eq!(monday.offset_seconds, 0);

    let once = preview(ScheduleInput::At("2099-01-02T03:04:05"), "UTC", now)?;
    assert_eq!(once.kind, ScheduleKind::Once);
    assert_eq!(once.cron_expr, "5 4 3 2 1 * 2099");
    assert_eq!(once.next_utc, utc(2099, 1, 2, 3, 4, 5)?);

    let interval = preview(ScheduleInput::EveryMinutes(120), "UTC", now)?;
    assert_eq!(interval.kind, ScheduleKind::Interval);
    assert_eq!(interval.cron_expr, "0 */2 * * *");
    assert_eq!(interval.next_utc, utc(2026, 12, 18, 2, 0, 0)?);

    assert_eq!(
        preview(ScheduleInput::EveryMinutes(90), "UTC", now),
        Err(PreviewError::UnsupportedInterval { minutes: 90 })
    );
    assert_eq!(
        preview(ScheduleInput::Cron("0 9 * * 8"), "UTC", now),
        Err(PreviewError::InvalidCron)
    );
    assert_eq!(
        preview(ScheduleInput::Cron("0 9 * * *"), "Asia/Shanghai", now),
        Err(PreviewError::InvalidTimezone)
    );

    assert!(matches!(
        TaskTimezone::parse("+08:00"),
        Some(TaskTimezone::Fixed(offset)) if offset.local_minus_utc() == 8 * 3600
    ));
    assert!(TaskTimezone::parse("Asia/Shanghai").is_none());
    let local = TaskTimezone::parse("+08:00").ok_or("missing fixed offset")?;
    assert_eq!(local.offset_seconds_at(now), 8 * 3600);
    assert_eq!(local.local_datetime(now).hour(), 8);
    Ok(())
}

#[test]
fn legacy_cron_task_methods_still_share_the_same_timezone_parser()
-> Result<(), Box<dyn std::error::Error>> {
    let now = utc(2026, 12, 18, 0, 0, 0)?;
    let mut task = CronTask::new("legacy", "0 9 * * 1", "prompt");
    task.timezone = "UTC".to_string();
    assert!(task.validate_cron());
    assert!(task.validate_timezone());
    assert_eq!(task.next_run_after(&now), Some(utc(2026, 12, 21, 9, 0, 0)?));

    let preview = preview(ScheduleInput::Cron("0 9 * * 1"), "UTC", now)?;
    assert_eq!(task.next_run_after(&now), Some(preview.next_utc));

    let mut invalid = CronTask::new("invalid", "0 9 * * *", "prompt");
    invalid.timezone = "Asia/Shanghai".to_string();
    assert!(!invalid.validate_timezone());
    invalid.timezone = "UTC".to_string();
    invalid.cron_expr = "not a cron".to_string();
    assert!(!invalid.validate_cron());
    Ok(())
}

/// DST behaviour is exercised in a dedicated test thread: `TZ` is process-wide
/// and `chrono::Local` caches per thread, so no other test in this binary may
/// depend on the host local timezone.
#[cfg(unix)]
#[test]
fn local_dst_gap_and_overlap_require_an_explicit_offset() -> Result<(), Box<dyn std::error::Error>>
{
    let previous = std::env::var("TZ").ok();
    // US Eastern POSIX rule: DST starts second Sunday of March (02:00 -> 03:00)
    // and ends first Sunday of November (02:00 -> 01:00).
    unsafe {
        std::env::set_var("TZ", "EST5EDT,M3.2.0,M11.1.0");
    }
    let now = utc(2026, 3, 1, 0, 0, 0)?;
    let gap = preview(ScheduleInput::At("2026-03-08T02:30:00"), "local", now);
    let overlap = preview(ScheduleInput::At("2026-11-01T01:30:00"), "local", now);
    let unambiguous = preview(ScheduleInput::At("2026-03-08T03:30:00"), "local", now);
    let offset_into_overlap = preview(ScheduleInput::At("2026-11-01T01:30:00-04:00"), "local", now);
    // After 2026-03-08T00:00Z (= 2026-03-07 19:00 EST), the next 02:30 local
    // wall time is the nonexistent one on the DST gap day and must be skipped.
    let gap_now = utc(2026, 3, 8, 0, 0, 0)?;
    let cron_gap = preview(ScheduleInput::Cron("30 2 * * *"), "local", gap_now);
    match previous {
        Some(value) => unsafe { std::env::set_var("TZ", value) },
        None => unsafe { std::env::remove_var("TZ") },
    }

    assert_eq!(gap, Err(PreviewError::NonexistentLocalTime));
    assert_eq!(overlap, Err(PreviewError::AmbiguousLocalTime));

    let unambiguous = unambiguous?;
    assert_eq!(unambiguous.timezone, "local");
    assert_eq!(unambiguous.next_utc, utc(2026, 3, 8, 7, 30, 0)?);
    assert_eq!(unambiguous.next_local.hour(), 3);
    assert_eq!(unambiguous.offset_seconds, -4 * 3600);

    let offset_into_overlap = offset_into_overlap?;
    // The requested local wall time is ambiguous; the exact instant is stored
    // as a UTC seven-field expression and still displayed in the requested zone.
    assert_eq!(offset_into_overlap.timezone, "UTC");
    assert_eq!(offset_into_overlap.display_timezone, "local");
    assert_eq!(offset_into_overlap.cron_expr, "0 30 5 1 11 * 2026");
    assert_eq!(offset_into_overlap.next_utc, utc(2026, 11, 1, 5, 30, 0)?);
    assert_eq!(offset_into_overlap.next_local.hour(), 1);
    assert_eq!(offset_into_overlap.offset_seconds, -4 * 3600);

    // The cron evaluator skips the nonexistent local 02:30 on the DST gap day.
    let cron_gap = cron_gap?;
    assert_eq!(cron_gap.next_utc, utc(2026, 3, 9, 6, 30, 0)?);
    assert_eq!(cron_gap.next_local.day(), 9);
    Ok(())
}
