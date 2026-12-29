//! Metra service alerts, from the JSON rendering of its GTFS-realtime alerts feed. Needs the same
//! token as the trip updates (`METRA_GTFS_TOKEN`).

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use thiserror::Error;

const ALERTS_URL: &str = "https://gtfspublic.metrarr.com/gtfs/alerts";
/// GTFS-realtime `Effect.ACCESSIBILITY_ISSUE` (elevator outages and the like). Left out, as CTA's
/// accessibility alerts are.
const EFFECT_ACCESSIBILITY: i32 = 11;

#[derive(Error, Debug)]
pub enum MetraAlertsError {
  #[error("Failed to fetch data from Metra's alerts feed")]
  RequestError(#[from] reqwest::Error),
  #[error("Failed to parse JSON data returned from Metra's alerts feed")]
  ParseError(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MetraAlert {
  pub id: String,
  pub headline: String,
  pub description: String,
  pub url: Option<String>,
  /// When the current active period began, if the feed says.
  pub start: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct Entity {
  id: String,
  alert: Option<RawAlert>,
}

#[derive(Deserialize)]
struct RawAlert {
  #[serde(default)]
  active_period: Vec<Period>,
  effect: Option<i32>,
  url: Option<Translated>,
  header_text: Option<Translated>,
  description_text: Option<Translated>,
}

#[derive(Deserialize)]
struct Period {
  start: Option<Time>,
  end: Option<Time>,
}

/// The trip updates feed writes times as RFC 3339 text; GTFS-realtime itself uses epoch seconds.
#[derive(Deserialize)]
#[serde(untagged)]
enum Time {
  Text(String),
  Epoch(i64),
}

impl Time {
  fn to_utc(&self) -> Option<DateTime<Utc>> {
    match self {
      Time::Text(t) => DateTime::parse_from_rfc3339(t).ok().map(|d| d.to_utc()),
      // Protobuf leaves an unset bound as 0.
      Time::Epoch(0) => None,
      Time::Epoch(e) => DateTime::from_timestamp(*e, 0),
    }
  }
}

#[derive(Deserialize)]
struct Translated {
  #[serde(default)]
  translation: Vec<Translation>,
}

#[derive(Deserialize)]
struct Translation {
  text: String,
  language: Option<String>,
}

/// The English text (or else the first), trimmed; `None` if there is none.
fn english(t: Option<Translated>) -> Option<String> {
  let mut all = t?.translation;
  let i = all.iter().position(|t| t.language.as_deref() == Some("en")).unwrap_or(0);
  if i >= all.len() {
    return None;
  }
  let text = all.swap_remove(i).text.trim().to_string();
  (!text.is_empty()).then_some(text)
}

/// Alerts in effect at `now`, without accessibility notices.
fn parse_alerts(body: &[u8], now: DateTime<Utc>) -> Result<Vec<MetraAlert>, serde_json::Error> {
  let entities: Vec<Entity> = serde_json::from_slice(body)?;
  Ok(
    entities
      .into_iter()
      .filter_map(|e| {
        let a = e.alert?;
        if a.effect == Some(EFFECT_ACCESSIBILITY) {
          return None;
        }
        let bound = |t: &Option<Time>| t.as_ref().and_then(Time::to_utc);
        let current = a.active_period.iter().find(|p| {
          bound(&p.start).is_none_or(|s| s <= now) && bound(&p.end).is_none_or(|end| end > now)
        });
        // No periods at all means the alert applies for as long as it is in the feed.
        if current.is_none() && !a.active_period.is_empty() {
          return None;
        }
        Some(MetraAlert {
          id: e.id,
          start: current.and_then(|p| bound(&p.start)),
          headline: english(a.header_text)?,
          description: english(a.description_text).unwrap_or_default(),
          url: english(a.url),
        })
      })
      .collect(),
  )
}

pub async fn get_alerts(token: &str) -> Result<Vec<MetraAlert>, MetraAlertsError> {
  let body = reqwest::Client::new()
    .get(ALERTS_URL)
    .bearer_auth(token)
    .timeout(Duration::from_secs(20))
    .send()
    .await?
    .error_for_status()?
    .bytes()
    .await?;
  Ok(parse_alerts(&body, Utc::now())?)
}

#[cfg(test)]
mod tests {
  use super::*;
  use chrono::TimeZone;

  fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap()
  }

  #[test]
  fn reads_english_text_and_skips_accessibility_notices() {
    let json = br#"[
      {"id":"a","alert":{"active_period":[],"effect":8,
        "url":{"translation":[{"text":"https://metrarail.com/x","language":"en"}]},
        "header_text":{"translation":[{"text":"Hola","language":"es"},{"text":"BNSF 1271 annulled ","language":"en"}]},
        "description_text":{"translation":[{"text":"Crew shortage.","language":"en"}]}}},
      {"id":"b","alert":{"effect":11,"header_text":{"translation":[{"text":"Elevator out"}]}}},
      {"id":"c","trip_update":{}}
    ]"#;
    let alerts = parse_alerts(json, now()).unwrap();
    assert_eq!(
      alerts,
      vec![MetraAlert {
        id: "a".into(),
        headline: "BNSF 1271 annulled".into(),
        description: "Crew shortage.".into(),
        url: Some("https://metrarail.com/x".into()),
        start: None,
      }]
    );
  }

  #[test]
  fn keeps_only_alerts_in_effect() {
    let json = br#"[
      {"id":"past","alert":{"active_period":[{"end":"2026-12-01T00:00:00Z"}],
        "header_text":{"translation":[{"text":"x"}]}}},
      {"id":"future","alert":{"active_period":[{"start":1900000000}],
        "header_text":{"translation":[{"text":"x"}]}}},
      {"id":"current","alert":{"active_period":[{"start":"2026-12-28T06:00:00Z","end":0}],
        "header_text":{"translation":[{"text":"x"}]}}}
    ]"#;
    let alerts = parse_alerts(json, now()).unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].id, "current");
    assert_eq!(alerts[0].start, Some(Utc.with_ymd_and_hms(2026, 12, 28, 6, 0, 0).unwrap()));
  }
}
