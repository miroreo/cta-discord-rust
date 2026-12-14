//! Persistent storage for pins (a live run/bus -> the scheduled trip it was matched to), so a
//! restart doesn't lose them. Pinning happens at a vehicle's first sighting and can't be redone.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{Pool, Postgres, Row};

use super::Agency;

#[derive(Debug, Clone)]
pub struct StoredPin {
  pub run_key: String,
  pub trip_id: String,
  pub service_date: NaiveDate,
  pub route_id: String,
  pub pinned_stop: String,
  pub last_seen: DateTime<Utc>,
}

/// Pins whose vehicle was seen within `max_age_secs`. Older rows are deleted: that vehicle is gone.
pub async fn load(
  db: &Pool<Postgres>,
  agency: Agency,
  max_age_secs: i64,
) -> Result<Vec<StoredPin>, sqlx::Error> {
  prune(db, agency, max_age_secs).await?;
  let rows = sqlx::query(
    "SELECT run_key, trip_id, service_date, route_id, pinned_stop, last_seen
     FROM otp_pins WHERE agency = $1;",
  )
  .bind(agency.as_str())
  .fetch_all(db)
  .await?;
  rows
    .into_iter()
    .map(|r| {
      Ok(StoredPin {
        run_key: r.try_get("run_key")?,
        trip_id: r.try_get("trip_id")?,
        service_date: r.try_get("service_date")?,
        route_id: r.try_get("route_id")?,
        pinned_stop: r.try_get("pinned_stop")?,
        last_seen: r.try_get("last_seen")?,
      })
    })
    .collect()
}

pub async fn save(db: &Pool<Postgres>, agency: Agency, pin: &StoredPin) -> Result<(), sqlx::Error> {
  sqlx::query(
    "INSERT INTO otp_pins(agency, run_key, trip_id, service_date, route_id, pinned_stop, last_seen)
     VALUES ($1, $2, $3, $4, $5, $6, $7)
     ON CONFLICT (agency, run_key) DO UPDATE SET
       trip_id = EXCLUDED.trip_id, service_date = EXCLUDED.service_date,
       route_id = EXCLUDED.route_id, pinned_stop = EXCLUDED.pinned_stop,
       last_seen = EXCLUDED.last_seen;",
  )
  .bind(agency.as_str())
  .bind(&pin.run_key)
  .bind(&pin.trip_id)
  .bind(pin.service_date)
  .bind(&pin.route_id)
  .bind(&pin.pinned_stop)
  .bind(pin.last_seen)
  .execute(db)
  .await?;
  Ok(())
}

/// Marks these vehicles as still running.
pub async fn touch(
  db: &Pool<Postgres>,
  agency: Agency,
  run_keys: &[String],
  now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
  if run_keys.is_empty() {
    return Ok(());
  }
  sqlx::query("UPDATE otp_pins SET last_seen = $3 WHERE agency = $1 AND run_key = ANY($2);")
    .bind(agency.as_str())
    .bind(run_keys)
    .bind(now)
    .execute(db)
    .await?;
  Ok(())
}

pub async fn delete(db: &Pool<Postgres>, agency: Agency, run_key: &str) -> Result<(), sqlx::Error> {
  sqlx::query("DELETE FROM otp_pins WHERE agency = $1 AND run_key = $2;")
    .bind(agency.as_str())
    .bind(run_key)
    .execute(db)
    .await?;
  Ok(())
}

/// Deletes pins for vehicles not seen for `max_age_secs`.
pub async fn prune(
  db: &Pool<Postgres>,
  agency: Agency,
  max_age_secs: i64,
) -> Result<(), sqlx::Error> {
  sqlx::query(
    "DELETE FROM otp_pins WHERE agency = $1 AND last_seen < now() - make_interval(secs => $2);",
  )
  .bind(agency.as_str())
  .bind(max_age_secs as f64)
  .execute(db)
  .await?;
  Ok(())
}

/// Vehicles seen within `max_age_secs`, pinned or not. Older rows are deleted.
pub async fn load_seen(
  db: &Pool<Postgres>,
  agency: Agency,
  max_age_secs: i64,
) -> Result<Vec<(String, DateTime<Utc>)>, sqlx::Error> {
  prune_seen(db, agency, max_age_secs).await?;
  sqlx::query_as::<_, (String, DateTime<Utc>)>(
    "SELECT run_key, last_seen FROM otp_seen WHERE agency = $1;",
  )
  .bind(agency.as_str())
  .fetch_all(db)
  .await
}

/// Records that these vehicles are in the feed right now.
pub async fn mark_seen(
  db: &Pool<Postgres>,
  agency: Agency,
  run_keys: &[String],
  now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
  if run_keys.is_empty() {
    return Ok(());
  }
  sqlx::query(
    "INSERT INTO otp_seen(agency, run_key, last_seen)
     SELECT $1, k, $3 FROM unnest($2::text[]) AS k
     ON CONFLICT (agency, run_key) DO UPDATE SET last_seen = EXCLUDED.last_seen;",
  )
  .bind(agency.as_str())
  .bind(run_keys)
  .bind(now)
  .execute(db)
  .await?;
  Ok(())
}

pub async fn forget_seen(
  db: &Pool<Postgres>,
  agency: Agency,
  run_key: &str,
) -> Result<(), sqlx::Error> {
  sqlx::query("DELETE FROM otp_seen WHERE agency = $1 AND run_key = $2;")
    .bind(agency.as_str())
    .bind(run_key)
    .execute(db)
    .await?;
  Ok(())
}

pub async fn prune_seen(
  db: &Pool<Postgres>,
  agency: Agency,
  max_age_secs: i64,
) -> Result<(), sqlx::Error> {
  sqlx::query(
    "DELETE FROM otp_seen WHERE agency = $1 AND last_seen < now() - make_interval(secs => $2);",
  )
  .bind(agency.as_str())
  .bind(max_age_secs as f64)
  .execute(db)
  .await?;
  Ok(())
}

/// True when the newest of these times is recent: the collector was running a moment ago, so a
/// vehicle missing from the seen list is genuinely new rather than one already running at startup.
pub fn recently_active(seen: &[DateTime<Utc>], now: DateTime<Utc>, within_secs: i64) -> bool {
  seen
    .iter()
    .max()
    .is_some_and(|t| (now - *t).num_seconds() <= within_secs)
}

#[cfg(test)]
mod tests {
  use super::*;
  use chrono::TimeZone;

  #[test]
  fn recently_active_needs_a_fresh_sighting() {
    let now = Utc.with_ymd_and_hms(2026, 12, 14, 19, 0, 0).unwrap();
    let ago = |s| now - chrono::Duration::seconds(s);
    assert!(recently_active(&[ago(30), ago(500)], now, 120));
    assert!(!recently_active(&[ago(500)], now, 120));
    assert!(!recently_active(&[], now, 120));
  }
}
