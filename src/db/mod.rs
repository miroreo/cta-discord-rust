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

pub async fn get_subscribed_guilds(
  db: impl Executor<'_, Database = Postgres>,
) -> Result<Vec<DBGuild>, sqlx::Error> {
  sqlx::query_as!(DBGuild, "SELECT * FROM guilds WHERE has_alerts = true;")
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

/// The channels subscribed to Metra alerts.
pub async fn get_metra_alert_channels(
  db: impl Executor<'_, Database = Postgres>,
) -> Result<Vec<i64>, sqlx::Error> {
  sqlx::query_scalar("SELECT channel_id FROM metra_alert_channels;")
    .fetch_all(db)
    .await
}

/// Like [`claim_alert`], for a Metra alert.
pub async fn claim_metra_alert(
  db: impl Executor<'_, Database = Postgres>,
  alert: &MetraAlert,
) -> Result<bool, sqlx::Error> {
  let result = sqlx::query(
    "INSERT INTO metra_alerts(alert_id, headline, description) VALUES ($1, $2, $3)
     ON CONFLICT (alert_id) DO NOTHING;",
  )
  .bind(&alert.id)
  .bind(&alert.headline)
  .bind(&alert.description)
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

pub async fn get_value(db: impl Executor<'_, Database = Postgres>, key: &str) {
  let res = sqlx::query_as!(DBKeyValue, "SELECT * FROM kv_store WHERE key = $1;", key)
    .fetch_one(db)
    .await;

  dbg!(res.unwrap());
}
