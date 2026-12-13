use crate::util::bool_from_string;
use chrono::NaiveDateTime;
use reqwest::get;
use serde::{Deserialize, Serialize};
use serde_with::{serde, serde_as, DisplayFromStr};
use std::{result::Result, str::FromStr};
use thiserror::Error;

#[derive(Deserialize, Debug)]
struct TopLevelResponse<I> {
  ctatt: I,
}

#[serde_as]
#[derive(Deserialize, Debug)]
struct PositionTT {
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "tmst")]
  timestamp: chrono::NaiveDateTime,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "errCd")]
  error_code: i32,
  #[serde(rename = "errNm")]
  error_name: Option<String>,
  // Absent on API errors; a lone route is serialized as an object, not an array.
  #[serde(default, deserialize_with = "one_or_many")]
  route: Vec<TTRoute>,
}

/// The Train Tracker JSON collapses single-element lists into a bare object.
fn one_or_many<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
  D: serde::Deserializer<'de>,
  T: Deserialize<'de>,
{
  #[derive(Deserialize)]
  #[serde(untagged)]
  enum OneOrMany<T> {
    Many(Vec<T>),
    One(T),
  }
  Ok(match OneOrMany::<T>::deserialize(deserializer)? {
    OneOrMany::Many(v) => v,
    OneOrMany::One(x) => vec![x],
  })
}

fn route_from_api_code<'de, D>(deserializer: D) -> Result<LRouteCode, D::Error>
where
  D: serde::Deserializer<'de>,
{
  let code = String::deserialize(deserializer)?;
  LRouteCode::ALL
    .into_iter()
    .find(|c| c.api_code().eq_ignore_ascii_case(&code))
    .ok_or_else(|| serde::de::Error::custom(format!("unknown route code '{code}'")))
}

#[serde_as]
#[derive(Deserialize, Debug)]
pub struct TTRoute {
  /// The API reports lowercase codes ("red", "org"); parsed into the typed route.
  #[serde(rename = "@name", deserialize_with = "route_from_api_code")]
  pub name: LRouteCode,
  #[serde(rename = "train", default, deserialize_with = "one_or_many")]
  pub trains: Vec<TTPosition>,
}

#[serde_as]
#[derive(Deserialize, Debug, Clone)]
pub struct TTPosition {
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "rn")]
  pub run_number: i32,
  #[serde(rename = "rt")]
  pub route: Option<LRouteCode>,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "destSt")]
  pub destination_station: i32,
  #[serde(rename = "destNm")]
  pub destination_name: String,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "trDr")]
  pub train_direction: i8,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "nextStaId")]
  pub next_station_id: i32,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "nextStpId")]
  pub next_stop_id: i32,
  #[serde(rename = "nextStaNm")]
  pub next_station_name: String,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "prdt")]
  pub prediction_time: NaiveDateTime,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "arrT")]
  pub arrival_time: NaiveDateTime,
  #[serde(deserialize_with = "bool_from_string")]
  #[serde(rename = "isApp")]
  pub is_approaching: bool,
  #[serde(deserialize_with = "bool_from_string")]
  #[serde(rename = "isDly")]
  pub is_delayed: bool,
  #[serde_as(as = "DisplayFromStr")]
  pub lat: f32,
  #[serde_as(as = "DisplayFromStr")]
  pub lon: f32,
  #[serde_as(as = "DisplayFromStr")]
  pub heading: i32,
}

#[serde_as]
#[derive(Deserialize, Debug)]
struct ArrivalsTT {
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "tmst")]
  timestamp: chrono::NaiveDateTime,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "errCd")]
  error_code: i32,
  #[serde(rename = "errNm")]
  error_name: Option<String>,
  // One arrival comes back as a bare object, and none at all as a missing field.
  #[serde(rename = "eta", default, deserialize_with = "one_or_many")]
  arrivals: Vec<TTArrival>,
}

#[allow(clippy::struct_excessive_bools)]
#[serde_as]
#[derive(Deserialize, Debug)]
pub struct TTArrival {
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "rn")]
  pub run_number: i32,
  #[serde(rename = "rt")]
  pub route: LRouteCode,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "destSt")]
  pub destination_station: i32,
  #[serde(rename = "destNm")]
  pub destination_name: String,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "trDr")]
  pub train_direction: i8,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "prdt")]
  pub prediction_time: NaiveDateTime,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "arrT")]
  pub arrival_time: NaiveDateTime,
  #[serde(deserialize_with = "bool_from_string")]
  #[serde(rename = "isApp")]
  pub is_approaching: bool,
  #[serde(deserialize_with = "bool_from_string")]
  #[serde(rename = "isSch")]
  pub is_scheduled: bool,
  #[serde(deserialize_with = "bool_from_string")]
  #[serde(rename = "isDly")]
  pub is_delayed: bool,
  #[serde(deserialize_with = "bool_from_string")]
  #[serde(rename = "isFlt")]
  pub is_faulted: bool,
  #[serde(rename = "lat")]
  pub latitude: Option<String>,
  #[serde(rename = "lon")]
  pub longitude: Option<String>,
  pub heading: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone, Copy)]
pub enum LRouteCode {
  Red,
  P,
  Y,
  Blue,
  Pink,
  G,
  Org,
  Brn,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
pub enum LRouteName {
  #[serde(rename = "Red Line")]
  Red,
  #[serde(rename = "Purple Line")]
  P,
  #[serde(rename = "Yellow Line")]
  Y,
  #[serde(rename = "Blue Line")]
  Blue,
  #[serde(rename = "Pink Line")]
  Pink,
  #[serde(rename = "Green Line")]
  G,
  #[serde(rename = "Orange Line")]
  Org,
  #[serde(rename = "Brown Line")]
  Brn,
}

impl LRouteCode {
  pub const ALL: [LRouteCode; 8] = [
    LRouteCode::Red,
    LRouteCode::P,
    LRouteCode::Y,
    LRouteCode::Blue,
    LRouteCode::Pink,
    LRouteCode::G,
    LRouteCode::Org,
    LRouteCode::Brn,
  ];

  /// Code used by the Train Tracker API's `rt` parameter.
  pub fn api_code(self) -> &'static str {
    match self {
      LRouteCode::Red => "red",
      LRouteCode::P => "p",
      LRouteCode::Y => "y",
      LRouteCode::Blue => "blue",
      LRouteCode::Pink => "pink",
      LRouteCode::G => "g",
      LRouteCode::Org => "org",
      LRouteCode::Brn => "brn",
    }
  }

  /// `route_id` used by the CTA GTFS feed.
  pub fn gtfs_id(self) -> &'static str {
    match self {
      LRouteCode::Red => "Red",
      LRouteCode::P => "P",
      LRouteCode::Y => "Y",
      LRouteCode::Blue => "Blue",
      LRouteCode::Pink => "Pink",
      LRouteCode::G => "G",
      LRouteCode::Org => "Org",
      LRouteCode::Brn => "Brn",
    }
  }
}

impl From<LRouteCode> for LRouteName {
  fn from(value: LRouteCode) -> Self {
    match value {
      LRouteCode::Red => LRouteName::Red,
      LRouteCode::P => LRouteName::P,
      LRouteCode::Y => LRouteName::Y,
      LRouteCode::Blue => LRouteName::Blue,
      LRouteCode::Pink => LRouteName::Pink,
      LRouteCode::G => LRouteName::G,
      LRouteCode::Org => LRouteName::Org,
      LRouteCode::Brn => LRouteName::Brn,
    }
  }
}
impl From<LRouteName> for LRouteCode {
  fn from(value: LRouteName) -> Self {
    match value {
      LRouteName::Red => LRouteCode::Red,
      LRouteName::P => LRouteCode::P,
      LRouteName::Y => LRouteCode::Y,
      LRouteName::Blue => LRouteCode::Blue,
      LRouteName::Pink => LRouteCode::Pink,
      LRouteName::G => LRouteCode::G,
      LRouteName::Org => LRouteCode::Org,
      LRouteName::Brn => LRouteCode::Brn,
    }
  }
}

#[serde_as]
#[derive(Deserialize, Debug)]
struct FollowTrainTT {
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "tmst")]
  timestamp: NaiveDateTime,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "errCd")]
  error_code: i32,
  #[serde(rename = "errNm")]
  error_name: Option<String>,
  // Both are absent when the run isn't active; a single eta is a bare object.
  #[serde(default)]
  position: Option<Position>,
  #[serde(default, deserialize_with = "one_or_many")]
  eta: Vec<TTFollowEta>,
}

#[serde_as]
#[derive(Deserialize, Debug)]
pub struct Position {
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "lat")]
  pub latitude: f32,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "lon")]
  pub longitude: f32,
  #[serde_as(as = "DisplayFromStr")]
  pub heading: i32,
}

#[allow(clippy::struct_excessive_bools)]
#[serde_as]
#[derive(Deserialize, Debug)]
pub struct TTFollowEta {
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "staId")]
  pub station_id: i32,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "stpId")]
  pub stop_id: i32,
  #[serde(rename = "staNm")]
  pub station_name: String,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "rn")]
  pub run_number: i32,
  #[serde(rename = "rt")]
  pub route: LRouteName,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "destSt")]
  pub destination_station: i32,
  #[serde(rename = "destNm")]
  pub destination_name: String,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "trDr")]
  pub train_direction: TrainDirection,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "prdt")]
  pub prediction_time: NaiveDateTime,
  #[serde_as(as = "DisplayFromStr")]
  #[serde(rename = "arrT")]
  pub arrival_time: NaiveDateTime,
  #[serde(deserialize_with = "bool_from_string")]
  #[serde(rename = "isApp")]
  pub is_approaching: bool,
  #[serde(deserialize_with = "bool_from_string")]
  #[serde(rename = "isSch")]
  pub is_scheduled: bool,
  #[serde(deserialize_with = "bool_from_string")]
  #[serde(rename = "isDly")]
  pub is_delayed: bool,
  #[serde(deserialize_with = "bool_from_string")]
  #[serde(rename = "isFlt")]
  pub is_faulted: bool,
}

#[derive(Debug, Clone)]
pub enum TrainDirection {
  Northbound = 1,
  Southbound = 5,
}
impl FromStr for TrainDirection {
  type Err = TrainTrackerError;
  fn from_str(s: &str) -> Result<Self, Self::Err> {
    match s {
      "1" => Ok(TrainDirection::Northbound),
      "5" => Ok(TrainDirection::Southbound),
      _ => Err(TrainTrackerError::DataError),
    }
  }
}
#[derive(Error, Debug)]
pub enum TrainTrackerError {
  #[error("Failed to fetch data from TrainTracker API")]
  RequestError(#[from] reqwest::Error),
  #[error("Failed to parse JSON data returned from TrainTracker API")]
  ParseError(#[from] serde_json::Error),
  #[error("TrainTracker API provided invalid data")]
  DataError,
}

#[derive(Serialize, Debug)]
pub struct ArrivalsParameters {
  #[serde(flatten)]
  pub id: MapOrStopID,
  pub max: Option<i32>,
  pub rt: Option<String>,
}
#[derive(Serialize, Debug)]
#[serde(untagged)]
pub enum MapOrStopID {
  MapID { mapid: i32 },
  StopID { stpid: i32 },
}
pub struct TrainTracker {
  token: String,
}
impl TrainTracker {
  const BASE_URL: &str = "https://lapi.transitchicago.com/api/1.0/";

  pub fn new(token: &str) -> Self {
    Self {
      token: token.to_string(),
    }
  }
  pub async fn follow_train(
    &self,
    train_number: i32,
  ) -> Result<Vec<TTFollowEta>, TrainTrackerError> {
    let resp_text = get(format!(
      "{}ttfollow.aspx?runnumber={train_number}&key={}&outputType=JSON",
      Self::BASE_URL,
      self.token
    ))
    .await?
    .text()
    .await?;
    // let topLevel: TopLevelResponse<FollowTrainTT> = ;
    Ok(
      serde_json::from_str::<TopLevelResponse<FollowTrainTT>>(&resp_text)?
        .ctatt
        .eta,
    )
  }
  pub async fn arrivals(
    &self,
    options: ArrivalsParameters,
  ) -> Result<Vec<TTArrival>, TrainTrackerError> {
    let mut params: String = match options.id {
      MapOrStopID::MapID { mapid } => format!("mapid={mapid}"),
      MapOrStopID::StopID { stpid } => format!("stpid={stpid}"),
    };
    if options.max.is_some() {
      params = format!("{}&max={}", params, options.max.unwrap());
    }
    if options.rt.is_some() {
      params = format!("{}&rt={}", params, options.rt.unwrap().as_str());
    }
    let resp_text = get(format!(
      "{}ttarrivals.aspx?{}&key={}&outputType=JSON",
      Self::BASE_URL,
      params,
      self.token
    ))
    .await?
    .text()
    .await?;
    // println!("{resp}", resp_text);
    Ok(
      serde_json::from_str::<TopLevelResponse<ArrivalsTT>>(&resp_text)?
        .ctatt
        .arrivals,
    )
  }

  pub async fn positions(&self, rt: Vec<LRouteCode>) -> Result<Vec<TTRoute>, TrainTrackerError> {
    let routes: String = rt
      .iter()
      .map(|r| r.api_code())
      .collect::<Vec<_>>()
      .join(",");
    let resp_text = get(format!(
      "{}ttpositions.aspx?rt={routes}&key={}&outputType=JSON",
      Self::BASE_URL,
      self.token
    ))
    .await?
    .text()
    .await?;
    // let topLevel: TopLevelResponse<FollowTrainTT> = ;
    Ok(
      serde_json::from_str::<TopLevelResponse<PositionTT>>(&resp_text)?
        .ctatt
        .route,
    )
  }
}

#[cfg(test)]
mod tests {
  // Note this useful idiom: importing names from outer (for mod tests) scope.
  use super::*;

  const TRAIN: &str = r#"{"rn":"820","destSt":"30089","destNm":"Howard","trDr":"1","nextStaId":"40900","nextStpId":"30173","nextStaNm":"Howard","prdt":"2015-04-30T20:23:32","arrT":"2015-04-30T20:25:32","isApp":"1","isDly":"0","lat":"41.9","lon":"-87.6","heading":"357"}"#;

  #[test]
  fn test_parse_positions_array_of_trains() {
    let json = format!(
      r#"{{"ctatt":{{"tmst":"2015-04-30T20:23:53","errCd":"0","errNm":null,"route":[{{"@name":"red","train":[{TRAIN},{TRAIN}]}}]}}}}"#
    );
    let parsed = serde_json::from_str::<TopLevelResponse<PositionTT>>(&json).unwrap();
    assert_eq!(parsed.ctatt.route.len(), 1);
    assert_eq!(parsed.ctatt.route[0].name, LRouteCode::Red);
    assert_eq!(parsed.ctatt.route[0].trains.len(), 2);
    assert_eq!(parsed.ctatt.route[0].trains[0].run_number, 820);
    assert!(parsed.ctatt.route[0].trains[0].is_approaching);
  }

  const ARRIVAL: &str = r#"{"staId":"40900","stpId":"30173","staNm":"Howard","stpDe":"Howard (Red Line Terminal Arrival)","rn":"822","rt":"Red","destSt":"30173","destNm":"Howard","trDr":"1","prdt":"2026-12-12T20:34:24","arrT":"2026-12-12T20:35:24","isApp":"1","isSch":"0","isDly":"0","isFlt":"0","flags":null,"lat":"42.01588","lon":"-87.66909","heading":"310"}"#;
  const FOLLOW_ETA: &str = r#"{"staId":"40760","stpId":"30147","staNm":"Granville","stpDe":"Service toward Howard","rn":"817","rt":"Red Line","destSt":"30173","destNm":"Howard","trDr":"1","prdt":"2026-12-12T20:35:59","arrT":"2026-12-12T20:36:59","isApp":"1","isSch":"0","isDly":"0","isFlt":"0","flags":null}"#;

  #[test]
  fn test_parse_arrivals_list_single_and_none() {
    let head = r#"{"ctatt":{"tmst":"2026-12-12T20:36:22","errCd":"0","errNm":null"#;
    let list = format!(r#"{head},"eta":[{ARRIVAL},{ARRIVAL}]}}}}"#);
    let single = format!(r#"{head},"eta":{ARRIVAL}}}}}"#);
    let none = format!("{head}}}}}");
    for (json, expected) in [(list, 2), (single, 1), (none, 0)] {
      let parsed = serde_json::from_str::<TopLevelResponse<ArrivalsTT>>(&json).unwrap();
      assert_eq!(parsed.ctatt.arrivals.len(), expected);
    }
  }

  #[test]
  fn test_parse_follow_single_eta_and_inactive_run() {
    let head = r#"{"ctatt":{"tmst":"2026-12-12T20:36:21","errCd":"0","errNm":null"#;
    let pos = r#""position":{"lat":"41.99","lon":"-87.65","heading":"356"}"#;
    let single = format!(r#"{head},{pos},"eta":{FOLLOW_ETA}}}}}"#);
    let parsed = serde_json::from_str::<TopLevelResponse<FollowTrainTT>>(&single).unwrap();
    assert_eq!(parsed.ctatt.eta.len(), 1);
    // A run that isn't active returns an error code with no position or eta.
    let inactive = r#"{"ctatt":{"tmst":"2026-12-12T20:36:21","errCd":"502","errNm":"No data"}}"#;
    let parsed = serde_json::from_str::<TopLevelResponse<FollowTrainTT>>(inactive).unwrap();
    assert!(parsed.ctatt.eta.is_empty());
  }

  #[test]
  fn test_parse_positions_single_train_and_empty_route() {
    // A lone train and a lone route are serialized as bare objects; an idle route has no `train`.
    let json = format!(
      r#"{{"ctatt":{{"tmst":"2015-04-30T20:23:53","errCd":"0","errNm":null,"route":{{"@name":"red","train":{TRAIN}}}}}}}"#
    );
    let parsed = serde_json::from_str::<TopLevelResponse<PositionTT>>(&json).unwrap();
    assert_eq!(parsed.ctatt.route[0].trains.len(), 1);

    let json = r#"{"ctatt":{"tmst":"2015-04-30T20:23:53","errCd":"0","errNm":null,"route":[{"@name":"y"}]}}"#;
    let parsed = serde_json::from_str::<TopLevelResponse<PositionTT>>(json).unwrap();
    assert!(parsed.ctatt.route[0].trains.is_empty());
  }
}
