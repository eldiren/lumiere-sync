//! Automation descriptors (SYNC-13). This module only describes when a job
//! should run; the timers and the folder watching live in the app.

use crate::time::DAY_MS;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Weekday {
    /// The weekday of a day counted from 1970-01-01 (a Thursday).
    fn of_day(day: i64) -> Weekday {
        const ALL: [Weekday; 7] =
            [Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri, Weekday::Sat, Weekday::Sun];
        ALL[(day + 3).rem_euclid(7) as usize]
    }
}

/// A local wall-clock time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeOfDay {
    pub hour: u8,
    #[serde(default)]
    pub minute: u8,
}

impl TimeOfDay {
    pub fn new(hour: u8, minute: u8) -> Self {
        Self { hour: hour.min(23), minute: minute.min(59) }
    }
    fn ms(self) -> i64 {
        (i64::from(self.hour.min(23)) * 60 + i64::from(self.minute.min(59))) * 60_000
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Trigger {
    /// Every so often, counted from the end of the last run.
    Interval {
        #[serde(rename = "every-secs")]
        every_secs: u64,
    },
    /// Every day at a local time.
    Daily { at: TimeOfDay },
    /// On the given weekdays at a local time.
    Weekly { days: Vec<Weekday>, at: TimeOfDay },
    /// When something in the folders changes, once changes have stopped for a while.
    OnChange {
        #[serde(rename = "settle-secs")]
        settle_secs: u64,
    },
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Automation {
    #[serde(default)]
    pub enabled: bool,
    /// Run as soon as possible when a scheduled time passed while the app was not running.
    #[serde(default = "yes")]
    pub run_missed: bool,
    #[serde(default)]
    pub triggers: Vec<Trigger>,
}

impl Default for Automation {
    fn default() -> Self {
        Self { enabled: false, run_missed: true, triggers: vec![] }
    }
}

/// The first local `at` strictly after `after_ms` on an allowed weekday.
fn occurrence_after(after_ms: i64, at: TimeOfDay, days: Option<&[Weekday]>, utc_offset_secs: i32) -> Option<i64> {
    let offset = i64::from(utc_offset_secs) * 1000;
    let local = after_ms + offset;
    let day = local.div_euclid(DAY_MS);
    (day..=day + 8)
        .filter(|d| days.is_none_or(|w| w.contains(&Weekday::of_day(*d))))
        .map(|d| d * DAY_MS + at.ms())
        .find(|c| *c > local)
        .map(|c| c - offset)
}

impl Automation {
    /// When the job should next run on a schedule, in milliseconds since the
    /// Unix epoch. A result at or before `now_ms` means "now". `last_run_ms`
    /// is when the job last ran (never: `None`), and `utc_offset_secs` is the
    /// local time zone's current offset from UTC. Returns `None` when
    /// automation is off or there is no time-based trigger.
    pub fn next_run(&self, now_ms: i64, last_run_ms: Option<i64>, utc_offset_secs: i32) -> Option<i64> {
        if !self.enabled {
            return None;
        }
        let timed = |at: TimeOfDay, days: Option<&[Weekday]>| -> Option<i64> {
            // "Exactly now" still counts as upcoming.
            let upcoming = occurrence_after(now_ms - 1, at, days, utc_offset_secs);
            match last_run_ms {
                None => upcoming,
                Some(last) => {
                    let due = occurrence_after(last, at, days, utc_offset_secs)?;
                    if due >= now_ms {
                        Some(due)
                    } else if self.run_missed {
                        Some(now_ms)
                    } else {
                        upcoming
                    }
                }
            }
        };
        self.triggers
            .iter()
            .filter_map(|t| match t {
                Trigger::Interval { every_secs } => Some(match last_run_ms {
                    None => now_ms,
                    Some(last) => (last + (*every_secs as i64).saturating_mul(1000)).max(now_ms),
                }),
                Trigger::Daily { at } => timed(*at, None),
                Trigger::Weekly { days, at } => timed(*at, Some(days)),
                Trigger::OnChange { .. } => None,
            })
            .min()
    }

    /// The settling delay if the job runs on folder changes.
    pub fn settle_secs(&self) -> Option<u64> {
        if !self.enabled {
            return None;
        }
        self.triggers
            .iter()
            .filter_map(|t| match t {
                Trigger::OnChange { settle_secs } => Some(*settle_secs),
                _ => None,
            })
            .min()
    }

    /// When a change-triggered run is due, given the time of the latest change.
    pub fn change_due(&self, last_change_ms: i64) -> Option<i64> {
        self.settle_secs().map(|s| last_change_ms + (s as i64).saturating_mul(1000))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::days_from_civil;

    fn at(y: i64, m: u32, d: u32, h: i64, min: i64) -> i64 {
        (days_from_civil(y, m, d) * 86_400 + h * 3600 + min * 60) * 1000
    }
    fn auto(t: Trigger) -> Automation {
        Automation { enabled: true, run_missed: true, triggers: vec![t] }
    }

    #[test]
    fn interval() {
        let a = auto(Trigger::Interval { every_secs: 600 });
        assert_eq!(a.next_run(1_000_000, None, 0), Some(1_000_000));
        assert_eq!(a.next_run(1_000_000, Some(900_000), 0), Some(1_500_000));
        assert_eq!(a.next_run(5_000_000, Some(900_000), 0), Some(5_000_000), "overdue means now");
        assert_eq!(Automation { enabled: false, ..a }.next_run(0, None, 0), None);
    }

    #[test]
    fn daily_in_local_time() {
        let a = auto(Trigger::Daily { at: TimeOfDay::new(2, 30) });
        // 2026-12-18 is a Friday. UTC+1: 02:30 local is 01:30 UTC.
        let now = at(2026, 12, 18, 12, 0);
        assert_eq!(a.next_run(now, None, 3600), Some(at(2026, 12, 19, 1, 30)));
        assert_eq!(a.next_run(now, Some(at(2026, 12, 18, 1, 31)), 3600), Some(at(2026, 12, 19, 1, 30)));
        // The run of the 18th was missed (last run was the 17th): due now.
        assert_eq!(a.next_run(now, Some(at(2026, 12, 17, 1, 30)), 3600), Some(now));
        let strict = Automation { run_missed: false, ..a.clone() };
        assert_eq!(strict.next_run(now, Some(at(2026, 12, 17, 1, 30)), 3600), Some(at(2026, 12, 19, 1, 30)));
        // Exactly on time.
        let on_time = at(2026, 12, 19, 1, 30);
        assert_eq!(a.next_run(on_time, None, 3600), Some(on_time));
        // West of Greenwich.
        assert_eq!(a.next_run(now, None, -5 * 3600), Some(at(2026, 12, 19, 7, 30)));
    }

    #[test]
    fn weekly() {
        let a = auto(Trigger::Weekly { days: vec![Weekday::Mon, Weekday::Thu], at: TimeOfDay::new(9, 0) });
        let fri = at(2026, 12, 18, 12, 0);
        assert_eq!(Weekday::of_day(days_from_civil(2026, 12, 18)), Weekday::Fri);
        assert_eq!(a.next_run(fri, None, 0), Some(at(2026, 12, 21, 9, 0)));
        assert_eq!(a.next_run(fri, Some(at(2026, 12, 17, 9, 0)), 0), Some(at(2026, 12, 21, 9, 0)));
        assert_eq!(a.next_run(fri, Some(at(2026, 12, 16, 9, 0)), 0), Some(fri), "Thursday's run was missed");
        assert_eq!(auto(Trigger::Weekly { days: vec![], at: TimeOfDay::new(9, 0) }).next_run(fri, None, 0), None);
    }

    #[test]
    fn on_change_and_earliest_trigger() {
        let mut a = auto(Trigger::OnChange { settle_secs: 30 });
        assert_eq!(a.next_run(0, None, 0), None, "the app's watcher starts these");
        assert_eq!(a.change_due(10_000), Some(40_000));
        a.triggers.push(Trigger::Interval { every_secs: 3600 });
        a.triggers.push(Trigger::Daily { at: TimeOfDay::new(0, 10) });
        let now = at(2026, 12, 18, 0, 0);
        assert_eq!(a.next_run(now, Some(now), 0), Some(at(2026, 12, 18, 0, 10)));
    }
}
