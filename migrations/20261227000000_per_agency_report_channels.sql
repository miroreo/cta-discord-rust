-- Each agency's daily on-time report gets its own channel per guild. A row means "post this
-- agency's report to this channel"; no row means the guild doesn't get it. Service alerts stay on
-- guilds.alert_channel / guilds.has_alerts.
CREATE TABLE otp_report_channels (
  guild_id BIGINT NOT NULL REFERENCES guilds(guild_id) ON DELETE CASCADE,
  agency TEXT NOT NULL,
  channel_id BIGINT NOT NULL,
  PRIMARY KEY (guild_id, agency)
);

-- Carry over existing subscriptions: every agency, to the channel the report used before.
INSERT INTO otp_report_channels(guild_id, agency, channel_id)
SELECT g.guild_id, a.agency, COALESCE(o.channel_id, g.alert_channel)
FROM guilds g
LEFT JOIN otp_guilds o ON o.guild_id = g.guild_id
CROSS JOIN (VALUES ('cta_rail'), ('cta_bus'), ('metra'), ('pace')) AS a(agency)
WHERE COALESCE(o.enabled, g.has_alerts, false)
  AND COALESCE(o.channel_id, g.alert_channel) IS NOT NULL;

DROP TABLE otp_guilds;
