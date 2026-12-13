//! Background collectors that turn realtime feeds into `observations` rows.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone};
use chrono_tz::{America::Chicago, Tz};
use tokio::time::{interval, MissedTickBehavior};

use super::schedule::{Anchor, RailSchedule};
use super::{record_observation, Agency, Observation};
use crate::cta::gtfs::CtaGTFS;
use crate::cta::traintracker::{LRouteCode, TTPosition};
use crate::CTASharedData;

const RAIL_POLL_SECS: u64 = 30;
/// Delays beyond this are treated as a bad trip match rather than real service.
const MAX_PLAUSIBLE_DELAY_SECS: i32 = 90 * 60;
const SCHEDULE_REFRESH: Duration = Duration::from_secs(24 * 60 * 60);
const SCHEDULE_RETRY: Duration = Duration::from_secs(60 * 60);

/// A train as seen in one poll of the Train Tracker positions feed.
#[derive(Debug, Clone)]
pub struct Sighting {
  pub run: i32,
  pub route: LRouteCode,
  pub next_stop: i32,
  /// Predicted arrival at `next_stop`.
  pub arrival: DateTime<Tz>,
  pub approaching: bool,
}

impl Sighting {
  pub fn from_position(route: LRouteCode, pos: &TTPosition) -> Option<Self> {
    Some(Self {
      run: pos.run_number,
      route,
      next_stop: pos.next_stop_id,
      arrival: Chicago.from_local_datetime(&pos.arrival_time).earliest()?,
      approaching: pos.is_approaching,
    })
  }
}

/// A train that has passed a stop.
#[derive(Debug, Clone, PartialEq)]
pub struct Arrived {
  pub run: i32,
  pub route: LRouteCode,
  pub stop_id: i32,
  pub at: DateTime<Tz>,
}

struct TrainState {
  sighting: Sighting,
  seen_at: DateTime<Tz>,
}

/// Infers stop arrivals: a train has reached a stop when its "next stop" moves on, or when it
/// disappears from the feed while approaching it (end of the line).
#[derive(Default)]
pub struct ArrivalTracker {
  trains: HashMap<i32, TrainState>,
}

impl ArrivalTracker {
  pub fn update(&mut self, now: DateTime<Tz>, sightings: Vec<Sighting>) -> Vec<Arrived> {
    let mut arrived = Vec::new();
    let mut next: HashMap<i32, TrainState> = HashMap::new();

    for s in sightings {
      if let Some(old) = self.trains.remove(&s.run) {
        if old.sighting.next_stop != s.next_stop {
          arrived.push(Self::passed(&old, now));
        }
      }
      next.insert(s.run, TrainState { seen_at: now, sighting: s });
    }
    // Trains that vanished: only trust it if they were about to arrive.
    for (_, old) in self.trains.drain() {
      if old.sighting.approaching {
        arrived.push(Self::passed(&old, now));
      }
    }
    self.trains = next;
    arrived
  }

  /// The last prediction we saw is our best estimate, bounded by when we actually observed things.
  fn passed(old: &TrainState, now: DateTime<Tz>) -> Arrived {
    let at = old.sighting.arrival.clamp(old.seen_at, now);
    Arrived {
      run: old.sighting.run,
      route: old.sighting.route,
      stop_id: old.sighting.next_stop,
      at,
    }
  }
}

async fn parse_rail_schedule(bytes: Vec<u8>) -> Result<RailSchedule, String> {
  tokio::task::spawn_blocking(move || RailSchedule::from_zip(Cursor::new(bytes)))
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// Loads the rail schedule, preferring the on-disk GTFS cache but only if it still covers today.
/// The bot never refreshes that cache on its own, so an expired one is replaced with a fresh
/// download (and written back so the next start is current too).
async fn load_rail_schedule(force_download: bool) -> Result<RailSchedule, String> {
  let today = chrono::Utc::now().with_timezone(&Chicago).date_naive();
  let cache_path = std::env::var("CACHE_DIRECTORY")
    .ok()
    .map(|d| std::path::Path::new(&d).join("google_transit.zip"));

  if let Some(path) = cache_path.as_ref().filter(|p| !force_download && p.exists()) {
    let bytes = tokio::fs::read(path).await.map_err(|e| e.to_string())?;
    match parse_rail_schedule(bytes).await {
      Ok(s) if s.valid_through().is_some_and(|d| d >= today) => return Ok(s),
      Ok(_) => println!("OTP: cached GTFS has expired; downloading a fresh copy."),
      Err(e) => println!("OTP: cached GTFS unreadable ({e}); downloading a fresh copy."),
    }
  }

  let bytes = reqwest::get(CtaGTFS::feed_url())
    .await
    .map_err(|e| e.to_string())?
    .error_for_status()
    .map_err(|e| e.to_string())?
    .bytes()
    .await
    .map_err(|e| e.to_string())?
    .to_vec();
  let schedule = parse_rail_schedule(bytes.clone()).await?;
  if let Some(path) = cache_path {
    if let Err(e) = tokio::fs::write(&path, &bytes).await {
      println!("OTP: couldn't update GTFS cache: {e}");
    }
  }
  Ok(schedule)
}

/// Polls Train Tracker and records each rail stop arrival against the GTFS schedule.
pub async fn run_cta_rail(shared: Arc<CTASharedData>) {
  let mut schedule = match load_rail_schedule(false).await {
    Ok(s) => s,
    Err(e) => {
      println!("OTP: could not load rail schedule, CTA rail metrics disabled: {e}");
      return;
    }
  };
  let mut loaded_at = std::time::Instant::now();
  let mut last_attempt = loaded_at;
  println!(
    "OTP: CTA rail collector started (schedule valid through {:?}). Polling every {RAIL_POLL_SECS} seconds.",
    schedule.valid_through()
  );

  let mut tracker = ArrivalTracker::default();
  let mut anchors: HashMap<i32, Anchor> = HashMap::new();
  let mut ticker = interval(Duration::from_secs(RAIL_POLL_SECS));
  ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
  loop {
    ticker.tick().await;

    // Refresh the schedule daily, or hourly if it has expired and the last attempt failed.
    let today = chrono::Utc::now().with_timezone(&Chicago).date_naive();
    let expired = schedule.valid_through().is_none_or(|d| d < today);
    if (loaded_at.elapsed() > SCHEDULE_REFRESH || expired)
      && last_attempt.elapsed() > SCHEDULE_RETRY
    {
      last_attempt = std::time::Instant::now();
      match load_rail_schedule(true).await {
        Ok(s) => {
          schedule = s;
          loaded_at = std::time::Instant::now();
          println!("OTP: reloaded rail schedule (valid through {:?}).", schedule.valid_through());
        }
        Err(e) => println!("OTP: schedule reload failed, keeping the old one: {e}"),
      }
    }

    let routes = match shared.traintracker.positions(LRouteCode::ALL.to_vec()).await {
      Ok(r) => r,
      Err(e) => {
        println!("OTP: Train Tracker positions failed: {e}");
        continue;
      }
    };
    let now = chrono::Utc::now().with_timezone(&Chicago);
    let mut sightings = Vec::new();
    for route in &routes {
      sightings.extend(
        route
          .trains
          .iter()
          .filter_map(|t| Sighting::from_position(route.name, t)),
      );
    }

    // Pin runs that are heading for an origin stop to the trip departing nearest that time.
    let mut newly_anchored = 0;
    for s in &sightings {
      if anchors.contains_key(&s.run) {
        continue;
      }
      let stop = s.next_stop.to_string();
      if let Some(a) = schedule.anchor(s.route.gtfs_id(), &stop, s.arrival) {
        anchors.insert(s.run, a);
        newly_anchored += 1;
      }
    }
    let live_runs: HashSet<i32> = sightings.iter().map(|s| s.run).collect();

    let train_count = sightings.len();
    let arrivals = tracker.update(now, sightings);
    let (mut scored, mut stored) = (0, 0);
    for a in &arrivals {
      // Runs we never saw leave a terminal (e.g. already mid-line at startup) can't be scored.
      let Some(anchor) = anchors.get(&a.run) else {
        continue;
      };
      let stop_id = a.stop_id.to_string();
      let finished_trip = schedule.is_last_stop(anchor, &stop_id);
      let scheduled = schedule.scheduled_at(anchor, &stop_id);
      let on_route = schedule.route_of(anchor) == Some(a.route.gtfs_id());
      let obs = scheduled.filter(|_| on_route).map(|scheduled| Observation {
        agency: Agency::CtaRail,
        route_id: a.route.gtfs_id().to_string(),
        trip_id: anchor.trip_id.clone(),
        stop_id,
        service_date: anchor.service_date,
        scheduled_at: scheduled,
        actual_at: a.at,
      });
      if finished_trip {
        anchors.remove(&a.run);
      }
      let Some(obs) = obs else { continue };
      // A huge gap means we pinned the wrong trip (or the train was taken out of service).
      if super::delay_secs(obs.scheduled_at, obs.actual_at).abs() > MAX_PLAUSIBLE_DELAY_SECS {
        continue;
      }
      scored += 1;
      match record_observation(&shared.db, &obs).await {
        Ok(true) => stored += 1,
        Ok(false) => {}
        Err(e) => println!("OTP: failed to record observation: {e}"),
      }
    }
    // Forget runs that have left the feed.
    anchors.retain(|run, _| live_runs.contains(run));

    if !arrivals.is_empty() || newly_anchored > 0 {
      println!(
        "OTP: {train_count} trains ({} anchored, {newly_anchored} new), {} arrivals, {scored} scored, {stored} stored",
        anchors.len(),
        arrivals.len()
      );
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn t(min: u32, sec: u32) -> DateTime<Tz> {
    Chicago.with_ymd_and_hms(2026, 12, 11, 8, min, sec).unwrap()
  }

  fn sighting(run: i32, next_stop: i32, arrival: DateTime<Tz>, approaching: bool) -> Sighting {
    Sighting { run, route: LRouteCode::Red, next_stop, arrival, approaching }
  }

  #[test]
  fn next_stop_change_records_arrival_at_last_prediction() {
    let mut tr = ArrivalTracker::default();
    assert!(tr.update(t(0, 0), vec![sighting(1, 100, t(0, 40), true)]).is_empty());
    let out = tr.update(t(1, 0), vec![sighting(1, 101, t(3, 0), false)]);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].stop_id, 100);
    assert_eq!(out[0].at, t(0, 40));
  }

  #[test]
  fn prediction_is_clamped_to_observation_window() {
    let mut tr = ArrivalTracker::default();
    tr.update(t(0, 0), vec![sighting(1, 100, t(9, 0), false)]);
    // Predicted far in the future, but the stop was already passed by the next poll.
    let out = tr.update(t(0, 30), vec![sighting(1, 101, t(3, 0), false)]);
    assert_eq!(out[0].at, t(0, 30));
  }

  #[test]
  fn same_next_stop_records_nothing() {
    let mut tr = ArrivalTracker::default();
    tr.update(t(0, 0), vec![sighting(1, 100, t(1, 0), false)]);
    assert!(tr.update(t(0, 30), vec![sighting(1, 100, t(1, 0), true)]).is_empty());
  }

  #[test]
  fn disappearing_train_counts_only_if_approaching() {
    let mut tr = ArrivalTracker::default();
    tr.update(t(0, 0), vec![sighting(1, 100, t(0, 20), true), sighting(2, 200, t(5, 0), false)]);
    let out = tr.update(t(0, 30), vec![]);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].run, 1);
    assert_eq!(out[0].at, t(0, 20));
  }
}
