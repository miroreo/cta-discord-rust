-- Service alerts are split by agency: each guild picks a channel per agency ('cta', 'metra'),
-- like otp_report_channels does for the daily reports. A row means "post this agency's alerts
-- to this channel"; no row means off.
CREATE TABLE alert_channels (
  guild_id BIGINT NOT NULL REFERENCES guilds(guild_id) ON DELETE CASCADE,
  agency TEXT NOT NULL,
  channel_id BIGINT NOT NULL,
  PRIMARY KEY (guild_id, agency)
);

-- Existing alert subscriptions were all CTA alerts. guilds.has_alerts / guilds.alert_channel are
-- no longer read (left in place so this migration is reversible by hand).
INSERT INTO alert_channels(guild_id, agency, channel_id)
SELECT guild_id, 'cta', alert_channel
FROM guilds
WHERE COALESCE(has_alerts, false) AND alert_channel IS NOT NULL;

-- Metra alert ids are strings, so they get their own table rather than sharing current_alerts
-- (CTA, integer ids). Rows are claimed before posting so an alert is never posted twice.
CREATE TABLE metra_alerts (
  alert_id TEXT PRIMARY KEY,
  headline TEXT NOT NULL,
  description TEXT NOT NULL,
  url TEXT,
  routes TEXT[] NOT NULL DEFAULT '{}',
  published_to INT NOT NULL DEFAULT 0,
  first_seen TIMESTAMPTZ NOT NULL DEFAULT now()
);
