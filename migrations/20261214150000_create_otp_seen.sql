-- Every run/bus the collectors have seen recently, pinned or not. After a restart this is how a
-- vehicle that was already running (and deliberately never pinned) is told apart from a new one.
CREATE TABLE IF NOT EXISTS otp_seen (
  agency TEXT NOT NULL,
  run_key TEXT NOT NULL,
  last_seen TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (agency, run_key)
);
