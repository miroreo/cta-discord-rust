-- One row per (trip, stop, service day): the first observed arrival compared to the GTFS schedule.
CREATE TABLE observations (
  id BIGSERIAL PRIMARY KEY,
  agency TEXT NOT NULL,
  route_id TEXT NOT NULL,
  trip_id TEXT NOT NULL,
  stop_id TEXT NOT NULL,
  service_date DATE NOT NULL,
  scheduled_at TIMESTAMPTZ NOT NULL,
  actual_at TIMESTAMPTZ NOT NULL,
  delay_secs INT NOT NULL,
  UNIQUE (agency, trip_id, stop_id, service_date)
);

CREATE INDEX observations_agency_route_date
  ON observations (agency, route_id, service_date);
