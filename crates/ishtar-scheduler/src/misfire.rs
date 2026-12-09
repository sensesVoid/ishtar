//! AUT-06 misfire policy: pure planning over the missed-occurrence
//! backlog plus the claiming-side enumeration/grace rules.
//!
//! Semantics (pinned by `crates/ishtar-scheduler/tests/misfire.rs`):
//!
//! - A due occurrence is *on-time* when `now - scheduled_for` is at
//!   most [`MISFIRE_GRACE_SECS`] (60s). Normal poll delay (the worker
//!   claims every 5s) is on-time and fires exactly as AUT-02 did,
//!   regardless of policy — a default-`skip` job must still run.
//! - The oldest due occurrence is *misfired* when its age exceeds the
//!   grace. Claim then treats **all** due in-window occurrences up to
//!   `now` as the missed backlog and applies the job's policy to the
//!   whole backlog in one transaction:
//!   - `skip`: every missed occurrence gets a `job_runs` row with
//!     status `skipped` (evidence preserved per occurrence), no task.
//!   - `run_once`: one task for the most recent missed occurrence;
//!     every older missed occurrence is `skipped`.
//!   - `catch_up`: tasks for up to `ISHTAR_MAX_CATCH_UP` (default 10)
//!     missed occurrences, oldest first; the rest are `skipped`.
//! - Advancement is to the next in-window occurrence strictly after
//!   `now` ([`window_next_run`](crate::service::window_next_run)),
//!   never merely after the first missed occurrence, so a backlog
//!   cannot trickle one-per-cycle after a restart.
//! - Occurrences outside `[starts_at, ends_at)` never enter the
//!   backlog and never get `job_runs` rows (AUT-02 window contract);
//!   a job whose end has passed is disabled with `schedule.completed`
//!   exactly once by the claiming code.
//! - Enumeration is capped at [`MAX_MISSED_ENUMERATED`] occurrences
//!   as a pathological-schedule guard (mirrors the cron engine's
//!   examined-candidate bound); beyond the cap the claim still
//!   advances past `now` rather than spinning.

use chrono::{DateTime, Utc};

use crate::cron::CronSchedule;

/// Grace window for on-time claiming, in seconds. An occurrence due
/// at most this long ago fires normally; older backlogs are misfires.
pub const MISFIRE_GRACE_SECS: i64 = 60;

/// Default cap for `catch_up` backlog tasks (`ISHTAR_MAX_CATCH_UP`).
pub const DEFAULT_MAX_CATCH_UP: usize = 10;

/// Upper bound on missed occurrences enumerated for one job in one
/// claim cycle (pathological-schedule guard; see module docs).
pub const MAX_MISSED_ENUMERATED: usize = 100_000;

/// Parse the `ISHTAR_MAX_CATCH_UP` value: a positive integer wins,
/// anything else (missing, blank, zero, negative, non-numeric)
/// falls back to [`DEFAULT_MAX_CATCH_UP`].
pub fn max_catch_up_from(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(DEFAULT_MAX_CATCH_UP)
}

/// `ISHTAR_MAX_CATCH_UP` from the environment (default 10).
pub fn max_catch_up_from_env() -> usize {
    max_catch_up_from(std::env::var("ISHTAR_MAX_CATCH_UP").ok().as_deref())
}

/// One job's misfire policy (`scheduled_jobs.misfire_policy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MisfirePolicy {
    Skip,
    RunOnce,
    CatchUp,
}

impl MisfirePolicy {
    /// Parse the persisted policy string. `None` for unknown values
    /// (write-time validation rejects those; claiming falls back to
    /// `Skip`, the schema default, rather than firing unpredictably).
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "skip" => Some(Self::Skip),
            "run_once" => Some(Self::RunOnce),
            "catch_up" => Some(Self::CatchUp),
            _ => None,
        }
    }

    /// The persisted policy string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::RunOnce => "run_once",
            Self::CatchUp => "catch_up",
        }
    }
}

/// Whether an occurrence due at `scheduled_for` is misfired at `now`:
/// strictly more than [`MISFIRE_GRACE_SECS`] late. Future/exact
/// occurrences are never misfired.
pub fn is_misfired(scheduled_for: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now.signed_duration_since(scheduled_for) > chrono::Duration::seconds(MISFIRE_GRACE_SECS)
}

/// What claiming should do with a missed backlog: which occurrences
/// run (create task + pending run) and which are marked `skipped`.
/// Both lists are ascending; every missed occurrence appears in
/// exactly one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MisfirePlan {
    pub run: Vec<DateTime<Utc>>,
    pub skipped: Vec<DateTime<Utc>>,
}

/// Plan the misfire handling for `missed` (any order; sorted and
/// deduped defensively):
/// - `skip`: run none, skip all;
/// - `run_once`: run only the most recent, skip the rest;
/// - `catch_up`: run the oldest `max_catch_up`, skip the rest.
pub fn plan_misfire(
    policy: MisfirePolicy,
    missed: &[DateTime<Utc>],
    max_catch_up: usize,
) -> MisfirePlan {
    let mut sorted: Vec<DateTime<Utc>> = missed.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    match policy {
        MisfirePolicy::Skip => MisfirePlan {
            run: Vec::new(),
            skipped: sorted,
        },
        MisfirePolicy::RunOnce => match sorted.split_last() {
            Some((last, older)) => MisfirePlan {
                run: vec![*last],
                skipped: older.to_vec(),
            },
            None => MisfirePlan {
                run: Vec::new(),
                skipped: Vec::new(),
            },
        },
        MisfirePolicy::CatchUp => {
            let keep = max_catch_up.min(sorted.len());
            let (run, skipped) = sorted.split_at(keep);
            MisfirePlan {
                run: run.to_vec(),
                skipped: skipped.to_vec(),
            }
        }
    }
}

/// All in-window occurrences `t` with `first_due <= t <= now`,
/// ascending. `first_due` itself is always included when in-window
/// (even if a hand-edited `next_run_at` is off-cron, preserving the
/// AUT-02 `scheduled_for` semantics); cron occurrences after it come
/// from the timezone-aware [`CronSchedule`]. Window is
/// `[starts_at, ends_at)`; enumeration stops at
/// [`MAX_MISSED_ENUMERATED`].
pub fn missed_occurrences(
    schedule: &CronSchedule,
    first_due: DateTime<Utc>,
    now: DateTime<Utc>,
    starts_at: Option<DateTime<Utc>>,
    ends_at: Option<DateTime<Utc>>,
) -> Vec<DateTime<Utc>> {
    let in_window = |t: DateTime<Utc>| {
        starts_at.is_none_or(|start| t >= start) && ends_at.is_none_or(|end| t < end)
    };
    // Exclusive upper bound: first whole-second instant after `now`,
    // clipped at `ends_at`.
    let mut to_exclusive = now
        .checked_add_signed(chrono::Duration::microseconds(1))
        .unwrap_or(now);
    if let Some(end) = ends_at
        && end < to_exclusive
    {
        to_exclusive = end;
    }
    let mut out: Vec<DateTime<Utc>> = Vec::new();
    if first_due <= now && in_window(first_due) {
        out.push(first_due);
    }
    if to_exclusive > first_due {
        for occurrence in
            schedule.occurrences_between(first_due, to_exclusive, MAX_MISSED_ENUMERATED)
        {
            if occurrence == first_due || !in_window(occurrence) || occurrence > now {
                continue;
            }
            if out.last().is_none_or(|last| occurrence > *last) {
                out.push(occurrence);
            }
        }
    }
    out
}
