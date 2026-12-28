//! Posts yesterday's on-time performance to subscribed guilds once a day.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Timelike};
use chrono_tz::{America::Chicago, Tz};
use serenity::all::{ChannelId, CreateEmbed, CreateEmbedFooter, CreateMessage, Http};
use sqlx::{Executor, Postgres};
use tokio::time::{interval, MissedTickBehavior};

use super::report::full_report;
use super::Agency;
use crate::CTASharedData;

const DEFAULT_POST_HOUR: u32 = 6;
const KV_KEY: &str = "otp_last_posted";

/// Local hour (Chicago) after which the previous day's report is posted. Override with `OTP_POST_HOUR`.
fn post_hour() -> u32 {
  std::env::var("OTP_POST_HOUR")
    .ok()
    .and_then(|v| v.trim().parse::<u32>().ok())
    .filter(|h| *h < 24)
    .unwrap_or(DEFAULT_POST_HOUR)
}

/// The service date to report on, if a post is due: it's past the post hour and that day hasn't
/// been posted yet. If the bot was down all day, the missed day is skipped rather than backfilled.
pub fn due_date(now: DateTime<Tz>, post_hour: u32, last_posted: Option<&str>) -> Option<NaiveDate> {
  if now.hour() < post_hour {
    return None;
  }
  let target = now.date_naive().pred_opt()?;
  if last_posted == Some(target.to_string().as_str()) {
    return None;
  }
  Some(target)
}

async fn last_posted(db: impl Executor<'_, Database = Postgres>) -> Result<Option<String>, sqlx::Error> {
  Ok(
    sqlx::query_scalar::<_, Option<String>>("SELECT value FROM kv_store WHERE key = $1;")
      .bind(KV_KEY)
      .fetch_optional(db)
      .await?
      .flatten(),
  )
}

/// Atomically records `date` as posted. Only one caller can win, so overlapping tasks or a restart
/// can't post the same day twice (the same claim-first approach as alert posting).
async fn claim_day(db: impl Executor<'_, Database = Postgres>, date: NaiveDate) -> Result<bool, sqlx::Error> {
  let result = sqlx::query(
    "INSERT INTO kv_store(key, value) VALUES ($1, $2)
     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value
     WHERE kv_store.value IS DISTINCT FROM EXCLUDED.value;",
  )
  .bind(KV_KEY)
  .bind(date.to_string())
  .execute(db)
  .await?;
  Ok(result.rows_affected() == 1)
}

/// (guild_id, channel_id, agency) for every subscribed agency report.
async fn target_channels(
  db: impl Executor<'_, Database = Postgres>,
) -> Result<Vec<(i64, i64, String)>, sqlx::Error> {
  sqlx::query_as::<_, (i64, i64, String)>(
    "SELECT guild_id, channel_id, agency FROM otp_report_channels ORDER BY guild_id, channel_id;",
  )
  .fetch_all(db)
  .await
}

/// One embed per agency that has data for `date`.
async fn build_embeds(
  shared: &CTASharedData,
  date: NaiveDate,
) -> Result<Vec<(Agency, CreateEmbed)>, sqlx::Error> {
  let mut embeds = Vec::new();
  for agency in Agency::ALL {
    let Some(text) = full_report(&shared.db, agency, date, date).await? else {
      continue;
    };
    embeds.push((
      agency,
      CreateEmbed::new()
        .title(format!("{} on-time performance", agency.display_name()))
        .description(text)
        .footer(CreateEmbedFooter::new(format!(
          "{} · estimated from realtime data vs. the schedule",
          date.format("%A, %B %-d")
        ))),
    ));
  }
  Ok(embeds)
}

/// Groups subscriptions by channel and picks the embeds each channel asked for, so a channel
/// subscribed to several agencies gets a single message.
fn plan_posts(
  targets: &[(i64, i64, String)],
  embeds: &[(Agency, CreateEmbed)],
) -> Vec<(i64, i64, Vec<CreateEmbed>)> {
  let mut posts: Vec<(i64, i64, Vec<CreateEmbed>)> = Vec::new();
  for (guild, channel, agency) in targets {
    let Some(agency) = Agency::parse(agency) else { continue };
    let Some((_, embed)) = embeds.iter().find(|(a, _)| *a == agency) else {
      continue;
    };
    match posts.iter_mut().find(|(g, c, _)| g == guild && c == channel) {
      Some((_, _, list)) => list.push(embed.clone()),
      None => posts.push((*guild, *channel, vec![embed.clone()])),
    }
  }
  posts
}

async fn post_if_due(shared: &CTASharedData, http: &Http, hour: u32) -> Result<(), sqlx::Error> {
  let now = chrono::Utc::now().with_timezone(&Chicago);
  let last = last_posted(&shared.db).await?;
  let Some(date) = due_date(now, hour, last.as_deref()) else {
    return Ok(());
  };
  // Claim before sending: if this fails or loses the race, nothing is posted.
  if !claim_day(&shared.db, date).await? {
    return Ok(());
  }

  let embeds = build_embeds(shared, date).await?;
  if embeds.is_empty() {
    println!("OTP: no observations for {date}; nothing to post.");
    return Ok(());
  }
  let posts = plan_posts(&target_channels(&shared.db).await?, &embeds);
  let mut sent = 0;
  for (guild_id, channel_id, list) in &posts {
    let message = list.iter().cloned().fold(CreateMessage::new(), CreateMessage::add_embed);
    match ChannelId::from(*channel_id as u64).send_message(http, message).await {
      Ok(_) => sent += 1,
      Err(e) => println!("OTP: couldn't post daily report to guild {guild_id}: {e}"),
    }
  }
  println!("OTP: posted the {date} report to {sent}/{} channels.", posts.len());
  Ok(())
}

/// Checks once a minute whether the daily report is due.
pub async fn run(shared: Arc<CTASharedData>, http: Arc<Http>) {
  let hour = post_hour();
  println!("OTP: daily report will post after {hour:02}:00 Chicago time.");
  let mut ticker = interval(Duration::from_secs(60));
  ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
  loop {
    ticker.tick().await;
    if let Err(e) = post_if_due(&shared, &http, hour).await {
      println!("OTP: daily report check failed: {e}");
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use chrono::TimeZone;

  fn at(d: u32, h: u32, m: u32) -> DateTime<Tz> {
    Chicago.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap()
  }

  #[test]
  fn groups_agencies_by_channel_and_skips_agencies_without_data() {
    let embeds = vec![
      (Agency::CtaRail, CreateEmbed::new().title("rail")),
      (Agency::Metra, CreateEmbed::new().title("metra")),
    ];
    let targets = vec![
      (1, 10, "cta_rail".to_string()),
      (1, 10, "metra".to_string()),
      (1, 11, "cta_bus".to_string()), // no data -> no post
      (2, 20, "metra".to_string()),
    ];
    let posts = plan_posts(&targets, &embeds);
    assert_eq!(posts.len(), 2);
    assert_eq!((posts[0].0, posts[0].1, posts[0].2.len()), (1, 10, 2));
    assert_eq!((posts[1].0, posts[1].1, posts[1].2.len()), (2, 20, 1));
  }

  #[test]
  fn not_due_before_post_hour() {
    assert_eq!(due_date(at(12, 5, 59), 6, None), None);
  }

  #[test]
  fn due_after_post_hour_for_yesterday() {
    assert_eq!(
      due_date(at(12, 6, 0), 6, None),
      Some(NaiveDate::from_ymd_opt(2026, 12, 11).unwrap())
    );
  }

  #[test]
  fn not_due_twice_for_the_same_day() {
    assert_eq!(due_date(at(12, 9, 0), 6, Some("2026-12-11")), None);
    // The next day it is due again.
    assert_eq!(
      due_date(at(13, 6, 5), 6, Some("2026-12-11")),
      Some(NaiveDate::from_ymd_opt(2026, 12, 12).unwrap())
    );
  }

  #[test]
  fn skips_days_missed_while_down() {
    // Last posted the 8th; the bot comes back on the 12th and only reports the 11th.
    assert_eq!(
      due_date(at(12, 7, 0), 6, Some("2026-12-08")),
      Some(NaiveDate::from_ymd_opt(2026, 12, 11).unwrap())
    );
  }
}
