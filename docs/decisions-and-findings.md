# Decisions and findings

A record of what was built, what was tried and dropped, and what the data showed, in roughly the
order it happened. Numbers are from the dev database around Dec 14 to Dec 27, 2026, unless stated.

## Bug fixes

### Duplicate and triplicate alert posts

Causes, in the order they were most likely:

1. **The watcher was spawned on every Discord `ready` event.** Serenity fires `ready` on each new
   gateway session, so every reconnect started another never-cancelled watcher loop. Fixed by an
   `AtomicBool` guard (`STARTED` in `main.rs`) so one-time setup and background tasks run once.
2. **Check, post, then insert.** An alert row was written only after posting, so two loops (or one
   slow cycle) both saw it as new. Fixed by claiming first: `db::claim_alert` does
   `INSERT ... ON CONFLICT DO NOTHING` and only the caller that inserted the row posts.
   `set_alert_published_count` records the count afterwards.
3. Insert errors were swallowed (`let _ =`), so a failed insert meant reposting every 10 seconds.
   Errors are now logged.
4. The loop used `std::thread::sleep` and held the shared-data read guard across awaits. It now
   uses a `tokio` interval with `MissedTickBehavior::Skip` and clones the `Arc` first.

### `/arrivals` "failed to parse JSON data from TrainTracker API"

Train Tracker's JSON is inconsistent: a list field is missing when empty and a bare object when it
has one element, route codes are lowercase in positions but capitalised in arrivals, and `ttfollow`
uses "Red Line". The parsers now accept all of these (`one_or_many`, a case-insensitive route
deserializer, defaults), and an empty result gives "No upcoming arrivals" instead of an error.

## Choosing how to measure

**Metric:** schedule adherence (realtime vs GTFS). **Outputs:** the `/ontime` command and a daily post
per agency, per line for rail.

### Rail matching: three approaches

CTA's current GTFS has no run numbers, so a Train Tracker run cannot be looked up.

1. *Nearest scheduled slot.* Rejected: a delay can never exceed about half the headway, so late
   trains are matched to the next trip and look nearly on time.
2. *Pin each run to a trip at its origin.* Failed: trains first appear mid-line, and a through train
   could be pinned to the wrong trip.
3. *Pin each new run to the trip nearest its predicted arrival at its first-seen stop*, and score
   later stops against that trip. Worked, but only covered runs that appeared after a restart.

All of this was replaced when CTA's GTFS-realtime feed turned up (below).

### Metra

Metra trip ids in the realtime feed match the schedule exactly, so no matching is needed. Metra's
static feed has spaces after every comma (read with trimming). The realtime host
`gtfspublic.metrarr.com` takes a token as a bearer header (`?api_token=` also works). The first
credentials (a username and password) returned 401 under every scheme tried; the cause was never
found, and a working token replaced them. A retry with the token also looked like a 401 at first
because the shell had silently not loaded the variable (see [development.md](development.md)).
The documented host in Metra's own pasted list, `gtfsapi.metrarail.com`, does not resolve.

### Pace

Pace has no realtime API (its page says predictions are "not available for download"). Its Bus
Tracker site pairs each upcoming bus's scheduled and predicted time, which makes matching
unnecessary. This is an unofficial use of the site's own endpoints, so it is opt-in and rate-limited.
The terms found covered only static GTFS and said nothing about realtime or automated access. Still
open: ask Pace for an official feed. Observed so far: real variation (about 5 minutes early to 3 late),
but a share of exactly-zero delays that may just be the schedule echoed back. About 17 rows collected.

### CTA bus

Bus Tracker's `tatripid` does not appear anywhere in CTA's GTFS (not as `trip_id`, `schd_trip_id` or
`block_id`), so trips had to be pinned like rail. Quota also bites: a vehicles call covers 10 routes
and a predictions call 10 buses, and the key has a daily limit (assumed 10,000, not verified). Ten
routes with about 275 buses cost about 29 calls per poll, so the whole network (about a thousand
buses) was not feasible.

## The early-skew problem and the grid

With pinning, 37-50% of CTA bus and rail arrivals scored more than a minute early. Rounding noise
could not explain it (23% of bus arrivals were over 3 minutes early). The cause for bus: CTA's GTFS
interpolates a time for every stop and only timepoints are held to the schedule, so buses run ahead
of the interpolated times between timepoints.

Options considered:

- **Score only timepoints.** There is no timepoint flag. A heuristic (a stop is a timepoint if at
  least 40% of the route's trips have a whole-minute time there) found about 5-8 per route and
  matched typical CTA timepoints, but left too few stops, and many of them were terminals.
- **Skip terminals.** Buses arrive early and wait there; scoring it is confusing. Done.
- **Chicago grid snapping (chosen).** Major streets are mile and half-mile lines, so a stop on one
  can be found from coordinates alone. Validated against stop names: on routes 9, 49, 53, 66, 77 and
  79 the qualifying stops were the expected arterial cross streets. 123 of 124 routes had at least
  one, and 109 had six or more. Calibration error: median 26 address numbers on east-west streets
  (90th percentile 60), looser on north-south streets (median 63, 90th percentile 154) partly
  because suburban streets share names like Central and Austin.
- **Rail connections as timepoints.** Discussed: many are already timepoints, so the grid and
  schedule data cover them. Forcing them in would bring back interpolated stops. Not built.
- **Headway reliability** and **observed crossings from vehicle position** (`pdist` against pattern
  distances, which would allow all routes within the quota) were proposed. Headway was built;
  the `pdist` approach was superseded by the GTFS-realtime feed and never tested.

## CTA GTFS-realtime feed

CTA added `TripUpdates.pb`, `VehiclePositions.pb` and `ServiceAlerts.pb` (protobuf, key required,
`?key=`). Tested with a key:

- Trip updates: about 1,055 trips across 94 routes (bus and rail), 547 KB; positions: 775 vehicles.
  About 26 seconds old when fetched. Stop times are epoch seconds with no delay field.
- Against CTA's **current** static schedule, trip ids matched 100% of rail and 97% of bus. The
  unmatched bus trips are short odd ids with no start date.
- Agrees with Train Tracker: for 62 trains matched by run number, the feed's predicted arrival at
  each train's next stop differed by a median of 0 seconds (range -87 to +72).
- Only 62 of 142 rail trips with a vehicle assigned matched a live train; the rest are probably
  upcoming trips with a train already named.

Decision: **use only GTFS for CTA data collection.** The Train Tracker and Bus Tracker collectors,
pinning, and their `otp_pins` / `otp_seen` storage were removed. One request per minute now
covers every route, which also removed the call-quota problem.

### A stale schedule cache

The cached `google_transit.zip` was from Dec 12 while CTA republished on Dec 16 (valid through
Feb 28, 2027); the realtime feed had already switched trip ids. The loader only refreshed on expiry
(Dec 31), so trip ids did not match. It now replaces a cache older than 24 hours.

### Memory

Loading all ~96,000 bus trips with every stop took about 1.5 GB and never shrank. The bus loader
now reads `stop_times.txt` in three passes (trip shapes, representative trips for the grid, then
times at scored stops only), which brought the bot to about 370 MB.

## What the data showed

First hour on the feed, after the stale-cache fix:

- **Bus:** 709 rows, 78% on time, average +137 s, only 5% more than a minute early. The early skew
  from the pinned collectors was gone.
- **Rail, schedule adherence:** 144 rows, 51% on time, with a large spread (standard deviation about
  440 s) equally at stops with whole-minute and interpolated times. By line: Brown 83%, Orange 82%,
  Pink 78%, Green 65%, Red 36%, Blue 16%. Single trips showed delay jumping several minutes between
  stops, and one Blue Line trip sat steadily about 14 minutes ahead of its schedule.
- **Rail, headway:** Red 85% on target, Green 91%, Pink 96%, Orange 92%, Purple 100%, Blue 61%,
  Brown 35%. The same Red line that scored 36% on schedule scores 85% on headway, which is why headway
  is the better measure for rail. Blue and Brown are unexplained and the samples were small.
- **Bus, headway:** looked wrong (46% "bunched"). Sample pairs showed arrival times equal to the poll
  time. The cause: a stop still in the feed long after its predicted time was recorded at the poll
  time when it finally left. Fixed by ignoring predictions already more than 90 seconds stale. Not
  re-measured afterwards.

## Smaller decisions

- Observations are `INSERT ... ON CONFLICT DO NOTHING`, first wins, so collectors are safe to overlap.
- Per-server channel config: a private setup panel instead of a modal, because this serenity version
  only supports text boxes in modals, with no channel picker.
- Reports cap long route lists to the worst 15 well-sampled routes (at least 10 observations) to stay
  under Discord's 4,096-character embed limit; bus has about 94 active routes.
- Dev data deletions (old test observations, leftover mid-line pins) were only done with explicit
  approval; the bad pins from a resume-logic bug were left in place at the user's request.
