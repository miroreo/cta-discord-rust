//! What share of late trips never ran at all.
//!
//! A trip that never runs has no arrivals, so it is missing from the on-time figures. These come
//! from the trips the realtime feeds mark as cancelled. The feeds don't say why.

use chrono::NaiveDate;
use sqlx::{Executor, Postgres};

use super::Agency;

/// One route's counts of trips, not stop arrivals.
#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct NotRunSummary {
  pub route_id: String,
  /// Trips with at least one observed arrival.
  pub ran: i64,
  /// Trips that ran and were late at the last stop observed.
  pub late: i64,
  /// Cancelled trips that were due and have no observed arrival.
  pub not_run: i64,
}

impl NotRunSummary {
  /// The part of the route's trips that never ran, from 0 to 1.
  pub fn not_run_share(&self) -> f64 {
    let all = self.ran + self.not_run;
    if all == 0 {
      0.0
    } else {
      self.not_run as f64 / all as f64
    }
  }
}

/// Trips are only counted from the first date with a cancellation on record, so that days from
/// before cancellations were saved don't read as days with none.
const QUERY: &str = "
  WITH tracked AS (
    SELECT MIN(service_date) AS since FROM cancellations WHERE agency = $1
  ), last_stop AS (
    SELECT DISTINCT ON (o.trip_id, o.service_date) o.route_id, o.delay_secs
    FROM observations o, tracked
    WHERE o.agency = $1 AND o.service_date BETWEEN $2 AND $3 AND o.service_date >= tracked.since
    ORDER BY o.trip_id, o.service_date, o.scheduled_at DESC
  ), trips AS (
    SELECT route_id, 1 AS ran, (delay_secs > $4)::int AS late, 0 AS not_run FROM last_stop
    UNION ALL
    SELECT c.route_id, 0, 0, 1 FROM cancellations c
    WHERE c.agency = $1 AND c.service_date BETWEEN $2 AND $3 AND c.scheduled_at <= NOW()
      AND NOT EXISTS (
        SELECT 1 FROM observations o
        WHERE o.agency = c.agency AND o.trip_id = c.trip_id AND o.service_date = c.service_date
      )
  )
  SELECT route_id, SUM(ran) AS ran, SUM(late) AS late, SUM(not_run) AS not_run
  FROM trips
  GROUP BY route_id
  ORDER BY route_id;";

pub async fn summarize(
  db: impl Executor<'_, Database = Postgres>,
  agency: Agency,
  from: NaiveDate,
  to: NaiveDate,
) -> Result<Vec<NotRunSummary>, sqlx::Error> {
  sqlx::query_as::<_, NotRunSummary>(QUERY)
    .bind(agency.as_str())
    .bind(from)
    .bind(to)
    .bind(agency.late_threshold_secs())
    .fetch_all(db)
    .await
}

/// "25% of late trains never ran (1 of 4)", or `None` when there is nothing to take a share of.
/// A trip that never ran counts as a late one.
pub fn line(agency: Agency, routes: &[NotRunSummary]) -> Option<String> {
  let not_run: i64 = routes.iter().map(|r| r.not_run).sum();
  let all = not_run + routes.iter().map(|r| r.late).sum::<i64>();
  if all == 0 {
    return None;
  }
  let noun = match agency {
    Agency::CtaRail | Agency::Metra => "trains",
    Agency::CtaBus | Agency::Pace => "buses",
  };
  let pct = not_run as f64 * 100.0 / all as f64;
  Some(format!("{pct:.0}% of late {noun} never ran ({not_run} of {all})"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn share_of_late_trips_that_never_ran() {
    let s = |late, not_run| [NotRunSummary { late, not_run, ..Default::default() }];
    assert_eq!(line(Agency::Metra, &s(3, 1)).unwrap(), "25% of late trains never ran (1 of 4)");
    assert_eq!(line(Agency::CtaBus, &s(5, 0)).unwrap(), "0% of late buses never ran (0 of 5)");
    assert_eq!(line(Agency::CtaRail, &s(0, 0)), None);
  }
}
