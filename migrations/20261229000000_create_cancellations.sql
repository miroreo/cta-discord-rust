-- Trips the realtime feed marked as cancelled. `scheduled_at` is the trip's scheduled start, so
-- cancellations announced ahead of time are not counted before the trip was due.
CREATE TABLE cancellations (
  agency TEXT NOT NULL,
  route_id TEXT NOT NULL,
  trip_id TEXT NOT NULL,
  service_date DATE NOT NULL,
  scheduled_at TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (agency, trip_id, service_date)
);

CREATE INDEX cancellations_agency_date ON cancellations (agency, service_date);
