# NITA Bot

The bot is being renamed from the CTA bot to **NITA Bot**. NITA is the Northern Illinois Transit
Authority, the oversight body for the CTA, Pace and Metra. The bot keeps its Discord application and
token, so no server has to re-invite it.

## Naming

- The product name is NITA Bot (set in the Discord Developer Portal, not in code).
- User-facing text keeps "CTA" where it is the specific agency: "CTA Rail", "CTA Bus", "CTA Alerts",
  "CTA alerts as they are published". Those say what the data is. Don't rename them to NITA.
- Internal names stay as they are for now: the crate and binary `cta-discord`, the nix module
  `services.cta-discord`, the systemd unit, the database `cta-discord` and the system user. The nix
  module ties database ownership to the user name, so renaming them risks the database for no
  visible gain. If they are renamed later, do it as its own change.

## Brand assets

- `assets/nita_bot_logo.svg`: the logo (Chicago-flag star in a red and blue ring).
- `assets/nita_bot_logo.png`: 1024x1024 render of it, because Discord does not accept SVG avatars.
  Upload this as the application icon and the bot avatar in the Developer Portal. The background is
  transparent.
- The SVG carries embedded C2PA content-credentials metadata. It is harmless to rendering.

## What changed for the new version

- Daily on-time reports and `/ontime` are images, not text walls
  ([on-time-performance.md](on-time-performance.md#report-image-srcmetricsimagers)).
- **Daily reports are opt-in.** Existing servers keep their service alerts exactly as before but get no
  daily report until they choose one in `/subscribe`
  ([subscriptions.md](subscriptions.md)).
- Pace is disabled for users for now (`Agency::ALL` in `src/metrics/mod.rs`).
- Bus routes are labeled and colored from CTA's GTFS (`route_names` table).

## Deploy checklist (flake)

The old deployment is months behind, so the database migrates through 11 new migrations on first start.
They run automatically at startup and have no down migrations.

1. **Back up the database** (`pg_dump`). Rolling back means restoring it and redeploying the old commit.
2. **Regenerate `Cargo.nix`** (`crate2nix generate`). It is stale: `prost` is missing, so `nix build`
   fails until it is regenerated.
3. **Environment.** New: `CTA_GTFS_KEY` (without it CTA collection stays off), `METRA_GTFS_TOKEN`.
   Optional: `OTP_POST_HOUR` (default 3, Chicago time). Existing and still required: `DISCORD_TOKEN`,
   `DATABASE_URL`, `CTA_BUS_API_KEY`, `CTA_RAIL_API_KEY`. Do not set `PACE_OTP_ENABLED`.
4. **Assets.** `ASSETS_DIR` must contain `ttf/Helvetica.ttf`, `Helvetica-Bold.ttf` and
   `Helvetica-Light.ttf`; the report images fail to render without them (the bot falls back to text).
5. **Cache directory** must be writable (`CacheDirectory` in the module). The CTA GTFS zip is about
   96 MB, and the bus schedule needs about 370 MB of RAM.
6. **Start and watch the logs** for the migrations, the GTFS load, "Registering global commands" and the
   collectors starting.
7. **Expect no reports at first.** Collection starts empty with no backfill. The first daily post
   appears the morning after the first full day, and only in channels that opted in. Check
   `observations` is growing for each agency.
8. **Developer Portal** (done by hand): rename the application and bot, upload the PNG, update the
   description. Slash commands are replaced on startup, so removed commands disappear on their own.

## Before merging this doc

`docs/nita-bot.md` already exists in the main checkout as an empty untracked file. Delete it there before
checking out the branch that contains this one, or git will refuse to overwrite it.
