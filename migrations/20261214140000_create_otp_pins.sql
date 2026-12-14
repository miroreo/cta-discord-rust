-- Which scheduled trip each live run/bus was pinned to. Kept in the database so a restart doesn't
-- throw away the pins (pinning needs a vehicle's first sighting, which can't be redone later).
CREATE TABLE IF NOT EXISTS otp_pins (
  agency TEXT NOT NULL,
  run_key TEXT NOT NULL,
  trip_id TEXT NOT NULL,
  service_date DATE NOT NULL,
  route_id TEXT NOT NULL,
  pinned_stop TEXT NOT NULL,
  last_seen TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (agency, run_key)
);
