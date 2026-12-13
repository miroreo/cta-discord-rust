//! Loads the parts of the CTA GTFS feed needed to score rail arrivals.
//!
//! `CtaGTFS` deliberately skips `stop_times.txt` (it is huge because of bus service). Here we stream
//! it once and keep only rail (`route_type == 1`) trips.
//!
//! The current CTA feed has no run numbers, so a Train Tracker run can't be looked up directly.
//! Instead a run is *anchored* to a scheduled trip when it is first seen heading for an origin stop
//! (the first stop of some trip), where trains run close to schedule and the nearest departure is
//! unambiguous. Every later stop of that run is then scored against the same trip. Matching each
//! arrival to the nearest slot instead would cap measured delay at about half the headway.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Weekday};
use chrono_tz::{America::Chicago, Tz};
use serde::Deserialize;
use thiserror::Error;

/// A run is only anchored to a trip whose origin departure is within this of the observed time.
const MAX_ANCHOR_DISTANCE_SECS: i64 = 20 * 60;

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
  /// (route_id, first stop_id) -> trips that start there. Platform stop ids are direction-specific.
  origins: HashMap<(String, String), Vec<String>>,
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
  pub fn from_zip<R: Read + Seek>(reader: R) -> Result<Self, ScheduleError> {
    let mut zip = zip::ZipArchive::new(reader)?;
    let mut schedule = RailSchedule::default();

    let mut rail_routes: HashSet<String> = HashSet::new();
    for row in csv_reader(zip.by_name("routes.txt")?).deserialize::<RouteRow>() {
      let row = row?;
      if row.route_type == 1 {
        rail_routes.insert(row.route_id);
      }
    }
    if rail_routes.is_empty() {
      return Err(ScheduleError::Invalid("no rail routes found".into()));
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

    for row in csv_reader(zip.by_name("stop_times.txt")?).deserialize::<StopTimeRow>() {
      let row = row?;
      let Some((route_id, service_id)) = rail_trips.get(&row.trip_id) else {
        continue;
      };
      let Some(secs) = parse_gtfs_time(&row.arrival_time) else {
        continue;
      };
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

    schedule.build_origins();
    Ok(schedule)
  }

  fn build_origins(&mut self) {
    self.origins.clear();
    for (trip_id, trip) in &self.trips {
      self
        .origins
        .entry((trip.route_id.clone(), trip.first.1.clone()))
        .or_default()
        .push(trip_id.clone());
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

  /// Whether `stop_id` is the first stop of any scheduled trip on `route_id`.
  pub fn is_origin(&self, route_id: &str, stop_id: &str) -> bool {
    self
      .origins
      .contains_key(&(route_id.to_string(), stop_id.to_string()))
  }

  /// Pins a run that is heading for origin stop `stop_id` at time `at` to the scheduled trip
  /// departing closest to that time. Returns `None` when `stop_id` isn't an origin for the route or
  /// nothing is scheduled nearby.
  ///
  /// Candidate service days are the observed day and the one before it (a 00:30 departure usually
  /// belongs to yesterday's service).
  pub fn anchor(&self, route_id: &str, stop_id: &str, at: DateTime<Tz>) -> Option<Anchor> {
    let trip_ids = self
      .origins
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
        let departs = day_start + Duration::seconds(trip.first.2);
        let distance = (at - departs).num_seconds().abs();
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
    s.build_origins();
    s
  }

  fn at(d: u32, h: u32, m: u32, sec: u32) -> DateTime<Tz> {
    Chicago.with_ymd_and_hms(2026, 12, d, h, m, sec).unwrap()
  }

  #[test]
  fn parses_times_past_midnight() {
    assert_eq!(parse_gtfs_time("08:15:30"), Some(8 * 3600 + 15 * 60 + 30));
    assert_eq!(parse_gtfs_time("25:10:00"), Some(25 * 3600 + 600));
    assert_eq!(parse_gtfs_time("bad"), None);
  }

  #[test]
  fn anchors_to_nearest_departure_at_origin() {
    let s = fixture();
    // Friday 2026-12-11, train departing the origin at 08:01.
    let a = s.anchor("Red", "100", at(11, 8, 1, 0)).unwrap();
    assert_eq!(a.trip_id, "a");
    assert_eq!(a.service_date, NaiveDate::from_ymd_opt(2026, 12, 11).unwrap());
    // 08:05 is closer to the 08:06 departure.
    assert_eq!(s.anchor("Red", "100", at(11, 8, 5, 0)).unwrap().trip_id, "b");
  }

  #[test]
  fn only_origin_stops_anchor() {
    let s = fixture();
    assert!(s.is_origin("Red", "100"));
    assert!(!s.is_origin("Red", "101"));
    assert!(s.anchor("Red", "101", at(11, 8, 5, 0)).is_none());
    assert!(s.anchor("Blue", "100", at(11, 8, 5, 0)).is_none());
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
