//! Background collectors that turn realtime feeds into `observations` rows.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone};
use chrono_tz::{America::Chicago, Tz};
use tokio::time::{interval, MissedTickBehavior};

use super::pins;
use super::schedule::{Anchor, RailSchedule};
use super::{record_observation, Agency, Observation};
use crate::cta::gtfs::CtaGTFS;
use crate::cta::traintracker::{LRouteCode, TTPosition};
use crate::CTASharedData;

const RAIL_POLL_SECS: u64 = 30;
/// Delays beyond this are treated as a bad trip match rather than real service.
const MAX_PLAUSIBLE_DELAY_SECS: i32 = 90 * 60;
/// How long a run can be missing from the feed before it counts as new again.
const RUN_FORGET_SECS: i64 = 10 * 60;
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

/// Which part of CTA's GTFS feed to load: GTFS route type, optionally only some route ids.
#[derive(Clone)]
pub struct ScheduleScope {
  pub route_type: u8,
  pub only_routes: Option<std::collections::HashSet<String>>,
}

async fn parse_schedule(bytes: Vec<u8>, scope: ScheduleScope) -> Result<RailSchedule, String> {
  tokio::task::spawn_blocking(move || {
    RailSchedule::from_zip_with(Cursor::new(bytes), scope.route_type, scope.only_routes.as_ref())
  })
  .await
  .map_err(|e| e.to_string())?
  .map_err(|e| e.to_string())
}

async fn load_rail_schedule(force_download: bool) -> Result<RailSchedule, String> {
  load_cta_schedule(
    force_download,
    ScheduleScope { route_type: super::schedule::GTFS_ROUTE_TYPE_SUBWAY, only_routes: None },
  )
  .await
}

/// Loads a CTA schedule, preferring the on-disk GTFS cache but only if it still covers today.
/// The bot never refreshes that cache on its own, so an expired one is replaced with a fresh
/// download (and written back so the next start is current too).
pub async fn load_cta_schedule(
  force_download: bool,
  scope: ScheduleScope,
) -> Result<RailSchedule, String> {
  let today = chrono::Utc::now().with_timezone(&Chicago).date_naive();
  let cache_path = std::env::var("CACHE_DIRECTORY")
    .ok()
    .map(|d| std::path::Path::new(&d).join("google_transit.zip"));

  if let Some(path) = cache_path.as_ref().filter(|p| !force_download && p.exists()) {
    let bytes = tokio::fs::read(path).await.map_err(|e| e.to_string())?;
    match parse_schedule(bytes, scope.clone()).await {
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
  let schedule = parse_schedule(bytes.clone(), scope).await?;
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
  // run -> (trip it is pinned to, the stop it was pinned at). The anchor stop is never scored.
  let mut anchors: HashMap<i32, (Anchor, i32)> = HashMap::new();
  // run -> when it was last in the feed. Brief dropouts don't make a run "new" again.
  let mut last_seen: HashMap<i32, DateTime<Tz>> = HashMap::new();
  let mut seeded = false;
  // Pins are stored in the database so a restart doesn't lose them.
  match pins::load(&shared.db, Agency::CtaRail, RUN_FORGET_SECS).await {
    Ok(stored) => {
      for p in &stored {
        if let (Ok(run), Ok(stop)) = (p.run_key.parse::<i32>(), p.pinned_stop.parse::<i32>()) {
          anchors.insert(
            run,
            (Anchor { trip_id: p.trip_id.clone(), service_date: p.service_date }, stop),
          );
        }
      }
      println!("OTP: restored {} rail pins from the database.", anchors.len());
    }
    Err(e) => println!("OTP: couldn't load saved rail pins: {e}"),
  }
  // Runs seen recently, pinned or not. If we were running a moment ago, a run missing from this
  // list is genuinely new; otherwise it may have been running for a while, so skip the first poll.
  match pins::load_seen(&shared.db, Agency::CtaRail, RUN_FORGET_SECS).await {
    Ok(seen) => {
      let times: Vec<_> = seen.iter().map(|(_, t)| *t).collect();
      seeded = pins::recently_active(&times, chrono::Utc::now(), 2 * RAIL_POLL_SECS as i64);
      for (key, at) in seen {
        if let Ok(run) = key.parse::<i32>() {
          last_seen.insert(run, at.with_timezone(&Chicago));
        }
      }
      println!("OTP: restored {} seen rail runs (resuming: {seeded}).", last_seen.len());
    }
    Err(e) => println!("OTP: couldn't load seen rail runs: {e}"),
  }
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

    // Pin each run that has just entered the feed to the scheduled trip nearest its predicted
    // arrival at its next stop. A train that just appeared hasn't built up much delay, so that match
    // is reliable, and later stops are scored against the same trip. Trains already running when
    // the bot starts (the first poll) are skipped, since their delay may already be large.
    let mut newly_anchored = 0;
    for s in &sightings {
      let is_new = !last_seen.contains_key(&s.run);
      last_seen.insert(s.run, now);
      if !seeded || !is_new {
        continue;
      }
      let stop = s.next_stop.to_string();
      let anchor = schedule.anchor(s.route.gtfs_id(), &stop, s.arrival);
      println!(
        "OTP: new run {} on {} heading for stop {stop}: {}",
        s.run,
        s.route.gtfs_id(),
        if anchor.is_some() { "anchored" } else { "no scheduled trip nearby, skipped" }
      );
      if let Some(a) = anchor {
        let pin = pins::StoredPin {
          run_key: s.run.to_string(),
          trip_id: a.trip_id.clone(),
          service_date: a.service_date,
          route_id: s.route.gtfs_id().to_string(),
          pinned_stop: stop.clone(),
          last_seen: now.to_utc(),
        };
        if let Err(e) = pins::save(&shared.db, Agency::CtaRail, &pin).await {
          println!("OTP: couldn't save rail pin: {e}");
        }
        anchors.insert(s.run, (a, s.next_stop));
        newly_anchored += 1;
      }
    }
    seeded = true;

    let train_count = sightings.len();
    let seen_runs: Vec<i32> = sightings.iter().map(|s| s.run).collect();
    let arrivals = tracker.update(now, sightings);
    let (mut scored, mut stored) = (0, 0);
    for a in &arrivals {
      // Runs already mid-line at startup were never anchored and can't be scored.
      let Some((anchor, anchor_stop)) = anchors.get(&a.run) else {
        continue;
      };
      let stop_id = a.stop_id.to_string();
      let finished_trip = schedule.is_last_stop(anchor, &stop_id);
      // The stop a run was anchored at was matched by nearest time, so it says nothing about delay.
      let scheduled = schedule
        .scheduled_at(anchor, &stop_id)
        .filter(|_| a.stop_id != *anchor_stop);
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
        // The run turns around and starts a new trip: treat its next sighting as a new run.
        anchors.remove(&a.run);
        last_seen.remove(&a.run);
        let key = a.run.to_string();
        if let Err(e) = pins::delete(&shared.db, Agency::CtaRail, &key).await {
          println!("OTP: couldn't delete rail pin: {e}");
        }
        if let Err(e) = pins::forget_seen(&shared.db, Agency::CtaRail, &key).await {
          println!("OTP: couldn't forget rail run: {e}");
        }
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
    // Forget runs that have been out of the feed for a while.
    last_seen.retain(|_, seen| (now - *seen).num_seconds() < RUN_FORGET_SECS);
    anchors.retain(|run, _| last_seen.contains_key(run));
    // Keep the saved pins in step: refresh the runs still in the feed, drop the ones long gone.
    let live: Vec<String> = seen_runs.iter().filter(|r| anchors.contains_key(r)).map(ToString::to_string).collect();
    if let Err(e) = pins::touch(&shared.db, Agency::CtaRail, &live, now.to_utc()).await {
      println!("OTP: couldn't refresh rail pins: {e}");
    }
    if let Err(e) = pins::prune(&shared.db, Agency::CtaRail, RUN_FORGET_SECS).await {
      println!("OTP: couldn't prune rail pins: {e}");
    }
    let all: Vec<String> = seen_runs.iter().map(ToString::to_string).collect();
    if let Err(e) = pins::mark_seen(&shared.db, Agency::CtaRail, &all, now.to_utc()).await {
      println!("OTP: couldn't record seen rail runs: {e}");
    }
    if let Err(e) = pins::prune_seen(&shared.db, Agency::CtaRail, RUN_FORGET_SECS).await {
      println!("OTP: couldn't prune seen rail runs: {e}");
    }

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
