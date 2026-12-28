# Subscriptions: alerts and per-agency reports

A server chooses, for each feed, which channel it is posted in. There are five feeds (key is the id used in `/subscribe`'s custom ids):

| Feed | Key | What it posts |
| --- | --- | --- |
| CTA service alerts | `alerts` | CTA alerts as they are published |
| Metra service alerts | `metra_alerts` | Metra alerts as they are published |
| CTA Rail daily report | `cta_rail` | Yesterday's on-time performance |
| CTA Bus daily report | `cta_bus` | same |
| Metra daily report | `metra` | same |

Each feed has its own channel and can be turned off on its own. Several feeds may share a channel.

## `/subscribe`

Needs the Manage Server permission, or being the bot's owner (the owner of the Discord application),
who can run it in any server to set it up on that server's behalf. The permission is checked in code on
the command and on every menu/button press, not through Discord's command permissions: those would
hide the command from the owner in servers where they lack Manage Server, so everyone sees it and
others get a refusal. It opens a private (ephemeral) panel:

1. **What to set up** menu: picks the feed being edited.
2. **Channel** menu: picks the channel for that feed. Choosing one turns the feed on, or moves it.
   The bot posts a short note in the channel first; if it can't, the channel is rejected and nothing is saved.
3. **Turn off** button: turns the selected feed off.

The summary at the top lists every feed with their channel, or "off". Every change saves
immediately and the panel is redrawn from the database, so no state is kept between interactions.
The selected feed is carried in the custom id of the channel menu and the button
(`subscribe:channel:<key>`, `subscribe:off:<key>`). A panel left open from before a bot update
uses old ids and does nothing; run `/subscribe` again.

Code: `src/commands/subscribe.rs`.

## Storage

- **Alerts** use `alert_channels (guild_id, agency, channel_id)`, primary key `(guild_id, agency)`, with
  `agency` = `cta` or `metra`. A row means "post this agency's alerts to this channel"; no row means off.
  Turning alerts off deletes the row. The old `guilds.has_alerts` / `guilds.alert_channel` columns are no longer read.
- **Reports** use `otp_report_channels (guild_id, agency, channel_id)`, primary key `(guild_id, agency)`.
  A row means "post this agency's report to this channel"; no row means off. Turning a report off deletes the row.
- Any subscription creates a `guilds` row if needed (required by the foreign keys).

Migration `20261227000000_per_agency_report_channels.sql` creates the table, copies every existing
report subscription to all four agencies (to the channel the report used before:
`otp_guilds.channel_id`, else `guilds.alert_channel`), and drops `otp_guilds`.
Before this change, one shared channel and one on/off switch covered all agencies and alerts together.

Daily reports are **opt-in**. `20261227020000_report_channels_opt_in.sql` runs right after and empties
`otp_report_channels`, so servers upgrading from before the reports existed are not enrolled
automatically; they choose in `/subscribe`. Service alerts are unaffected.

Migration `20261227030000_split_alert_channels_by_agency.sql` creates `alert_channels`, copies every
server that had alerts on into a `cta` row, and creates `metra_alerts` (below).

## Alert posting

- **CTA**: `watcher::watch` polls CTA's alerts API every 10 s; new alerts are claimed in `current_alerts`
  (integer ids) and posted to every `cta` channel.
- **Metra**: `watcher::watch_metra` polls `gtfspublic.metrarr.com/gtfs/alerts` (Metra's JSON GTFS-realtime
  alerts, bearer `METRA_GTFS_TOKEN`, same as the collector) every 60 s. Metra ids are strings, so alerts are
  claimed in `metra_alerts` and posted to every `metra` channel. Without the token it logs and stays off.
  Parsing is in `src/metra/alerts.rs`. Only new ids are posted; edits to an already-seen alert are not reposted
  (same as CTA). The first run posts all currently active alerts.
- `/alerts agency:<CTA|Metra>` shows the current alerts of either agency on demand.
- `/broadcast` goes to every distinct subscribed channel, whichever agency.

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
