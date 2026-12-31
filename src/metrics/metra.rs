//! Metra: static schedule loading. Realtime trip ids match the schedule's `trip_id` exactly (for
//! example `BNSF_BN1200_V4_A`), so unlike CTA rail no matching or anchoring is needed.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::{America::Chicago, Tz};
use serde::Deserialize;
use sqlx::{Pool, Postgres};
use tokio::time::{interval, MissedTickBehavior};

use super::schedule::{Anchor, RailSchedule, GTFS_ROUTE_TYPE_RAIL};
use super::{record_cancellation, record_observation, Agency, Cancellation, Observation};

/// Public, no credentials needed.
const SCHEDULE_URL: &str = "https://schedules.metrarail.com/gtfs/schedule.zip";

/// Downloads and parses Metra's static schedule (commuter rail routes only).
pub async fn load_schedule() -> Result<RailSchedule, String> {
  let bytes = reqwest::get(SCHEDULE_URL)
    .await
    .map_err(|e| e.to_string())?
    .error_for_status()
    .map_err(|e| e.to_string())?
    .bytes()
    .await
    .map_err(|e| e.to_string())?
    .to_vec();
  tokio::task::spawn_blocking(move || {
    RailSchedule::from_zip_for_route_type(Cursor::new(bytes), GTFS_ROUTE_TYPE_RAIL)
  })
  .await
  .map_err(|e| e.to_string())?
  .map_err(|e| e.to_string())
}

const TRIP_UPDATES_URL: &str = "https://gtfspublic.metrarr.com/gtfs/tripUpdates";
const POLL_SECS: u64 = 30;
const SCHEDULE_REFRESH: Duration = Duration::from_secs(24 * 60 * 60);
const SCHEDULE_RETRY: Duration = Duration::from_secs(60 * 60);
/// A stop that leaves the feed while its prediction is still further out than this was skipped or
/// cancelled rather than reached.
const MAX_EARLY_DROP_SECS: i64 = 3 * 60;
/// A prediction that was already this far in the past when last seen is stale (see `passed`).
const MAX_STALE_PREDICTION_SECS: i64 = 90;
/// A delay this large means the data is wrong (or the train was annulled), not that it is late.
const MAX_PLAUSIBLE_DELAY_SECS: i32 = 90 * 60;
const SCHEDULE_REL_SKIPPED: i32 = 1;
const SCHEDULE_REL_CANCELED: i32 = 3;

// ---- Realtime trip updates (Metra's JSON rendering of GTFS-RT) ----

#[derive(Debug, Deserialize)]
struct Entity {
  trip_update: Option<TripUpdate>,
}

#[derive(Debug, Deserialize)]
struct TripUpdate {
  trip: TripDescriptor,
  #[serde(default)]
  stop_time_update: Vec<StopTimeUpdate>,
}

#[derive(Debug, Deserialize)]
struct TripDescriptor {
  trip_id: String,
  start_date: Option<String>,
  schedule_relationship: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct StopTimeUpdate {
  stop_id: Option<String>,
  schedule_relationship: Option<i32>,
  arrival: Option<TimeField>,
  departure: Option<TimeField>,
}

#[derive(Debug, Deserialize)]
struct TimeField {
  time: Option<TimeValue>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum TimeValue {
  Text(String),
  Epoch(i64),
}

impl TimeValue {
  fn to_utc(&self) -> Option<DateTime<Utc>> {
    match self {
      TimeValue::Text(t) => DateTime::parse_from_rfc3339(t).ok().map(|d| d.to_utc()),
      TimeValue::Epoch(e) => DateTime::from_timestamp(*e, 0),
    }
  }
}

/// One trip's remaining predicted stop arrivals.
#[derive(Debug, Clone, PartialEq)]
pub struct TripFeed {
  pub trip_id: String,
  pub service_date: NaiveDate,
  pub stops: Vec<(String, DateTime<Utc>)>,
}

/// One poll of a realtime feed.
#[derive(Debug, Default)]
pub struct Feed {
  pub trips: Vec<TripFeed>,
  /// (trip_id, service_date) of trips marked cancelled.
  pub cancelled: Vec<(String, NaiveDate)>,
}

fn parse_trip_updates(body: &[u8]) -> Result<Feed, serde_json::Error> {
  let entities: Vec<Entity> = serde_json::from_slice(body)?;
  let cancelled = entities
    .iter()
    .filter_map(|e| e.trip_update.as_ref())
    .filter(|u| u.trip.schedule_relationship == Some(SCHEDULE_REL_CANCELED))
    .filter_map(|u| {
      let date = NaiveDate::parse_from_str(u.trip.start_date.as_deref()?, "%Y%m%d").ok()?;
      Some((u.trip.trip_id.clone(), date))
    })
    .collect();
  let trips = entities
      .into_iter()
      .filter_map(|e| e.trip_update)
      .filter(|u| u.trip.schedule_relationship != Some(SCHEDULE_REL_CANCELED))
      .filter_map(|u| {
        let date = NaiveDate::parse_from_str(u.trip.start_date.as_deref()?, "%Y%m%d").ok()?;
        let stops = u
          .stop_time_update
          .into_iter()
          .filter(|s| s.schedule_relationship != Some(SCHEDULE_REL_SKIPPED))
          .filter_map(|s| {
            let at = s.arrival.or(s.departure)?.time?.to_utc()?;
            Some((s.stop_id?, at))
          })
          .collect();
        Some(TripFeed { trip_id: u.trip.trip_id, service_date: date, stops })
      })
      .collect();
  Ok(Feed { trips, cancelled })
}

// ---- Arrival inference ----

#[derive(Debug, Clone, PartialEq)]
pub struct Arrived {
  pub trip_id: String,
  pub service_date: NaiveDate,
  pub stop_id: String,
  pub at: DateTime<Utc>,
}

struct TripState {
  pending: HashMap<String, DateTime<Utc>>,
  seen: DateTime<Utc>,
}

/// Predictions for a stop are dropped from the feed once the train has been through it. The last
/// prediction we saw, clamped to the window since the previous poll, is the arrival time.
#[derive(Default)]
pub struct ArrivalTracker {
  trips: HashMap<(String, NaiveDate), TripState>,
}

impl ArrivalTracker {
  /// Drops a cancelled trip, so its leaving the feed isn't mistaken for reaching its next stops.
  pub fn forget(&mut self, trip_id: &str, service_date: NaiveDate) {
    self.trips.remove(&(trip_id.to_string(), service_date));
  }

  pub fn update(&mut self, now: DateTime<Utc>, feed: Vec<TripFeed>) -> Vec<Arrived> {
    let mut out = Vec::new();
    let mut present = HashSet::new();
    for trip in feed {
      let key = (trip.trip_id, trip.service_date);
      let new: HashMap<String, DateTime<Utc>> = trip.stops.into_iter().collect();
      if let Some(old) = self.trips.get(&key) {
        for (stop, predicted) in &old.pending {
          if !new.contains_key(stop) {
            Self::passed(&mut out, &key, stop, *predicted, old.seen, now);
          }
        }
      }
      present.insert(key.clone());
      self.trips.insert(key, TripState { pending: new, seen: now });
    }
    // A trip that left the feed: whatever was about to happen has happened (end of the line).
    let gone: Vec<_> = self.trips.keys().filter(|k| !present.contains(*k)).cloned().collect();
    for key in gone {
      if let Some(old) = self.trips.remove(&key) {
        for (stop, predicted) in &old.pending {
          Self::passed(&mut out, &key, stop, *predicted, old.seen, now);
        }
      }
    }
    out
  }

  fn passed(
    out: &mut Vec<Arrived>,
    key: &(String, NaiveDate),
    stop: &str,
    predicted: DateTime<Utc>,
    seen: DateTime<Utc>,
    now: DateTime<Utc>,
  ) {
    if (predicted - now).num_seconds() > MAX_EARLY_DROP_SECS {
      return;
    }
    // A stop still listed well after its predicted time hadn't been reached, or the feed hadn't
    // caught up. Either way its last prediction says nothing about when the vehicle got there, and
    // clamping it would just record the poll time.
    if (seen - predicted).num_seconds() > MAX_STALE_PREDICTION_SECS {
      return;
    }
    out.push(Arrived {
      trip_id: key.0.clone(),
      service_date: key.1,
      stop_id: stop.to_string(),
      at: predicted.clamp(seen, now),
    });
  }
}

/// Converts an arrival into a scored observation, or `None` if the schedule can't place it.
pub fn observe(schedule: &RailSchedule, a: &Arrived) -> Option<Observation> {
  let anchor = Anchor { trip_id: a.trip_id.clone(), service_date: a.service_date };
  let scheduled = schedule.scheduled_at(&anchor, &a.stop_id)?;
  let route_id = schedule.route_of(&anchor)?.to_string();
  let actual_at: DateTime<Tz> = a.at.with_timezone(&Chicago);
  if super::delay_secs(scheduled, actual_at).abs() > MAX_PLAUSIBLE_DELAY_SECS {
    return None;
  }
  Some(Observation {
    agency: Agency::Metra,
    route_id,
    trip_id: a.trip_id.clone(),
    stop_id: a.stop_id.clone(),
    service_date: a.service_date,
    scheduled_at: scheduled,
    actual_at,
  })
}

async fn fetch_trip_updates(client: &reqwest::Client, token: &str) -> Result<Feed, String> {
  let body = client
    .get(TRIP_UPDATES_URL)
    .bearer_auth(token)
    .send()
    .await
    .map_err(|e| e.to_string())?
    .error_for_status()
    .map_err(|e| e.to_string())?
    .bytes()
    .await
    .map_err(|e| e.to_string())?;
  parse_trip_updates(&body).map_err(|e| format!("bad trip updates JSON: {e}"))
}

/// Polls Metra's realtime trip updates and records each stop arrival against the static schedule.
/// Disabled (with a log line) if `METRA_GTFS_TOKEN` is not set.
pub async fn run(db: Pool<Postgres>) {
  let Ok(token) = std::env::var("METRA_GTFS_TOKEN") else {
    println!("OTP: METRA_GTFS_TOKEN not set, Metra metrics disabled.");
    return;
  };
  let client = match reqwest::Client::builder().timeout(Duration::from_secs(20)).build() {
    Ok(c) => c,
    Err(e) => {
      println!("OTP: couldn't build Metra HTTP client: {e}");
      return;
    }
  };
  let mut schedule = match load_schedule().await {
    Ok(s) => s,
    Err(e) => {
      println!("OTP: could not load Metra schedule, Metra metrics disabled: {e}");
      return;
    }
  };
  let mut loaded_at = std::time::Instant::now();
  let mut last_attempt = loaded_at;
  println!(
    "OTP: Metra collector started (schedule valid through {:?}). Polling every {POLL_SECS} seconds.",
    schedule.valid_through()
  );

  let mut tracker = ArrivalTracker::default();
  let mut ticker = interval(Duration::from_secs(POLL_SECS));
  ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
  loop {
    ticker.tick().await;

    let today = Utc::now().with_timezone(&Chicago).date_naive();
    let expired = schedule.valid_through().is_none_or(|d| d < today);
    if (loaded_at.elapsed() > SCHEDULE_REFRESH || expired) && last_attempt.elapsed() > SCHEDULE_RETRY
    {
      last_attempt = std::time::Instant::now();
      match load_schedule().await {
        Ok(s) => {
          schedule = s;
          loaded_at = std::time::Instant::now();
          println!("OTP: reloaded Metra schedule (valid through {:?}).", schedule.valid_through());
        }
        Err(e) => println!("OTP: Metra schedule reload failed, keeping the old one: {e}"),
      }
    }

    let feed = match fetch_trip_updates(&client, &token).await {
      Ok(f) => f,
      Err(e) => {
        println!("OTP: Metra trip updates failed: {e}");
        continue;
      }
    };
    for (trip_id, service_date) in &feed.cancelled {
      tracker.forget(trip_id, *service_date);
      let Some((route_id, scheduled_at)) = schedule.trip_start(trip_id, *service_date) else {
        continue;
      };
      let c = Cancellation {
        agency: Agency::Metra,
        route_id: route_id.to_string(),
        trip_id: trip_id.clone(),
        service_date: *service_date,
        scheduled_at,
      };
      if let Err(e) = record_cancellation(&db, &c).await {
        println!("OTP: failed to record Metra cancellation: {e}");
      }
    }
    let trips = feed.trips.len();
    let arrivals = tracker.update(Utc::now(), feed.trips);
    let (mut scored, mut stored) = (0, 0);
    for a in &arrivals {
      let Some(obs) = observe(&schedule, a) else { continue };
      scored += 1;
      match record_observation(&db, &obs).await {
        Ok(true) => stored += 1,
        Ok(false) => {}
        Err(e) => println!("OTP: failed to record Metra observation: {e}"),
      }
    }
    if !arrivals.is_empty() {
      println!(
        "OTP: Metra {trips} trips, {} arrivals, {scored} scored, {stored} stored",
        arrivals.len()
      );
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::metrics::schedule::Anchor;
  use chrono::{NaiveDate, TimeZone};
  use chrono_tz::America::Chicago;
  use std::io::Write;

  /// A tiny feed shaped like Metra's real one: spaces after every comma, a subway route that must
  /// be ignored, and a trip running past midnight.
  fn metra_like_zip() -> Vec<u8> {
    let files = [
      (
        "routes.txt",
        "route_id, route_short_name, route_long_name, route_desc, agency_id, route_type\n\
         BNSF, BNSF, Burlington Northern, , METRA, 2\n\
         SUB, SUB, Not Metra, , METRA, 1\n",
      ),
      (
        "calendar.txt",
        "service_id, monday, tuesday, wednesday, thursday, friday, saturday, sunday, start_date, end_date\n\
         A1, 1, 1, 1, 1, 1, 0, 0, 20260101, 20261220\n",
      ),
      (
        "trips.txt",
        "route_id, service_id, trip_id, trip_headsign, block_id, shape_id, direction_id\n\
         BNSF, A1, BNSF_BN1200_V4_A, Chicago Union Station, , BNSF_IB_1,  1\n\
         BNSF, A1, BNSF_BN1299_V1_A, Aurora, , BNSF_OB_1,  0\n\
         SUB, A1, SUB_1, Nowhere, , S_1,  0\n",
      ),
      (
        "stop_times.txt",
        "trip_id, arrival_time, departure_time, stop_id, stop_sequence, pickup_type\n\
         BNSF_BN1200_V4_A,  04:00:01,  04:00:01,  AURORA,  1,  0\n\
         BNSF_BN1200_V4_A,  04:08:00,  04:08:00,  ROUTE59,  3,  0\n\
         BNSF_BN1200_V4_A,  05:10:00,  05:10:00,  CUS,  9,  0\n\
         BNSF_BN1299_V1_A,  24:15:00,  24:15:00,  CUS,  1,  0\n\
         SUB_1,  05:00:00,  05:00:00,  X,  1,  0\n",
      ),
    ];
    let mut buf = Cursor::new(Vec::new());
    {
      let mut zip = zip::ZipWriter::new(&mut buf);
      for (name, body) in files {
        zip
          .start_file(name, zip::write::SimpleFileOptions::default())
          .unwrap();
        zip.write_all(body.as_bytes()).unwrap();
      }
      zip.finish().unwrap();
    }
    buf.into_inner()
  }

  fn utc(h: u32, m: u32, s: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 14, h, m, s).unwrap()
  }

  fn feed(trip: &str, stops: &[(&str, DateTime<Utc>)]) -> TripFeed {
    TripFeed {
      trip_id: trip.into(),
      service_date: NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(),
      stops: stops.iter().map(|(s, t)| ((*s).to_string(), *t)).collect(),
    }
  }

  #[test]
  fn parses_json_feed_and_skips_cancelled_and_skipped() {
    let json = br#"[
      {"id":"1","trip_update":{"trip":{"trip_id":"A","start_date":"20261214","schedule_relationship":0},
        "stop_time_update":[
          {"stop_id":"S1","schedule_relationship":0,"arrival":{"time":"2026-12-14T19:13:11.000Z"}},
          {"stop_id":"S2","schedule_relationship":1,"arrival":{"time":"2026-12-14T19:15:00.000Z"}},
          {"stop_id":"S3","departure":{"time":1797276000}}]}},
      {"id":"2","trip_update":{"trip":{"trip_id":"B","start_date":"20261214","schedule_relationship":3}}},
      {"id":"3","vehicle":{}}
    ]"#;
    let parsed = parse_trip_updates(json).unwrap();
    assert_eq!(parsed.cancelled, [("B".to_string(), NaiveDate::from_ymd_opt(2026, 12, 14).unwrap())]);
    let parsed = parsed.trips;
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].trip_id, "A");
    let ids: Vec<_> = parsed[0].stops.iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(ids, ["S1", "S3"]);
  }

  #[test]
  fn stop_leaving_the_feed_is_an_arrival_at_its_last_prediction() {
    let mut t = ArrivalTracker::default();
    assert!(t.update(utc(19, 0, 0), vec![feed("A", &[("S1", utc(19, 1, 10)), ("S2", utc(19, 9, 0))])]).is_empty());
    let out = t.update(utc(19, 1, 30), vec![feed("A", &[("S2", utc(19, 9, 0))])]);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].stop_id, "S1");
    assert_eq!(out[0].at, utc(19, 1, 10));
  }

  #[test]
  fn prediction_is_clamped_to_the_poll_window() {
    let mut t = ArrivalTracker::default();
    t.update(utc(19, 0, 0), vec![feed("A", &[("S1", utc(19, 2, 0)), ("S2", utc(19, 9, 0))])]);
    // S1 vanished at 19:01:00 though it was predicted for 19:02: it can't have happened later than now.
    let out = t.update(utc(19, 1, 0), vec![feed("A", &[("S2", utc(19, 9, 0))])]);
    assert_eq!(out[0].at, utc(19, 1, 0));
  }

  #[test]
  fn a_prediction_already_stale_when_last_seen_is_not_an_arrival() {
    let mut t = ArrivalTracker::default();
    // At 19:10 the stop is still listed with a prediction for 19:05: the vehicle clearly hasn't
    // been through at that time, so when it later drops off there is no arrival time to record.
    t.update(utc(19, 10, 0), vec![feed("A", &[("S1", utc(19, 5, 0)), ("S2", utc(19, 30, 0))])]);
    assert!(t.update(utc(19, 12, 0), vec![feed("A", &[("S2", utc(19, 30, 0))])]).is_empty());
  }

  #[test]
  fn stop_dropped_far_ahead_of_its_prediction_is_not_an_arrival() {
    let mut t = ArrivalTracker::default();
    t.update(utc(19, 0, 0), vec![feed("A", &[("S1", utc(19, 20, 0)), ("S2", utc(19, 30, 0))])]);
    let out = t.update(utc(19, 0, 30), vec![feed("A", &[("S2", utc(19, 30, 0))])]);
    assert!(out.is_empty());
  }

  #[test]
  fn trip_leaving_the_feed_records_its_imminent_stops_only() {
    let mut t = ArrivalTracker::default();
    t.update(utc(19, 0, 0), vec![feed("A", &[("END", utc(19, 0, 50)), ("FAR", utc(19, 40, 0))])]);
    let out = t.update(utc(19, 1, 0), vec![]);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].stop_id, "END");
  }

  #[test]
  fn a_forgotten_trip_records_no_arrivals_when_it_leaves() {
    let mut t = ArrivalTracker::default();
    t.update(utc(19, 0, 0), vec![feed("A", &[("S1", utc(19, 0, 50))])]);
    t.forget("A", NaiveDate::from_ymd_opt(2026, 12, 14).unwrap());
    assert!(t.update(utc(19, 1, 0), vec![]).is_empty());
  }

  #[test]
  fn observe_scores_against_the_schedule() {
    let s = RailSchedule::from_zip_for_route_type(Cursor::new(metra_like_zip()), GTFS_ROUTE_TYPE_RAIL)
      .unwrap();
    let a = Arrived {
      trip_id: "BNSF_BN1200_V4_A".into(),
      service_date: NaiveDate::from_ymd_opt(2026, 12, 11).unwrap(),
      stop_id: "ROUTE59".into(),
      // 04:08 CST is 10:08 UTC; this is 2 minutes late.
      at: Utc.with_ymd_and_hms(2026, 12, 11, 10, 10, 0).unwrap(),
    };
    let o = observe(&s, &a).unwrap();
    assert_eq!(o.route_id, "BNSF");
    assert_eq!(super::super::delay_secs(o.scheduled_at, o.actual_at), 120);
    // Unknown trip is ignored.
    let unknown = Arrived { trip_id: "NOPE".into(), ..a };
    assert!(observe(&s, &unknown).is_none());
  }

  #[test]
  fn loads_commuter_rail_only_and_trims_padding() {
    let s = RailSchedule::from_zip_for_route_type(Cursor::new(metra_like_zip()), GTFS_ROUTE_TYPE_RAIL)
      .unwrap();
    assert!(s.knows_trip("BNSF_BN1200_V4_A"));
    assert!(!s.knows_trip("SUB_1"));
    assert_eq!(
      s.valid_through(),
      Some(NaiveDate::from_ymd_opt(2026, 12, 20).unwrap())
    );
  }

  #[test]
  fn scores_a_trip_directly_by_id() {
    let s = RailSchedule::from_zip_for_route_type(Cursor::new(metra_like_zip()), GTFS_ROUTE_TYPE_RAIL)
      .unwrap();
    let anchor = Anchor {
      trip_id: "BNSF_BN1200_V4_A".into(),
      service_date: NaiveDate::from_ymd_opt(2026, 12, 11).unwrap(),
    };
    assert_eq!(
      s.scheduled_at(&anchor, "ROUTE59").unwrap(),
      Chicago.with_ymd_and_hms(2026, 12, 11, 4, 8, 0).unwrap()
    );
    assert_eq!(s.route_of(&anchor), Some("BNSF"));
    assert!(s.is_last_stop(&anchor, "CUS"));
    assert!(!s.is_last_stop(&anchor, "ROUTE59"));
    // A stop the trip doesn't serve.
    assert!(s.scheduled_at(&anchor, "NOPE").is_none());
  }

  #[test]
  fn past_midnight_times_roll_into_the_next_day() {
    let s = RailSchedule::from_zip_for_route_type(Cursor::new(metra_like_zip()), GTFS_ROUTE_TYPE_RAIL)
      .unwrap();
    let anchor = Anchor {
      trip_id: "BNSF_BN1299_V1_A".into(),
      service_date: NaiveDate::from_ymd_opt(2026, 12, 11).unwrap(),
    };
    assert_eq!(
      s.scheduled_at(&anchor, "CUS").unwrap(),
      Chicago.with_ymd_and_hms(2026, 12, 12, 0, 15, 0).unwrap()
    );
  }
}
