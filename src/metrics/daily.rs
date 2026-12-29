//! Posts on-time performance to subscribed guilds: the previous service day's report at 3 AM,
//! and, for subscriptions that opted in, silent partial reports of the service day so far at 8 AM, noon and 6 PM.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Timelike};
use chrono_tz::{America::Chicago, Tz};
use serenity::all::{
  ChannelId, CreateAttachment, CreateEmbed, CreateEmbedFooter, CreateMessage, Http, MessageFlags,
};
use sqlx::{Executor, Postgres};
use tokio::time::{interval, MissedTickBehavior};

use super::report::{full_report, image_report};
use super::{service_date, Agency, SERVICE_DAY_END_HOUR};
use crate::CTASharedData;

const DEFAULT_POST_HOUR: u32 = SERVICE_DAY_END_HOUR;
/// Local hours (Chicago) at which partial reports are posted.
const PARTIAL_HOURS: [u32; 3] = [8, 12, 18];
const KV_DAILY: &str = "otp_last_posted";
const KV_PARTIAL: &str = "otp_last_partial";

/// Local hour (Chicago) after which the previous day's report is posted. Override with `OTP_POST_HOUR`.
fn post_hour() -> u32 {
  std::env::var("OTP_POST_HOUR")
    .ok()
    .and_then(|v| v.trim().parse::<u32>().ok())
    .filter(|h| *h < 24)
    .unwrap_or(DEFAULT_POST_HOUR)
}

/// The service date to report on, if a post is due: it's past the post hour and the service day
/// before this calendar day hasn't been posted yet. If the bot was down all day, the missed day is skipped rather than backfilled.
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

/// The key of the partial report to post now, if any. Each one is only due during its own hour, so
/// a slot missed while the bot was down is skipped.
fn due_partial(now: DateTime<Tz>, last_posted: Option<&str>) -> Option<String> {
  if !PARTIAL_HOURS.contains(&now.hour()) {
    return None;
  }
  let slot = format!("{}@{:02}", now.date_naive(), now.hour());
  (last_posted != Some(slot.as_str())).then_some(slot)
}

async fn last_posted(db: impl Executor<'_, Database = Postgres>, key: &str) -> Result<Option<String>, sqlx::Error> {
  Ok(
    sqlx::query_scalar::<_, Option<String>>("SELECT value FROM kv_store WHERE key = $1;")
      .bind(key)
      .fetch_optional(db)
      .await?
      .flatten(),
  )
}

/// Atomically records `value` as posted. Only one caller can win, so overlapping tasks or a restart
/// can't post the same report twice (the same claim-first approach as alert posting).
async fn claim(
  db: impl Executor<'_, Database = Postgres>,
  key: &str,
  value: &str,
) -> Result<bool, sqlx::Error> {
  let result = sqlx::query(
    "INSERT INTO kv_store(key, value) VALUES ($1, $2)
     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value
     WHERE kv_store.value IS DISTINCT FROM EXCLUDED.value;",
  )
  .bind(key)
  .bind(value)
  .execute(db)
  .await?;
  Ok(result.rows_affected() == 1)
}

/// (guild_id, channel_id, agency) for every subscribed agency report, or only those that opted
/// into partial reports.
async fn target_channels(
  db: impl Executor<'_, Database = Postgres>,
  partial_only: bool,
) -> Result<Vec<(i64, i64, String)>, sqlx::Error> {
  sqlx::query_as::<_, (i64, i64, String)>(
    "SELECT guild_id, channel_id, agency FROM otp_report_channels
     WHERE partial OR NOT $1 ORDER BY guild_id, channel_id;",
  )
  .bind(partial_only)
  .fetch_all(db)
  .await
}

/// What goes out for one agency: the report image, or the plain text embed if it couldn't be drawn.
#[derive(Clone)]
enum AgencyPost {
  Image { file: CreateAttachment, note: Option<String> },
  Text(CreateEmbed),
}

/// One post per agency that has data for `date`.
async fn build_posts(
  shared: &CTASharedData,
  date: NaiveDate,
  subtitle: &str,
) -> Result<Vec<(Agency, AgencyPost)>, sqlx::Error> {
  let mut posts = Vec::new();
  for agency in Agency::ALL {
    if let Some(image) = image_report(&shared.db, agency, date, date, subtitle).await? {
      let file = CreateAttachment::bytes(image.png, format!("{}.png", agency.as_str()))
        .description(image.summary);
      let note = image.headway_note.map(|n| format!("**{}** — {n}", agency.display_name()));
      posts.push((agency, AgencyPost::Image { file, note }));
      continue;
    }
    let Some(text) = full_report(&shared.db, agency, date, date).await? else {
      continue;
    };
    posts.push((
      agency,
      AgencyPost::Text(
        CreateEmbed::new()
          .title(format!("{} on-time performance", agency.display_name()))
          .description(text)
          .footer(CreateEmbedFooter::new(format!(
            "{subtitle} · estimated from realtime data vs. the schedule"
          ))),
      ),
    ));
  }
  Ok(posts)
}

/// The text that accompanies the report images (headway summaries), if any.
fn notes_text(list: &[AgencyPost]) -> Option<String> {
  let notes: Vec<&str> = list
    .iter()
    .filter_map(|p| match p {
      AgencyPost::Image { note: Some(n), .. } => Some(n.as_str()),
      _ => None,
    })
    .collect();
  (!notes.is_empty()).then(|| notes.join("\n"))
}

fn build_message(list: &[AgencyPost]) -> CreateMessage {
  let mut message = CreateMessage::new();
  for post in list {
    message = match post {
      AgencyPost::Image { file, .. } => message.add_file(file.clone()),
      AgencyPost::Text(embed) => message.add_embed(embed.clone()),
    };
  }
  match notes_text(list) {
    Some(notes) => message.content(notes),
    None => message,
  }
}

/// Groups subscriptions by channel and picks the posts each channel asked for, so a channel
/// subscribed to several agencies gets a single message.
fn plan_posts(
  targets: &[(i64, i64, String)],
  reports: &[(Agency, AgencyPost)],
) -> Vec<(i64, i64, Vec<AgencyPost>)> {
  let mut posts: Vec<(i64, i64, Vec<AgencyPost>)> = Vec::new();
  for (guild, channel, agency) in targets {
    let Some(agency) = Agency::parse(agency) else { continue };
    let Some((_, post)) = reports.iter().find(|(a, _)| *a == agency) else {
      continue;
    };
    match posts.iter_mut().find(|(g, c, _)| g == guild && c == channel) {
      Some((_, _, list)) => list.push(post.clone()),
      None => posts.push((*guild, *channel, vec![post.clone()])),
    }
  }
  posts
}

/// Builds the reports for `date` and sends each subscribed channel its share. Silent posts don't
/// notify anyone.
async fn post_reports(
  shared: &CTASharedData,
  http: &Http,
  date: NaiveDate,
  subtitle: &str,
  partial: bool,
) -> Result<(), sqlx::Error> {
  let targets = target_channels(&shared.db, partial).await?;
  if targets.is_empty() {
    return Ok(());
  }
  let reports = build_posts(shared, date, subtitle).await?;
  let posts = plan_posts(&targets, &reports);
  let mut sent = 0;
  for (guild_id, channel_id, list) in &posts {
    let mut message = build_message(list);
    if partial {
      message = message.flags(MessageFlags::SUPPRESS_NOTIFICATIONS);
    }
    match ChannelId::from(*channel_id as u64).send_message(http, message).await {
      Ok(_) => sent += 1,
      Err(e) => println!("OTP: couldn't post report to guild {guild_id}: {e}"),
    }
  }
  println!("OTP: posted the {subtitle} report to {sent}/{} channels.", posts.len());
  Ok(())
}

async fn post_daily_if_due(shared: &CTASharedData, http: &Http, hour: u32) -> Result<(), sqlx::Error> {
  let now = chrono::Utc::now().with_timezone(&Chicago);
  let last = last_posted(&shared.db, KV_DAILY).await?;
  let Some(date) = due_date(now, hour, last.as_deref()) else {
    return Ok(());
  };
  // Claim before sending: if this fails or loses the race, nothing is posted.
  if !claim(&shared.db, KV_DAILY, &date.to_string()).await? {
    return Ok(());
  }
  let subtitle = date.format("%A, %B %-d").to_string();
  post_reports(shared, http, date, &subtitle, false).await
}

async fn post_partial_if_due(shared: &CTASharedData, http: &Http) -> Result<(), sqlx::Error> {
  let now = chrono::Utc::now().with_timezone(&Chicago);
  let last = last_posted(&shared.db, KV_PARTIAL).await?;
  let Some(slot) = due_partial(now, last.as_deref()) else {
    return Ok(());
  };
  if !claim(&shared.db, KV_PARTIAL, &slot).await? {
    return Ok(());
  }
  let subtitle = now.format("%A, %B %-d · so far, as of %-I:%M %p").to_string();
  post_reports(shared, http, service_date(now), &subtitle, true).await
}

/// Checks once a minute whether a report is due.
pub async fn run(shared: Arc<CTASharedData>, http: Arc<Http>) {
  let hour = post_hour();
  println!("OTP: daily report will post after {hour:02}:00 Chicago time.");
  let mut ticker = interval(Duration::from_secs(60));
  ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
  loop {
    ticker.tick().await;
    if let Err(e) = post_daily_if_due(&shared, &http, hour).await {
      println!("OTP: daily report check failed: {e}");
    }
    if let Err(e) = post_partial_if_due(&shared, &http).await {
      println!("OTP: partial report check failed: {e}");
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
      (Agency::CtaRail, AgencyPost::Text(CreateEmbed::new().title("rail"))),
      (Agency::Metra, AgencyPost::Text(CreateEmbed::new().title("metra"))),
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
  fn notes_are_collected_from_image_posts_only() {
    let image = |note: Option<&str>| AgencyPost::Image {
      file: CreateAttachment::bytes(vec![1], "a.png"),
      note: note.map(str::to_string),
    };
    assert_eq!(notes_text(&[image(None), AgencyPost::Text(CreateEmbed::new())]), None);
    assert_eq!(
      notes_text(&[image(Some("one")), image(None), image(Some("two"))]).as_deref(),
      Some("one\ntwo")
    );
  }

  #[test]
  fn partials_are_due_once_in_each_of_their_hours() {
    assert_eq!(due_partial(at(12, 7, 59), None), None);
    assert_eq!(due_partial(at(12, 8, 0), None).as_deref(), Some("2026-12-12@08"));
    assert_eq!(due_partial(at(12, 8, 1), Some("2026-12-12@08")), None);
    assert_eq!(due_partial(at(12, 12, 0), Some("2026-12-12@08")).as_deref(), Some("2026-12-12@12"));
    assert_eq!(due_partial(at(12, 18, 30), None).as_deref(), Some("2026-12-12@18"));
    // Missed slots aren't made up later.
    assert_eq!(due_partial(at(12, 13, 0), None), None);
  }

  #[test]
  fn daily_is_due_once_the_service_day_is_over() {
    assert_eq!(due_date(at(12, 2, 59), DEFAULT_POST_HOUR, None), None);
    assert_eq!(
      due_date(at(12, 3, 0), DEFAULT_POST_HOUR, None),
      NaiveDate::from_ymd_opt(2026, 12, 11)
    );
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
