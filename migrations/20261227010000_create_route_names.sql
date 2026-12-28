-- Route names and colors from the GTFS feed ("22" -> "Clark"), so reports can label and color bus
-- routes. Colors are 6-digit hex without the "#"; CTA colors bus routes by type of service.
CREATE TABLE IF NOT EXISTS route_names (
  agency TEXT NOT NULL,
  route_id TEXT NOT NULL,
  name TEXT NOT NULL,
  color TEXT,
  text_color TEXT,
  PRIMARY KEY (agency, route_id)
);
