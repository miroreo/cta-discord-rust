//! Chicago's street grid, used to find "major street" bus stops.
//!
//! Addresses are numbered from State & Madison at 800 per mile, and the arterials sit on mile and
//! half-mile lines, so on the grid a major street is a multiple of 400 (Chicago Ave 800 N, North
//! Ave 1600 N, Western 2400 W, and so on). Rather than matching street names, a stop is converted
//! to grid coordinates and checked against those lines on the axis the bus is *crossing*.
//!
//! South of Madison the printed numbers are stretched until 31st Street (Roosevelt is 1200 S), but
//! the arterials are still on real half-mile lines, so snapping on physical distance stays right.
//! This only holds inside Chicago; it says nothing about suburban street patterns.

use std::collections::HashMap;

/// State & Madison, address 0 on both axes.
const ORIGIN_LAT: f64 = 41.88203;
const ORIGIN_LON: f64 = -87.62779;
const METERS_PER_DEGREE_LAT: f64 = 111_195.0;
const METERS_PER_MILE: f64 = 1609.344;
const ADDRESSES_PER_MILE: f64 = 800.0;

// A straight-line correction fitted against stops named for well-known arterials (Western,
// Pulaski, Fullerton, Belmont, ...). Without it the error grows to ~150 addresses at the city limits.
const WEST_OFFSET: f64 = -90.0;
const WEST_SCALE: f64 = 0.0294;
const NORTH_OFFSET: f64 = -65.0;
const NORTH_SCALE: f64 = 0.0068;

/// Spacing of the arterial lines, in addresses (a half mile).
const LINE_SPACING: f64 = 400.0;
/// How far from a line a stop can be and still count as at the intersection (about half a block).
const SNAP_TOLERANCE: f64 = 40.0;
/// A route must run clearly along one axis for its crossing street to be defined.
const AXIS_DOMINANCE: f64 = 1.5;

/// Position in Chicago address numbers: west of State, north of Madison (negative = east / south).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridPoint {
  pub west: f64,
  pub north: f64,
}

pub fn to_grid(lat: f64, lon: f64) -> GridPoint {
  let addresses_per_meter = ADDRESSES_PER_MILE / METERS_PER_MILE;
  let north = (lat - ORIGIN_LAT) * METERS_PER_DEGREE_LAT * addresses_per_meter;
  let east = (lon - ORIGIN_LON) * METERS_PER_DEGREE_LAT * lat.to_radians().cos() * addresses_per_meter;
  GridPoint {
    west: (-east - WEST_OFFSET) / (1.0 + WEST_SCALE),
    north: (north - NORTH_OFFSET) / (1.0 + NORTH_SCALE),
  }
}

/// The coordinate along the street being crossed, given a stop and its neighbours on the route.
/// A bus heading north/south crosses east/west streets, so that is the north coordinate, and the
/// reverse. `None` on a diagonal stretch, where neither axis is clearly the one being crossed.
fn crossing_coordinate(prev: GridPoint, cur: GridPoint, next: GridPoint) -> Option<f64> {
  let dx = (next.west - prev.west).abs();
  let dy = (next.north - prev.north).abs();
  if dy > AXIS_DOMINANCE * dx {
    Some(cur.north)
  } else if dx > AXIS_DOMINANCE * dy {
    Some(cur.west)
  } else {
    None
  }
}

fn on_arterial_line(coordinate: f64) -> bool {
  let line = (coordinate / LINE_SPACING).round() * LINE_SPACING;
  (coordinate - line).abs() <= SNAP_TOLERANCE
}

/// Stops of one trip's stop sequence (in order) that sit on an arterial cross street.
/// The first and last stop are never returned: they have only one neighbour.
pub fn arterial_stops(sequence: &[String], coords: &HashMap<String, (f64, f64)>) -> Vec<String> {
  let points: Vec<Option<GridPoint>> = sequence
    .iter()
    .map(|id| coords.get(id).map(|&(lat, lon)| to_grid(lat, lon)))
    .collect();
  let mut out = Vec::new();
  for i in 1..sequence.len().saturating_sub(1) {
    let (Some(prev), Some(cur), Some(next)) = (points[i - 1], points[i], points[i + 1]) else {
      continue;
    };
    if crossing_coordinate(prev, cur, next).is_some_and(on_arterial_line) {
      out.push(sequence[i].clone());
    }
  }
  out
}

/// Inverse of `to_grid`, so tests can place stops by address.
#[cfg(test)]
pub(crate) fn point_at(west: f64, north: f64) -> (f64, f64) {
  let per_meter = ADDRESSES_PER_MILE / METERS_PER_MILE;
  let n = north * (1.0 + NORTH_SCALE) + NORTH_OFFSET;
  let lat = ORIGIN_LAT + n / (METERS_PER_DEGREE_LAT * per_meter);
  let e = -(west * (1.0 + WEST_SCALE) + WEST_OFFSET);
  let lon = ORIGIN_LON + e / (METERS_PER_DEGREE_LAT * lat.to_radians().cos() * per_meter);
  (lat, lon)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn at(west: f64, north: f64) -> (f64, f64) {
    point_at(west, north)
  }

  fn coords(points: &[(&str, f64, f64)]) -> HashMap<String, (f64, f64)> {
    points.iter().map(|&(id, w, n)| (id.to_string(), at(w, n))).collect()
  }

  fn ids(points: &[(&str, f64, f64)]) -> Vec<String> {
    points.iter().map(|p| p.0.to_string()).collect()
  }

  #[test]
  fn round_trips_through_the_grid() {
    let (lat, lon) = at(2400.0, 1600.0);
    let p = to_grid(lat, lon);
    assert!((p.west - 2400.0).abs() < 0.5 && (p.north - 1600.0).abs() < 0.5);
  }

  #[test]
  fn state_and_madison_is_the_origin_before_calibration() {
    let p = to_grid(ORIGIN_LAT, ORIGIN_LON);
    // The calibration shifts the origin by design; it must stay within a block or so.
    assert!(p.west.abs() < 100.0 && p.north.abs() < 100.0, "{p:?}");
  }

  #[test]
  fn a_north_south_route_crosses_arterials_on_the_north_axis() {
    // Along Western (2400 W) going north: only the stops at 1200 and 1600 are on a 400 line.
    let pts = [
      ("a", 2400.0, 1000.0),
      ("b", 2400.0, 1200.0),
      ("c", 2400.0, 1500.0),
      ("d", 2400.0, 1600.0),
      ("e", 2400.0, 1900.0),
    ];
    assert_eq!(arterial_stops(&ids(&pts), &coords(&pts)), ["b", "d"]);
  }

  #[test]
  fn an_east_west_route_crosses_arterials_on_the_west_axis() {
    // Along Chicago Ave (800 N) going west.
    let pts = [
      ("a", 1700.0, 800.0),
      ("b", 2000.0, 800.0),
      ("c", 2250.0, 800.0),
      ("d", 2400.0, 800.0),
      ("e", 2700.0, 800.0),
    ];
    assert_eq!(arterial_stops(&ids(&pts), &coords(&pts)), ["b", "d"]);
  }

  #[test]
  fn terminals_and_diagonals_are_never_returned() {
    // Endpoints have one neighbour; a 45 degree stretch has no clear crossing axis.
    let diag = [("a", 2000.0, 1000.0), ("b", 2400.0, 1400.0), ("c", 2800.0, 1800.0)];
    assert!(arterial_stops(&ids(&diag), &coords(&diag)).is_empty());
    let line = [("a", 2400.0, 1200.0), ("b", 2400.0, 1600.0)];
    assert!(arterial_stops(&ids(&line), &coords(&line)).is_empty());
  }

  #[test]
  fn a_stop_missing_from_the_stop_list_is_skipped() {
    let pts = [("a", 2400.0, 1000.0), ("b", 2400.0, 1200.0), ("c", 2400.0, 1500.0)];
    let mut c = coords(&pts);
    c.remove("b");
    assert!(arterial_stops(&ids(&pts), &c).is_empty());
  }
}
