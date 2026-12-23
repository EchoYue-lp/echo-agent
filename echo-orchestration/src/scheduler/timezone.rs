//! Task timezone parsing and the typed schedule preview contract.
//!
//! `CronTask::cron_expr` is evaluated in `CronTask::timezone`. Both the
//! validation helpers used by `CronTask` and [`preview`] share the single
//! timezone parser and cron normalizer in this module, so a preview can never
//! disagree with what the runner will later evaluate.
//!
//! [`preview`] accepts the three mutually exclusive schedule inputs:
//! [`ScheduleInput::Cron`] (a cron expression), [`ScheduleInput::At`] (an
//! absolute one-off instant) and [`ScheduleInput::EveryMinutes`] (an aligned
//! fixed interval), and returns the expression/timezone to persist together
//! with the next UTC/local instant and its offset.
//!
//! The accepted timezone syntax is unchanged from `CronTask`:
//!
//! - `"local"` (exact lowercase) — the host local timezone via `chrono::Local`;
//! - `"UTC"` / `"Z"` (case-insensitive);
//! - a fixed offset `±HH:MM` or `UTC±HH:MM` within `-12:00..=+14:00`.
//!
//! IANA names such as `Asia/Shanghai` are rejected; no timezone dependency is
//! added. Fixed offsets are deterministic and are the recommended choice for
//! tasks that must not move across a host timezone or DST transition.

use chrono::{
    DateTime, Datelike, FixedOffset, Local, LocalResult, NaiveDateTime, TimeZone, Timelike, Utc,
};
use cron::Schedule;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Default task timezone used by `CronTask::new` and legacy records.
pub const DEFAULT_TIMEZONE: &str = "local";
const MIN_FIXED_OFFSET_SECONDS: i32 = -12 * 3600;
const MAX_FIXED_OFFSET_SECONDS: i32 = 14 * 3600;

/// Supported one-off input formats without an explicit offset.
const NAIVE_AT_FORMATS: [&str; 4] = [
    "%Y-%m-%dT%H:%M:%S",
    "%Y-%m-%dT%H:%M",
    "%Y-%m-%d %H:%M:%S",
    "%Y-%m-%d %H:%M",
];

/// The `cron` crate only accepts years in `1970..=2100`.
const CRON_MIN_YEAR: i32 = 1970;
const CRON_MAX_YEAR: i32 = 2100;

/// Parsed task timezone used for cron evaluation and previews.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskTimezone {
    Local,
    Utc,
    Fixed(FixedOffset),
}

impl TaskTimezone {
    /// Parse the same timezone syntax accepted by `CronTask::timezone`.
    pub fn parse(value: &str) -> Option<Self> {
        if value == DEFAULT_TIMEZONE {
            return Some(Self::Local);
        }
        if value.eq_ignore_ascii_case("utc") || value.eq_ignore_ascii_case("z") {
            return Some(Self::Utc);
        }
        parse_fixed_offset_value(value).map(Self::Fixed)
    }

    /// UTC offset in seconds at one instant (may differ over DST for `local`).
    pub fn offset_seconds_at(&self, instant: DateTime<Utc>) -> i32 {
        match self {
            Self::Local => instant.with_timezone(&Local).offset().local_minus_utc(),
            Self::Utc => 0,
            Self::Fixed(offset) => offset.local_minus_utc(),
        }
    }

    /// Project one UTC instant into this timezone as a fixed-offset datetime.
    pub fn local_datetime(&self, instant: DateTime<Utc>) -> DateTime<FixedOffset> {
        match self {
            Self::Local => instant.with_timezone(&Local).fixed_offset(),
            Self::Utc => instant.fixed_offset(),
            Self::Fixed(offset) => instant.with_timezone(offset),
        }
    }

    /// First cron occurrence strictly after `after`, evaluated in this zone.
    pub(super) fn next_after(
        &self,
        schedule: &Schedule,
        after: &DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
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

/// Compatibility wrapper for `CronTask`'s original private parser; it shares
/// the exact same `TaskTimezone::parse` implementation as previews.
pub(super) fn parse_timezone(value: &str) -> Option<TaskTimezone> {
    TaskTimezone::parse(value)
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
pub(super) fn normalize_cron_expression(expression: &str) -> Option<String> {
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

/// The three mutually exclusive schedule inputs accepted by [`preview`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleInput<'a> {
    /// A standard cron expression (5/6/7 fields, standard weekday numbering).
    Cron(&'a str),
    /// One-off ISO-8601 local time in the explicit timezone, or RFC 3339 with offset.
    At(&'a str),
    /// Aligned interval in whole minutes (whole minutes/hours only).
    EveryMinutes(u64),
}

impl ScheduleInput<'_> {
    /// Kind of this input, matching the existing `schedule_kind` metadata values.
    pub fn kind(self) -> ScheduleKind {
        match self {
            Self::Cron(_) => ScheduleKind::Cron,
            Self::At(_) => ScheduleKind::Once,
            Self::EveryMinutes(_) => ScheduleKind::Interval,
        }
    }
}

/// Schedule kind, matching the existing lower-case `schedule_kind` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleKind {
    Cron,
    Once,
    Interval,
}

impl ScheduleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cron => "cron",
            Self::Once => "once",
            Self::Interval => "interval",
        }
    }
}

/// Typed result of [`preview`]: what to persist and when it fires next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SchedulePreview {
    /// Kind of the input, matching `ScheduleKind::as_str` metadata values.
    pub kind: ScheduleKind,
    /// Expression to persist as `CronTask::cron_expr`.
    ///
    /// For `Cron` this is the caller's trimmed expression; for `At` it is a
    /// 7-field one-off expression; for `EveryMinutes` it is an aligned cron.
    pub cron_expr: String,
    /// Timezone to persist as `CronTask::timezone`.
    ///
    /// This is normally the requested timezone. It is `"UTC"` when an
    /// offset-bearing `at` falls on an ambiguous local wall time and is stored
    /// as an explicit UTC seven-field expression instead.
    pub timezone: String,
    /// Requested timezone used to project `next_local` and `offset_seconds`.
    pub display_timezone: String,
    /// First occurrence strictly after `now_utc`.
    pub next_utc: DateTime<Utc>,
    /// Same instant in `display_timezone`.
    pub next_local: DateTime<FixedOffset>,
    /// UTC offset in seconds of `next_local`.
    pub offset_seconds: i32,
}

/// Typed preview rejection. `Invalid*` means the input could never be used;
/// `Expired` means it is valid but has no future occurrence after `now_utc`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PreviewError {
    InvalidCron,
    InvalidTimezone,
    InvalidAt,
    UnsupportedInterval {
        minutes: u64,
    },
    /// The local wall time does not exist (DST gap); require an explicit offset.
    NonexistentLocalTime,
    /// The local wall time occurs twice (DST overlap); require an explicit offset.
    AmbiguousLocalTime,
    /// Valid input without a future occurrence after `now_utc`.
    Expired,
    /// Valid input that cannot be represented by the cron grammar (year range).
    OutOfRange,
}

impl fmt::Display for PreviewError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCron => formatter.write_str("invalid cron expression"),
            Self::InvalidTimezone => formatter.write_str("invalid timezone"),
            Self::InvalidAt => formatter.write_str("invalid one-off time"),
            Self::UnsupportedInterval { minutes } => write!(
                formatter,
                "unsupported interval of {minutes} minutes; use a whole minute/hour interval or a cron expression"
            ),
            Self::NonexistentLocalTime => formatter
                .write_str("local time does not exist on a DST boundary; use an explicit offset"),
            Self::AmbiguousLocalTime => formatter
                .write_str("local time is ambiguous on a DST boundary; use an explicit offset"),
            Self::Expired => formatter.write_str("schedule has no future occurrence"),
            Self::OutOfRange => {
                formatter.write_str("one-off time is outside the supported year range")
            }
        }
    }
}

impl std::error::Error for PreviewError {}

fn parse_naive_at(value: &str) -> Option<NaiveDateTime> {
    NAIVE_AT_FORMATS
        .into_iter()
        .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())
}

fn resolve_naive_in_zone(
    naive: NaiveDateTime,
    zone: TaskTimezone,
) -> Result<DateTime<Utc>, PreviewError> {
    match zone {
        TaskTimezone::Local => match Local.from_local_datetime(&naive) {
            LocalResult::Single(value) => Ok(value.with_timezone(&Utc)),
            LocalResult::Ambiguous(_, _) => Err(PreviewError::AmbiguousLocalTime),
            LocalResult::None => Err(PreviewError::NonexistentLocalTime),
        },
        TaskTimezone::Utc => Ok(Utc.from_utc_datetime(&naive)),
        TaskTimezone::Fixed(offset) => offset
            .from_local_datetime(&naive)
            .single()
            .map(|value| value.with_timezone(&Utc))
            .ok_or(PreviewError::InvalidAt),
    }
}

fn format_cron_at(wall: NaiveDateTime) -> String {
    format!(
        "{} {} {} {} {} * {}",
        wall.second(),
        wall.minute(),
        wall.hour(),
        wall.day(),
        wall.month(),
        wall.year()
    )
}

fn next_for(expression: &str, zone: TaskTimezone, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let normalized = normalize_cron_expression(expression)?;
    let schedule = Schedule::from_str(&normalized).ok()?;
    zone.next_after(&schedule, &after)
}

fn interval_expression(minutes: u64) -> Result<String, PreviewError> {
    if minutes == 0 {
        return Err(PreviewError::UnsupportedInterval { minutes });
    }
    if minutes <= 60 && 60 % minutes == 0 {
        return Ok(match minutes {
            1 => "* * * * *".to_string(),
            60 => "0 * * * *".to_string(),
            value => format!("*/{value} * * * *"),
        });
    }
    if minutes.is_multiple_of(60) {
        let hours = minutes / 60;
        if hours <= 24 && 24 % hours == 0 {
            return Ok(match hours {
                1 => "0 * * * *".to_string(),
                24 => "0 0 * * *".to_string(),
                value => format!("0 */{value} * * *"),
            });
        }
    }
    Err(PreviewError::UnsupportedInterval { minutes })
}

fn preview_cron(
    expression: &str,
    timezone: &str,
    zone: TaskTimezone,
    now_utc: DateTime<Utc>,
) -> Result<SchedulePreview, PreviewError> {
    let trimmed = expression.trim();
    let normalized = normalize_cron_expression(trimmed).ok_or(PreviewError::InvalidCron)?;
    let schedule = Schedule::from_str(&normalized).map_err(|_| PreviewError::InvalidCron)?;
    let next_utc = zone
        .next_after(&schedule, &now_utc)
        .ok_or(PreviewError::Expired)?;
    let next_local = zone.local_datetime(next_utc);
    Ok(SchedulePreview {
        kind: ScheduleKind::Cron,
        cron_expr: trimmed.to_string(),
        timezone: timezone.to_string(),
        display_timezone: timezone.to_string(),
        next_utc,
        next_local,
        offset_seconds: next_local.offset().local_minus_utc(),
    })
}

fn preview_interval(
    minutes: u64,
    timezone: &str,
    zone: TaskTimezone,
    now_utc: DateTime<Utc>,
) -> Result<SchedulePreview, PreviewError> {
    let cron_expr = interval_expression(minutes)?;
    let next_utc = next_for(&cron_expr, zone, now_utc).ok_or(PreviewError::Expired)?;
    let next_local = zone.local_datetime(next_utc);
    Ok(SchedulePreview {
        kind: ScheduleKind::Interval,
        cron_expr,
        timezone: timezone.to_string(),
        display_timezone: timezone.to_string(),
        next_utc,
        next_local,
        offset_seconds: next_local.offset().local_minus_utc(),
    })
}

fn preview_at(
    value: &str,
    timezone: &str,
    zone: TaskTimezone,
    now_utc: DateTime<Utc>,
) -> Result<SchedulePreview, PreviewError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(PreviewError::InvalidAt);
    }
    let (instant, absolute) = match DateTime::parse_from_rfc3339(trimmed) {
        Ok(parsed) => (parsed.with_timezone(&Utc), true),
        Err(_) => {
            let naive = parse_naive_at(trimmed).ok_or(PreviewError::InvalidAt)?;
            (resolve_naive_in_zone(naive, zone)?, false)
        }
    };
    if instant.timestamp_subsec_nanos() != 0 {
        // A cron expression only carries second precision; never silently drop it.
        return Err(PreviewError::InvalidAt);
    }
    if instant <= now_utc {
        return Err(PreviewError::Expired);
    }
    if !(CRON_MIN_YEAR..=CRON_MAX_YEAR).contains(&instant.year()) {
        return Err(PreviewError::OutOfRange);
    }
    let next_local = zone.local_datetime(instant);
    let wall = next_local.naive_local();
    let expressible = match zone {
        TaskTimezone::Local => Local
            .from_local_datetime(&wall)
            .single()
            .is_some_and(|resolved| resolved.with_timezone(&Utc) == instant),
        TaskTimezone::Utc | TaskTimezone::Fixed(_) => true,
    };
    let (cron_expr, stored_timezone) = if expressible {
        (format_cron_at(wall), timezone.to_string())
    } else if absolute {
        // The requested local wall time is ambiguous and the cron grammar cannot
        // select one of the two instants. Persist the exact instant as a UTC
        // seven-field expression and keep the requested zone for display.
        (format_cron_at(instant.naive_utc()), "UTC".to_string())
    } else {
        // A naive local time was already required to resolve uniquely above.
        return Err(PreviewError::AmbiguousLocalTime);
    };
    let stored_zone = TaskTimezone::parse(&stored_timezone).ok_or(PreviewError::InvalidTimezone)?;
    // Verify from `instant - 1s`, not from `now_utc`. cron 0.12.1's
    // `next_after` builds the first year's month range from the `after` month:
    // for a seven-field expression with an explicit future year whose month is
    // earlier than `now_utc`'s month, that only allowed year is consumed with
    // an empty month range and `None` is returned. Starting one second before
    // the target makes `initial_datetime == instant`, so the month is the
    // target month; the check is exact and still rejects any mismatch.
    // `instant > now_utc`, second precision and the year range are checked above.
    let verify_after = instant - chrono::Duration::seconds(1);
    if next_for(&cron_expr, stored_zone, verify_after) != Some(instant) {
        return Err(PreviewError::InvalidAt);
    }
    Ok(SchedulePreview {
        kind: ScheduleKind::Once,
        cron_expr,
        timezone: stored_timezone,
        display_timezone: timezone.to_string(),
        next_utc: instant,
        next_local,
        offset_seconds: next_local.offset().local_minus_utc(),
    })
}

/// Validate one schedule input and compute its normalized form and next instant.
///
/// The returned `next_utc` is strictly later than `now_utc`. `Expired` is
/// distinct from `Invalid*`: a syntactically valid expression with no future
/// occurrence is expired, not invalid. `At` inputs without an offset are
/// interpreted in the explicit `timezone`; a local wall time that is ambiguous
/// or nonexistent on a DST boundary is rejected (`AmbiguousLocalTime` /
/// `NonexistentLocalTime`) instead of being moved silently. An offset-bearing
/// `At` whose requested local wall time is ambiguous is persisted as an
/// explicit UTC seven-field expression (`preview.timezone == "UTC"`, with
/// `display_timezone`/`next_local` still in the requested zone).
pub fn preview(
    input: ScheduleInput<'_>,
    timezone: &str,
    now_utc: DateTime<Utc>,
) -> Result<SchedulePreview, PreviewError> {
    let zone = TaskTimezone::parse(timezone).ok_or(PreviewError::InvalidTimezone)?;
    match input {
        ScheduleInput::Cron(expression) => preview_cron(expression, timezone, zone, now_utc),
        ScheduleInput::At(value) => preview_at(value, timezone, zone, now_utc),
        ScheduleInput::EveryMinutes(minutes) => preview_interval(minutes, timezone, zone, now_utc),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> DateTime<Utc> {
        match Utc.with_ymd_and_hms(year, month, day, hour, minute, second) {
            LocalResult::Single(value) => value,
            other => panic!("invalid fixed test instant: {other:?}"),
        }
    }

    fn now() -> DateTime<Utc> {
        utc(2026, 12, 18, 0, 0, 0)
    }

    // 使用隔离子进程的本地时区，不修改并发测试进程的 TZ。
    #[cfg(unix)]
    #[test]
    fn local_preview_rejects_dst_gap_and_overlap_and_preserves_explicit_instants()
    -> Result<(), Box<dyn std::error::Error>> {
        const CHILD: &str = "ECHO_PREVIEW_DST_FIXTURE";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "local_preview_rejects_dst_gap_and_overlap_and_preserves_explicit_instants",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .env("TZ", "America/New_York")
                .output()?;
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        let fixed = utc(2026, 1, 1, 0, 0, 0);
        assert_eq!(
            preview(ScheduleInput::At("2026-03-08T02:30:00"), "local", fixed).err(),
            Some(PreviewError::NonexistentLocalTime)
        );
        assert_eq!(
            preview(ScheduleInput::At("2026-11-01T01:30:00"), "local", fixed).err(),
            Some(PreviewError::AmbiguousLocalTime)
        );
        for (at, hour) in [
            ("2026-11-01T01:30:00-04:00", 5),
            ("2026-11-01T01:30:00-05:00", 6),
        ] {
            let planned = preview(ScheduleInput::At(at), "local", fixed)?;
            assert_eq!(planned.next_utc, utc(2026, 11, 1, hour, 30, 0));
            assert_eq!(planned.timezone, "UTC");
        }
        Ok(())
    }

    #[test]
    fn preview_cron_is_strictly_after_now_and_uses_standard_weekdays() {
        let monday = preview(ScheduleInput::Cron("0 9 * * 1"), "UTC", now()).expect("preview");
        assert_eq!(monday.kind, ScheduleKind::Cron);
        assert_eq!(monday.kind.as_str(), "cron");
        assert_eq!(monday.cron_expr, "0 9 * * 1");
        assert_eq!(monday.timezone, "UTC");
        assert_eq!(monday.display_timezone, "UTC");
        assert_eq!(monday.next_utc, utc(2026, 12, 21, 9, 0, 0));
        assert_eq!(monday.next_local, utc(2026, 12, 21, 9, 0, 0).fixed_offset());
        assert_eq!(monday.offset_seconds, 0);

        let sunday_zero = preview(ScheduleInput::Cron("0 9 * * 0"), "UTC", now()).expect("preview");
        let sunday_seven =
            preview(ScheduleInput::Cron("0 9 * * 7"), "UTC", now()).expect("preview");
        let sunday_name =
            preview(ScheduleInput::Cron("0 9 * * SUN"), "UTC", now()).expect("preview");
        assert_eq!(sunday_zero.next_utc, sunday_seven.next_utc);
        assert_eq!(sunday_zero.next_utc, sunday_name.next_utc);
        assert_eq!(sunday_zero.next_utc, utc(2026, 12, 20, 9, 0, 0));

        // Strictly after: an exact boundary is not repeated.
        let boundary = utc(2026, 12, 21, 9, 0, 0);
        let after = preview(ScheduleInput::Cron("0 9 * * 1"), "UTC", boundary).expect("preview");
        assert_eq!(after.next_utc, utc(2026, 12, 28, 9, 0, 0));
    }

    #[test]
    fn preview_cron_projects_the_next_instant_in_a_fixed_offset() {
        let preview = preview(ScheduleInput::Cron("0 9 * * *"), "+08:00", now()).expect("preview");
        assert_eq!(preview.next_utc, utc(2026, 12, 18, 1, 0, 0));
        // DateTime equality compares instants: 09:00+08:00 == 01:00Z.
        assert_eq!(
            preview.next_local,
            utc(2026, 12, 18, 1, 0, 0).fixed_offset()
        );
        assert_eq!(preview.offset_seconds, 8 * 3600);
        assert_eq!(preview.timezone, "+08:00");
        assert_eq!(preview.next_local.offset().local_minus_utc(), 8 * 3600);
        assert_eq!(preview.next_local.hour(), 9);
    }

    #[test]
    fn preview_distinguishes_invalid_cron_from_expired() {
        assert_eq!(
            preview(ScheduleInput::Cron("not a cron"), "UTC", now()),
            Err(PreviewError::InvalidCron)
        );
        assert_eq!(
            preview(ScheduleInput::Cron("0 9 * * 8"), "UTC", now()),
            Err(PreviewError::InvalidCron)
        );
        // Syntactically valid but no date matches February 30.
        assert_eq!(
            preview(ScheduleInput::Cron("0 0 30 2 *"), "UTC", now()),
            Err(PreviewError::Expired)
        );
        // A single-year expression in the past is expired, not invalid.
        assert_eq!(
            preview(ScheduleInput::Cron("0 0 9 1 1 * 2020"), "UTC", now()),
            Err(PreviewError::Expired)
        );
        // A leap day rolls to the next leap year.
        let leap = preview(ScheduleInput::Cron("0 0 29 2 *"), "UTC", now()).expect("preview");
        assert_eq!(leap.next_utc, utc(2028, 2, 29, 0, 0, 0));
    }

    #[test]
    fn preview_accepts_only_the_existing_timezone_syntax() {
        for valid in [
            "local",
            "UTC",
            "utc",
            "Z",
            "z",
            "+08:00",
            "UTC-12:00",
            "UTC+14:00",
        ] {
            assert!(
                preview(ScheduleInput::Cron("0 9 * * *"), valid, now()).is_ok(),
                "{valid} must be accepted"
            );
        }
        for invalid in [
            "Asia/Shanghai",
            "GMT",
            "UTC+8",
            "+15:00",
            "-13:00",
            "UTC+25:00",
            "UTC+08:60",
            "",
            " local",
            "local ",
            "+8:00",
        ] {
            assert_eq!(
                preview(ScheduleInput::Cron("0 9 * * *"), invalid, now()),
                Err(PreviewError::InvalidTimezone),
                "{invalid:?} must be rejected"
            );
        }
    }

    #[test]
    fn preview_interval_reuses_alignment_rules_and_rejects_90() {
        assert_eq!(
            preview(ScheduleInput::EveryMinutes(30), "UTC", now())
                .expect("preview")
                .cron_expr,
            "*/30 * * * *"
        );
        assert_eq!(
            preview(ScheduleInput::EveryMinutes(120), "UTC", now())
                .expect("preview")
                .cron_expr,
            "0 */2 * * *"
        );
        assert_eq!(
            preview(ScheduleInput::EveryMinutes(1), "UTC", now())
                .expect("preview")
                .cron_expr,
            "* * * * *"
        );
        assert_eq!(
            preview(ScheduleInput::EveryMinutes(60), "UTC", now())
                .expect("preview")
                .cron_expr,
            "0 * * * *"
        );
        assert_eq!(
            preview(ScheduleInput::EveryMinutes(1440), "UTC", now())
                .expect("preview")
                .cron_expr,
            "0 0 * * *"
        );
        let half_hour = preview(ScheduleInput::EveryMinutes(30), "UTC", now()).expect("preview");
        assert_eq!(half_hour.kind, ScheduleKind::Interval);
        assert_eq!(half_hour.next_utc, utc(2026, 12, 18, 0, 30, 0));
        let two_hours = preview(ScheduleInput::EveryMinutes(120), "UTC", now()).expect("preview");
        assert_eq!(two_hours.next_utc, utc(2026, 12, 18, 2, 0, 0));

        for rejected in [0, 7, 45, 90, 150, 24 * 60 + 1] {
            assert_eq!(
                preview(ScheduleInput::EveryMinutes(rejected), "UTC", now()),
                Err(PreviewError::UnsupportedInterval { minutes: rejected }),
                "{rejected} minutes must be rejected instead of being rewritten"
            );
        }
    }

    #[test]
    fn preview_one_off_naive_and_offset_inputs_match_the_persisted_expression() {
        let naive =
            preview(ScheduleInput::At("2099-01-02T03:04:05"), "UTC", now()).expect("naive at");
        assert_eq!(naive.kind, ScheduleKind::Once);
        assert_eq!(naive.cron_expr, "5 4 3 2 1 * 2099");
        assert_eq!(naive.timezone, "UTC");
        assert_eq!(naive.next_utc, utc(2099, 1, 2, 3, 4, 5));

        let offset_into_utc =
            preview(ScheduleInput::At("2099-01-02T03:04:05+08:00"), "UTC", now()).expect("at");
        assert_eq!(offset_into_utc.cron_expr, "5 4 19 1 1 * 2099");
        assert_eq!(offset_into_utc.next_utc, utc(2099, 1, 1, 19, 4, 5));

        let utc_into_offset =
            preview(ScheduleInput::At("2099-01-02T03:04:05Z"), "+08:00", now()).expect("at");
        assert_eq!(utc_into_offset.cron_expr, "5 4 11 2 1 * 2099");
        assert_eq!(utc_into_offset.timezone, "+08:00");
        assert_eq!(utc_into_offset.next_utc, utc(2099, 1, 2, 3, 4, 5));
        assert_eq!(utc_into_offset.next_local.hour(), 11);
        assert_eq!(utc_into_offset.offset_seconds, 8 * 3600);
    }

    #[test]
    fn preview_one_off_rejects_expired_invalid_and_out_of_range() {
        assert_eq!(
            preview(ScheduleInput::At("2000-01-01T00:00:00Z"), "UTC", now()),
            Err(PreviewError::Expired)
        );
        assert_eq!(
            preview(ScheduleInput::At("2026-12-18T00:00:00Z"), "UTC", now()),
            Err(PreviewError::Expired)
        );
        for invalid in [
            "",
            "not a time",
            "2026-02-30T00:00:00",
            "2026-12-18T24:00:00",
            "2099-01-02T03:04:05.500Z",
        ] {
            assert_eq!(
                preview(ScheduleInput::At(invalid), "UTC", now()),
                Err(PreviewError::InvalidAt),
                "{invalid:?} must be invalid"
            );
        }
        assert_eq!(
            preview(ScheduleInput::At("2200-01-01T00:00:00Z"), "UTC", now()),
            Err(PreviewError::OutOfRange)
        );
    }

    #[test]
    fn preview_one_off_naive_uses_the_explicit_fixed_offset() {
        let preview =
            preview(ScheduleInput::At("2099-01-02T03:04:05"), "+08:00", now()).expect("preview");
        assert_eq!(preview.cron_expr, "5 4 3 2 1 * 2099");
        assert_eq!(preview.timezone, "+08:00");
        assert_eq!(preview.next_utc, utc(2099, 1, 1, 19, 4, 5));
        assert_eq!(preview.next_local.hour(), 3);
    }

    #[test]
    fn preview_rejects_subsecond_and_returns_second_precision_instants() {
        let at = preview(ScheduleInput::At("2099-01-02T03:04:05Z"), "UTC", now()).expect("at");
        assert_eq!(at.next_utc.timestamp_subsec_nanos(), 0);
    }

    #[test]
    fn preview_reports_expired_interval_after_the_cron_year_limit() {
        let late = utc(2100, 12, 31, 23, 59, 30);
        assert_eq!(
            preview(ScheduleInput::EveryMinutes(30), "UTC", late),
            Err(PreviewError::Expired)
        );
    }
}
