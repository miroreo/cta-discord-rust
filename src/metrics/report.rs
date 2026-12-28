//! Aggregates `observations` into on-time performance summaries.

use chrono::{Duration, NaiveDate, Utc};
use chrono_tz::America::Chicago;
use sqlx::{Executor, Postgres};

use super::{Agency, EARLY_THRESHOLD_SECS};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
  Today,
  Yesterday,
  Last7Days,
  Last30Days,
}

impl Period {
  pub fn parse(s: &str) -> Option<Self> {
    match s {
      "today" => Some(Period::Today),
      "yesterday" => Some(Period::Yesterday),
      "7d" => Some(Period::Last7Days),
      "30d" => Some(Period::Last30Days),
      _ => None,
    }
  }

  pub fn label(self) -> &'static str {
    match self {
      Period::Today => "Today",
      Period::Yesterday => "Yesterday",
      Period::Last7Days => "Last 7 days",
      Period::Last30Days => "Last 30 days",
    }
  }

  /// Inclusive service-date range, in Chicago time.
  pub fn date_range(self) -> (NaiveDate, NaiveDate) {
    let today = Utc::now().with_timezone(&Chicago).date_naive();
    self.date_range_from(today)
  }

  fn date_range_from(self, today: NaiveDate) -> (NaiveDate, NaiveDate) {
    match self {
      Period::Today => (today, today),
      Period::Yesterday => (today - Duration::days(1), today - Duration::days(1)),
      Period::Last7Days => (today - Duration::days(6), today),
      Period::Last30Days => (today - Duration::days(29), today),
    }
  }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RouteSummary {
  pub route_id: String,
  pub total: i64,
  pub on_time: i64,
  pub avg_delay_secs: Option<f64>,
}

impl RouteSummary {
  pub fn on_time_pct(&self) -> f64 {
    if self.total == 0 {
      0.0
    } else {
      self.on_time as f64 * 100.0 / self.total as f64
    }
  }
}

pub async fn summarize(
  db: impl Executor<'_, Database = Postgres>,
  agency: Agency,
  from: NaiveDate,
  to: NaiveDate,
) -> Result<Vec<RouteSummary>, sqlx::Error> {
  sqlx::query_as::<_, RouteSummary>(
    "SELECT route_id,
            COUNT(*) AS total,
            COUNT(*) FILTER (WHERE delay_secs BETWEEN $4 AND $5) AS on_time,
            AVG(delay_secs)::float8 AS avg_delay_secs
     FROM observations
     WHERE agency = $1 AND service_date BETWEEN $2 AND $3
     GROUP BY route_id
     ORDER BY route_id;",
  )
  .bind(agency.as_str())
  .bind(from)
  .bind(to)
  .bind(EARLY_THRESHOLD_SECS)
  .bind(agency.late_threshold_secs())
  .fetch_all(db)
  .await
}

pub fn route_display_name(agency: Agency, route_id: &str) -> String {
  match (agency, route_id) {
    (Agency::CtaRail, "Red") => "Red Line".into(),
    (Agency::CtaRail, "Blue") => "Blue Line".into(),
    (Agency::CtaRail, "Brn") => "Brown Line".into(),
    (Agency::CtaRail, "G") => "Green Line".into(),
    (Agency::CtaRail, "Org") => "Orange Line".into(),
    (Agency::CtaRail, "P") => "Purple Line".into(),
    (Agency::CtaRail, "Pink") => "Pink Line".into(),
    (Agency::CtaRail, "Y") => "Yellow Line".into(),
    _ => route_id.to_string(),
  }
}

fn format_delay(secs: f64) -> String {
  let sign = if secs < 0.0 { "-" } else { "+" };
  let abs = secs.abs().round() as i64;
  format!("{sign}{}:{:02}", abs / 60, abs % 60)
}

/// Embeds are capped at 4,096 characters, so a long route list shows only its worst routes.
const MAX_ROUTES_SHOWN: usize = 15;
/// A route needs this many data points to be ranked among the worst (one bad arrival isn't a trend).
const MIN_OBSERVATIONS_TO_RANK: i64 = 10;

/// All rows when there are few; otherwise the worst-scoring well-sampled ones. Also returns how
/// many rows were left out.
pub(super) fn worst_routes<T>(
  rows: &[T],
  score: impl Fn(&T) -> f64,
  samples: impl Fn(&T) -> i64,
) -> (Vec<&T>, usize) {
  let mut shown: Vec<&T> = rows.iter().collect();
  if shown.len() <= MAX_ROUTES_SHOWN {
    return (shown, 0);
  }
  shown.retain(|r| samples(r) >= MIN_OBSERVATIONS_TO_RANK);
  shown.sort_by(|a, b| score(a).total_cmp(&score(b)));
  shown.truncate(MAX_ROUTES_SHOWN);
  let left_out = rows.len() - shown.len();
  (shown, left_out)
}

/// Overall figure (all routes combined) plus a line per route (the worst ones when there are many).
pub fn format_summary(agency: Agency, rows: &[RouteSummary]) -> String {
  if rows.is_empty() {
    return "No observations recorded for this period.".to_string();
  }
  let total: i64 = rows.iter().map(|r| r.total).sum();
  let on_time: i64 = rows.iter().map(|r| r.on_time).sum();
  let overall = on_time as f64 * 100.0 / total as f64;
  let mut out = format!("**Overall: {overall:.1}% on time** ({total} observations)\n\n");
  let (shown, left_out) = worst_routes(rows, RouteSummary::on_time_pct, |r| r.total);
  for r in shown {
    out.push_str(&format!(
      "**{}** — {:.1}% on time, avg {} ({} obs)\n",
      route_display_name(agency, &r.route_id),
      r.on_time_pct(),
      r.avg_delay_secs.map_or_else(|| "n/a".into(), format_delay),
      r.total
    ));
  }
  if left_out > 0 {
    out.push_str(&format!("\n…and {left_out} more routes (showing the lowest on-time).\n"));
  }
  out
}

/// Discord rejects an embed description longer than this.
const MAX_DESCRIPTION_CHARS: usize = 4000;

/// The full report text for one agency: on-time performance, plus headways where the agency has
/// frequent service. `None` when there are no observations at all.
pub async fn full_report(
  db: &sqlx::Pool<Postgres>,
  agency: Agency,
  from: NaiveDate,
  to: NaiveDate,
) -> Result<Option<String>, sqlx::Error> {
  let rows = summarize(db, agency, from, to).await?;
  if rows.is_empty() {
    return Ok(None);
  }
  let mut text = format_summary(agency, &rows);
  // The headway section is an extra: a failed query shouldn't hide the on-time figures.
  match super::headway::summarize(db, agency, from, to).await {
    Ok(gaps) => {
      if let Some(section) = super::headway::format_headways(agency, &gaps) {
        text.push_str("\n\n");
        text.push_str(&section);
      }
    }
    Err(e) => println!("OTP: headway query failed: {e}"),
  }
  Ok(Some(text.chars().take(MAX_DESCRIPTION_CHARS).collect()))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn row(route: &str, total: i64, on_time: i64, avg: f64) -> RouteSummary {
    RouteSummary { route_id: route.into(), total, on_time, avg_delay_secs: Some(avg) }
  }

  #[test]
  fn period_ranges() {
    let today = NaiveDate::from_ymd_opt(2026, 12, 12).unwrap();
    assert_eq!(Period::Today.date_range_from(today), (today, today));
    let y = NaiveDate::from_ymd_opt(2026, 12, 11).unwrap();
    assert_eq!(Period::Yesterday.date_range_from(today), (y, y));
    assert_eq!(
      Period::Last7Days.date_range_from(today).0,
      NaiveDate::from_ymd_opt(2026, 12, 6).unwrap()
    );
  }

  #[test]
  fn formats_delays() {
    assert_eq!(format_delay(90.0), "+1:30");
    assert_eq!(format_delay(-45.0), "-0:45");
  }

  #[test]
  fn summary_aggregates_overall_and_per_route() {
    let text = format_summary(Agency::CtaRail, &[row("Blue", 100, 90, 60.0), row("Red", 100, 70, 120.0)]);
    assert!(text.contains("Overall: 80.0% on time"));
    assert!(text.contains("Blue Line"));
    assert!(text.contains("90.0% on time"));
    assert_eq!(format_summary(Agency::CtaRail, &[]), "No observations recorded for this period.");
  }
}
