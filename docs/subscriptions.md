# Subscriptions: alerts and per-agency reports

A server chooses, for each feed, which channel it is posted in. There are five feeds:

| Feed | Key | What it posts |
| --- | --- | --- |
| Service alerts | `alerts` | CTA alerts as they are published |
| CTA Rail daily report | `cta_rail` | Yesterday's on-time performance |
| CTA Bus daily report | `cta_bus` | same |
| Metra daily report | `metra` | same |

Each feed has its own channel and can be turned off on its own. Several feeds may share a channel.

## `/subscribe`

Needs the Manage Server permission. It opens a private (ephemeral) panel:

1. **What to set up** menu: picks the feed being edited.
2. **Channel** menu: picks the channel for that feed. Choosing one turns the feed on, or moves it.
   The bot posts a short note in the channel first; if it can't, the channel is rejected and nothing is saved.
3. **Turn off** button: turns the selected feed off.

The summary at the top lists all five feeds with their channel, or "off". Every change saves
immediately and the panel is redrawn from the database, so no state is kept between interactions.
The selected feed is carried in the custom id of the channel menu and the button
(`subscribe:channel:<key>`, `subscribe:off:<key>`). A panel left open from before a bot update
uses old ids and does nothing; run `/subscribe` again.

Code: `src/commands/subscribe.rs`.

## `/subscribe-for` (bot owner)

An admin command, registered only in the `ADMIN_GUILDS` servers like `/broadcast`. It works only for the
owner of the Discord application (checked on every call). Options:

- `server` (required): the server ID. The bot must be in it.
- `feed`: one of the five feeds.
- `channel`: a channel ID in that server. Sets the feed there, with the same "can the bot post?" check
  and note as `/subscribe`. A channel from a different server is rejected.
- `off`: turns the feed off.

With neither `channel` nor `off` it only shows that server's subscriptions. Changes are logged.
The panel's own menus can't do this: a channel menu lists the channels of the server it is posted in,
so the owner would only ever see the admin server's channels. Code: `run_for` in `src/commands/subscribe.rs`.

## Storage

- **Alerts** use the existing `guilds` columns: `alert_channel` is the channel and `has_alerts` is on/off.
  Turning alerts off keeps the channel but sets `has_alerts = false`.
- **Reports** use `otp_report_channels (guild_id, agency, channel_id)`, primary key `(guild_id, agency)`.
  A row means "post this agency's report to this channel"; no row means off. Turning a report off deletes the row.
- A server that only subscribes to reports still gets a `guilds` row (required by the foreign key),
  with `has_alerts = false`, so it receives no alerts.

Migration `20261227000000_per_agency_report_channels.sql` creates the table, copies every existing
report subscription to all four agencies (to the channel the report used before:
`otp_guilds.channel_id`, else `guilds.alert_channel`), and drops `otp_guilds`.
Before this change, one shared channel and one on/off switch covered all agencies and alerts together.

Daily reports are **opt-in**. `20261227020000_report_channels_opt_in.sql` runs right after and empties
`otp_report_channels`, so servers upgrading from before the reports existed are not enrolled
automatically; they choose in `/subscribe`. Service alerts are unaffected.

## Daily report posting

`src/metrics/daily.rs` posts once a day after `OTP_POST_HOUR` (default 06:00 Chicago) for the previous service day.

1. It builds one report per agency that has data for the day: an image (see
   [on-time-performance.md](on-time-performance.md#report-image-srcmetricsimagers)), or a text embed if
   the image can't be drawn.
2. `plan_posts` groups subscriptions by `(guild, channel)` and picks, for each channel, only the reports
   of the agencies subscribed there. A channel subscribed to several agencies gets a single message with several images.
3. Agencies with no data that day are skipped. A channel whose agencies all have no data gets nothing.

The day is claimed in `kv_store` before sending, so a restart or overlapping tasks can't post it twice.

## Running the dev bot from a worktree

- The nix dev shell forces `CACHE_DIRECTORY=./.cache`, so a worktree needs a `.cache` directory.
  Symlink it to the main checkout's cache (`ln -s <main>/.cache .cache`, gitignored) instead of re-downloading the 96 MB schedule.
- The bot talks to the local Postgres in the main checkout: `DATABASE_URL=postgres://tessa@localhost/postgres?host=<main checkout>`.
- Migrations run at startup. Only one bot should run against a token: an old build still reading `otp_guilds`
  will fail its daily post once the migration has dropped the table, and both builds will answer every command.
- Known race: an interaction arriving before startup finishes panics in `db_of` (`no shared data`),
  because `CTAShared` is registered after the client connects. It only drops that interaction.

## Tests

`cargo test` (with `SQLX_OFFLINE=true`, inside `nix develop`): panel text for fresh and configured servers,
feed key round-tripping, error phrasing, and the channel grouping in `plan_posts`.
