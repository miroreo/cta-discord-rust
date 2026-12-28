# Development notes

## Branches

New features go on a branch, not on `master`. Bug fixes may go on `master`.

| Branch | Contents |
|---|---|
| `master` | Duplicate-alert fix, `/arrivals` parser fix, and (committed before the branch rule) the first on-time-performance work: Train Tracker rail collector, Metra, Bus Tracker collector, persisted pins, `/subscribe`. Not pushed |
| `feature/otp-cta-gtfs-rt-and-pace` | Bus timepoint scoring (since replaced), experimental Pace, then the CTA GTFS-realtime collector and Chicago grid scoring |
| `feature/otp-headway-reliability` | Headway reliability, the stale-prediction guard, the route-list cap. Contains everything above |
| `worktree-per-agency-channels` | Stacked on the headway branch: separate alert and per-agency report channels in `/subscribe`, with a migration that replaces `otp_guilds` with `otp_report_channels`. Lives in its own worktree |

Nothing has been pushed. `Cargo.nix` has not been regenerated for the new dependencies (`csv`, `zip`,
`prost`, sqlx `chrono`).

## Running the dev bot

The bot is `ctabot-dev`. The repo's `.env` is the dev setup.

```sh
nix develop --command env SQLX_OFFLINE=true cargo run
```

Postgres runs from the repo's `.db` directory on a unix socket:

```sh
nix develop --command bash -c 'postgres -D .db -k "$PWD" -c listen_addresses=""'
# then DATABASE_URL="postgres://tessa@localhost/postgres?host=$PWD"
```

Tests: `nix develop --command env SQLX_OFFLINE=true cargo test`. New queries are runtime
`sqlx::query` / `query_as` so the offline `.sqlx/` metadata does not need regenerating.

To try Pace: `PACE_OTP_ENABLED=1 PACE_OTP_ROUTES=208,290`.

## Pitfalls hit

- **`.env` loading.** The `.env` `DATABASE_URL` line is malformed for dotenv (`host\=`), and sourcing
  the file in a shell stops at it. A launcher that reads `.env` line by line also skips a **last line
  with no trailing newline** unless the loop uses `read -r l || [ -n "$l" ]`. Both silently left
  keys unset. Leave a newline at the end of `.env`.
- **One dev bot per token and database.** Two bots on the same Discord token both receive every
  interaction, and bots started from different worktrees can kill or confuse each other. Branches that
  add migrations also change the shared dev database, which breaks a bot running another branch
  (the per-agency-channels migration dropped `otp_guilds` while this branch still used it). Use a
  separate database per worktree, or run one bot at a time.
- **Stale GTFS cache.** See [decisions-and-findings.md](decisions-and-findings.md). The loader now
  replaces a cache older than a day, but the bot's other GTFS code (`CtaGTFS`) still never refreshes
  the same file on its own.
- **Serenity `ready` fires on every reconnect.** Anything started there must be guarded.
- **reqwest here has no `json` feature**, so requests build and parse JSON by hand.
- **Errors can leak keys.** A reqwest error prints the URL. For requests with a key in the query string
  use `.without_url()` on the error (the CTA collector does).

## Open items

- Decide how the headway and per-agency-channels branches merge, and where the dev bot runs.
- Ask Pace about an official realtime feed.
- Rail early skew and Blue / Brown line headways are unexplained; bus headways need re-measuring after
  the stale-prediction fix.
- Old observation rows from earlier collection methods still skew reports for the days they cover.
- The daily post has not been exercised against a real channel with real data.
- Read CTA's Developer License Agreement; its rate limits for the realtime feed are unstated.
- `otp_pins` and `otp_seen` tables are unused and could be dropped.
- Regenerate `Cargo.nix`.
