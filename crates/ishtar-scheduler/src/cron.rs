//! Timezone-aware cron engine (AUT-01).
//!
//! Expression forms accepted by [`CronSchedule::parse`]:
//!
//! - Standard **5-field** `minute hour day-of-month month day-of-week`,
//!   normalised by prepending seconds `0` (fires at second 0).
//! - **6-field** `second minute hour day-of-month month day-of-week`.
//!
//! Everything else is rejected with a `cron` field error: `@yearly`-style
//! shorthands, 4-field expressions, and 7-field expressions (the optional
//! trailing year field the underlying `cron` crate supports is *not*
//! accepted here). Field syntax otherwise follows the `cron` crate: `*`,
//! lists, ranges, steps, month/day names, and `?` in day-of-month /
//! day-of-week. Day-of-week numbering preserves the `cron` crate's
//! convention (**1 = Sunday .. 7 = Saturday**); no POSIX remapping is
//! applied.
//!
//! DST policy (overrides raw `cron` crate iteration, which may emit both
//! folds of an ambiguous local time):
//!
//! - Occurrences are computed in the job's IANA timezone, then converted
//!   back to UTC.
//! - A nonexistent local time (spring-forward gap) is skipped entirely —
//!   never shifted to a different wall-clock time.
//! - An ambiguous local time (fall-back) fires only at the **earlier**
//!   offset; the later fold is never emitted, so no instant repeats.
//! - [`CronSchedule::next_after`] is strictly after its input.
//! - [`CronSchedule::occurrences_between`] returns the occurrences in the
//!   half-open window `[from, to)` (`from` inclusive, `to` exclusive),
//!   strictly increasing, honouring `limit`.

use std::str::FromStr;

use chrono::{DateTime, LocalResult, TimeZone, Utc};
use chrono_tz::Tz;

/// Upper bound on raw candidates examined per query; guards against any
/// pathological schedule making a query spin. Real schedules match well
/// within this bound.
const MAX_EXAMINED: usize = 100_000;

/// Parse/validation failures for a cron expression or timezone name. Each
/// variant carries the offending `field` so callers can surface a stable
/// field error at write time.
#[derive(Debug, thiserror::Error)]
pub enum ScheduleError {
    #[error("invalid cron expression: {message}")]
    InvalidCron {
        field: &'static str,
        message: String,
    },
    #[error("invalid timezone '{tz}': not an IANA timezone name")]
    InvalidTimezone { field: &'static str, tz: String },
}

impl ScheduleError {
    /// The field this error should be attributed to (`"cron"`/`"timezone"`).
    pub fn field(&self) -> &'static str {
        match self {
            ScheduleError::InvalidCron { field, .. } => field,
            ScheduleError::InvalidTimezone { field, .. } => field,
        }
    }
}

/// A parsed cron schedule bound to an IANA timezone.
#[derive(Debug)]
pub struct CronSchedule {
    schedule: cron::Schedule,
    timezone: Tz,
}

impl CronSchedule {
    /// Parse a 5- or 6-field cron expression plus an IANA timezone name
    /// (exact, case-sensitive full name such as `America/New_York`).
    pub fn parse(expr: &str, tz: &str) -> Result<Self, ScheduleError> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        let normalized = match fields.len() {
            5 => format!("0 {}", expr.trim()),
            6 => expr.trim().to_owned(),
            other => {
                return Err(ScheduleError::InvalidCron {
                    field: "cron",
                    message: format!(
                        "expected a 5-field (minute hour day-of-month month \
                         day-of-week) or 6-field (with leading seconds) \
                         expression, got {other} field(s)"
                    ),
                });
            }
        };
        let schedule =
            cron::Schedule::from_str(&normalized).map_err(|error| ScheduleError::InvalidCron {
                field: "cron",
                message: error.to_string(),
            })?;
        let timezone: Tz = tz.parse().map_err(|_| ScheduleError::InvalidTimezone {
            field: "timezone",
            tz: tz.to_owned(),
        })?;
        Ok(Self { schedule, timezone })
    }

    /// The schedule's IANA timezone.
    pub fn timezone(&self) -> Tz {
        self.timezone
    }

    /// First occurrence **strictly after** `after`, in UTC.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let after_local = after.with_timezone(&self.timezone);
        let iter = self.schedule.after(&after_local);
        self.collect(iter, after, None, 1).pop()
    }

    /// Occurrences in `[from, to)` (`from` inclusive, `to` exclusive),
    /// strictly increasing, at most `limit`. Empty when `from >= to`,
    /// `limit == 0`, or nothing matches; never panics on inverted windows.
    pub fn occurrences_between(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        limit: usize,
    ) -> Vec<DateTime<Utc>> {
        if limit == 0 || from >= to {
            return Vec::new();
        }
        // Inclusive `from`: step the exclusive lower bound one microsecond
        // below it. Occurrences are whole-second instants, so an occurrence
        // exactly at `from` is included and anything strictly before is not.
        let lower = from
            .checked_sub_signed(chrono::Duration::microseconds(1))
            .unwrap_or(from);
        let lower_local = lower.with_timezone(&self.timezone);
        let iter = self.schedule.after(&lower_local);
        self.collect(iter, lower, Some(to), limit)
    }

    /// Drive the crate iterator in the job timezone, mapping each candidate
    /// back through the timezone's local-time resolution so ambiguous wall
    /// times collapse to their earlier fold (duplicates suppressed by the
    /// strictly-increasing check) and nonexistent wall times are dropped.
    fn collect<I>(
        &self,
        iter: I,
        exclusive_lower: DateTime<Utc>,
        to_exclusive: Option<DateTime<Utc>>,
        limit: usize,
    ) -> Vec<DateTime<Utc>>
    where
        I: Iterator<Item = DateTime<Tz>>,
    {
        let mut out: Vec<DateTime<Utc>> = Vec::new();
        for candidate in iter.take(MAX_EXAMINED) {
            let instant = match self.timezone.from_local_datetime(&candidate.naive_local()) {
                LocalResult::Single(dt) => dt,
                // Earlier offset only; if the crate also yields the later
                // fold it maps to this same instant and is dropped below.
                LocalResult::Ambiguous(earliest, _) => earliest,
                // Nonexistent wall time: skipped, never shifted.
                LocalResult::None => continue,
            };
            let instant_utc = instant.with_timezone(&Utc);
            if instant_utc <= exclusive_lower {
                continue;
            }
            if let Some(last) = out.last()
                && instant_utc <= *last
            {
                continue;
            }
            if let Some(to) = to_exclusive
                && instant_utc >= to
            {
                break;
            }
            out.push(instant_utc);
            if out.len() >= limit {
                break;
            }
        }
        out
    }
}
