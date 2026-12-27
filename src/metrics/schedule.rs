//! Loads the parts of the CTA GTFS feed needed to score rail arrivals.
//!
//! `CtaGTFS` deliberately skips `stop_times.txt` (it is huge because of bus service). Here we stream
//! it once and keep only rail (`route_type == 1`) trips.
//!
//! The current CTA feed has no run numbers, so a Train Tracker run can't be looked up directly.
//! Instead a run is *anchored* to a scheduled trip the first time it appears in the realtime feed,
//! by picking the trip scheduled nearest its predicted arrival at its next stop. A train that has
//! just entered the feed hasn't built up much delay, so that match is reliable. Every later stop of
//! that run is then scored against the same trip. Matching every arrival to the nearest slot
//! instead would cap measured delay at about half the headway.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Weekday};
use chrono_tz::{America::Chicago, Tz};
use serde::Deserialize;
use thiserror::Error;

pub const GTFS_ROUTE_TYPE_SUBWAY: u8 = 1;
pub const GTFS_ROUTE_TYPE_RAIL: u8 = 2;

/// A run is only anchored to a trip scheduled within this of the observed arrival time.
const MAX_ANCHOR_DISTANCE_SECS: i64 = 15 * 60;

#[derive(Error, Debug)]
pub enum ScheduleError {
  #[error("GTFS zip error: {0}")]
  Zip(#[from] zip::result::ZipError),
  #[error("GTFS csv error: {0}")]
  Csv(#[from] csv::Error),
  #[error("Invalid GTFS data: {0}")]
  Invalid(String),
}

#[derive(Deserialize)]
struct CalendarRow {
  service_id: String,
  monday: u8,
  tuesday: u8,
  wednesday: u8,
  thursday: u8,
  friday: u8,
  saturday: u8,
  sunday: u8,
  start_date: String,
  end_date: String,
}

#[derive(Deserialize)]
struct CalendarDateRow {
  service_id: String,
  date: String,
  exception_type: u8,
}

#[derive(Deserialize)]
struct RouteRow {
  route_id: String,
  route_type: u8,
}

#[derive(Deserialize)]
struct TripRow {
  route_id: String,
  service_id: String,
  trip_id: String,
}

#[derive(Deserialize)]
struct StopTimeRow {
  trip_id: String,
  arrival_time: String,
  stop_id: String,
  stop_sequence: u32,
}

struct ServiceCalendar {
  days: [bool; 7], // Monday = 0
  start: NaiveDate,
  end: NaiveDate,
}

/// A scheduled rail trip.
struct TripSchedule {
  route_id: String,
  service_id: String,
  /// stop_id -> scheduled seconds after the service day's start (may exceed 24h).
  stops: HashMap<String, i64>,
  /// (stop_sequence, stop_id, secs) of the first stop.
  first: (u32, String, i64),
  /// (stop_sequence, stop_id) of the last stop.
  last: (u32, String),
}

/// A run pinned to a scheduled trip on a service day.
#[derive(Debug, Clone, PartialEq)]
pub struct Anchor {
  pub trip_id: String,
  pub service_date: NaiveDate,
}

#[derive(Default)]
pub struct RailSchedule {
  calendar: HashMap<String, ServiceCalendar>,
  /// (service_id, date) -> service added (true) or removed (false)
  exceptions: HashMap<(String, NaiveDate), bool>,
  trips: HashMap<String, TripSchedule>,
  /// (route_id, stop_id) -> trips that serve the stop. Platform stop ids are direction-specific.
  by_stop: HashMap<(String, String), Vec<String>>,
  /// (route_id, stop_id) pairs that look like real timepoints. CTA's bus schedule interpolates a
  /// time for every stop, and only timepoints are held to the schedule, so only they can be scored.
  timepoints: HashSet<(String, String)>,
}

/// A stop needs this many trips on a route before it can be judged a timepoint.
const MIN_TRIPS_FOR_TIMEPOINT: u32 = 10;
/// Interpolated times land on a whole minute rarely (a few percent of trips); timepoints do so on
/// most trips. This is the share of a route's trips at a stop that must be on a whole minute.
const TIMEPOINT_WHOLE_MINUTE_SHARE: f64 = 0.4;

/// `counts`: (route, stop) -> (trips with a time there, of which on a whole minute).
fn timepoints_from(counts: &HashMap<(String, String), (u32, u32)>) -> HashSet<(String, String)> {
  counts
    .iter()
    .filter(|(_, (total, whole))| {
      *total >= MIN_TRIPS_FOR_TIMEPOINT
        && f64::from(*whole) >= TIMEPOINT_WHOLE_MINUTE_SHARE * f64::from(*total)
    })
    .map(|(key, _)| key.clone())
    .collect()
}

/// "HH:MM:SS" where HH may exceed 23 for trips running past midnight.
fn parse_gtfs_time(s: &str) -> Option<i64> {
  let mut parts = s.trim().split(':');
  let h: i64 = parts.next()?.parse().ok()?;
  let m: i64 = parts.next()?.parse().ok()?;
  let sec: i64 = parts.next()?.parse().ok()?;
  Some(h * 3600 + m * 60 + sec)
}

fn parse_gtfs_date(s: &str) -> Option<NaiveDate> {
  NaiveDate::parse_from_str(s.trim(), "%Y%m%d").ok()
}

fn csv_reader<R: Read>(r: R) -> csv::Reader<R> {
  csv::ReaderBuilder::new()
    .trim(csv::Trim::All)
    .flexible(true)
    .from_reader(r)
}

impl RailSchedule {
  /// CTA rail ("L") schedule: GTFS route type 1.
  pub fn from_zip<R: Read + Seek>(reader: R) -> Result<Self, ScheduleError> {
    Self::from_zip_for_route_type(reader, GTFS_ROUTE_TYPE_SUBWAY)
  }

  /// Loads the trips of every route with the given GTFS `route_type` (1 = subway, 2 = commuter rail).
  pub fn from_zip_for_route_type<R: Read + Seek>(
    reader: R,
    route_type: u8,
  ) -> Result<Self, ScheduleError> {
    Self::from_zip_with(reader, route_type, None)
  }

  /// Like `from_zip_for_route_type`, optionally limited to the given route ids (a whole bus
  /// network is millions of stop times, so buses load only the routes being tracked).
  pub fn from_zip_with<R: Read + Seek>(
    reader: R,
    route_type: u8,
    only_routes: Option<&HashSet<String>>,
  ) -> Result<Self, ScheduleError> {
    let mut zip = zip::ZipArchive::new(reader)?;
    let mut schedule = RailSchedule::default();

    let mut rail_routes: HashSet<String> = HashSet::new();
    for row in csv_reader(zip.by_name("routes.txt")?).deserialize::<RouteRow>() {
      let row = row?;
      if row.route_type == route_type && only_routes.is_none_or(|r| r.contains(&row.route_id)) {
        rail_routes.insert(row.route_id);
      }
    }
    if rail_routes.is_empty() {
      return Err(ScheduleError::Invalid(format!(
        "no routes of type {route_type} found"
      )));
    }

    for row in csv_reader(zip.by_name("calendar.txt")?).deserialize::<CalendarRow>() {
      let row = row?;
      let (Some(start), Some(end)) = (parse_gtfs_date(&row.start_date), parse_gtfs_date(&row.end_date))
      else {
        continue;
      };
      schedule.calendar.insert(
        row.service_id,
        ServiceCalendar {
          days: [
            row.monday == 1,
            row.tuesday == 1,
            row.wednesday == 1,
            row.thursday == 1,
            row.friday == 1,
            row.saturday == 1,
            row.sunday == 1,
          ],
          start,
          end,
        },
      );
    }

    // calendar_dates.txt is optional in GTFS.
    if let Ok(file) = zip.by_name("calendar_dates.txt") {
      for row in csv_reader(file).deserialize::<CalendarDateRow>() {
        let row = row?;
        if let Some(date) = parse_gtfs_date(&row.date) {
          schedule
            .exceptions
            .insert((row.service_id, date), row.exception_type == 1);
        }
      }
    }

    // trip_id -> (route_id, service_id), rail trips only
    let mut rail_trips: HashMap<String, (String, String)> = HashMap::new();
    for row in csv_reader(zip.by_name("trips.txt")?).deserialize::<TripRow>() {
      let row = row?;
      if rail_routes.contains(&row.route_id) {
        rail_trips.insert(row.trip_id, (row.route_id, row.service_id));
      }
    }

    let mut whole_minute: HashMap<(String, String), (u32, u32)> = HashMap::new();
    for row in csv_reader(zip.by_name("stop_times.txt")?).deserialize::<StopTimeRow>() {
      let row = row?;
      let Some((route_id, service_id)) = rail_trips.get(&row.trip_id) else {
        continue;
      };
      let Some(secs) = parse_gtfs_time(&row.arrival_time) else {
        continue;
      };
      let counted = whole_minute
        .entry((route_id.clone(), row.stop_id.clone()))
        .or_insert((0, 0));
      counted.0 += 1;
      counted.1 += u32::from(secs % 60 == 0);
      let trip = schedule
        .trips
        .entry(row.trip_id)
        .or_insert_with(|| TripSchedule {
          route_id: route_id.clone(),
          service_id: service_id.clone(),
          stops: HashMap::new(),
          first: (row.stop_sequence, row.stop_id.clone(), secs),
          last: (row.stop_sequence, row.stop_id.clone()),
        });
      if row.stop_sequence < trip.first.0 {
        trip.first = (row.stop_sequence, row.stop_id.clone(), secs);
      }
      if row.stop_sequence > trip.last.0 {
        trip.last = (row.stop_sequence, row.stop_id.clone());
      }
      // A trip can serve the same stop twice (loops); keep the first visit.
      trip.stops.entry(row.stop_id).or_insert(secs);
    }

    schedule.timepoints = timepoints_from(&whole_minute);
    schedule.build_index();
    Ok(schedule)
  }

  fn build_index(&mut self) {
    self.by_stop.clear();
    for (trip_id, trip) in &self.trips {
      for stop_id in trip.stops.keys() {
        self
          .by_stop
          .entry((trip.route_id.clone(), stop_id.clone()))
          .or_default()
          .push(trip_id.clone());
      }
    }
  }

  /// Last day any service in this feed runs. A feed that ends before today can't score anything.
  pub fn valid_through(&self) -> Option<NaiveDate> {
    self.calendar.values().map(|c| c.end).max()
  }

  fn service_active(&self, service_id: &str, date: NaiveDate) -> bool {
    if let Some(added) = self.exceptions.get(&(service_id.to_string(), date)) {
      return *added;
    }
    let Some(cal) = self.calendar.get(service_id) else {
      return false;
    };
    let weekday_idx = match date.weekday() {
      Weekday::Mon => 0,
      Weekday::Tue => 1,
      Weekday::Wed => 2,
      Weekday::Thu => 3,
      Weekday::Fri => 4,
      Weekday::Sat => 5,
      Weekday::Sun => 6,
    };
    date >= cal.start && date <= cal.end && cal.days[weekday_idx]
  }

  /// Start of a GTFS service day: noon minus 12h, which stays correct across DST changes.
  fn service_day_start(date: NaiveDate) -> Option<DateTime<Tz>> {
    let noon = date.and_time(NaiveTime::from_hms_opt(12, 0, 0)?);
    Some(Chicago.from_local_datetime(&noon).earliest()? - Duration::hours(12))
  }

  /// Pins a newly seen run that is due at `stop_id` at time `at` to the trip scheduled closest to
  /// that time. Returns `None` when the route doesn't serve the stop or nothing is scheduled nearby.
  ///
  /// Candidate service days are the observed day and the one before it (a 00:30 arrival usually
  /// belongs to yesterday's service).
  pub fn anchor(&self, route_id: &str, stop_id: &str, at: DateTime<Tz>) -> Option<Anchor> {
    let trip_ids = self
      .by_stop
      .get(&(route_id.to_string(), stop_id.to_string()))?;
    let today = at.date_naive();
    let dates = [today, today.pred_opt()?];

    let mut best: Option<(i64, Anchor)> = None;
    for date in dates {
      let Some(day_start) = Self::service_day_start(date) else {
        continue;
      };
      let active: HashSet<&str> = self
        .calendar
        .keys()
        .map(String::as_str)
        .filter(|s| self.service_active(s, date))
        .collect();
      for trip_id in trip_ids {
        let trip = &self.trips[trip_id];
        if !active.contains(trip.service_id.as_str()) {
          continue;
        }
        let Some(secs) = trip.stops.get(stop_id) else {
          continue;
        };
        let scheduled = day_start + Duration::seconds(*secs);
        let distance = (at - scheduled).num_seconds().abs();
        if distance > MAX_ANCHOR_DISTANCE_SECS {
          continue;
        }
        if best.as_ref().is_none_or(|(d, _)| distance < *d) {
          best = Some((
            distance,
            Anchor {
              trip_id: trip_id.clone(),
              service_date: date,
            },
          ));
        }
      }
    }
    best.map(|(_, a)| a)
  }

  /// Whether `stop_id` looks like a real timepoint on `route_id` (see `timepoints`).
  pub fn is_timepoint(&self, route_id: &str, stop_id: &str) -> bool {
    self
      .timepoints
      .contains(&(route_id.to_string(), stop_id.to_string()))
  }

  /// Whether the schedule contains `trip_id`. For feeds whose realtime trip ids match GTFS exactly
  /// (Metra), a trip can be scored directly with `Anchor { trip_id, service_date }`, no matching.
  pub fn knows_trip(&self, trip_id: &str) -> bool {
    self.trips.contains_key(trip_id)
  }

  /// Scheduled time of the anchored trip at `stop_id`, if the trip serves that stop.
  pub fn scheduled_at(&self, anchor: &Anchor, stop_id: &str) -> Option<DateTime<Tz>> {
    let secs = self.trips.get(&anchor.trip_id)?.stops.get(stop_id)?;
    Some(Self::service_day_start(anchor.service_date)? + Duration::seconds(*secs))
  }

  /// Route of the anchored trip.
  pub fn route_of(&self, anchor: &Anchor) -> Option<&str> {
    self.trips.get(&anchor.trip_id).map(|t| t.route_id.as_str())
  }

  /// Whether `stop_id` is where the anchored trip ends.
  pub fn is_last_stop(&self, anchor: &Anchor, stop_id: &str) -> bool {
    self
      .trips
      .get(&anchor.trip_id)
      .is_some_and(|t| t.last.1 == stop_id)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Red Line, weekdays. Origin "100". Trips depart at 08:00 and 08:06 and run 100 -> 101 -> 102,
  /// plus a late-night trip departing at 24:30 (past midnight).
  fn fixture() -> RailSchedule {
    let mut s = RailSchedule::default();
    s.calendar.insert(
      "wk".into(),
      ServiceCalendar {
        days: [true, true, true, true, true, false, false],
        start: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        end: NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
      },
    );
    for (id, depart) in [("a", 8 * 3600), ("b", 8 * 3600 + 360), ("late", 24 * 3600 + 30 * 60)] {
      s.trips.insert(
        id.into(),
        TripSchedule {
          route_id: "Red".into(),
          service_id: "wk".into(),
          stops: HashMap::from([
            ("100".to_string(), depart),
            ("101".to_string(), depart + 300),
            ("102".to_string(), depart + 900),
          ]),
          first: (1, "100".into(), depart),
          last: (3, "102".into()),
        },
      );
    }
    s.build_index();
    s
  }

  fn at(d: u32, h: u32, m: u32, sec: u32) -> DateTime<Tz> {
    Chicago.with_ymd_and_hms(2026, 12, d, h, m, sec).unwrap()
  }

  #[test]
  fn timepoints_are_stops_scheduled_on_whole_minutes_for_many_trips() {
    let counts = HashMap::from([
      (("22".to_string(), "tp".to_string()), (100, 70)),
      (("22".to_string(), "interpolated".to_string()), (100, 3)),
      (("22".to_string(), "rare".to_string()), (5, 5)),
    ]);
    let tps = timepoints_from(&counts);
    assert!(tps.contains(&("22".to_string(), "tp".to_string())));
    assert!(!tps.contains(&("22".to_string(), "interpolated".to_string())));
    // Too few trips to say.
    assert!(!tps.contains(&("22".to_string(), "rare".to_string())));
  }

  #[test]
  fn parses_times_past_midnight() {
    assert_eq!(parse_gtfs_time("08:15:30"), Some(8 * 3600 + 15 * 60 + 30));
    assert_eq!(parse_gtfs_time("25:10:00"), Some(25 * 3600 + 600));
    assert_eq!(parse_gtfs_time("bad"), None);
  }

  #[test]
  fn anchors_to_trip_scheduled_nearest_at_any_stop() {
    let s = fixture();
    // Friday 2026-12-11. Trip a is due at stop 101 at 08:05, trip b at 08:11.
    let a = s.anchor("Red", "101", at(11, 8, 6, 0)).unwrap();
    assert_eq!(a.trip_id, "a");
    assert_eq!(a.service_date, NaiveDate::from_ymd_opt(2026, 12, 11).unwrap());
    // 08:09 is closer to trip b's 08:11.
    assert_eq!(s.anchor("Red", "101", at(11, 8, 9, 0)).unwrap().trip_id, "b");
    // Anchoring works at the first stop too.
    assert_eq!(s.anchor("Red", "100", at(11, 8, 1, 0)).unwrap().trip_id, "a");
  }

  #[test]
  fn unknown_stop_or_route_does_not_anchor() {
    let s = fixture();
    assert!(s.anchor("Red", "999", at(11, 8, 5, 0)).is_none());
    assert!(s.anchor("Blue", "101", at(11, 8, 5, 0)).is_none());
  }

  #[test]
  fn late_train_is_scored_against_its_own_trip() {
    // The nearest-slot flaw: a train 4.5 min late at stop 101 sits closer to trip b's slot. With
    // anchoring it stays pinned to trip a, so the full delay shows up.
    let s = fixture();
    let a = s.anchor("Red", "100", at(11, 8, 0, 0)).unwrap();
    assert_eq!(a.trip_id, "a");
    let scheduled = s.scheduled_at(&a, "101").unwrap();
    assert_eq!(scheduled, at(11, 8, 5, 0));
    let actual = at(11, 8, 9, 30); // 4.5 min late
    assert_eq!((actual - scheduled).num_seconds(), 270);
  }

  #[test]
  fn last_stop_and_unserved_stop() {
    let s = fixture();
    let a = s.anchor("Red", "100", at(11, 8, 0, 0)).unwrap();
    assert!(s.is_last_stop(&a, "102"));
    assert!(!s.is_last_stop(&a, "101"));
    assert!(s.scheduled_at(&a, "999").is_none());
    assert_eq!(s.route_of(&a), Some("Red"));
  }

  #[test]
  fn after_midnight_belongs_to_previous_service_day() {
    let s = fixture();
    // Saturday 2026-12-12 00:31 is Friday's 24:30 departure; Saturday has no weekday service.
    let a = s.anchor("Red", "100", at(12, 0, 31, 0)).unwrap();
    assert_eq!(a.trip_id, "late");
    assert_eq!(a.service_date, NaiveDate::from_ymd_opt(2026, 12, 11).unwrap());
    assert_eq!(s.scheduled_at(&a, "100").unwrap(), at(12, 0, 30, 0));
  }

  #[test]
  fn rejects_far_departures_and_inactive_days() {
    let s = fixture();
    assert!(s.anchor("Red", "100", at(11, 14, 0, 0)).is_none());
    // Sunday: weekday service is inactive.
    assert!(s.anchor("Red", "100", at(13, 8, 0, 0)).is_none());
  }
}
