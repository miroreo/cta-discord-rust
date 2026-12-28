use serde::{Deserialize, Serialize};
use sqlx::postgres::PgRow;
use sqlx::types::Json;
use sqlx::{Executor, Postgres};

use crate::cta::alerts::{Alert, Service};
use crate::metra::alerts::MetraAlert;

#[derive(Debug, Deserialize, Serialize)]
pub struct DBAlert {
  pub alert_id: i32,
  pub headline: String,
  pub short_description: String,
  pub full_description: String,
  pub severity_score: i32,
  pub severity_color: String,
  pub impact: String,
  pub tbd: bool,
  pub major_alert: bool,
  pub alert_url: String,
  pub impacted_services: Vec<sqlx::types::Json<Service>>,
  pub published_to: i32,
}

#[derive(sqlx::FromRow, Debug)]
pub struct DBGuild {
  pub guild_id: i64,
  pub guild_name: Option<String>,
  pub has_alerts: Option<bool>,
  pub alert_channel: Option<i64>,
  pub accessibility_alerts: Option<bool>,
  pub planned_alerts: Option<bool>,
  pub route_ids: Option<Vec<String>>,
  pub ephemeral_arrivals: Option<bool>,
}
#[derive(sqlx::FromRow, Debug)]
pub struct DBKeyValue {
  key: String,
  value: Option<String>,
}

pub async fn get_guilds(
  db: impl Executor<'_, Database = Postgres>,
) -> Result<Vec<DBGuild>, sqlx::Error> {
  sqlx::query_as!(DBGuild, "SELECT * FROM guilds;")
    .fetch_all(db)
    .await
}

/// Alert agencies a guild can subscribe to, as stored in `alert_channels.agency`.
pub const ALERT_AGENCY_CTA: &str = "cta";
pub const ALERT_AGENCY_METRA: &str = "metra";

/// `(guild_id, channel_id)` for every guild subscribed to `agency`'s service alerts.
pub async fn get_alert_channels(
  db: impl Executor<'_, Database = Postgres>,
  agency: &str,
) -> Result<Vec<(i64, i64)>, sqlx::Error> {
  sqlx::query_as::<_, (i64, i64)>("SELECT guild_id, channel_id FROM alert_channels WHERE agency = $1;")
    .bind(agency)
    .fetch_all(db)
    .await
}

/// `(agency, channel_id)` for each alert feed `guild` has turned on.
pub async fn get_alert_channels_for_guild(
  db: impl Executor<'_, Database = Postgres>,
  guild: i64,
) -> Result<Vec<(String, i64)>, sqlx::Error> {
  sqlx::query_as::<_, (String, i64)>("SELECT agency, channel_id FROM alert_channels WHERE guild_id = $1;")
    .bind(guild)
    .fetch_all(db)
    .await
}

/// Every distinct (guild, channel) subscribed to any agency's alerts (used by `/broadcast`).
pub async fn get_all_alert_channels(
  db: impl Executor<'_, Database = Postgres>,
) -> Result<Vec<(i64, i64)>, sqlx::Error> {
  sqlx::query_as::<_, (i64, i64)>("SELECT DISTINCT guild_id, channel_id FROM alert_channels;")
    .fetch_all(db)
    .await
}

/// Atomically claims a Metra alert by inserting it; `true` only for the caller that inserted it.
pub async fn claim_metra_alert(
  db: impl Executor<'_, Database = Postgres>,
  alert: &MetraAlert,
) -> Result<bool, sqlx::Error> {
  let result = sqlx::query(
    "INSERT INTO metra_alerts(alert_id, headline, description, url, routes)
     VALUES ($1, $2, $3, $4, $5) ON CONFLICT (alert_id) DO NOTHING;",
  )
  .bind(&alert.id)
  .bind(&alert.headline)
  .bind(&alert.description)
  .bind(&alert.url)
  .bind(&alert.routes)
  .execute(db)
  .await?;
  Ok(result.rows_affected() == 1)
}

pub async fn set_metra_alert_published_count(
  db: impl Executor<'_, Database = Postgres>,
  alert_id: &str,
  publish_count: i32,
) -> Result<(), sqlx::Error> {
  sqlx::query("UPDATE metra_alerts SET published_to = $2 WHERE alert_id = $1;")
    .bind(alert_id)
    .bind(publish_count)
    .execute(db)
    .await?;
  Ok(())
}

/// Ids among `ids` that are already stored.
pub async fn known_metra_alert_ids(
  db: impl Executor<'_, Database = Postgres>,
  ids: &[String],
) -> Result<Vec<String>, sqlx::Error> {
  sqlx::query_scalar::<_, String>("SELECT alert_id FROM metra_alerts WHERE alert_id = ANY($1);")
    .bind(ids)
    .fetch_all(db)
    .await
}

pub async fn get_alerts_with_ids(
  db: impl Executor<'_, Database = Postgres>,
  ids: &[i32],
) -> Result<Vec<DBAlert>, sqlx::Error> {
  sqlx::query_as!(
        DBAlert,
        "SELECT 
            impacted_services AS \"impacted_services: Vec<Json<Service>>\",
            headline, short_description, full_description, severity_score, severity_color, impact, tbd, major_alert, alert_url, alert_id, published_to
            FROM current_alerts 
            WHERE alert_id = ANY($1);",
        &ids
    )
    .fetch_all(db)
    .await
}
pub async fn drop_alerts_not_with_ids(
  db: impl Executor<'_, Database = Postgres>,
  ids: &[i32],
) -> Result<Vec<PgRow>, sqlx::Error> {
  sqlx::query_as!(
        DBAlert,
        "DELETE FROM current_alerts
            WHERE NOT alert_id = ANY($1);",
        &ids
    )
    .fetch_all(db)
    .await
}
/// Atomically claims an alert by inserting it. Returns `true` only for the caller
/// that inserted the row, which is then responsible for posting it.
pub async fn claim_alert(
  db: impl Executor<'_, Database = Postgres>,
  alert: &Alert,
) -> Result<bool, sqlx::Error> {
  let impacted_services_value = alert
    .impacted_services
    .impacted_services
    .iter()
    .map(|s| serde_json::to_value(s).unwrap())
    .collect::<Vec<_>>();
  let result = sqlx::query(
    "INSERT INTO
      current_alerts(alert_id, headline, short_description, full_description, severity_score, severity_color, impact, tbd, major_alert, alert_url, impacted_services, published_to)
      VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 0)
      ON CONFLICT (alert_id) DO NOTHING;",
  )
  .bind(alert.id)
  .bind(&alert.headline)
  .bind(&alert.short_description)
  .bind(&alert.full_description.inner)
  .bind(alert.severity_score)
  .bind(&alert.severity_color)
  .bind(&alert.impact)
  .bind(alert.tbd)
  .bind(alert.major_alert)
  .bind(&alert.alert_url.inner)
  .bind(&impacted_services_value)
  .execute(db)
  .await?;
  Ok(result.rows_affected() == 1)
}

pub async fn set_alert_published_count(
  db: impl Executor<'_, Database = Postgres>,
  alert_id: i32,
  publish_count: i32,
) -> Result<(), sqlx::Error> {
  sqlx::query("UPDATE current_alerts SET published_to = $2 WHERE alert_id = $1;")
    .bind(alert_id)
    .bind(publish_count)
    .execute(db)
    .await?;
  Ok(())
}

pub async fn get_value(db: impl Executor<'_, Database = Postgres>, key: &str) {
  let res = sqlx::query_as!(DBKeyValue, "SELECT * FROM kv_store WHERE key = $1;", key)
    .fetch_one(db)
    .await;

  dbg!(res.unwrap());
}
