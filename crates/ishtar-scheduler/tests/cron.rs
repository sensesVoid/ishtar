//! AUT-01 cron engine tests: 5/6-field parsing, field errors, strictly-after
//! semantics, window listing, and America/New_York DST spring-forward /
//! fall-back behaviour with hand-derived UTC expectations.

use chrono::{DateTime, Utc};
use ishtar_scheduler::{CronSchedule, ScheduleError};

fn utc(s: &str) -> DateTime<Utc> {
    s.parse::<DateTime<Utc>>().unwrap()
}

fn field_of(err: &ScheduleError) -> &str {
    match err {
        ScheduleError::InvalidCron { field, .. } => field,
        ScheduleError::InvalidTimezone { field, .. } => field,
    }
}

// ---------- parsing ----------

#[test]
fn valid_5_field_next_run() {
    let schedule = CronSchedule::parse("30 2 * * *", "UTC").unwrap();
    assert_eq!(
        schedule.next_after(utc("2024-01-01T00:00:00Z")),
        Some(utc("2024-01-01T02:30:00Z"))
    );
}

#[test]
fn valid_6_field_with_seconds() {
    let schedule = CronSchedule::parse("15 30 2 * * *", "UTC").unwrap();
    assert_eq!(
        schedule.next_after(utc("2024-01-01T00:00:00Z")),
        Some(utc("2024-01-01T02:30:15Z"))
    );

    let every_20s = CronSchedule::parse("*/20 * * * * *", "UTC").unwrap();
    assert_eq!(
        every_20s.next_after(utc("2024-01-01T00:00:00Z")),
        Some(utc("2024-01-01T00:00:20Z"))
    );
    assert_eq!(
        every_20s.next_after(utc("2024-01-01T00:00:20Z")),
        Some(utc("2024-01-01T00:00:40Z")),
        "6-field schedule is also strictly after"
    );
}

#[test]
fn reject_wrong_arity_shorthand_and_year_field() {
    for expr in [
        "@daily",
        "@hourly",
        "",
        "* * * *",
        "* * * * * * *",
        "0 0 * * * * 2024",
        "0 0 * *",
    ] {
        let err = CronSchedule::parse(expr, "UTC").unwrap_err();
        assert_eq!(
            field_of(&err),
            "cron",
            "expr {expr:?} must be a cron field error"
        );
    }
}

#[test]
fn reject_malformed_expressions() {
    for expr in [
        "61 * * * *",
        "* 25 * * *",
        "0 0 32 1 *",
        "a b c d e",
        "*/0 * * * *",
        "0 0 * FOO *",
        "0 0 * * 8",
        "0,,1 * * * *",
    ] {
        let err = CronSchedule::parse(expr, "UTC").unwrap_err();
        assert_eq!(field_of(&err), "cron", "expr {expr:?} must be rejected");
    }
}

#[test]
fn reject_invalid_timezone_with_timezone_field() {
    for tz in [
        "Mars/Olympus_Mons",
        "america/new_york",
        "AMERICA/NEW_YORK",
        "",
        "Not/AZone",
    ] {
        let err = CronSchedule::parse("30 2 * * *", tz).unwrap_err();
        assert_eq!(
            field_of(&err),
            "timezone",
            "tz {tz:?} must be a timezone field error"
        );
    }
    for tz in ["UTC", "America/New_York", "Europe/London", "Asia/Kolkata"] {
        assert!(CronSchedule::parse("30 2 * * *", tz).is_ok(), "tz {tz}");
    }
}

#[test]
fn names_lists_ranges_steps_and_question_mark() {
    // MON-FRI range: Friday 2024-01-05 10:00Z -> Monday 2024-01-08 09:00Z.
    let weekdays = CronSchedule::parse("0 9 * * MON-FRI", "UTC").unwrap();
    assert_eq!(
        weekdays.next_after(utc("2024-01-05T10:00:00Z")),
        Some(utc("2024-01-08T09:00:00Z"))
    );

    // Month name: after June -> next Jan 1.
    let january = CronSchedule::parse("0 0 1 JAN *", "UTC").unwrap();
    assert_eq!(
        january.next_after(utc("2024-06-01T00:00:00Z")),
        Some(utc("2025-01-01T00:00:00Z"))
    );

    // List of hours.
    let twice_daily = CronSchedule::parse("0 9,17 * * *", "UTC").unwrap();
    assert_eq!(
        twice_daily.next_after(utc("2024-01-01T10:00:00Z")),
        Some(utc("2024-01-01T17:00:00Z"))
    );

    // Step in minutes.
    let quarter = CronSchedule::parse("*/15 * * * *", "UTC").unwrap();
    assert_eq!(
        quarter.next_after(utc("2024-01-01T00:07:00Z")),
        Some(utc("2024-01-01T00:15:00Z"))
    );

    // `?` in day-of-month (crate-supported), Mondays at noon.
    let mondays = CronSchedule::parse("0 12 ? * MON", "UTC").unwrap();
    assert_eq!(
        mondays.next_after(utc("2024-01-07T13:00:00Z")),
        Some(utc("2024-01-08T12:00:00Z"))
    );
}

#[test]
fn day_of_week_numbering_preserves_cron_crate_sunday_first() {
    // cron crate: 1 = Sunday .. 7 = Saturday (documented, no POSIX remapping).
    let sundays = CronSchedule::parse("0 9 * * 1", "UTC").unwrap();
    assert_eq!(
        sundays.next_after(utc("2024-01-06T10:00:00Z")), // Saturday
        Some(utc("2024-01-07T09:00:00Z"))                // Sunday
    );
    let saturdays = CronSchedule::parse("0 9 * * 7", "UTC").unwrap();
    assert_eq!(
        saturdays.next_after(utc("2024-01-06T00:00:00Z")), // Saturday 00:00
        Some(utc("2024-01-06T09:00:00Z"))
    );
}

// ---------- strictly-after / occurrences ----------

#[test]
fn next_after_is_strictly_after_and_never_repeats() {
    let hourly = CronSchedule::parse("0 * * * *", "UTC").unwrap();
    let first = hourly.next_after(utc("2024-01-01T00:00:00Z")).unwrap();
    assert_eq!(
        first,
        utc("2024-01-01T01:00:00Z"),
        "exact occurrence is skipped"
    );
    assert_ne!(first, utc("2024-01-01T00:00:00Z"));

    let mut seen = Vec::new();
    let mut cursor = utc("2024-01-01T00:00:00Z");
    for _ in 0..24 {
        let next = hourly.next_after(cursor).unwrap();
        assert!(next > cursor, "strictly increasing");
        seen.push(next);
        cursor = next;
    }
    let mut deduped = seen.clone();
    deduped.dedup();
    assert_eq!(seen.len(), deduped.len(), "no repeated instants");
}

#[test]
fn occurrences_between_inclusive_from_exclusive_to_limit_and_sorted() {
    let every_minute = CronSchedule::parse("* * * * *", "UTC").unwrap();
    let from = utc("2024-01-01T00:00:00Z");
    let to = utc("2024-01-01T00:03:00Z");

    // Documented semantics: [from, to) — from inclusive, to exclusive.
    assert_eq!(
        every_minute.occurrences_between(from, to, 100),
        vec![
            utc("2024-01-01T00:00:00Z"),
            utc("2024-01-01T00:01:00Z"),
            utc("2024-01-01T00:02:00Z"),
        ]
    );

    // limit honored
    assert_eq!(
        every_minute.occurrences_between(from, utc("2024-01-01T01:00:00Z"), 3),
        vec![
            utc("2024-01-01T00:00:00Z"),
            utc("2024-01-01T00:01:00Z"),
            utc("2024-01-01T00:02:00Z"),
        ]
    );

    // strictly increasing output
    let many = every_minute.occurrences_between(from, utc("2024-01-01T00:10:00Z"), 100);
    assert_eq!(many.len(), 10);
    assert!(many.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn occurrences_between_empty_cases_do_not_panic() {
    let daily = CronSchedule::parse("30 2 * * *", "UTC").unwrap();
    let t = utc("2024-01-01T00:00:00Z");
    assert!(daily.occurrences_between(t, t, 10).is_empty(), "from == to");
    assert!(
        daily
            .occurrences_between(utc("2024-01-02T00:00:00Z"), t, 10)
            .is_empty(),
        "from > to"
    );
    assert!(
        daily
            .occurrences_between(t, utc("2024-01-02T00:00:00Z"), 0)
            .is_empty(),
        "limit 0"
    );
    assert!(
        daily
            .occurrences_between(t, utc("2024-01-01T00:01:00Z"), 10)
            .is_empty(),
        "no matches in window"
    );
}

// ---------- timezone conversion ----------

#[test]
fn timezone_conversion_summer_and_winter() {
    let schedule = CronSchedule::parse("30 9 * * *", "America/New_York").unwrap();
    // June: EDT (UTC-4) -> 13:30Z
    assert_eq!(
        schedule.next_after(utc("2024-06-01T00:00:00Z")),
        Some(utc("2024-06-01T13:30:00Z"))
    );
    // January: EST (UTC-5) -> 14:30Z
    assert_eq!(
        schedule.next_after(utc("2024-01-15T00:00:00Z")),
        Some(utc("2024-01-15T14:30:00Z"))
    );
}

// ---------- DST America/New_York ----------

#[test]
fn dst_spring_forward_nonexistent_0230_skipped_to_next_day() {
    // 2024-03-10 02:00 EST -> 03:00 EDT; 02:30 does not exist.
    let schedule = CronSchedule::parse("30 2 * * *", "America/New_York").unwrap();
    assert_eq!(
        schedule.next_after(utc("2024-03-09T12:00:00Z")),
        Some(utc("2024-03-11T06:30:00Z")),
        "Mar 9 02:30 EST already passed; Mar 10 02:30 nonexistent; Mar 11 02:30 EDT = 06:30Z"
    );
    // From just before the gap on Mar 10 (01:00 EST = 06:00Z): same result.
    assert_eq!(
        schedule.next_after(utc("2024-03-10T06:00:00Z")),
        Some(utc("2024-03-11T06:30:00Z"))
    );
    // Window listing proves no Mar 10 occurrence is emitted (no shifted time).
    assert_eq!(
        schedule.occurrences_between(utc("2024-03-09T00:00:00Z"), utc("2024-03-12T00:00:00Z"), 10),
        vec![
            utc("2024-03-09T07:30:00Z"), // Mar 9 02:30 EST
            utc("2024-03-11T06:30:00Z"), // Mar 11 02:30 EDT
        ]
    );
}

#[test]
fn dst_fall_back_ambiguous_0130_uses_earlier_offset_only() {
    // 2024-11-03 02:00 EDT -> 01:00 EST; 01:30 occurs at 05:30Z (EDT, earlier)
    // and 06:30Z (EST, later). Requirement: earlier fold only.
    let schedule = CronSchedule::parse("30 1 * * *", "America/New_York").unwrap();
    let first = schedule.next_after(utc("2024-11-02T12:00:00Z")).unwrap();
    assert_eq!(first, utc("2024-11-03T05:30:00Z"));
    assert_eq!(
        schedule.next_after(first),
        Some(utc("2024-11-04T06:30:00Z")),
        "later fold (2024-11-03T06:30Z) must not be emitted; next is Nov 4 01:30 EST"
    );
}

#[test]
fn dst_fall_back_after_between_folds_skips_later_fold() {
    let schedule = CronSchedule::parse("30 1 * * *", "America/New_York").unwrap();
    // 05:45Z = 01:45 EDT: earlier 01:30 has passed, later fold still ahead.
    assert_eq!(
        schedule.next_after(utc("2024-11-03T05:45:00Z")),
        Some(utc("2024-11-04T06:30:00Z"))
    );
}

#[test]
fn dst_fall_back_occurrences_between_has_no_duplicate_later_fold() {
    let schedule = CronSchedule::parse("30 1 * * *", "America/New_York").unwrap();
    assert_eq!(
        schedule.occurrences_between(utc("2024-11-02T00:00:00Z"), utc("2024-11-05T00:00:00Z"), 10),
        vec![
            utc("2024-11-02T05:30:00Z"), // Nov 2 01:30 EDT
            utc("2024-11-03T05:30:00Z"), // Nov 3 01:30 EDT (earlier fold only)
            utc("2024-11-04T06:30:00Z"), // Nov 4 01:30 EST
        ]
    );
}
