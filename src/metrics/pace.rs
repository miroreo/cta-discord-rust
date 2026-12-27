//! Pace bus on-time metrics (experimental, off by default).
//!
//! Pace has no official realtime feed. Its public Bus Tracker site (an IBS "OnRoute WebWatch"
//! ASP.NET app) answers, for one route/direction/stop, with the next few buses' scheduled and
//! predicted times. Pace pairs the two itself, so no GTFS matching is needed: a crossing that drops
//! off the list has happened, and its last prediction is its arrival.
//!
//! This is an unofficial use of a website's own endpoints, so it is deliberately gentle: opt-in
//! (`PACE_OTP_ENABLED=1`), only the routes named in `PACE_OTP_ROUTES`, a few stops per route,
//! one request at a time with a pause between, and a long back-off after repeated failures.
//! Times have minute resolution, so delays are only good to about a minute.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::{America::Chicago, Tz};
use serde::Deserialize;
use sqlx::{Pool, Postgres};
use tokio::time::{interval, sleep, MissedTickBehavior};

use super::{record_observation, Agency, Observation};

const BASE_URL: &str = "https://tmweb.pacebus.com/TMWebWatch";
const USER_AGENT: &str = "cta-discord-bot-otp/0.1 (transit on-time research; low request rate)";
const DEFAULT_POLL_SECS: u64 = 300;
/// Stops sampled per route direction, spread along the route.
const STOPS_PER_DIRECTION: usize = 3;
/// Pause between requests.
const REQUEST_GAP: Duration = Duration::from_secs(2);
/// After this many failed requests in a row, stop for `BACKOFF` instead of hammering the site.
const MAX_CONSECUTIVE_FAILURES: u32 = 8;
const BACKOFF: Duration = Duration::from_secs(30 * 60);
/// A crossing that leaves the list while still predicted this far out was cancelled, not reached.
const MAX_EARLY_DROP_SECS: i64 = 3 * 60;
const MAX_PLAUSIBLE_DELAY_SECS: i32 = 90 * 60;

#[derive(Debug, Deserialize)]
struct Envelope<T> {
  d: T,
}

#[derive(Debug, Deserialize)]
struct NamedId {
  name: String,
  id: i64,
}

/// The site sends `null` instead of an empty list when there is nothing to show.
fn null_as_empty<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
  D: serde::Deserializer<'de>,
  T: Deserialize<'de>,
{
  Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StopTimesBody {
  #[serde(default, deserialize_with = "null_as_empty")]
  route_stops: Vec<RouteStops>,
}

#[derive(Debug, Deserialize)]
struct RouteStops {
  #[serde(default, deserialize_with = "null_as_empty")]
  stops: Vec<StopEntry>,
}

#[derive(Debug, Deserialize)]
struct StopEntry {
  #[serde(default, deserialize_with = "null_as_empty")]
  crossings: Vec<RawCrossing>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCrossing {
  #[serde(default)]
  cancelled: bool,
  sched_time: Option<String>,
  sched_period: Option<String>,
  pred_time: Option<String>,
  pred_period: Option<String>,
}

/// One scheduled bus at a stop and its predicted time, if it has one.
#[derive(Debug, Clone, PartialEq)]
pub struct Crossing {
  pub scheduled: DateTime<Utc>,
  pub predicted: Option<DateTime<Utc>>,
}

/// "2:30" + "pm" as the instant nearest `now` (the site only shows the next few buses, so the
/// right day is whichever of yesterday/today/tomorrow lands closest).
pub fn parse_clock(time: &str, period: &str, now: DateTime<Tz>) -> Option<DateTime<Tz>> {
  let (h, m) = time.trim().split_once(':')?;
  let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
  let pm = match period.trim().to_ascii_lowercase().as_str() {
    "pm" => true,
    "am" => false,
    _ => return None,
  };
  if !(1..=12).contains(&h) || m > 59 {
    return None;
  }
  let hour24 = (h % 12) + if pm { 12 } else { 0 };
  let clock = NaiveTime::from_hms_opt(hour24, m, 0)?;
  let today: NaiveDate = now.date_naive();
  [today.pred_opt()?, today, today.succ_opt()?]
    .into_iter()
    .filter_map(|d| Chicago.from_local_datetime(&d.and_time(clock)).earliest())
    .min_by_key(|t| (*t - now).num_seconds().abs())
}

fn crossings_from(body: StopTimesBody, now: DateTime<Tz>) -> Vec<Crossing> {
  body
    .route_stops
    .into_iter()
    .flat_map(|r| r.stops)
    .flat_map(|s| s.crossings)
    .filter(|c| !c.cancelled)
    .filter_map(|c| {
      let scheduled = parse_clock(c.sched_time.as_deref()?, c.sched_period.as_deref()?, now)?;
      let predicted = match (c.pred_time.as_deref(), c.pred_period.as_deref()) {
        (Some(t), Some(p)) => parse_clock(t, p, now),
        _ => None,
      };
      Some(Crossing { scheduled: scheduled.to_utc(), predicted: predicted.map(|p| p.to_utc()) })
    })
    .collect()
}

/// A bus that has passed a stop.
#[derive(Debug, Clone, PartialEq)]
pub struct Passed {
  pub scheduled: DateTime<Utc>,
  pub actual: DateTime<Utc>,
}

struct Pending {
  predicted: Option<DateTime<Utc>>,
  seen: DateTime<Utc>,
}

/// Per stop: the crossings last listed. One that disappears has been passed.
#[derive(Default)]
pub struct StopTracker {
  pending: HashMap<DateTime<Utc>, Pending>,
}

impl StopTracker {
  pub fn update(&mut self, now: DateTime<Utc>, listed: Vec<Crossing>) -> Vec<Passed> {
    let mut next: HashMap<DateTime<Utc>, Pending> = HashMap::new();
    for c in listed {
      // Keep the last prediction if the site stops showing one for a bus that is about to arrive.
      let predicted = c
        .predicted
        .or_else(|| self.pending.get(&c.scheduled).and_then(|p| p.predicted));
      next.insert(c.scheduled, Pending { predicted, seen: now });
    }
    let mut out = Vec::new();
    for (scheduled, old) in &self.pending {
      if next.contains_key(scheduled) {
        continue;
      }
      let Some(predicted) = old.predicted else { continue };
      if (predicted - now).num_seconds() > MAX_EARLY_DROP_SECS {
        continue;
      }
      out.push(Passed { scheduled: *scheduled, actual: predicted.clamp(old.seen, now) });
    }
    self.pending = next;
    out
  }
}

/// A stop being watched.
#[derive(Debug, Clone)]
struct Target {
  route_id: i64,
  route: String,
  direction_id: i64,
  direction: String,
  stop_id: i64,
}

struct Client {
  http: reqwest::Client,
}

impl Client {
  async fn call<T: for<'de> Deserialize<'de>>(
    &self,
    path: &str,
    body: serde_json::Value,
  ) -> Result<T, String> {
    let text = self
      .http
      .post(format!("{BASE_URL}/{path}"))
      .header(reqwest::header::CONTENT_TYPE, "application/json; charset=utf-8")
      .body(body.to_string())
      .send()
      .await
      .map_err(|e| e.to_string())?
      .error_for_status()
      .map_err(|e| e.to_string())?
      .text()
      .await
      .map_err(|e| e.to_string())?;
    serde_json::from_str::<Envelope<T>>(&text)
      .map(|r| r.d)
      .map_err(|e| format!("unexpected response from {path}: {e}"))
  }

  async fn routes(&self) -> Result<Vec<NamedId>, String> {
    self.call("Arrivals.aspx/getRoutes", serde_json::json!({})).await
  }

  async fn directions(&self, route: i64) -> Result<Vec<NamedId>, String> {
    self
      .call("Arrivals.aspx/getDirections", serde_json::json!({ "routeID": route }))
      .await
  }

  async fn stops(&self, route: i64, direction: i64) -> Result<Vec<NamedId>, String> {
    self
      .call(
        "Arrivals.aspx/getStops",
        serde_json::json!({ "routeID": route, "directionID": direction }),
      )
      .await
  }

  async fn stop_times(&self, t: &Target) -> Result<StopTimesBody, String> {
    self
      .call(
        "Arrivals.aspx/getStopTimes",
        serde_json::json!({
          "routeID": t.route_id, "directionID": t.direction_id, "stopID": t.stop_id,
          "tpID": 0, "useArrivalTimes": true
        }),
      )
      .await
  }
}

/// Stops spread along the route, skipping the very ends (terminals only show departures).
fn sample_stops(stops: &[NamedId], count: usize) -> Vec<i64> {
  if stops.len() <= 2 || count == 0 {
    return stops.iter().map(|s| s.id).collect();
  }
  let inner = &stops[1..stops.len() - 1];
  let count = count.min(inner.len());
  (0..count)
    .map(|i| inner[(i * 2 + 1) * inner.len() / (count * 2)].id)
    .collect()
}

/// "208 - Golf Road" -> "208".
fn route_abbr(name: &str) -> &str {
  name.split(" - ").next().unwrap_or(name).trim()
}

async fn discover(client: &Client, wanted: &[String]) -> Result<Vec<Target>, String> {
  let routes = client.routes().await?;
  let mut targets = Vec::new();
  for abbr in wanted {
    let Some(route) = routes.iter().find(|r| route_abbr(&r.name) == abbr) else {
      println!("OTP: Pace route {abbr} not found on the tracker, skipping.");
      continue;
    };
    sleep(REQUEST_GAP).await;
    for dir in client.directions(route.id).await? {
      sleep(REQUEST_GAP).await;
      let stops = client.stops(route.id, dir.id).await?;
      for stop_id in sample_stops(&stops, STOPS_PER_DIRECTION) {
        targets.push(Target {
          route_id: route.id,
          route: abbr.clone(),
          direction_id: dir.id,
          direction: dir.name.clone(),
          stop_id,
        });
      }
    }
  }
  Ok(targets)
}

fn observation(t: &Target, p: &Passed) -> Option<Observation> {
  let scheduled = p.scheduled.with_timezone(&Chicago);
  let actual_at = p.actual.with_timezone(&Chicago);
  if super::delay_secs(scheduled, actual_at).abs() > MAX_PLAUSIBLE_DELAY_SECS {
    return None;
  }
  Some(Observation {
    agency: Agency::Pace,
    route_id: t.route.clone(),
    // Pace gives no trip id, so one is made from what identifies the bus: route, direction, time.
    trip_id: format!("{}:{}:{}", t.route, t.direction, scheduled.format("%H%M")),
    stop_id: t.stop_id.to_string(),
    service_date: scheduled.date_naive(),
    scheduled_at: scheduled,
    actual_at,
  })
}

/// Opt in with `PACE_OTP_ENABLED=1` and name the routes in `PACE_OTP_ROUTES` (e.g. `208,290`).
pub async fn run(db: Pool<Postgres>) {
  if std::env::var("PACE_OTP_ENABLED").as_deref() != Ok("1") {
    println!("OTP: Pace metrics are off (set PACE_OTP_ENABLED=1 and PACE_OTP_ROUTES to turn on).");
    return;
  }
  let wanted: Vec<String> = std::env::var("PACE_OTP_ROUTES")
    .unwrap_or_default()
    .split(',')
    .map(|r| r.trim().to_string())
    .filter(|r| !r.is_empty())
    .collect();
  if wanted.is_empty() {
    println!("OTP: PACE_OTP_ROUTES is empty, Pace metrics disabled.");
    return;
  }
  let poll_secs = std::env::var("PACE_OTP_POLL_SECS")
    .ok()
    .and_then(|s| s.parse().ok())
    .unwrap_or(DEFAULT_POLL_SECS);
  let http = match reqwest::Client::builder()
    .user_agent(USER_AGENT)
    .timeout(Duration::from_secs(20))
    .build()
  {
    Ok(h) => h,
    Err(e) => {
      println!("OTP: couldn't build Pace HTTP client: {e}");
      return;
    }
  };
  let client = Client { http };
  let targets = match discover(&client, &wanted).await {
    Ok(t) if !t.is_empty() => t,
    Ok(_) => {
      println!("OTP: no Pace stops found for routes {}, Pace metrics disabled.", wanted.join(","));
      return;
    }
    Err(e) => {
      println!("OTP: couldn't look up Pace routes, Pace metrics disabled: {e}");
      return;
    }
  };
  println!(
    "OTP: Pace collector started: {} stops on routes {}. Polling every {poll_secs} seconds.",
    targets.len(),
    wanted.join(",")
  );

  let mut trackers: HashMap<(i64, i64, i64), StopTracker> = HashMap::new();
  let mut failures = 0u32;
  let mut ticker = interval(Duration::from_secs(poll_secs));
  ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
  loop {
    ticker.tick().await;
    let (mut passed_total, mut stored) = (0, 0);
    for t in &targets {
      sleep(REQUEST_GAP).await;
      let body = match client.stop_times(t).await {
        Ok(b) => {
          failures = 0;
          b
        }
        Err(e) => {
          failures += 1;
          println!("OTP: Pace stop times failed ({failures} in a row): {e}");
          if failures >= MAX_CONSECUTIVE_FAILURES {
            println!("OTP: Pace keeps failing; pausing for {} minutes.", BACKOFF.as_secs() / 60);
            sleep(BACKOFF).await;
            failures = 0;
          }
          continue;
        }
      };
      let now = Utc::now();
      let listed = crossings_from(body, now.with_timezone(&Chicago));
      let tracker = trackers.entry((t.route_id, t.direction_id, t.stop_id)).or_default();
      for p in tracker.update(now, listed) {
        passed_total += 1;
        let Some(obs) = observation(t, &p) else { continue };
        match record_observation(&db, &obs).await {
          Ok(true) => stored += 1,
          Ok(false) => {}
          Err(e) => println!("OTP: failed to record Pace observation: {e}"),
        }
      }
    }
    if passed_total > 0 {
      println!("OTP: Pace {} stops, {passed_total} arrivals, {stored} stored", targets.len());
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn now() -> DateTime<Tz> {
    Chicago.with_ymd_and_hms(2026, 12, 14, 14, 1, 0).unwrap()
  }

  fn at(h: u32, m: u32) -> DateTime<Utc> {
    Chicago.with_ymd_and_hms(2026, 12, 14, h, m, 0).unwrap().to_utc()
  }

  #[test]
  fn parses_twelve_hour_clock() {
    assert_eq!(parse_clock("2:30", "pm", now()).unwrap().to_utc(), at(14, 30));
    assert_eq!(parse_clock("12:05", "pm", now()).unwrap().to_utc(), at(12, 5));
    assert_eq!(parse_clock("12:05", "am", now()).unwrap().date_naive().day(), 15);
    assert!(parse_clock("13:00", "pm", now()).is_none());
    assert!(parse_clock("2:30", "xx", now()).is_none());
  }

  #[test]
  fn picks_the_nearest_day_across_midnight() {
    let late = Chicago.with_ymd_and_hms(2026, 12, 14, 23, 50, 0).unwrap();
    let after = parse_clock("12:10", "am", late).unwrap();
    assert_eq!(after.date_naive(), NaiveDate::from_ymd_opt(2026, 12, 15).unwrap());
    let early = Chicago.with_ymd_and_hms(2026, 12, 15, 0, 5, 0).unwrap();
    let before = parse_clock("11:55", "pm", early).unwrap();
    assert_eq!(before.date_naive(), NaiveDate::from_ymd_opt(2026, 12, 14).unwrap());
  }

  #[test]
  fn parses_the_stop_times_response() {
    let json = r#"{"d":{"errorMessage":null,"routeStops":[{"routeID":8,"stops":[{"stopID":1,
      "crossings":[
        {"cancelled":false,"schedTime":"2:30","schedPeriod":"pm","predTime":"2:33","predPeriod":"pm"},
        {"cancelled":false,"schedTime":"2:56","schedPeriod":"pm","predTime":null,"predPeriod":null},
        {"cancelled":true,"schedTime":"3:23","schedPeriod":"pm","predTime":null,"predPeriod":null}]}]}]}}"#;
    let body: Envelope<StopTimesBody> = serde_json::from_str(json).unwrap();
    let c = crossings_from(body.d, now());
    assert_eq!(c.len(), 2);
    assert_eq!(c[0], Crossing { scheduled: at(14, 30), predicted: Some(at(14, 33)) });
    assert_eq!(c[1].predicted, None);
  }

  #[test]
  fn null_lists_mean_nothing_to_show() {
    for json in [
      r#"{"d":{"routeStops":null}}"#,
      r#"{"d":{"routeStops":[{"stops":null}]}}"#,
      r#"{"d":{"routeStops":[{"stops":[{"crossings":null}]}]}}"#,
    ] {
      let body: Envelope<StopTimesBody> = serde_json::from_str(json).unwrap();
      assert!(crossings_from(body.d, now()).is_empty());
    }
  }

  #[test]
  fn a_crossing_that_leaves_the_list_is_an_arrival_at_its_last_prediction() {
    let mut t = StopTracker::default();
    let c = |s, p| Crossing { scheduled: s, predicted: p };
    t.update(at(14, 0), vec![c(at(14, 2), Some(at(14, 4))), c(at(14, 30), Some(at(14, 31)))]);
    let out = t.update(at(14, 5), vec![c(at(14, 30), Some(at(14, 31)))]);
    assert_eq!(out, vec![Passed { scheduled: at(14, 2), actual: at(14, 4) }]);
  }

  #[test]
  fn keeps_the_last_prediction_when_the_site_drops_it() {
    let mut t = StopTracker::default();
    let c = |s, p| Crossing { scheduled: s, predicted: p };
    t.update(at(14, 0), vec![c(at(14, 2), Some(at(14, 4)))]);
    t.update(at(14, 2), vec![c(at(14, 2), None)]);
    let out = t.update(at(14, 5), vec![]);
    assert_eq!(out[0].actual, at(14, 4));
  }

  #[test]
  fn far_off_or_unpredicted_crossings_are_not_arrivals() {
    let mut t = StopTracker::default();
    let c = |s, p| Crossing { scheduled: s, predicted: p };
    t.update(at(14, 0), vec![c(at(14, 40), Some(at(14, 41))), c(at(14, 50), None)]);
    assert!(t.update(at(14, 1), vec![]).is_empty());
  }

  #[test]
  fn samples_inner_stops_spread_along_the_route() {
    let stops: Vec<NamedId> = (0..12).map(|i| NamedId { name: i.to_string(), id: i }).collect();
    let picked = sample_stops(&stops, 3);
    assert_eq!(picked.len(), 3);
    assert!(picked.iter().all(|&id| id != 0 && id != 11));
    assert!(picked.windows(2).all(|w| w[0] < w[1]));
  }

  #[test]
  fn abbreviates_route_names() {
    assert_eq!(route_abbr("208 - Golf Road"), "208");
    assert_eq!(route_abbr("100 - Pulse Milwaukee Line"), "100");
  }
}
