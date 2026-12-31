# On-time performance (OTP) metrics

The bot records how CTA bus, CTA rail, Metra and (experimentally) Pace service runs against the
schedule, and reports it two ways: the `/ontime` slash command and a daily post per subscribed
server.

Everything here is **estimated** from realtime feeds, not measured by the agencies. The numbers are
only as good as the predictions behind them (see [Limits](#limits-and-known-issues)).

## What is measured

**Schedule adherence.** For each stop a vehicle serves, `delay = actual arrival - scheduled arrival`
(positive is late). A stop counts as *on time* when the delay is within:

| Agency | Early limit | Late limit |
|---|---|---|
| CTA bus and rail, Pace | 1:00 early | 5:00 late |
| Metra | 1:00 early | 5:59 late (Metra's own standard) |

**Headway reliability** (CTA only in practice). For two consecutive scheduled trips at a stop, the
*observed gap* between their arrivals is compared with the *scheduled gap* between the same two
trips. Rail is run by headway, not by timetable slot, so this is the fairer measure there. A pair
only counts when the scheduled gap is 1 to 15 minutes (frequent service), so Metra has none.

- **On target:** observed gap no more than 3 minutes longer than scheduled.
- **Bunched:** observed gap under half the scheduled gap.
- **Average:** mean of (observed gap - scheduled gap).

Both appear in `/ontime` and the daily post. Headway lives in `src/metrics/headway.rs`.

**Late trips that never ran** (`src/metrics/not_run.rs`): `not run / (late + not run)`, counted in
whole trips. *Not run* is a trip the realtime feed marked cancelled, due by now, with no observed
arrival. *Late* is a trip that was late at the last stop observed. A trip cancelled partway counts
as run. The feeds give no reason for a cancellation. Late trips are only counted from the first
date with a saved cancellation for that agency, and no figure is shown before there is one. The
on-time percentage itself still covers only arrivals that happened.

In the report image, each row stands for all of the route's trips. The colored bar is the on-time
percentage of those that ran, a faded stretch is the rest of those that ran, and the empty end is the
share that never ran (`not run / (ran + not run)`), also written beside the average delay. A route with no arrivals at all has no row.

## Where the data comes from

| Agency | Realtime source | Schedule | Scored at |
|---|---|---|---|
| CTA bus and rail | CTA GTFS-realtime `TripUpdates.pb` (protobuf), polled every 60 s | CTA static GTFS | Rail: every stop. Bus: arterial cross-street stops, never terminals |
| Metra | Metra GTFS-realtime trip updates (JSON), polled every 30 s | Metra static GTFS | Every stop |
| Pace (experimental) | Pace's public Bus Tracker site (unofficial), polled every 5 min | Pace's own scheduled/predicted pairs | A few sampled stops on named routes |

### CTA (`src/metrics/cta_rt.rs`)

One request per poll returns every active bus and rail trip with a predicted arrival at each
upcoming stop. The feed's `trip_id` values are the static schedule's own, so a trip's scheduled
time at a stop is a direct lookup: **no matching or "pinning" is involved.** Checked against the
current schedule, rail trip ids matched 100% and bus 97%. Stop ids matched 99.9%.

Skipped when scoring arrivals: cancelled trips (saved to `cancellations`), trips with no vehicle assigned (their predictions are just the schedule),
trips with no service date, and skipped stops.

Needs `CTA_GTFS_KEY`. Without it the collector logs that it is off and does nothing.

The schedule loader (`src/metrics/collector.rs`, `schedule.rs`) uses the on-disk GTFS cache only if
it is under 24 hours old and not expired; otherwise it downloads a fresh copy. CTA republishes
the schedule mid-pick and the realtime feed switches to the new trip ids at once, so an old cache
makes trip ids stop matching. The schedule is reloaded daily while the bot runs.

### Metra (`src/metrics/metra.rs`)

Trip ids in Metra's realtime feed match its static schedule exactly, so no matching is needed.
Needs `METRA_GTFS_TOKEN`, sent as a bearer token to `gtfspublic.metrarr.com`. Without it the
collector is off. The static schedule is public (`schedules.metrarail.com/gtfs/schedule.zip`).

### Pace (`src/metrics/pace.rs`) - experimental, off by default

**Currently disabled for users:** Pace is not in `Agency::ALL`, so it is not offered in `/ontime`,
`/subscribe` or the daily post. The collector below still exists and only runs with
`PACE_OTP_ENABLED=1`. To bring Pace back, add `Agency::Pace` to `Agency::ALL`.

Pace has **no official realtime feed**. Its public Bus Tracker (an IBS "OnRoute WebWatch" site)
shows, per stop, the next buses' scheduled and predicted times together, so no GTFS matching is
needed. This uses that site's own page endpoints, which is unofficial, so it is deliberately gentle:
opt-in, only the routes you name, three sampled stops per direction, one request at a time with a
2 s gap, an identifying User-Agent, and a 30-minute pause after 8 failures in a row. Times have
minute resolution.

## How an arrival is inferred

The realtime feeds give predictions, not actual arrivals. The shared arrival tracker
(`ArrivalTracker` in `metra.rs`) infers an arrival this way:

- A vehicle's list of upcoming stops shrinks as it passes them. When a stop drops off the list, the
  vehicle has been through it, and its **last prediction** is the arrival time, clamped to the window
  between the previous poll and now.
- When a trip leaves the feed entirely, its stops about to happen count as arrivals (end of the line).
- **Guards**, each of which discards the arrival:
  - the stop left the list while still predicted more than 3 minutes ahead (skipped or cancelled);
  - the last prediction was already more than 90 seconds in the past when last seen (stale; clamping
    it would just record the poll time, which looked like bogus bunching);
  - the delay is over 90 minutes (bad data, or the trip was annulled).
- Observations are keyed on (agency, trip, stop, service date) and the first one wins, so overlapping
  or restarted collectors cannot double-count.

## Chicago grid and arterial bus stops (`src/metrics/grid.rs`)

CTA's bus schedule interpolates a time for every stop, and only timepoints are held to the schedule,
so scoring every stop makes buses look early. CTA's GTFS has no timepoint flag, so bus scoring
uses Chicago's street grid instead:

- Addresses are numbered from State & Madison at 800 per mile, and the major streets sit on mile and
  half-mile lines, i.e. multiples of 400 (Chicago Ave 800 N, North Ave 1600 N, Western 2400 W...).
- Each stop's lat/lon is converted to grid coordinates (with a straight-line correction fitted against
  stops named for well-known arterials). A stop counts when, on the axis the bus is *crossing*, it
  is within 40 address numbers of a multiple of 400. Diagonal stretches are skipped.
- South of Madison the printed numbers are stretched up to 31st Street, but the arterials are still
  on real half-mile lines, so snapping on physical distance stays right.
- **Terminals are excluded**: a stop where at least 20% of the trips serving it start or end.
  Buses arrive early and wait there, which reads confusingly.
- This is Chicago-only. It says nothing about suburban street patterns, so it is not used for Pace.

About 2,500 (route, stop) pairs qualify across the bus network. The bus schedule loads in three
passes and keeps stop times only for scored stops, which keeps memory near 370 MB (loading every
stop of every trip took about 1.5 GB).

## Reports

- **`/ontime agency [period]`**: an image (see below) with a one-line headway summary where the
  agency has frequent service. `period` is `today` (default), `yesterday`, `7d` or `30d`.
- **Daily post**: after `OTP_POST_HOUR` (default 3, Chicago time, when the service day ends) the bot posts the previous service
  day for each agency that has data. It claims the day in `kv_store` (`otp_last_posted`) before
  posting, so a restart cannot post twice. Same image as `/ontime`.
- **Partial reports**: opt-in per agency, posted silently at 8 AM, noon and 6 PM covering the
  service day so far (see [subscriptions.md](subscriptions.md#daily-report-posting)).
- **`/subscribe`**: a private setup panel (needs Manage Server) with a channel picker, a menu for
  "Service alerts" and "Daily on-time report", and an Unsubscribe button. Every change saves
  immediately. When a channel is picked, the bot posts a short note there first, so a channel it
  cannot post in is refused.

### Report image (`src/metrics/image.rs`)

Styled like the arrival display: flat route colors, white Helvetica (rendered with `resvg` from
`assets/ttf`), a bar whose length is the on-time percentage, the percentage and average delay on
the right, and the overall figure in the header. A 100% bar spans the whole row, so the text sits
on top of it: it takes the route's text color over the bar and white or gray over the track.

- **CTA Rail and Metra**: every line, worst first, in the line's color (`route_colors`). Black text
  on the light colors (Yellow, Metra MD-W, UP-NW, UP-W). CTA rail matches the arrival display.
- **CTA Bus and Pace**: the 5 worst and 5 best routes among those with at least
  `MIN_OBSERVATIONS_TO_RANK` observations (fewer routes than that: one list). Bus routes are
  labeled "22 Clark" and colored with the `route_color`/`route_text_color` from CTA's GTFS, which
  CTA assigns by type of service (express, core, local, ...). Names and colors are saved to the
  `route_names` table whenever the CTA schedule loads, because reports only have the database.
  Pace has no names or colors, so it shows route ids in a neutral color.
- Row text has at least 3:1 contrast (`MIN_CONTRAST`) with what is behind it; a test checks every
  line at every percentage, except that CTA's white on Blue and Pink (2.9 and 2.7) is kept. A feed text color that falls short is replaced with white or black.
- Bars darker than a luminance threshold get a thin outline so they stay visible on the dark track.
- The image carries alt text (worst and best route). If a report can't be drawn, or there is no
  route data, the old text embed is posted instead.
- Per-route headway detail is no longer in the daily post or `/ontime`; only the overall headway
  line is. `full_report` (text, capped at 4,000 characters, Discord's limit is 4,096) remains as the
  fallback.

## Database

| Table | Purpose |
|---|---|
| `observations` | One row per (agency, trip, stop, service date): scheduled time, actual time, delay in seconds, route |
| `otp_guilds` | Per-server report channel / opt-out. **Replaced by `otp_report_channels` on the per-agency-channels branch** |
| `cancellations` | One row per cancelled (agency, trip, service date), with its scheduled start |
| `route_names` | GTFS route name and colors per (agency, route), refreshed when the CTA schedule loads; used to label and color bus routes in report images |
| `otp_pins`, `otp_seen` | Left from the pinning approach; nothing uses them now |
| `guilds`, `kv_store`, `current_alerts`, `alert_history` | Existing bot tables |

Migrations are in `migrations/`. Several were added for this work: `create_observations`,
`create_otp_guilds`, `create_otp_pins`, `create_otp_seen`.

## Configuration

| Variable | Used by | Notes |
|---|---|---|
| `CTA_GTFS_KEY` | CTA collector | CTA GTFS-realtime key. Without it CTA bus and rail metrics are off |
| `CTA_GTFS_POLL_SECS` | CTA collector | Default 60 |
| `METRA_GTFS_TOKEN` | Metra collector | Without it Metra is off |
| `PACE_OTP_ENABLED` | Pace | Must be `1`; off by default |
| `PACE_OTP_ROUTES` | Pace | Comma-separated route numbers, e.g. `208,290`. Empty disables Pace |
| `PACE_OTP_POLL_SECS` | Pace | Default 300 |
| `OTP_POST_HOUR` | Daily post | 0-23, default 3 |
| `CACHE_DIRECTORY` | Schedule loader | Where `google_transit.zip` is cached |
| `CTA_RAIL_API_KEY`, `CTA_BUS_API_KEY` | `/arrivals`, `/bus`, etc. | Still used by the existing commands, no longer by the OTP collectors |

## Limits and known issues

- **Predictions, not measurements.** Delays inherit the error of CTA's and Metra's predictions.
- **Rail schedule adherence is noisy.** Rail operators space trains by headway, so trip-by-trip
  scoring shows large swings even when service is fine. Use the headway section for rail. The CTA
  feed agrees with Train Tracker to within about a minute, so this is not a feed bug.
- **Bus scoring is arterial stops only**, so some routes have few scored stops, and the schedule time
  at a non-timepoint arterial stop is still interpolated.
- **Old rows.** The `observations` table still holds rows from earlier collection methods (Train
  Tracker / Bus Tracker with pinning, which skewed early, and a short-lived timepoint-only bus
  scorer). They can skew `/ontime` for the days they cover.
- **Cancellations are only what the feed declares.** A trip that silently never shows up is not
  counted. Metra's feed has not yet been seen marking an annulled train as cancelled.
- **Coverage after a restart.** The arrival tracker's state is in memory, so a restart loses the
  arrivals that happen while the bot is down, a few stops per vehicle.
- **Metra's server returns the occasional 500.** The collector logs it and skips that poll.
- The daily post has never been exercised against a real channel with real data.
