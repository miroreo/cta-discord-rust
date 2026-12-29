-- Metra service alerts are opt-in and have their own channel per guild, separate from CTA's
-- (guilds.alert_channel). A row means "post Metra alerts to this channel".
CREATE TABLE metra_alert_channels (
  guild_id BIGINT PRIMARY KEY REFERENCES guilds(guild_id) ON DELETE CASCADE,
  channel_id BIGINT NOT NULL
);
-- Metra alerts already handled, so each is posted once. Its ids are strings, unlike CTA's.
CREATE TABLE metra_alerts (
  alert_id TEXT PRIMARY KEY,
  headline TEXT NOT NULL,
  description TEXT NOT NULL,
  published_to INT NOT NULL DEFAULT 0
);
