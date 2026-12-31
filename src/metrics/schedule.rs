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
pub const GTFS_ROUTE_TYPE_BUS: u8 = 3;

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
  #[serde(default)]
  route_long_name: String,
  #[serde(default)]
  route_color: String,
  #[serde(default)]
  route_text_color: String,
}

/// Display details for a route from the GTFS feed. Colors are 6-digit hex without the `#`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RouteInfo {
  pub name: String,
  pub color: Option<String>,
  pub text_color: Option<String>,
}

#[derive(Deserialize)]
struct TripRow {
  route_id: String,
  service_id: String,
  trip_id: String,
  #[serde(default)]
  direction_id: String,
}

#[derive(Deserialize)]
struct StopRow {
  stop_id: String,
  #[serde(default)]
  stop_lat: String,
  #[serde(default)]
  stop_lon: String,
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
  /// route_id -> GTFS name and colors, for the loaded routes.
  route_info: HashMap<String, RouteInfo>,
  calendar: HashMap<String, ServiceCalendar>,
  /// (service_id, date) -> service added (true) or removed (false)
  exceptions: HashMap<(String, NaiveDate), bool>,
  trips: HashMap<String, TripSchedule>,
  /// (route_id, stop_id) -> trips that serve the stop. Platform stop ids are direction-specific.
  by_stop: HashMap<(String, String), Vec<String>>,
  /// (route_id, stop_id) pairs on a Chicago arterial cross street (bus routes only; see `grid`).
  arterial_stops: HashSet<(String, String)>,
  /// (route_id, stop_id) pairs where a meaningful share of the route's trips start or end.
  terminals: HashSet<(String, String)>,
}

/// A stop is a terminal when at least this share of the trips serving it start or end there.
const TERMINAL_SHARE: f64 = 0.2;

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
  pub fn route_info(&self) -> &HashMap<String, RouteInfo> {
    &self.route_info
  }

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
        let non_empty = |s: String| (!s.is_empty()).then_some(s);
        schedule.route_info.insert(
          row.route_id.clone(),
          RouteInfo {
            name: row.route_long_name,
            color: non_empty(row.route_color),
            text_color: non_empty(row.route_text_color),
          },
        );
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
    let is_bus = route_type == GTFS_ROUTE_TYPE_BUS;
    let mut rail_trips: HashMap<String, (String, String)> = HashMap::new();
    // Bus only: what is needed to find arterial stops (direction of each trip, stop order).
    let mut trip_direction: HashMap<String, String> = HashMap::new();
    for row in csv_reader(zip.by_name("trips.txt")?).deserialize::<TripRow>() {
      let row = row?;
      if rail_routes.contains(&row.route_id) {
        if is_bus {
          trip_direction.insert(row.trip_id.clone(), row.direction_id);
        }
        rail_trips.insert(row.trip_id, (row.route_id, row.service_id));
      }
    }
    let mut stop_coords: HashMap<String, (f64, f64)> = HashMap::new();
    if is_bus {
      for row in csv_reader(zip.by_name("stops.txt")?).deserialize::<StopRow>() {
        let row = row?;
        if let (Ok(lat), Ok(lon)) = (row.stop_lat.parse::<f64>(), row.stop_lon.parse::<f64>()) {
          stop_coords.insert(row.stop_id, (lat, lon));
        }
      }
    }
    if is_bus {
      schedule.load_bus_stop_times(&mut zip, &rail_trips, &trip_direction, &stop_coords)?;
      return Ok(schedule);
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

    schedule.build_index();
    Ok(schedule)
  }

  /// Bus schedules: millions of stop times, of which only arterial non-terminal stops are ever
  /// scored. Rather than hold them all (over a gigabyte), this reads the file in passes and keeps
  /// only what is needed:
  ///   1. the shape of each trip (first and last stop, length) and how many trips serve each stop;
  ///   2. the stop order of one representative trip per route and direction, to find arterial stops;
  ///   3. the scheduled times at the stops that ended up being scored.
  fn load_bus_stop_times<R: Read + Seek>(
    &mut self,
    zip: &mut zip::ZipArchive<R>,
    trips: &HashMap<String, (String, String)>,
    direction: &HashMap<String, String>,
    coords: &HashMap<String, (f64, f64)>,
  ) -> Result<(), ScheduleError> {
    struct Extent {
      len: u32,
      first: (u32, String, i64),
      last: (u32, String),
    }

    // Pass 1.
    let mut extents: HashMap<String, Extent> = HashMap::new();
    let mut serving: HashMap<(String, String), u32> = HashMap::new();
    for row in csv_reader(zip.by_name("stop_times.txt")?).deserialize::<StopTimeRow>() {
      let row = row?;
      let Some((route, _)) = trips.get(&row.trip_id) else { continue };
      let Some(secs) = parse_gtfs_time(&row.arrival_time) else { continue };
      *serving.entry((route.clone(), row.stop_id.clone())).or_default() += 1;
      match extents.get_mut(&row.trip_id) {
        Some(e) => {
          e.len += 1;
          if row.stop_sequence < e.first.0 {
            e.first = (row.stop_sequence, row.stop_id.clone(), secs);
          }
          if row.stop_sequence > e.last.0 {
            e.last = (row.stop_sequence, row.stop_id);
          }
        }
        None => {
          let first = (row.stop_sequence, row.stop_id.clone(), secs);
          let last = (row.stop_sequence, row.stop_id);
          extents.insert(row.trip_id, Extent { len: 1, first, last });
        }
      }
    }

    let mut ends: HashMap<(String, String), u32> = HashMap::new();
    let mut longest: HashMap<(String, String), (u32, String)> = HashMap::new();
    for (trip_id, e) in &extents {
      let route = &trips[trip_id].0;
      for stop in [&e.first.1, &e.last.1] {
        *ends.entry((route.clone(), stop.clone())).or_default() += 1;
      }
      let key = (route.clone(), direction.get(trip_id).cloned().unwrap_or_default());
      if longest.get(&key).is_none_or(|(len, _)| e.len > *len) {
        longest.insert(key, (e.len, trip_id.clone()));
      }
    }
    self.terminals = ends
      .into_iter()
      .filter(|(key, n)| {
        serving
          .get(key)
          .is_some_and(|total| f64::from(*n) >= TERMINAL_SHARE * f64::from(*total))
      })
      .map(|(key, _)| key)
      .collect();
    let representatives: HashMap<String, String> = longest
      .into_iter()
      .map(|((route, _), (_, trip))| (trip, route))
      .collect();

    // Pass 2.
    let mut sequences: HashMap<String, Vec<(u32, String)>> = HashMap::new();
    for row in csv_reader(zip.by_name("stop_times.txt")?).deserialize::<StopTimeRow>() {
      let row = row?;
      if representatives.contains_key(&row.trip_id) {
        sequences.entry(row.trip_id).or_default().push((row.stop_sequence, row.stop_id));
      }
    }
    for (trip_id, mut sequence) in sequences {
      sequence.sort_by_key(|(order, _)| *order);
      let stops: Vec<String> = sequence.into_iter().map(|(_, stop)| stop).collect();
      let route = &representatives[&trip_id];
      for stop in super::grid::arterial_stops(&stops, coords) {
        self.arterial_stops.insert((route.clone(), stop));
      }
    }

    // Pass 3.
    let mut scored: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (route, stop) in self.arterial_stops.difference(&self.terminals) {
      scored.entry(route).or_default().insert(stop);
    }
    let mut kept: HashMap<String, TripSchedule> = HashMap::with_capacity(extents.len());
    for (trip_id, e) in extents {
      let (route_id, service_id) = trips[&trip_id].clone();
      kept.insert(
        trip_id,
        TripSchedule { route_id, service_id, stops: HashMap::new(), first: e.first, last: e.last },
      );
    }
    for row in csv_reader(zip.by_name("stop_times.txt")?).deserialize::<StopTimeRow>() {
      let row = row?;
      let Some(trip) = kept.get_mut(&row.trip_id) else { continue };
      let is_scored = scored
        .get(trip.route_id.as_str())
        .is_some_and(|stops| stops.contains(row.stop_id.as_str()));
      if !is_scored {
        continue;
      }
      if let Some(secs) = parse_gtfs_time(&row.arrival_time) {
        // A trip can serve the same stop twice (loops); keep the first visit.
        trip.stops.entry(row.stop_id).or_insert(secs);
      }
    }
    self.trips = kept;
    self.build_index();
    Ok(())
  }

  /// How many (route, stop) pairs `is_scored_bus_stop` accepts.
  pub fn scored_bus_stop_count(&self) -> usize {
    self.arterial_stops.difference(&self.terminals).count()
  }

  /// Whether a bus arrival at `stop_id` is worth scoring: on a Chicago arterial cross street and
  /// not a terminal (arrivals there are layovers, which read confusingly early).
  pub fn is_scored_bus_stop(&self, route_id: &str, stop_id: &str) -> bool {
    let key = (route_id.to_string(), stop_id.to_string());
    self.arterial_stops.contains(&key) && !self.terminals.contains(&key)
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

  /// A trip's route and scheduled departure from its first stop.
  pub fn trip_start(&self, trip_id: &str, service_date: NaiveDate) -> Option<(&str, DateTime<Tz>)> {
    let trip = self.trips.get(trip_id)?;
    let start = Self::service_day_start(service_date)? + Duration::seconds(trip.first.2);
    Some((trip.route_id.as_str(), start))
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

  /// A bus route running north along Western (2400 W): five stops, the middle three at 1200 N,
  /// 1500 N and 1600 N, so only the stops at 1200 and 1600 sit on arterial cross streets, and the
  /// first and last stops are the trips' terminals. Two trips, in the same direction.
  fn western_bus_zip() -> Vec<u8> {
    use std::io::Write;
    let stop_rows: String = [("a", 1000.0), ("b", 1200.0), ("c", 1500.0), ("d", 1600.0), ("e", 1900.0)]
      .iter()
      .map(|(id, north)| {
        let (lat, lon) = super::super::grid::point_at(2400.0, *north);
        format!("{id},{lat},{lon}\n")
      })
      .collect();
    let times = |trip: &str, start_min: u32| -> String {
      ["a", "b", "c", "d", "e"]
        .iter()
        .enumerate()
        .map(|(i, stop)| {
          let m = start_min + 3 * u32::try_from(i).unwrap();
          format!("{trip},08:{m:02}:00,08:{m:02}:00,{stop},{}\n", i + 1)
        })
        .collect()
    };
    let files = [
      ("routes.txt", "route_id,route_type\n49,3\n".to_string()),
      (
        "calendar.txt",
        "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\n\
         wk,1,1,1,1,1,1,1,20260101,20271231\n"
          .to_string(),
      ),
      (
        "trips.txt",
        "route_id,service_id,trip_id,direction_id\n49,wk,T1,0\n49,wk,T2,0\n".to_string(),
      ),
      ("stops.txt", format!("stop_id,stop_lat,stop_lon\n{stop_rows}")),
      (
        "stop_times.txt",
        format!(
          "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n{}{}",
          times("T1", 0),
          times("T2", 20)
        ),
      ),
    ];
    let mut buf = std::io::Cursor::new(Vec::new());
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

  #[test]
  fn bus_schedule_keeps_only_arterial_non_terminal_stops() {
    let s = RailSchedule::from_zip_with(
      std::io::Cursor::new(western_bus_zip()),
      GTFS_ROUTE_TYPE_BUS,
      None,
    )
    .unwrap();
    assert!(s.is_scored_bus_stop("49", "b"));
    assert!(s.is_scored_bus_stop("49", "d"));
    // Off the arterial lines, and the terminals.
    for stop in ["a", "c", "e"] {
      assert!(!s.is_scored_bus_stop("49", stop), "{stop}");
    }
    assert_eq!(s.scored_bus_stop_count(), 2);
    // Trips are still known (so rail and bus can be told apart), and only scored stops keep a time.
    assert!(s.knows_trip("T1"));
    let anchor = Anchor { trip_id: "T1".into(), service_date: NaiveDate::from_ymd_opt(2026, 12, 14).unwrap() };
    assert_eq!(s.scheduled_at(&anchor, "b").unwrap(), at(14, 8, 3, 0));
    assert!(s.scheduled_at(&anchor, "c").is_none());
    assert!(s.is_last_stop(&anchor, "e"));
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
