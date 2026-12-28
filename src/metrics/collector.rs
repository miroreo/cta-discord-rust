//! Loading CTA's static GTFS schedule for the on-time collectors.

use std::io::Cursor;
use std::time::Duration;

use chrono_tz::America::Chicago;

use super::schedule::RailSchedule;
use crate::cta::gtfs::CtaGTFS;

/// How old the on-disk copy may be before a fresh one is downloaded.
pub const SCHEDULE_REFRESH: Duration = Duration::from_secs(24 * 60 * 60);
pub const SCHEDULE_RETRY: Duration = Duration::from_secs(60 * 60);

/// Which part of CTA's GTFS feed to load: GTFS route type, optionally only some route ids.
#[derive(Clone)]
pub struct ScheduleScope {
  pub route_type: u8,
  pub only_routes: Option<std::collections::HashSet<String>>,
}

async fn parse_schedule(bytes: Vec<u8>, scope: ScheduleScope) -> Result<RailSchedule, String> {
  tokio::task::spawn_blocking(move || {
    RailSchedule::from_zip_with(Cursor::new(bytes), scope.route_type, scope.only_routes.as_ref())
  })
  .await
  .map_err(|e| e.to_string())?
  .map_err(|e| e.to_string())
}

/// Loads a CTA schedule, preferring the on-disk GTFS cache but only if it is recent and still
/// covers today. The bot never refreshes that cache on its own, so an old or expired one is
/// replaced with a fresh download (and written back so the next start is current too).
pub async fn load_cta_schedule(
  force_download: bool,
  scope: ScheduleScope,
) -> Result<RailSchedule, String> {
  let today = chrono::Utc::now().with_timezone(&Chicago).date_naive();
  let cache_path = std::env::var("CACHE_DIRECTORY")
    .ok()
    .map(|d| std::path::Path::new(&d).join("google_transit.zip"));

  // CTA republishes the schedule mid-pick (the realtime feed switches to the new trip ids at once),
  // so a cache older than a day is replaced even when it hasn't technically expired.
  let cache_is_recent = |p: &std::path::PathBuf| {
    std::fs::metadata(p)
      .and_then(|m| m.modified())
      .ok()
      .and_then(|t| t.elapsed().ok())
      .is_some_and(|age| age < SCHEDULE_REFRESH)
  };
  if let Some(path) = cache_path
    .as_ref()
    .filter(|p| !force_download && p.exists() && cache_is_recent(p))
  {
    let bytes = tokio::fs::read(path).await.map_err(|e| e.to_string())?;
    match parse_schedule(bytes, scope.clone()).await {
      Ok(s) if s.valid_through().is_some_and(|d| d >= today) => return Ok(s),
      Ok(_) => println!("OTP: cached GTFS has expired; downloading a fresh copy."),
      Err(e) => println!("OTP: cached GTFS unreadable ({e}); downloading a fresh copy."),
    }
  }

  let bytes = reqwest::get(CtaGTFS::feed_url())
    .await
    .map_err(|e| e.to_string())?
    .error_for_status()
    .map_err(|e| e.to_string())?
    .bytes()
    .await
    .map_err(|e| e.to_string())?
    .to_vec();
  let schedule = parse_schedule(bytes.clone(), scope).await?;
  if let Some(path) = cache_path {
    if let Err(e) = tokio::fs::write(&path, &bytes).await {
      println!("OTP: couldn't update GTFS cache: {e}");
    }
  }
  Ok(schedule)
}
