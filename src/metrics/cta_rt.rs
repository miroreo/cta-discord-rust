//! CTA bus and rail on-time metrics from CTA's GTFS-realtime Trip Updates feed.
//!
//! One file lists every active trip with its predicted arrival at each upcoming stop, and the
//! feed's trip ids are the static schedule's own, so a trip's scheduled time at a stop is a direct
//! lookup. No matching or pinning is involved. As with Metra, a stop dropping off a trip's list
//! means the vehicle has been through it, and its last prediction is the arrival time.
//!
//! Needs `CTA_GTFS_KEY`; without it this collector stays off.

use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::America::Chicago;
use prost::Message;
use sqlx::{Pool, Postgres};
use tokio::time::{interval, MissedTickBehavior};

use super::collector::{load_cta_schedule, ScheduleScope, SCHEDULE_REFRESH, SCHEDULE_RETRY};
use super::metra::{ArrivalTracker, Arrived, Feed, TripFeed};
use super::schedule::{
  Anchor, RailSchedule, GTFS_ROUTE_TYPE_BUS, GTFS_ROUTE_TYPE_SUBWAY,
};
use super::{record_cancellation, record_observation, Agency, Cancellation, Observation};

const TRIP_UPDATES_URL: &str = "https://transitdata.transitchicago.com/GtfsRealtime/TripUpdates.pb";
/// The file is ~550 KB, so this is deliberately not faster. Override with `CTA_GTFS_POLL_SECS`.
const DEFAULT_POLL_SECS: u64 = 60;
/// A delay this large means the data is wrong (or the trip was annulled), not that it is late.
const MAX_PLAUSIBLE_DELAY_SECS: i32 = 90 * 60;
const SCHEDULE_REL_SKIPPED: i32 = 1;
const SCHEDULE_REL_CANCELED: i32 = 3;

/// The slice of the GTFS-realtime schema this needs. Unknown fields are ignored on decode.
mod pb {
  #[derive(Clone, PartialEq, prost::Message)]
  pub struct FeedMessage {
    #[prost(message, repeated, tag = "2")]
    pub entity: Vec<FeedEntity>,
  }

  #[derive(Clone, PartialEq, prost::Message)]
  pub struct FeedEntity {
    #[prost(string, optional, tag = "1")]
    pub id: Option<String>,
    #[prost(message, optional, tag = "3")]
    pub trip_update: Option<TripUpdate>,
  }

  #[derive(Clone, PartialEq, prost::Message)]
  pub struct TripUpdate {
    #[prost(message, optional, tag = "1")]
    pub trip: Option<TripDescriptor>,
    #[prost(message, repeated, tag = "2")]
    pub stop_time_update: Vec<StopTimeUpdate>,
    #[prost(message, optional, tag = "3")]
    pub vehicle: Option<VehicleDescriptor>,
  }

  #[derive(Clone, PartialEq, prost::Message)]
  pub struct VehicleDescriptor {
    #[prost(string, optional, tag = "1")]
    pub id: Option<String>,
  }

  #[derive(Clone, PartialEq, prost::Message)]
  pub struct TripDescriptor {
    #[prost(string, optional, tag = "1")]
    pub trip_id: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub start_date: Option<String>,
    #[prost(int32, optional, tag = "4")]
    pub schedule_relationship: Option<i32>,
  }

  #[derive(Clone, PartialEq, prost::Message)]
  pub struct StopTimeUpdate {
    #[prost(message, optional, tag = "2")]
    pub arrival: Option<StopTimeEvent>,
    #[prost(message, optional, tag = "3")]
    pub departure: Option<StopTimeEvent>,
    #[prost(string, optional, tag = "4")]
    pub stop_id: Option<String>,
    #[prost(int32, optional, tag = "5")]
    pub schedule_relationship: Option<i32>,
  }

  #[derive(Clone, PartialEq, prost::Message)]
  pub struct StopTimeEvent {
    #[prost(int64, optional, tag = "2")]
    pub time: Option<i64>,
  }
}

/// The active trips in a feed, ready for the arrival tracker.
///
/// Skipped: cancelled trips, trips with no vehicle assigned (their "predictions" are just the
/// schedule), trips without a service date, and skipped stops.
fn trip_feeds(msg: pb::FeedMessage) -> Vec<TripFeed> {
  msg
    .entity
    .into_iter()
    .filter_map(|e| e.trip_update)
    .filter_map(|u| {
      u.vehicle.as_ref()?;
      let trip = u.trip?;
      if trip.schedule_relationship == Some(SCHEDULE_REL_CANCELED) {
        return None;
      }
      let service_date = NaiveDate::parse_from_str(trip.start_date.as_deref()?, "%Y%m%d").ok()?;
      let stops = u
        .stop_time_update
        .into_iter()
        .filter(|s| s.schedule_relationship != Some(SCHEDULE_REL_SKIPPED))
        .filter_map(|s| {
          let secs = s.arrival.and_then(|a| a.time).or(s.departure.and_then(|d| d.time))?;
          Some((s.stop_id?, DateTime::from_timestamp(secs, 0)?))
        })
        .collect();
      Some(TripFeed { trip_id: trip.trip_id?, service_date, stops })
    })
    .collect()
}

/// (trip_id, service_date) of trips marked cancelled. These usually have no vehicle.
fn cancelled_trips(msg: &pb::FeedMessage) -> Vec<(String, NaiveDate)> {
  msg
    .entity
    .iter()
    .filter_map(|e| e.trip_update.as_ref()?.trip.as_ref())
    .filter(|t| t.schedule_relationship == Some(SCHEDULE_REL_CANCELED))
    .filter_map(|t| {
      let date = NaiveDate::parse_from_str(t.start_date.as_deref()?, "%Y%m%d").ok()?;
      Some((t.trip_id.clone()?, date))
    })
    .collect()
}

/// Places a cancelled trip in the rail or bus schedule.
fn cancellation(
  rail: &RailSchedule,
  bus: &RailSchedule,
  trip_id: &str,
  service_date: NaiveDate,
) -> Option<Cancellation> {
  let (schedule, agency) = if rail.knows_trip(trip_id) {
    (rail, Agency::CtaRail)
  } else {
    (bus, Agency::CtaBus)
  };
  let (route_id, scheduled_at) = schedule.trip_start(trip_id, service_date)?;
  Some(Cancellation {
    agency,
    route_id: route_id.to_string(),
    trip_id: trip_id.to_string(),
    service_date,
    scheduled_at,
  })
}

/// Scores an arrival against the schedule it belongs to. Rail is scored at every stop; buses only
/// at arterial non-terminal stops (the others have interpolated schedule times, or are layovers).
pub fn observe(rail: &RailSchedule, bus: &RailSchedule, a: &Arrived) -> Option<Observation> {
  let (schedule, agency) = if rail.knows_trip(&a.trip_id) {
    (rail, Agency::CtaRail)
  } else if bus.knows_trip(&a.trip_id) {
    (bus, Agency::CtaBus)
  } else {
    return None;
  };
  let anchor = Anchor { trip_id: a.trip_id.clone(), service_date: a.service_date };
  let route_id = schedule.route_of(&anchor)?.to_string();
  if agency == Agency::CtaBus && !schedule.is_scored_bus_stop(&route_id, &a.stop_id) {
    return None;
  }
  let scheduled_at = schedule.scheduled_at(&anchor, &a.stop_id)?;
  let actual_at = a.at.with_timezone(&Chicago);
  if super::delay_secs(scheduled_at, actual_at).abs() > MAX_PLAUSIBLE_DELAY_SECS {
    return None;
  }
  Some(Observation {
    agency,
    route_id,
    trip_id: a.trip_id.clone(),
    stop_id: a.stop_id.clone(),
    service_date: a.service_date,
    scheduled_at,
    actual_at,
  })
}

async fn fetch(client: &reqwest::Client, key: &str) -> Result<Feed, String> {
  // The key is in the URL, so errors must not echo it.
  let bytes = client
    .get(TRIP_UPDATES_URL)
    .query(&[("key", key)])
    .send()
    .await
    .map_err(|e| e.without_url().to_string())?
    .error_for_status()
    .map_err(|e| e.without_url().to_string())?
    .bytes()
    .await
    .map_err(|e| e.without_url().to_string())?;
  let msg = pb::FeedMessage::decode(bytes).map_err(|e| format!("bad trip updates feed: {e}"))?;
  let cancelled = cancelled_trips(&msg);
  Ok(Feed { trips: trip_feeds(msg), cancelled })
}

struct Schedules {
  rail: RailSchedule,
  bus: RailSchedule,
}

async fn load_schedules(force_download: bool) -> Result<Schedules, String> {
  let rail = load_cta_schedule(
    force_download,
    ScheduleScope { route_type: GTFS_ROUTE_TYPE_SUBWAY, only_routes: None },
  )
  .await?;
  let bus = load_cta_schedule(
    false,
    ScheduleScope { route_type: GTFS_ROUTE_TYPE_BUS, only_routes: None },
  )
  .await?;
  Ok(Schedules { rail, bus })
}

/// Keeps bus route names and colors (for "22 Clark" labels in reports) in step with the loaded schedule.
async fn save_route_names(db: &Pool<Postgres>, schedules: &Schedules) {
  if let Err(e) = super::report::store_route_info(db, Agency::CtaBus, schedules.bus.route_info()).await {
    println!("OTP: couldn't save bus route info: {e}");
  }
}

pub async fn run(db: Pool<Postgres>) {
  let Ok(key) = std::env::var("CTA_GTFS_KEY") else {
    println!("OTP: CTA_GTFS_KEY not set, CTA bus and rail metrics disabled.");
    return;
  };
  let poll_secs = std::env::var("CTA_GTFS_POLL_SECS")
    .ok()
    .and_then(|s| s.parse().ok())
    .unwrap_or(DEFAULT_POLL_SECS);
  let client = match reqwest::Client::builder().timeout(Duration::from_secs(30)).build() {
    Ok(c) => c,
    Err(e) => {
      println!("OTP: couldn't build CTA HTTP client: {e}");
      return;
    }
  };
  let mut schedules = match load_schedules(false).await {
    Ok(s) => s,
    Err(e) => {
      println!("OTP: could not load CTA schedule, CTA metrics disabled: {e}");
      return;
    }
  };
  save_route_names(&db, &schedules).await;
  let mut loaded_at = std::time::Instant::now();
  let mut last_attempt = loaded_at;
  println!(
    "OTP: CTA collector started (rail schedule valid through {:?}; scoring {} bus stops). Polling every {poll_secs} seconds.",
    schedules.rail.valid_through(),
    schedules.bus.scored_bus_stop_count()
  );

  let mut tracker = ArrivalTracker::default();
  let mut ticker = interval(Duration::from_secs(poll_secs));
  ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
  loop {
    ticker.tick().await;

    let today = Utc::now().with_timezone(&Chicago).date_naive();
    let expired = schedules.rail.valid_through().is_none_or(|d| d < today);
    if (loaded_at.elapsed() > SCHEDULE_REFRESH || expired) && last_attempt.elapsed() > SCHEDULE_RETRY
    {
      last_attempt = std::time::Instant::now();
      match load_schedules(true).await {
        Ok(s) => {
          schedules = s;
          save_route_names(&db, &schedules).await;
          loaded_at = std::time::Instant::now();
          println!(
            "OTP: reloaded CTA schedule (valid through {:?}).",
            schedules.rail.valid_through()
          );
        }
        Err(e) => println!("OTP: CTA schedule reload failed, keeping the old one: {e}"),
      }
    }

    let feed = match fetch(&client, &key).await {
      Ok(f) => f,
      Err(e) => {
        println!("OTP: CTA trip updates failed: {e}");
        continue;
      }
    };
    for (trip_id, service_date) in &feed.cancelled {
      tracker.forget(trip_id, *service_date);
      let Some(c) = cancellation(&schedules.rail, &schedules.bus, trip_id, *service_date) else {
        continue;
      };
      if let Err(e) = record_cancellation(&db, &c).await {
        println!("OTP: failed to record CTA cancellation: {e}");
      }
    }
    let trips = feed.trips.len();
    let arrivals = tracker.update(Utc::now(), feed.trips);
    let (mut scored, mut stored) = (0, 0);
    for a in &arrivals {
      let Some(obs) = observe(&schedules.rail, &schedules.bus, a) else { continue };
      scored += 1;
      match record_observation(&db, &obs).await {
        Ok(true) => stored += 1,
        Ok(false) => {}
        Err(e) => println!("OTP: failed to record CTA observation: {e}"),
      }
    }
    if !arrivals.is_empty() {
      println!(
        "OTP: CTA {trips} trips, {} arrivals, {scored} scored, {stored} stored",
        arrivals.len()
      );
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use chrono::TimeZone;
  use std::io::{Cursor, Write};

  fn update(trip: &str, rel: Option<i32>, vehicle: bool, stops: &[(&str, i64)]) -> pb::FeedEntity {
    pb::FeedEntity {
      id: Some(trip.into()),
      trip_update: Some(pb::TripUpdate {
        trip: Some(pb::TripDescriptor {
          trip_id: Some(trip.into()),
          start_date: Some("20261227".into()),
          schedule_relationship: rel,
        }),
        stop_time_update: stops
          .iter()
          .map(|(id, t)| pb::StopTimeUpdate {
            arrival: Some(pb::StopTimeEvent { time: Some(*t) }),
            departure: None,
            stop_id: Some((*id).into()),
            schedule_relationship: None,
          })
          .collect(),
        vehicle: vehicle.then(|| pb::VehicleDescriptor { id: Some("v".into()) }),
      }),
    }
  }

  #[test]
  fn decodes_a_feed_and_keeps_only_active_trips_with_a_vehicle() {
    let msg = pb::FeedMessage {
      entity: vec![
        update("good", Some(0), true, &[("s1", 1_798_416_338), ("s2", 1_798_416_518)]),
        update("cancelled", Some(SCHEDULE_REL_CANCELED), true, &[]),
        update("no-vehicle", Some(0), false, &[("s1", 1_798_416_338)]),
      ],
    };
    // Through the wire format, as the real feed arrives.
    let decoded = pb::FeedMessage::decode(msg.encode_to_vec().as_slice()).unwrap();
    assert_eq!(
      cancelled_trips(&decoded),
      [("cancelled".to_string(), NaiveDate::from_ymd_opt(2026, 12, 27).unwrap())]
    );
    let feeds = trip_feeds(decoded);
    assert_eq!(feeds.len(), 1);
    assert_eq!(feeds[0].trip_id, "good");
    assert_eq!(feeds[0].service_date, NaiveDate::from_ymd_opt(2026, 12, 27).unwrap());
    assert_eq!(feeds[0].stops.len(), 2);
    assert_eq!(feeds[0].stops[0].0, "s1");
  }

  #[test]
  fn skipped_stops_and_missing_ids_are_dropped() {
    let mut e = update("t", Some(0), true, &[("s1", 100), ("s2", 200)]);
    e.trip_update.as_mut().unwrap().stop_time_update[1].schedule_relationship =
      Some(SCHEDULE_REL_SKIPPED);
    e.trip_update.as_mut().unwrap().stop_time_update.push(pb::StopTimeUpdate::default());
    let feeds = trip_feeds(pb::FeedMessage { entity: vec![e] });
    let ids: Vec<_> = feeds[0].stops.iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(ids, ["s1"]);
  }

  /// A one-trip rail schedule: Red line trip "T1" calls at A 08:00:00 and B 08:10:00.
  fn rail_zip() -> Vec<u8> {
    let files = [
      ("routes.txt", "route_id,route_type\nRed,1\n"),
      (
        "calendar.txt",
        "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\n\
         wk,1,1,1,1,1,1,1,20260101,20271231\n",
      ),
      ("trips.txt", "route_id,service_id,trip_id\nRed,wk,T1\n"),
      (
        "stop_times.txt",
        "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
         T1,08:00:00,08:00:00,A,1\nT1,08:10:00,08:10:00,B,2\n",
      ),
    ];
    let mut buf = Cursor::new(Vec::new());
    {
      let mut zip = zip::ZipWriter::new(&mut buf);
      for (name, body) in files {
        zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(body.as_bytes()).unwrap();
      }
      zip.finish().unwrap();
    }
    buf.into_inner()
  }

  fn arrived(trip: &str, stop: &str, h: u32, m: u32) -> Arrived {
    Arrived {
      trip_id: trip.into(),
      service_date: NaiveDate::from_ymd_opt(2026, 12, 27).unwrap(),
      stop_id: stop.into(),
      at: Chicago.with_ymd_and_hms(2026, 12, 27, h, m, 0).unwrap().to_utc(),
    }
  }

  #[test]
  fn scores_rail_directly_by_trip_id() {
    let rail = RailSchedule::from_zip(Cursor::new(rail_zip())).unwrap();
    let bus = RailSchedule::default();
    let o = observe(&rail, &bus, &arrived("T1", "B", 8, 13)).unwrap();
    assert_eq!(o.agency, Agency::CtaRail);
    assert_eq!(o.route_id, "Red");
    assert_eq!(super::super::delay_secs(o.scheduled_at, o.actual_at), 180);
    // A cancelled trip is placed by its scheduled start.
    let c = cancellation(&rail, &bus, "T1", o.service_date).unwrap();
    assert_eq!((c.agency, c.route_id.as_str()), (Agency::CtaRail, "Red"));
    assert_eq!(c.scheduled_at, Chicago.with_ymd_and_hms(2026, 12, 27, 8, 0, 0).unwrap());
    assert!(cancellation(&rail, &bus, "NOPE", o.service_date).is_none());
    // Unknown trip, unknown stop, and an absurd delay are all ignored.
    assert!(observe(&rail, &bus, &arrived("NOPE", "B", 8, 13)).is_none());
    assert!(observe(&rail, &bus, &arrived("T1", "Z", 8, 13)).is_none());
    assert!(observe(&rail, &bus, &arrived("T1", "B", 12, 0)).is_none());
  }
}
