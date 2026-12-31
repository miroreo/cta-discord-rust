//! On-time performance (OTP) metrics derived from schedule adherence:
//! observed arrivals from realtime feeds compared against the GTFS schedule.

pub mod collector;
pub mod cta_rt;
pub mod daily;
pub mod grid;
pub mod headway;
pub mod image;
pub mod metra;
pub mod not_run;
pub mod pace;
pub mod report;
pub mod schedule;

use chrono::{DateTime, Duration, NaiveDate};
use chrono_tz::Tz;
use sqlx::{Executor, Postgres};

/// Arrivals earlier than this (in seconds, as a negative delay) count as early, not on time.
pub const EARLY_THRESHOLD_SECS: i32 = -60;
/// Arrivals later than this count as late. Metra's own standard is 5:59; we use 5 min for CTA/Pace.
pub const LATE_THRESHOLD_SECS: i32 = 5 * 60;

/// The local hour at which one service day is over and the next begins. CTA's last trips are
/// scheduled to about 1:30 AM; this leaves room for late running.
pub const SERVICE_DAY_END_HOUR: u32 = 3;

/// The service day in progress at `now`.
pub fn service_date(now: DateTime<Tz>) -> NaiveDate {
  (now.naive_local() - Duration::hours(i64::from(SERVICE_DAY_END_HOUR))).date()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Agency {
  CtaRail,
  CtaBus,
  Metra,
  Pace,
}

impl Agency {
  pub fn as_str(self) -> &'static str {
    match self {
      Agency::CtaRail => "cta_rail",
      Agency::CtaBus => "cta_bus",
      Agency::Metra => "metra",
      Agency::Pace => "pace",
    }
  }

  pub fn display_name(self) -> &'static str {
    match self {
      Agency::CtaRail => "CTA Rail",
      Agency::CtaBus => "CTA Bus",
      Agency::Metra => "Metra",
      Agency::Pace => "Pace",
    }
  }

  pub fn parse(s: &str) -> Option<Self> {
    match s {
      "cta_rail" => Some(Agency::CtaRail),
      "cta_bus" => Some(Agency::CtaBus),
      "metra" => Some(Agency::Metra),
      "pace" => Some(Agency::Pace),
      _ => None,
    }
  }

  /// The agencies offered to users (`/ontime`, `/subscribe`, the daily post). Pace is left out
  /// while it is disabled; `parse` still accepts it so existing rows keep loading.
  pub const ALL: [Agency; 3] = [Agency::CtaRail, Agency::CtaBus, Agency::Metra];

  /// Seconds late (inclusive) that still counts as on time.
  pub fn late_threshold_secs(self) -> i32 {
    match self {
      Agency::Metra => 5 * 60 + 59,
      _ => LATE_THRESHOLD_SECS,
    }
  }
}

/// Positive delay = late, negative = early.
pub fn delay_secs(scheduled: DateTime<Tz>, actual: DateTime<Tz>) -> i32 {
  i32::try_from((actual - scheduled).num_seconds()).unwrap_or(i32::MAX)
}

pub fn is_on_time(agency: Agency, delay_secs: i32) -> bool {
  (EARLY_THRESHOLD_SECS..=agency.late_threshold_secs()).contains(&delay_secs)
}

#[derive(Debug, Clone)]
pub struct Observation {
  pub agency: Agency,
  pub route_id: String,
  pub trip_id: String,
  pub stop_id: String,
  pub service_date: NaiveDate,
  pub scheduled_at: DateTime<Tz>,
  pub actual_at: DateTime<Tz>,
}

/// Stores an observation. The first observation for a (trip, stop, service day) wins, which makes
/// the collector safe to re-run or overlap. Returns whether a new row was written.
pub async fn record_observation(
  db: impl Executor<'_, Database = Postgres>,
  obs: &Observation,
) -> Result<bool, sqlx::Error> {
  let delay = delay_secs(obs.scheduled_at, obs.actual_at);
  let result = sqlx::query(
    "INSERT INTO observations(agency, route_id, trip_id, stop_id, service_date, scheduled_at, actual_at, delay_secs)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
     ON CONFLICT (agency, trip_id, stop_id, service_date) DO NOTHING;",
  )
  .bind(obs.agency.as_str())
  .bind(&obs.route_id)
  .bind(&obs.trip_id)
  .bind(&obs.stop_id)
  .bind(obs.service_date)
  .bind(obs.scheduled_at.to_utc())
  .bind(obs.actual_at.to_utc())
  .bind(delay)
  .execute(db)
  .await?;
  Ok(result.rows_affected() == 1)
}

/// A scheduled trip the agency says is not running.
#[derive(Debug, Clone, PartialEq)]
pub struct Cancellation {
  pub agency: Agency,
  pub route_id: String,
  pub trip_id: String,
  pub service_date: NaiveDate,
  /// The trip's scheduled start.
  pub scheduled_at: DateTime<Tz>,
}

/// Stores a cancellation. Feeds repeat them on every poll, so repeats are ignored.
pub async fn record_cancellation(
  db: impl Executor<'_, Database = Postgres>,
  c: &Cancellation,
) -> Result<(), sqlx::Error> {
  sqlx::query(
    "INSERT INTO cancellations(agency, route_id, trip_id, service_date, scheduled_at)
     VALUES ($1, $2, $3, $4, $5)
     ON CONFLICT (agency, trip_id, service_date) DO NOTHING;",
  )
  .bind(c.agency.as_str())
  .bind(&c.route_id)
  .bind(&c.trip_id)
  .bind(c.service_date)
  .bind(c.scheduled_at.to_utc())
  .execute(db)
  .await?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use chrono::TimeZone;
  use chrono_tz::America::Chicago;

  #[test]
  fn on_time_window() {
    assert!(is_on_time(Agency::CtaRail, 0));
    assert!(is_on_time(Agency::CtaRail, 300));
    assert!(!is_on_time(Agency::CtaRail, 301));
    assert!(is_on_time(Agency::CtaRail, -60));
    assert!(!is_on_time(Agency::CtaRail, -61));
  }

  #[test]
  fn metra_allows_five_fifty_nine() {
    assert!(is_on_time(Agency::Metra, 359));
    assert!(!is_on_time(Agency::Metra, 360));
    assert!(!is_on_time(Agency::CtaRail, 359));
  }

  #[test]
  fn service_day_rolls_over_at_3am() {
    let at = |h, m| Chicago.with_ymd_and_hms(2026, 12, 12, h, m, 0).unwrap();
    let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
    assert_eq!(service_date(at(0, 0)), day(11));
    assert_eq!(service_date(at(2, 59)), day(11));
    assert_eq!(service_date(at(3, 0)), day(12));
  }

  #[test]
  fn delay_sign() {
    let sched = Chicago.with_ymd_and_hms(2026, 12, 12, 8, 0, 0).unwrap();
    let late = Chicago.with_ymd_and_hms(2026, 12, 12, 8, 2, 30).unwrap();
    assert_eq!(delay_secs(sched, late), 150);
    assert_eq!(delay_secs(late, sched), -150);
  }

  #[test]
  fn pace_is_not_offered_to_users() {
    assert!(!Agency::ALL.contains(&Agency::Pace));
    assert_eq!(Agency::parse("pace"), Some(Agency::Pace));
  }

  #[test]
  fn agency_roundtrip() {
    for a in Agency::ALL {
      assert_eq!(Agency::parse(a.as_str()), Some(a));
    }
  }
}
