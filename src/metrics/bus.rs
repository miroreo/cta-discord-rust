//! CTA bus: Bus Tracker predictions compared against the GTFS schedule.
//!
//! Bus Tracker trip ids (`tatripid`) don't appear anywhere in CTA's GTFS, so like CTA rail each bus
//! is pinned to a scheduled trip when it first appears: the trip on its route nearest the bus's
//! first predicted stop. Later stops are scored against that trip, and the pinning stop is not.
//!
//! The API caps requests at 10 routes / 10 vehicles per call and keys have a daily call budget, so
//! only a configured set of routes is tracked, polled every few minutes. Predictions are
//! minute-resolution, so individual delays are only good to about +-1 minute.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use chrono_tz::America::Chicago;
use tokio::time::{interval, MissedTickBehavior};

use super::collector::{load_cta_schedule, ScheduleScope};
use super::metra::{Arrived, ArrivalTracker, TripFeed};
use super::pins;
use super::schedule::{Anchor, RailSchedule};
use super::{record_observation, Agency, Observation};
use crate::cta::bustracker::{
  BusTracker, Prediction, PredictionType, PredictionsParameters, StpidOrVid, VehiclesParameters,
  VidOrRt,
};
use crate::CTASharedData;

/// GTFS route type for buses.
const GTFS_ROUTE_TYPE_BUS: u8 = 3;
/// Busy routes tracked unless `OTP_BUS_ROUTES` (comma separated) says otherwise.
const DEFAULT_ROUTES: &str = "4,8,9,22,36,49,53,66,77,79";
/// Seconds between polls unless `OTP_BUS_POLL_SECS` says otherwise. One poll costs roughly
/// 1 + (buses / 10) API calls: the default routes run ~230 buses, ~25 calls, ~7,000 calls a day.
const DEFAULT_POLL_SECS: u64 = 300;
const API_BATCH: usize = 10;
const FORGET_SECS: i64 = 15 * 60;
const MAX_PLAUSIBLE_DELAY_SECS: i32 = 90 * 60;
const SCHEDULE_REFRESH: Duration = Duration::from_secs(24 * 60 * 60);
const SCHEDULE_RETRY: Duration = Duration::from_secs(60 * 60);

/// One bus's upcoming stops, from its predictions.
#[derive(Debug, Clone)]
pub struct BusSighting {
  pub route: String,
  /// `vid:tatripid`, unique for one bus on one trip.
  pub key: String,
  /// Upcoming (stop id, predicted arrival), soonest first.
  pub stops: Vec<(String, DateTime<Utc>)>,
}

/// Groups predictions by bus. Departure predictions and unparseable times are ignored.
pub fn sightings_from_predictions(predictions: &[Prediction]) -> Vec<BusSighting> {
  let mut by_key: HashMap<String, BusSighting> = HashMap::new();
  for p in predictions {
    if !matches!(p.typ, PredictionType::A) {
      continue;
    }
    let Ok(at) = BusTracker::parse_bustime(&p.prdtm) else {
      continue;
    };
    let key = format!("{}:{}", p.vid, p.tatripid);
    by_key
      .entry(key.clone())
      .or_insert_with(|| BusSighting { route: p.rt.clone(), key, stops: Vec::new() })
      .stops
      .push((p.stpid.to_string(), at.to_utc()));
  }
  let mut out: Vec<_> = by_key.into_values().collect();
  for s in &mut out {
    s.stops.sort_by_key(|(_, t)| *t);
  }
  out
}

/// Turns an arrival into a scored observation against the trip the bus was pinned to.
pub fn score(
  schedule: &RailSchedule,
  anchor: &Anchor,
  route: &str,
  pinned_stop: &str,
  a: &Arrived,
) -> Option<Observation> {
  // The pinning stop was matched by nearest time, so it says nothing about delay. Only timepoints
  // are held to the schedule: CTA interpolates times for every other stop, and buses routinely
  // run ahead of those.
  if a.stop_id == pinned_stop
    || schedule.route_of(anchor) != Some(route)
    || !schedule.is_timepoint(route, &a.stop_id)
  {
    return None;
  }
  let scheduled = schedule.scheduled_at(anchor, &a.stop_id)?;
  let actual_at = a.at.with_timezone(&Chicago);
  if super::delay_secs(scheduled, actual_at).abs() > MAX_PLAUSIBLE_DELAY_SECS {
    return None;
  }
  Some(Observation {
    agency: Agency::CtaBus,
    route_id: route.to_string(),
    trip_id: anchor.trip_id.clone(),
    stop_id: a.stop_id.clone(),
    service_date: anchor.service_date,
    scheduled_at: scheduled,
    actual_at,
  })
}

fn tracked_routes() -> Vec<String> {
  std::env::var("OTP_BUS_ROUTES")
    .unwrap_or_else(|_| DEFAULT_ROUTES.to_string())
    .split(',')
    .map(|r| r.trim().to_string())
    .filter(|r| !r.is_empty())
    .collect()
}

/// All predictions for the buses currently running on `routes`. Errors if any call fails, so a
/// partial result is never mistaken for buses having left.
async fn fetch_predictions(
  shared: &CTASharedData,
  routes: &[String],
) -> Result<Vec<Prediction>, String> {
  let mut vids = Vec::new();
  for chunk in routes.chunks(API_BATCH) {
    let vehicles = shared
      .bustracker
      .get_vehicles(VehiclesParameters { search: VidOrRt::Rt { route_codes: chunk.to_vec() } })
      .await
      .map_err(|e| format!("vehicles: {e}"))?;
    vids.extend(vehicles.into_iter().map(|v| v.vid));
  }
  let mut out = Vec::new();
  for chunk in vids.chunks(API_BATCH) {
    out.extend(
      shared
        .bustracker
        .get_predictions(PredictionsParameters { search: StpidOrVid::Vid { vid: chunk.to_vec() } })
        .await
        .map_err(|e| format!("predictions: {e}"))?,
    );
  }
  Ok(out)
}

pub async fn run(shared: Arc<CTASharedData>) {
  let routes = tracked_routes();
  let poll_secs = std::env::var("OTP_BUS_POLL_SECS")
    .ok()
    .and_then(|s| s.parse().ok())
    .unwrap_or(DEFAULT_POLL_SECS);
  let scope = ScheduleScope {
    route_type: GTFS_ROUTE_TYPE_BUS,
    only_routes: Some(routes.iter().cloned().collect::<HashSet<_>>()),
  };
  let mut schedule = match load_cta_schedule(false, scope.clone()).await {
    Ok(s) => s,
    Err(e) => {
      println!("OTP: could not load bus schedule, CTA bus metrics disabled: {e}");
      return;
    }
  };
  let mut loaded_at = std::time::Instant::now();
  let mut last_attempt = loaded_at;
  println!(
    "OTP: CTA bus collector started for routes {} (schedule valid through {:?}). Polling every {poll_secs} seconds.",
    routes.join(","),
    schedule.valid_through()
  );

  let mut tracker = ArrivalTracker::default();
  // bus key -> (trip it is pinned to, route, the stop it was pinned at)
  let mut pins: HashMap<String, (Anchor, String, String)> = HashMap::new();
  let mut last_seen: HashMap<String, DateTime<Utc>> = HashMap::new();
  let mut seeded = false;
  // Pins are stored in the database so a restart doesn't lose them.
  match pins::load(&shared.db, Agency::CtaBus, FORGET_SECS).await {
    Ok(stored) => {
      for p in stored {
        pins.insert(
          p.run_key,
          (Anchor { trip_id: p.trip_id, service_date: p.service_date }, p.route_id, p.pinned_stop),
        );
      }
      println!("OTP: restored {} bus pins from the database.", pins.len());
    }
    Err(e) => println!("OTP: couldn't load saved bus pins: {e}"),
  }
  // Buses seen recently, pinned or not. If we were running a moment ago, a bus missing from this
  // list is genuinely new; otherwise it may have been running for a while, so skip the first poll.
  match pins::load_seen(&shared.db, Agency::CtaBus, FORGET_SECS).await {
    Ok(seen) => {
      let times: Vec<_> = seen.iter().map(|(_, t)| *t).collect();
      seeded = pins::recently_active(&times, Utc::now(), 2 * poll_secs as i64);
      last_seen.extend(seen);
      println!("OTP: restored {} seen buses (resuming: {seeded}).", last_seen.len());
    }
    Err(e) => println!("OTP: couldn't load seen buses: {e}"),
  }
  let mut ticker = interval(Duration::from_secs(poll_secs));
  ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
  loop {
    ticker.tick().await;

    let today = Utc::now().with_timezone(&Chicago).date_naive();
    let expired = schedule.valid_through().is_none_or(|d| d < today);
    if (loaded_at.elapsed() > SCHEDULE_REFRESH || expired) && last_attempt.elapsed() > SCHEDULE_RETRY
    {
      last_attempt = std::time::Instant::now();
      match load_cta_schedule(true, scope.clone()).await {
        Ok(s) => {
          schedule = s;
          loaded_at = std::time::Instant::now();
          println!("OTP: reloaded bus schedule (valid through {:?}).", schedule.valid_through());
        }
        Err(e) => println!("OTP: bus schedule reload failed, keeping the old one: {e}"),
      }
    }

    let predictions = match fetch_predictions(&shared, &routes).await {
      Ok(p) => p,
      Err(e) => {
        println!("OTP: Bus Tracker failed: {e}");
        continue;
      }
    };
    let now = Utc::now();
    let sightings = sightings_from_predictions(&predictions);

    // Pin each bus that just appeared; buses already running at startup are skipped.
    for s in &sightings {
      let is_new = !last_seen.contains_key(&s.key);
      last_seen.insert(s.key.clone(), now);
      if !seeded || !is_new {
        continue;
      }
      let Some((stop, at)) = s.stops.first() else { continue };
      if let Some(anchor) = schedule.anchor(&s.route, stop, at.with_timezone(&Chicago)) {
        let saved = pins::StoredPin {
          run_key: s.key.clone(),
          trip_id: anchor.trip_id.clone(),
          service_date: anchor.service_date,
          route_id: s.route.clone(),
          pinned_stop: stop.clone(),
          last_seen: now,
        };
        if let Err(e) = pins::save(&shared.db, Agency::CtaBus, &saved).await {
          println!("OTP: couldn't save bus pin: {e}");
        }
        pins.insert(s.key.clone(), (anchor, s.route.clone(), stop.clone()));
      }
    }
    seeded = true;

    let buses = sightings.len();
    let seen_keys: Vec<String> = sightings.iter().map(|s| s.key.clone()).collect();
    let feed: Vec<TripFeed> = sightings
      .into_iter()
      .map(|s| TripFeed {
        trip_id: s.key,
        service_date: today,
        stops: s.stops,
      })
      .collect();
    let arrivals = tracker.update(now, feed);
    let (mut scored, mut stored) = (0, 0);
    for a in &arrivals {
      let Some((anchor, route, pinned_stop)) = pins.get(&a.trip_id) else {
        continue;
      };
      let Some(obs) = score(&schedule, anchor, route, pinned_stop, a) else {
        continue;
      };
      scored += 1;
      match record_observation(&shared.db, &obs).await {
        Ok(true) => stored += 1,
        Ok(false) => {}
        Err(e) => println!("OTP: failed to record bus observation: {e}"),
      }
    }
    last_seen.retain(|_, seen| (now - *seen).num_seconds() < FORGET_SECS);
    pins.retain(|key, _| last_seen.contains_key(key));
    // Keep the saved pins in step: refresh the buses still in the feed, drop the ones long gone.
    let live: Vec<String> = seen_keys.iter().filter(|k| pins.contains_key(*k)).cloned().collect();
    let all_keys = seen_keys;
    if let Err(e) = pins::touch(&shared.db, Agency::CtaBus, &live, now).await {
      println!("OTP: couldn't refresh bus pins: {e}");
    }
    if let Err(e) = pins::prune(&shared.db, Agency::CtaBus, FORGET_SECS).await {
      println!("OTP: couldn't prune bus pins: {e}");
    }
    if let Err(e) = pins::mark_seen(&shared.db, Agency::CtaBus, &all_keys, now).await {
      println!("OTP: couldn't record seen buses: {e}");
    }
    if let Err(e) = pins::prune_seen(&shared.db, Agency::CtaBus, FORGET_SECS).await {
      println!("OTP: couldn't prune seen buses: {e}");
    }

    if !arrivals.is_empty() {
      println!(
        "OTP: Bus {buses} buses ({} pinned), {} arrivals, {scored} scored, {stored} stored",
        pins.len(),
        arrivals.len()
      );
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn prediction(vid: &str, trip: &str, stpid: i32, prdtm: &str, typ: &str) -> Prediction {
    serde_json::from_value(serde_json::json!({
      "tmstmp": "20261214 13:00", "typ": typ, "stpnm": "X", "stpid": stpid.to_string(),
      "vid": vid, "dstp": 100, "rt": "22", "rtdir": "Northbound", "des": "Howard",
      "prdtm": prdtm, "dly": false, "tablockid": "22 -514", "tatripid": trip,
      "prdctdn": "5", "zone": ""
    }))
    .unwrap()
  }

  #[test]
  fn groups_by_bus_and_trip_sorted_and_skips_departures() {
    let preds = vec![
      prediction("1", "100", 20, "20261214 13:20", "A"),
      prediction("1", "100", 10, "20261214 13:10", "A"),
      prediction("1", "100", 30, "20261214 13:30", "D"),
      prediction("2", "200", 10, "20261214 13:12", "A"),
    ];
    let mut s = sightings_from_predictions(&preds);
    s.sort_by(|a, b| a.key.cmp(&b.key));
    assert_eq!(s.len(), 2);
    assert_eq!(s[0].key, "1:100");
    let stops: Vec<_> = s[0].stops.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(stops, ["10", "20"]);
  }

  #[test]
  fn bus_stop_dropped_from_predictions_becomes_an_arrival() {
    let mut t = ArrivalTracker::default();
    let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
    let at = |m| chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 12, 14, 19, m, 0).unwrap();
    let feed = |stops: &[(&str, u32)]| {
      vec![TripFeed {
        trip_id: "1:100".into(),
        service_date: day,
        stops: stops.iter().map(|(s, m)| ((*s).to_string(), at(*m))).collect(),
      }]
    };
    t.update(at(0), feed(&[("10", 1), ("20", 8)]));
    let out = t.update(at(3), feed(&[("20", 8)]));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].stop_id, "10");
    assert_eq!(out[0].at, at(1));
  }
}
