//! Headway reliability: the gap between consecutive vehicles at a stop, compared with the gap the
//! schedule promises between the same two trips.
//!
//! On frequent service riders feel the gap, not the timetable slot, and operators space vehicles
//! by headway rather than holding each one to its slot, so trip-by-trip schedule adherence is a
//! poor measure there. A gap needs no trip matching beyond what the schedule already gives: for
//! two consecutive scheduled trips at a stop, the observed gap is `actual_B - actual_A` and the
//! promised gap is `scheduled_B - scheduled_A`.
//!
//! The pairs come from `observations`, so a pair only counts when both trips were observed at that
//! stop. If a trip in between wasn't, the pair spans two trips and is compared against the schedule
//! over the same span, so it stays consistent.

use chrono::NaiveDate;
use sqlx::{Executor, Postgres};

use super::report::{route_display_name, worst_routes};
use super::Agency;

/// Scheduled gaps outside this range aren't frequent service (or are two patterns at one stop).
const MIN_SCHEDULED_GAP_SECS: i32 = 60;
const MAX_SCHEDULED_GAP_SECS: i32 = 15 * 60;
/// A gap is on target when it runs no more than this much longer than scheduled.
const ALLOWED_EXTRA_SECS: i32 = 3 * 60;
/// A gap shorter than this share of the scheduled one means vehicles are bunched.
const BUNCHED_BELOW: f64 = 0.5;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct HeadwaySummary {
  pub route_id: String,
  pub gaps: i64,
  pub on_target: i64,
  pub bunched: i64,
  /// Average of (observed gap - scheduled gap), in seconds. Positive = longer waits than promised.
  pub avg_extra_secs: Option<f64>,
}

impl HeadwaySummary {
  pub fn on_target_pct(&self) -> f64 {
    pct(self.on_target, self.gaps)
  }

  pub fn bunched_pct(&self) -> f64 {
    pct(self.bunched, self.gaps)
  }
}

fn pct(part: i64, whole: i64) -> f64 {
  if whole == 0 {
    0.0
  } else {
    part as f64 * 100.0 / whole as f64
  }
}

/// Per-route headway figures for the service dates in `from..=to`. Routes with no frequent-service
/// pairs don't appear, so this is empty for agencies such as Metra.
pub async fn summarize(
  db: impl Executor<'_, Database = Postgres>,
  agency: Agency,
  from: NaiveDate,
  to: NaiveDate,
) -> Result<Vec<HeadwaySummary>, sqlx::Error> {
  sqlx::query_as::<_, HeadwaySummary>(
    "WITH ordered AS (
       SELECT route_id, scheduled_at, actual_at,
              LAG(scheduled_at) OVER w AS prev_scheduled,
              LAG(actual_at) OVER w AS prev_actual
       FROM observations
       WHERE agency = $1 AND service_date BETWEEN $2 AND $3
       WINDOW w AS (PARTITION BY route_id, stop_id, service_date ORDER BY scheduled_at)
     ), gaps AS (
       SELECT route_id,
              EXTRACT(EPOCH FROM (scheduled_at - prev_scheduled))::float8 AS scheduled_gap,
              EXTRACT(EPOCH FROM (actual_at - prev_actual))::float8 AS actual_gap
       FROM ordered
       WHERE prev_scheduled IS NOT NULL
     )
     SELECT route_id,
            COUNT(*) AS gaps,
            COUNT(*) FILTER (WHERE actual_gap <= scheduled_gap + $6) AS on_target,
            COUNT(*) FILTER (WHERE actual_gap < scheduled_gap * $7) AS bunched,
            AVG(actual_gap - scheduled_gap)::float8 AS avg_extra_secs
     FROM gaps
     WHERE scheduled_gap BETWEEN $4 AND $5
     GROUP BY route_id
     ORDER BY route_id;",
  )
  .bind(agency.as_str())
  .bind(from)
  .bind(to)
  .bind(f64::from(MIN_SCHEDULED_GAP_SECS))
  .bind(f64::from(MAX_SCHEDULED_GAP_SECS))
  .bind(f64::from(ALLOWED_EXTRA_SECS))
  .bind(BUNCHED_BELOW)
  .fetch_all(db)
  .await
}

fn format_extra(secs: f64) -> String {
  let sign = if secs < 0.0 { "-" } else { "+" };
  let abs = secs.abs().round() as i64;
  format!("{sign}{}:{:02}", abs / 60, abs % 60)
}

/// One line with the overall headway figures, or `None` when there are no frequent-service gaps.
pub fn overall_line(rows: &[HeadwaySummary]) -> Option<String> {
  if rows.is_empty() {
    return None;
  }
  let gaps: i64 = rows.iter().map(|r| r.gaps).sum();
  let on_target: i64 = rows.iter().map(|r| r.on_target).sum();
  let bunched: i64 = rows.iter().map(|r| r.bunched).sum();
  Some(format!(
    "Headways: {:.1}% on target (within +3 min), {:.1}% bunched ({gaps} gaps)",
    pct(on_target, gaps),
    pct(bunched, gaps)
  ))
}

/// A section for a report, or `None` when the agency has no frequent-service gaps to show.
pub fn format_headways(agency: Agency, rows: &[HeadwaySummary]) -> Option<String> {
  if rows.is_empty() {
    return None;
  }
  let gaps: i64 = rows.iter().map(|r| r.gaps).sum();
  let on_target: i64 = rows.iter().map(|r| r.on_target).sum();
  let bunched: i64 = rows.iter().map(|r| r.bunched).sum();
  let mut out = format!(
    "**Headways** — gaps between vehicles vs. schedule\n\
     **Overall: {:.1}% on target** (within +3 min), {:.1}% bunched ({gaps} gaps)\n\n",
    pct(on_target, gaps),
    pct(bunched, gaps)
  );
  let (shown, left_out) = worst_routes(rows, HeadwaySummary::on_target_pct, |r| r.gaps);
  for r in shown {
    out.push_str(&format!(
      "**{}** — {:.1}% on target, {:.1}% bunched, avg {} ({} gaps)\n",
      route_display_name(agency, &r.route_id),
      r.on_target_pct(),
      r.bunched_pct(),
      r.avg_extra_secs.map_or_else(|| "n/a".into(), format_extra),
      r.gaps
    ));
  }
  if left_out > 0 {
    out.push_str(&format!("\n…and {left_out} more routes (showing the lowest on target).\n"));
  }
  Some(out)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn row(route: &str, gaps: i64, on_target: i64, bunched: i64, extra: f64) -> HeadwaySummary {
    HeadwaySummary {
      route_id: route.into(),
      gaps,
      on_target,
      bunched,
      avg_extra_secs: Some(extra),
    }
  }

  #[test]
  fn overall_line_summarizes_all_routes() {
    let rows = [row("Red", 100, 80, 10, 45.0), row("Blue", 100, 60, 20, -30.0)];
    assert_eq!(
      overall_line(&rows).unwrap(),
      "Headways: 70.0% on target (within +3 min), 15.0% bunched (200 gaps)"
    );
    assert!(overall_line(&[]).is_none());
  }

  #[test]
  fn no_rows_means_no_section() {
    assert!(format_headways(Agency::CtaRail, &[]).is_none());
  }

  #[test]
  fn overall_and_per_route_lines() {
    let rows = [row("Red", 100, 80, 10, 45.0), row("Blue", 100, 60, 20, -30.0)];
    let text = format_headways(Agency::CtaRail, &rows).unwrap();
    assert!(text.contains("**Overall: 70.0% on target**"), "{text}");
    assert!(text.contains("15.0% bunched (200 gaps)"), "{text}");
    assert!(text.contains("**Red Line** — 80.0% on target, 10.0% bunched, avg +0:45 (100 gaps)"));
    assert!(text.contains("**Blue Line** — 60.0% on target, 20.0% bunched, avg -0:30 (100 gaps)"));
  }

  #[test]
  fn a_long_route_list_shows_only_the_worst_well_sampled_routes() {
    // 30 routes: r00 is the worst but has too few gaps to rank, r01 is the worst ranked.
    let rows: Vec<_> = (0..30)
      .map(|i| {
        let gaps = if i == 0 { 3 } else { 50 };
        row(&format!("r{i:02}"), gaps, i64::from(i), 0, 0.0)
      })
      .collect();
    let text = format_headways(Agency::CtaBus, &rows).unwrap();
    assert!(text.contains("**r01**"), "{text}");
    assert!(!text.contains("**r00**"), "{text}");
    assert!(!text.contains("**r29**"), "{text}");
    assert!(text.contains("more routes"), "{text}");
    assert!(text.len() < 4096, "{}", text.len());
  }
}
