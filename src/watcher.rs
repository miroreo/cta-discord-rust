use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveTime;
use serenity::all::{ChannelId, Context, CreateEmbed, CreateEmbedAuthor, CreateEmbedFooter, CreateMessage, Timestamp};
use sqlx::{Executor, Postgres};
use thiserror::Error;
use tokio::time::{interval, MissedTickBehavior};

use crate::{
  cta::{
    self,
    alerts::{Alert, AlertsOptions},
  },
  db::{self, DBAlert},
  metra::{self, alerts::MetraAlert},
  CTAShared, CTASharedData,
};

static ALERTS_ICON_URL: &str = "https://www.transitchicago.com/assets/1/16/DimRiderToolDesktop/quick-link-4.png?14576";

pub async fn watch(ctx: Context) {
  static INTERVAL_SECS: u64 = 10;
  println!("Alert watcher task spawned. Polling every {INTERVAL_SECS} seconds.");
  let mut ticker = interval(Duration::from_secs(INTERVAL_SECS));
  ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
  loop {
    ticker.tick().await;
    check(ctx.clone()).await;
  }
}

/// Clone the shared data handle so the TypeMap read lock isn't held across awaits.
async fn shared(ctx: &Context) -> Arc<CTASharedData> {
  ctx
    .data
    .read()
    .await
    .get::<CTAShared>()
    .expect("no shared data")
    .clone()
}

async fn check(ctx: Context) {
  let data = shared(&ctx).await;
  let alerts = cta::alerts::get_alerts(AlertsOptions {
    route_ids: ["red", "blue", "g", "org", "brn", "p", "pink", "y"]
      .iter()
      .map(std::string::ToString::to_string)
      .collect(),
    active_only: Some(true),
    accessibility: Some(false),
    planned: Some(true),
    by_start_date: None,
    recent_days: None,
  })
  .await;

  match alerts {
    Ok(api_alerts) => {
      if !api_alerts.is_empty() {
        // let db_alerts = db::get_alerts_with_ids(&data.db, &list.iter().map(|f| f.id).collect::<Vec<_>>()).await;
        // // println!("Found {} alerts!", list.len());
        // for f in &list {
        //   dbg!(f);
        // }

        match db::get_alerts_with_ids(&data.db, &api_alerts.iter().map(|f| f.id).collect::<Vec<_>>()).await {
          Ok(db_alerts) => {
            let untracked_alerts = new_alerts(&db_alerts, &api_alerts);
            let updated_alerts = alerts_should_update(&db_alerts, &api_alerts);            
            if !untracked_alerts.is_empty() {
              println!("{} untracked alerts found!", untracked_alerts.len());
            }
            // if !updated_alerts.is_empty() {
            //   println!("{} updated alerts found!", updated_alerts.len());
            // }
            for a in &untracked_alerts {
              if let Err(e) = trigger(&ctx, a.clone()).await {
                println!("Error publishing alert {}: {e}", a.id);
              }
            }

          }
          Err(e) => {
            println!("Error getting alerts in database: {e}");
          }
        }
        // This function is likely causing a lot of duplicate messages
        // match db::drop_alerts_not_with_ids(&data.db, &api_alerts.iter().map(|f| f.id).collect::<Vec<_>>()).await {
        //   Ok(rows) => {
        //     if rows.len() != 0 {
        //       println!("Dropped {} outdated alerts from the database", rows.len());
        //     }
        //   }
        //   Err(e) => {
        //     println!("Error dropping alerts: {e}");
        //   }
        // }
      }
    }
    Err(e) => {
      println!("Error: {e}");
    }
  }

  // dbg!(alerts.len());
}
fn new_alerts(db_alerts: &[DBAlert], current_alerts: &[Alert]) -> Vec<Alert> {
  current_alerts.iter().filter(|a| !db_alerts.iter().any(|dba| a.id == dba.alert_id)).cloned().collect()
}

fn alerts_should_update(db_alerts: &[DBAlert], current_alerts: &[Alert]) -> Vec<Alert> {
  // if it's got the same ID, different headline or short_description, update
  current_alerts.iter().filter(|a| {
    db_alerts.iter().any(|dba| {
      a.id == dba.alert_id &&
      (!a.headline.eq(&dba.headline) || !a.short_description.eq(&dba.short_description))
    })
  }).cloned().collect()
}
// async fn find_new(ctx: &Context, alerts: Vec<Alert>) -> Result<Vec<Alert>, sqlx::Error> {
//   let data = ctx.data.read().await;
//   let data = data.get::<CTAShared>().expect("no shared data");
//   let db_alerts =
//     db::get_alerts_with_ids(
//       &data.db,
//       &alerts
//         .iter()
//         .map(|a| a.id)
//         .collect::<Vec<_>>()).await?;
//   Ok(
//     alerts
//       .iter()
//       .filter(|a| !db_alerts.iter().any(|dba| a.id == dba.alert_id))
//       .cloned()
//       .collect(),
//   )
// }
// fn compare

#[derive(Error, Debug)]
pub enum PublishError {
  #[error("Failed to save alert to database.")]
  DBError(#[from] sqlx::Error),
  #[error("Failed to publish alert to Discord.")]
  DiscordError(#[from] serenity::Error),
  #[error("No Channel Set")]
  NoChannelError
}

async fn trigger(ctx: &Context, alert: Alert) -> Result<(), PublishError> {
  let data = shared(ctx).await;
  let alert_id = alert.id;

  // Claim the alert first: only the caller that inserts the row may post it.
  // This makes check-then-post atomic even if two watchers ever overlap.
  if !db::claim_alert(&data.db, &alert).await? {
    return Ok(());
  }
  let mut publish_count = 0;
  let start_time: i64 = match alert.event_start {
    cta::alerts::DateOrDateTime::DateTime(naive_date_time) => naive_date_time
      .and_local_timezone(chrono_tz::America::Chicago)
      .earliest()
      .unwrap()
      .timestamp(),
    cta::alerts::DateOrDateTime::Date(naive_date) => naive_date
      .and_time(NaiveTime::from_hms_opt(0, 0, 0).unwrap())
      .and_local_timezone(chrono_tz::America::Chicago)
      .earliest()
      .unwrap()
      .timestamp(),
  };

  // send alerts via discord
  for &(_guild, chan_id) in &db::get_alert_channels(&data.db, db::ALERT_AGENCY_CTA).await? {
    {
      if ChannelId::from(chan_id as u64)
        .send_message(&ctx.http, 
          CreateMessage::new().add_embed(CreateEmbed::new()
            .author(CreateEmbedAuthor::new("CTA Alerts").icon_url(ALERTS_ICON_URL))
            .title(&alert.headline)
            .description(&alert.short_description)
            .timestamp(Timestamp::from_unix_timestamp(start_time).unwrap()))).await.is_ok() {
        publish_count += 1;
      };
    }
  };
  db::set_alert_published_count(&data.db, alert_id, publish_count).await?;

  Ok(())
}

// ---- Metra ----

/// Polls Metra's alerts feed and posts new alerts to the guilds subscribed to Metra alerts.
/// Disabled (with a log line) if `METRA_GTFS_TOKEN` is not set.
pub async fn watch_metra(ctx: Context) {
  static INTERVAL_SECS: u64 = 60;
  let Ok(token) = std::env::var("METRA_GTFS_TOKEN") else {
    println!("Metra alerts: METRA_GTFS_TOKEN not set, Metra alerts disabled.");
    return;
  };
  let client = match metra::alerts::client() {
    Ok(c) => c,
    Err(e) => {
      println!("Metra alerts: couldn't build HTTP client: {e}");
      return;
    }
  };
  println!("Metra alert watcher task spawned. Polling every {INTERVAL_SECS} seconds.");
  let mut ticker = interval(Duration::from_secs(INTERVAL_SECS));
  ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
  loop {
    ticker.tick().await;
    check_metra(&ctx, &client, &token).await;
  }
}

async fn check_metra(ctx: &Context, client: &reqwest::Client, token: &str) {
  let data = shared(ctx).await;
  let api_alerts = match metra::alerts::get_alerts(client, token).await {
    Ok(a) => a,
    Err(e) => {
      println!("Metra alerts: fetch failed: {e}");
      return;
    }
  };
  if api_alerts.is_empty() {
    return;
  }
  let ids: Vec<String> = api_alerts.iter().map(|a| a.id.clone()).collect();
  let known = match db::known_metra_alert_ids(&data.db, &ids).await {
    Ok(k) => k,
    Err(e) => {
      println!("Metra alerts: error reading database: {e}");
      return;
    }
  };
  for a in api_alerts.iter().filter(|a| !known.contains(&a.id)) {
    if let Err(e) = trigger_metra(ctx, a).await {
      println!("Error publishing Metra alert {}: {e}", a.id);
    }
  }
}

pub fn metra_embed(alert: &MetraAlert) -> CreateEmbed {
  let mut embed = CreateEmbed::new()
    .author(CreateEmbedAuthor::new("Metra Alerts"))
    .title(&alert.headline)
    .description(&alert.description);
  if let Some(url) = &alert.url {
    embed = embed.url(url);
  }
  if !alert.routes.is_empty() {
    embed = embed.footer(CreateEmbedFooter::new(alert.routes.join(", ")));
  }
  if let Some(ts) = alert.start.and_then(|s| Timestamp::from_unix_timestamp(s.timestamp()).ok()) {
    embed = embed.timestamp(ts);
  }
  embed
}

async fn trigger_metra(ctx: &Context, alert: &MetraAlert) -> Result<(), PublishError> {
  let data = shared(ctx).await;
  if !db::claim_metra_alert(&data.db, alert).await? {
    return Ok(());
  }
  let mut publish_count = 0;
  for &(_guild, chan_id) in &db::get_alert_channels(&data.db, db::ALERT_AGENCY_METRA).await? {
    if ChannelId::from(chan_id as u64)
      .send_message(&ctx.http, CreateMessage::new().add_embed(metra_embed(alert)))
      .await
      .is_ok()
    {
      publish_count += 1;
    }
  }
  db::set_metra_alert_published_count(&data.db, &alert.id, publish_count).await?;
  Ok(())
}
