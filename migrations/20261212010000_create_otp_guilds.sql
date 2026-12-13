-- Optional per-guild settings for the daily on-time performance post. Guilds with alerts enabled
-- get the post in their alert channel by default; a row here overrides the channel or opts out.
CREATE TABLE otp_guilds (
  guild_id BIGINT PRIMARY KEY REFERENCES guilds(guild_id) ON DELETE CASCADE,
  channel_id BIGINT,
  enabled BOOLEAN NOT NULL DEFAULT TRUE
);
