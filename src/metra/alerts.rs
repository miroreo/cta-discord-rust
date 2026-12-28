//! Metra service alerts, from Metra's JSON rendering of the GTFS-realtime alerts feed
//! (same host and bearer token as the trip updates the collector reads).

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Deserialize;

const ALERTS_URL: &str = "https://gtfspublic.metrarr.com/gtfs/alerts";

#[derive(Debug, Deserialize)]
struct Entity {
  id: String,
  alert: Option<RawAlert>,
}

#[derive(Debug, Deserialize)]
struct RawAlert {
  #[serde(default)]
  active_period: Vec<Period>,
  #[serde(default)]
  informed_entity: Vec<Informed>,
  url: Option<Translated>,
  header_text: Option<Translated>,
  description_text: Option<Translated>,
}

#[derive(Debug, Deserialize)]
struct Period {
  start: Option<crate::metrics::metra::TimeValue>,
}

#[derive(Debug, Deserialize)]
struct Informed {
  route_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Translated {
  #[serde(default)]
  translation: Vec<Translation>,
}

#[derive(Debug, Deserialize)]
struct Translation {
  text: String,
  language: Option<String>,
}

impl Translated {
  /// The English text if there is any, else the first translation.
  fn text(&self) -> Option<String> {
    self
      .translation
      .iter()
      .find(|t| t.language.as_deref().is_none_or(|l| l.starts_with("en")))
      .or_else(|| self.translation.first())
      .map(|t| t.text.trim().to_string())
      .filter(|t| !t.is_empty())
  }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MetraAlert {
  pub id: String,
  pub headline: String,
  pub description: String,
  pub url: Option<String>,
  /// Metra route ids the alert applies to (for example `UP-N`); empty means system-wide.
  pub routes: Vec<String>,
  pub start: Option<DateTime<Utc>>,
}

pub fn parse_alerts(body: &[u8]) -> Result<Vec<MetraAlert>, serde_json::Error> {
  let entities: Vec<Entity> = serde_json::from_slice(body)?;
  Ok(
    entities
      .into_iter()
      .filter_map(|e| {
        let a = e.alert?;
        let description = a.description_text.as_ref().and_then(Translated::text);
        let headline = a
          .header_text
          .as_ref()
          .and_then(Translated::text)
          .or_else(|| description.clone())?;
        let mut routes: Vec<String> = a.informed_entity.into_iter().filter_map(|i| i.route_id).collect();
        routes.sort();
        routes.dedup();
        Some(MetraAlert {
          id: e.id,
          description: description.unwrap_or_default(),
          headline,
          url: a.url.as_ref().and_then(Translated::text),
          routes,
          start: a.active_period.iter().filter_map(|p| p.start.as_ref()?.to_utc()).min(),
        })
      })
      .collect(),
  )
}

pub fn client() -> Result<reqwest::Client, reqwest::Error> {
  reqwest::Client::builder().timeout(Duration::from_secs(20)).build()
}

pub async fn get_alerts(client: &reqwest::Client, token: &str) -> Result<Vec<MetraAlert>, String> {
  let body = client
    .get(ALERTS_URL)
    .bearer_auth(token)
    .send()
    .await
    .map_err(|e| e.to_string())?
    .error_for_status()
    .map_err(|e| e.to_string())?
    .bytes()
    .await
    .map_err(|e| e.to_string())?;
  parse_alerts(&body).map_err(|e| format!("bad alerts JSON: {e}"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parses_alerts_and_skips_other_entities() {
    let body = br#"[
      {"id":"a1","alert":{
        "active_period":[{"start":"2026-12-27T10:00:00Z"}],
        "informed_entity":[{"route_id":"UP-N"},{"route_id":"UP-N"},{"route_id":"BNSF"}],
        "url":{"translation":[{"text":"https://metra.com/x","language":"en"}]},
        "header_text":{"translation":[{"text":"UP-N delays","language":"en"}]},
        "description_text":{"translation":[{"text":"Train 7 is 20 min late.","language":"en"}]}}},
      {"id":"t1"},
      {"id":"a2","alert":{"description_text":{"translation":[{"text":"Only a body"}]}}}
    ]"#;
    let alerts = parse_alerts(body).unwrap();
    assert_eq!(alerts.len(), 2);
    assert_eq!(alerts[0].routes, vec!["BNSF", "UP-N"]);
    assert_eq!(alerts[0].headline, "UP-N delays");
    assert_eq!(alerts[0].url.as_deref(), Some("https://metra.com/x"));
    assert!(alerts[0].start.is_some());
    assert_eq!(alerts[1].headline, "Only a body");
    assert!(alerts[1].routes.is_empty());
  }
}
