# Log delay report (0.3.57; composite pages, Fetch now, hourly report: 0.3.61; three levels, fixes on every row: 0.3.62)

Developer contract for the log delay report: the one definition of "late", the scheduled
measurement with silent devices and delay periods, the stored records, the recommended fixes,
the `LOGDELAY_*` messages, and the `log_delay` report kind with its HTML mail. The UI is built
from this file alone; where it and the code disagree, one of them has a bug. Decisions are
the owner's (canvas boards Main, Cluster, Device, Mail, Storage, Plan, Fix; 2026-11-05/07).
The figures on the boards are example data; the behaviour is the spec.

Code: `crates/elasticpro-core/src/logdelay/` (`levels`, `tz`, `measure`, `collect`, `state`, `store`,
`docs`, `fixes`, `summary`, `report`, `time`, `mod`), `report/logdelay_job.rs`, and the run in
`bridge.rs` `run_delay_sink`. Tests: each module's own, `tests/logdelay.rs`,
`tests/logdelay_scale.rs` (25 000 devices), `tests/delay_sink.rs`.

```text
  delay sink tick (every_hours, hosted, armed) · DELAY_SINK_RUN · Fetch now (JOB_RUN)
    └── per cluster: composite pages of ≤ 1000 devices (after_key) ──▶ readings (device, docs, arrival, event, extras)
          └── tracker.apply: the cluster's log time zone detected and taken out (tz), states, periods open/solve, silences
                ├── built-in store  <data>/logdelay/…          always (the pages read it)
                └── documents ──▶ history store | sink cluster   by destination, gated as before
    └── fixes over every cluster's stored periods + fleet-cache facts ──▶ findings.json
  LOGDELAY_* ──▶ summary over the built-in store ──▶ pages
  report kind log_delay ──▶ .xlsx (one sheet per section + Fixes), .csv, HTML + text mail
```

## Levels — one definition (`logdelay/levels.rs`)

| state | rule (minutes `m` = arrival − event) | label |
|---|---|---|
| `no_delay` | `m < delayFrom` (30) | on time ("Below 30 min") |
| `delay` | `delayFrom ≤ m ≤ criticalOver` (30–60, 60 inclusive) | delayed ("30–60 min") |
| `critical` | `m > criticalOver` (>60) | critical ("Above 60 min") |
| `little` | **not produced since 0.3.62** (there is no little-delay band — the owner's rule); kept so points and daily totals stored before it still read; everywhere counted and shown as `no_delay` | on time |
| `clock_ahead` | `m ≤ −delayFrom` (tested first) | clock ahead — can't measure: how late it is, is not known |
| `other_tz` | the raw gap sits at a real UTC offset other than the cluster's, two runs in a row ("Time zones" below) | other time zone — not late, counted apart |
| `silent` | seen recently, no document for `silentAfterHours` (2) | silent — never on time, never 0 min |
| `unmeasured` | arrival or event time unreadable | can't measure — never 0 min |
| `part_delay` | some of its measured log types late, some on time ("Log types" below) | part delayed — neither late nor on time, its own count |

* `m` is the **corrected** delay: the raw gap (arrival − event) with the cluster's log time zone
  taken out ("Time zones" below). Without a zone the raw gap is the delay, as before 0.3.62.
* **Late** = `delay` or `critical`. **On time** = `no_delay` (and an old `little`) alone
  (`State::on_time`). **Can't measure** = `unmeasured` or `clock_ahead` (0.3.89: a clock ahead
  was counted on time). Silent, can't-measure and other-time-zone are neither late nor on time.
* **No delay** (owner, 2026-11-24; `State::no_delay`, `summary::Totals`; on the pages `noDelayOf` in `core/logdelay-report.js`) is the count of devices
  not shown to be late: on time + silent + can't measure. It is what every "without delay" figure
  shows, always with the split beside it (`noDelayText`: "No delay 95 % (on time 89 % · silent 6 % ·
  can't measure 0 %)"); a silent or can't-measure device keeps its own state and is never itself
  called on time. `lateBeforeSilent` counts the silent ones whose delay period was open when they
  went silent ("1 of them was late before it went silent"): they count in No delay, their period
  stays unsolved. Percentages have one decimal and add up to 100 (largest remainder). A cluster never
  measured, or whose last run failed, has **no** percentage (`notMeasured` says why) and is in no
  fleet percentage (`pctOf: {clusters, ofClusters, devices, ofDevices}`); no device, no percentage.
* **`noDelayUnder` stays in the `levels` JSON for compatibility** (the settings file, the Zabbix
  modules and older clients send it) and is always equal to `delayFrom`: whatever is sent is
  ignored, the two lines `delayFrom` / `criticalOver` are the levels. The `little` counts in
  `totals`, `days[]` and the history store's daily mapping stay (always 0 now); the report's
  *Day by day* sheet has no Little delay column; a schedule's `devices: "little"` reads as
  `delayed`.
* **A delay period** starts at the first measurement ≥ `delayFrom` and is solved at the first
  measurement back under it. Silent, unmeasured or clock-ahead measurements change nothing about an
  open period (unknown solves nothing). Start/solve times are the run's time: as exact as the
  interval.
* **An open period counts up to the device's last measurement**, not to now, once more than one
  interval or the silence limit, whichever is smaller, has passed since it, and half of that again
  (30 minutes at least) for the next run to be read and written (`state::stale_after_ms`, the one rule): `lastMeasuredMs`, `measuredUntilMs`, `stale: true`, and the state text is "late when
  last measured 10:05, not measured since", never "still late". A period that ends without being
  solved says why (`ended`, `endedWhy`): the device was forgotten (it lasted to its last measurement,
  0.3.89), its time zone changed, or only some of its log types are late from then on (0.3.90).
* **Resolution per cluster** (`logdelay::levels_for`): `logdelay.json` `clusters.<id>.levels`
  → the clusters file's `delayThresholds` on that cluster (`delayMinutes` → `delayFrom`,
  `criticalMinutes` → `criticalOver`; today's override, kept) → `logdelay.json` `levels` →
  shipped 30/60. `LOGDELAY_SETTINGS_GET` says which (`levelsFrom`).
* **UI copy to remove**: `ui/js/core/log-delay.js` `DEFAULT_THRESHOLDS`, `thresholds(cluster)`
  and `classify()`; the per-cluster `delayThresholds` reading in `ui/js/core/config.js`
  normalisation stays only as the config field. Read `levels` from `LOGDELAY_SETTINGS_GET`
  (`resolved[].levels`) and classify with the table above. `STATUS` names map: OK→`no_delay`
  (+`little`), DELAYED→`delay`, CRITICAL→`critical`, CLOCK_AHEAD→`clock_ahead`,
  NO_DATA→`silent`, ERROR→`unmeasured`.

## Log types (0.3.90; `levels.rs` `State::of_types`, `state.rs` `take_types`)

A device's logs are measured per **log type**: the value of `log_type` (`levels::LOG_TYPE_FIELD`,
the same on every cluster; no setting). Only the mapping decides `log_type` or `log_type.keyword`.

* **The field.** One `_field_caps` per cluster and run, over the indices with documents in the
  window. Not in the mapping → off for that cluster: `logTypeField: null`, `logTypeWhy: "log_type is
  not in the mapping"`, and everything is as before 0.3.90. Not answered → as the last run that was
  (`"mapping not read"` when none was). Off, with the reason, where indices map it as different kinds of
  field, or where the cluster refuses the search by log types (status 400, too many buckets; tried once
  with pages of 100): the devices are then measured by their newest document. Documents without the field are the type `(no log type)`
  (`noType: true`); a real value of that text is another type, quoted in lists of names.
* **A series is a device and a log type**: its own newest document, zone, level, delay periods, points
  and last measurement, by the same code as the device's (`DeviceState::take_reading`) and the
  cluster's levels. A log type measured for the first time is in its device's zone, where known.
* **The device's state**, from its log types read in the run (two or more, one measured at least):
  every measured one late → late, at the worst one's level; some late → `part_delay` ("part delayed —
  1 of 3 log types late: threat"); none → on time, or `other_tz` when all of them are. With one log
  type, with none measured, or with the field off, its newest document decides, as before.
* **Its figures** (delay, raw gap, event time) are its worst late log type's (`delayLogType`); with none
  late, its newest document's. A part delayed device's minutes are therefore one log type's.
* **No document in the window** → that log type is `silent`, "no logs since 12:40": never on time,
  never a reason to call the device silent, and it solves nothing. Counted as not late.
* **More than 20 log types in a device's window** (`types_truncated`): those not read are left as they
  were and said (`types.truncated`). An index that maps the field otherwise counts here too. After
  150 000 log types of a cluster a run reads the rest of its devices without them (`TYPES_PER_RUN`).
  **Not read is not on time**: such a device keeps its state, periods, points and log types, all
  `stale` as of their own last measurement, and `stateText` ends "log types not read in this run (N
  devices over the limit)"; nothing is solved, opened or forgotten. One never read by log types has its
  newest document's state, and says the same. `typesUnread` counts them (totals, per cluster; on a device
  the cluster's count, else `null`). The next run begins where the limit was reached and turns at the
  last name (`collect::Walk`), so no device is always past it.
* **A run over part of the cluster** (one device, the late ones) replaces nothing the cluster's run said
  of its coverage (`Tracker::run_read`): last run, how it was read, `logTypesNotKept`.
* **A name over 256 bytes** is its first 200, "…" and 8 hex of its sha256 (`measure::type_name`): never
  another one's, never `(no log type)`.
* **Periods.** A device's own period is open only while the whole device is late; when it becomes part
  delayed the period ends, unsolved ("only some of its log types are late"). Every series has periods
  of its own. Time part delayed is `partLateMs`, never in `lateMs`. A device's periods from before it
  was read by log types carry `beforeLogTypes: true`.
* **Counts.** `partDelayed` is in neither `late` nor `noDelay`; `noDelay` + part delayed + late + other
  zone = devices, and their percentages 100. `logTypes {total, late, above}` counts series (`null`: not
  read by log types — not 0); no logs and can't measure are not late.
* **Kept.** A series' points 8 days in the tracker (`TYPE_RECENT_MS`; a device's 31 days), older ones
  from the day files for the one device asked for; its ended periods 31 days, at most 100 000 a
  cluster (`seriesPeriodsFromMs`: what started up to then is not all kept). A log type not seen for 7 days is
  dropped, its open period ended. At most 40 log types a device and 100 000 a cluster are kept:
  one beyond counts in its device's state, has no history, and is said (`types.truncated`,
  `logTypesNotKept`). Memory and disk: `tests/logdelay_scale.rs`.
* **Not changed by it.** The zone detection, *vs yesterday*, `newlyLate`/`solved` and the history's
  `started`/`solved` are the devices'. State and day files from before load. **Back to 0.3.89**: a
  tracker that holds a `part_delay` is not read by an older core (it starts the cluster's memory anew).

## Time zones (`logdelay/tz.rs`; applied in `state.rs` `Tracker::apply_run`)

**The problem (owner, 2026-11-14).** A device's raw message carries local time; the parser turns
it into `event_created` in UTC correctly; but `@timestamp` is stamped in the cluster's local time
and stored as if it were UTC. Arrival − event is then the zone's offset: 330 minutes, "critical",
on every device of an IST cluster whose logs are on time. Root cause in ElasticPro: delay was
arrival − event with no zone step, and the one check that called a steady delay "a time-zone
offset, not a queue" matched whole hours alone, so +05:30 and +05:45 never matched.

**The rule.**

1. **The cluster's log time zone** is, in this order: the zone set in its config (`logTimeZone`:
   `UTC`, or an IANA name such as `Asia/Kolkata`; a Zabbix cluster's in its overlay); otherwise
   the zone **detected** from its devices; otherwise none (no correction).
2. **Detection** (every complete run of a cluster): each device's raw gap is matched against every
   real UTC offset in use (the IANA database compiled in — `chrono-tz` — so half- and quarter-hour
   zones are in it: +05:30, +05:45, −03:30), within `TOLERANCE_MINUTES` = **3** (the figure the
   clusters file's `delayThresholds.tzToleranceMinutes` and the browser's `PATTERN.tzToleranceMinutes`
   have always named; one definition, tools/unit holds them equal). The cluster's zone is the offset
   most measured devices fall in when at least **60 %** agree (`MAJORITY_PERCENT`) **and** the same
   offset wins the last **3** complete runs (`STEADY_RUNS`). A queue drifts from run to run; an
   offset does not. It is let go the same way: three runs in a row without that majority — one odd
   run neither sets nor unsets a zone. UTC itself can be detected (most devices within 3 min of
   their arrival); nothing is corrected by it, but devices at another offset are then named.
3. **Corrected delay** = raw gap − the cluster's offset **at the event's own time**: DST-aware
   through the zone's rules when a name is known (set, or detected and named), the fixed offset
   when only an offset was detected. Every board, report, mail, Zabbix value and `LOGDELAY_*`
   answer uses the corrected figure; the raw gap is kept beside it (`rawGapMinutes`) and so is
   what was taken out (`tzOffsetMinutes`).
4. **Another time zone** (`other_tz`): a device whose raw gap sits at a real offset other than the
   cluster's, `DEVICE_STEADY_RUNS` = **2** runs in a row, is in another zone — its clock, or the
   parser's date filter for it. Not late, counted apart (`totals.otherTz`), its delay shown against
   its own offset, with its own offset (`+08:00`) in the *Device time zone* column. One run at
   another offset could still be a backlog, so the first one is levelled as measured. A device in
   another zone solves any open delay period of its own (it is not late). **A device's own zone is
   kept** (`state::Home`, `DeviceRow.ownZone`, 0.3.89): once found — the cluster's, or its own after
   the two runs — a gap at a *different* offset is a delay until it has sat there
   `REHOME_RUNS` = **12** runs at least `REHOME_RUN_GAP_MS` = 30 min apart, so a device 60 min late
   for an afternoon is late, not "+01:00". Then the zone is the new one and the period is ended
   ("time zone changed"), never "solved". The same holds for a device seen on time in the cluster's
   zone, or whose open period has other readings, before any zone of its own was found. A device **east** of the
   cluster that writes its local time as UTC has its event *ahead*: its gap sits under the
   cluster's offset, and `cluster offset − gap` is its zone (`Offsets::device_zone`) — an India
   device on a UTC cluster, gap −330, is `other_tz` at `+05:30` (−330 taken out), not a clock
   ahead; a gap under the cluster's at no zone (−400) stays `clock_ahead`.
5. **Unknown is not zero.** Under the majority, or not yet steady, the cluster says
   `timeZone.mode: "none"` — "not detected (41 % agree)" — nothing is corrected, delays are as
   measured, and no device is called "other time zone" (there is nothing to compare against). A
   named zone that is not in the database is refused at save time (`bad_request`, by name), never
   kept as "no correction".
6. **History is not rewritten.** Corrected figures apply from the next measurement; stored points,
   periods and day files stay as they were measured. The mail carries the note, with the instant
   detection began (`timeZone.since`); the boards no longer show it (the owner, 0.3.81 — the
   cluster board's chip says whether a zone is taken out).

**Naming a detected offset.** A detected zone is an offset. It is given a name only when one is
unambiguous — the server's own zone (`volume::schedule::server_zone`) or a zone set by name on
another cluster sits at that offset now; otherwise the pages show the offset (`+05:30`) and never
invent a name. The fix texts quote an *example* zone at an offset (`tz::example_zone`), as such.

**Partial runs** (one device, the late devices — "Fetch now") are not runs the zone is detected
from; they are corrected by the zone in force.

**What the window reads.** A run's window is the arrival field as stored, up to the run's time. Where
it is the *arrival* that is written in local time, the newest logs are stored past the window's end
and the ones measured are older by the offset. A reading cannot tell which of its two times the zone
shifts, so this is said (`timeZone.windowNote`, the report's About sheet), not corrected.

**`timeZone`** — on every `byCluster[]` row, `LOGDELAY_CLUSTER`, `LOGDELAY_DEVICE` and
`LOGDELAY_SETTINGS_GET` `resolved[]` (with `logTimeZone`, the setting: `detect` | `UTC` | name):

```json
{ "setting": "detect", "mode": "detected", "zone": "Asia/Kolkata", "offsetMinutes": 330, "offset": "+05:30",
  "agree": 1112, "of": 1240, "pct": 89.7, "pluralityOffset": 330, "pluralityOffsetText": "+05:30",
  "since": 1763000000000, "steadyRuns": 3, "runsNeeded": 3, "majorityPercent": 60, "toleranceMinutes": 3.0 }
```

`mode` is `set` (offset now, `zone` the setting), `detected` (`zone` null when no name is
unambiguous) or `none` (`offsetMinutes` null; `pct` says how many agree on `pluralityOffset`).
`agree`/`of`/`pct` are the last complete run's; null before any. `since` is the first of the runs
that agreed (detected only).

**Rows.** `DeviceRow` carries `rawGapMinutes`, `tzOffsetMinutes` (what was taken out: the
cluster's offset, or the device's own for `other_tz`; null = nothing, the cluster has no zone),
`deviceTzOffset` (the real offset the gap sits at, if any) and `clusterTzOffset` (the cluster's
offset now, null = none). The Delay cell's title spells the sum out: *arrival 10:42 − event 04:30
− time zone 5 h 30 = 42 min*. *Device time zone* reads `same as cluster`, the device's offset for
`other_tz`, `—` when the cluster has no zone. The measurement documents carry `raw_gap_minutes`,
`tz_offset_minutes`, `device_tz_offset`; the day's totals `otherTz`.

**Setting it.** Config-Management › Clusters › Edit cluster › **Log time zone**: *Detect from
devices (now: Asia/Kolkata, +05:30)* (default), *UTC (no correction)*, then every IANA zone with
its offset now. A config-file cluster writes `logTimeZone` on its entry (`CLUSTER_SAVE` checks the
name and keeps the canonical spelling; `detect` is not written); a Zabbix cluster keeps it in
ElasticPro's overlay (`ZABBIX_CLUSTER_SAVE {set: {logTimeZone}}`, reset = detect). Write-gated as
every cluster edit. The core reads it off the cluster's spec (`ClusterSpec.logTimeZone`, carried
on `PRIME` by the UI).

**Recommended fixes.** Two rules read from this (table under "Recommended fixes"): `device_time_zone`
(*Device clock / parser*: devices in another zone, one finding per offset, the Logstash
`date { timezone => "…" }` hint with an example zone) and `cluster` (*Cluster*: the setting is
`detect` and over half the measured devices sit at one offset — "set it" while it is not detected,
naming the devices that show the offset as delay; "confirm it" once it is). UTC as the plurality
raises no Cluster finding: nothing would change.

**Browser.** `ui/js/core/log-tz.js` is the same rule for what the browser measures itself (Log
Delay › Live, Play, the Zabbix scraper): the cluster's `timeZone` as the core said it
(`delay-levels.js zoneOf`, remembered from `byCluster`/`resolved`/a cluster answer), a named zone
applied at the event's time through Intl, a detected offset fixed, `none` corrects nothing. A live
row cannot know steadiness, so it says *looks like +08:00* for a gap at another offset and levels
the corrected delay. Live's Logs card writes Arrived and Event time in the same (cluster) zone,
named in the card's head, so the difference seen is the delay.

## Measurement (`logdelay/measure.rs`, `bridge.rs` `run_delay_sink`)

* The schedule is `delay_sink.rs`'s: hosted only, armed by an admin (`DELAY_SINK_SET`),
  `everyHours` 1–24, default **2**, 60 s tick, back-off on failure. Unchanged.
* **Destination** (`DELAY_SINK_SET config.destination`): `cluster` (a sink cluster, as before
  0.3.53; needs the config's `readOnly=false`), `history` (the history store, under its two
  gates — `HISTORY_STORE_WRITES=true` and *Write history* armed after a passing test — and the
  routing's history kind not `builtin`), or **`builtin`** (new): the server's own files only,
  nothing written to any cluster; needs only arming and a cluster the core can reach — a Zabbix
  host or a primed cluster (`SinkConfig::targets`; before 0.3.84 only primed ones, so a cluster
  from Zabbix was never measured and the run said "ok, 0 measured"). The built-in store
  is written in every mode; the destination gets a mirror.
* **Fields per cluster** (`Core::logdelay_fields`): `auth::DelayShape` (the cluster's own
  `delayFields`/`timeField`/`logIndexPattern`, the clusters file's `defaults:`, config.txt
  `UI_TIME_FIELD`/`UI_LOG_INDEX_PATTERN`, the shipped names) with `logdelay.json` `fields`
  (defaults for every cluster) and `clusters.<id>.fields` over it. Device field is aggregated
  (`src_hostname.keyword`); arrival `@timestamp`; event-time fields tried in order
  (`event_created`, `ingested_time`, `event.created` by default); extras default
  `tag1, fwd_tag, parser_tag, Zone` (≤ 12 names).
* **Pages, nothing cut** (`measure::page_body`, `collect.rs`): per cluster, a composite
  aggregation on the device field, read `after_key` by `after_key`, at most 1000 devices a page —
  500 with log types, whose newest documents are in the same search (`types`: 20 a device, and
  `no_type`): 21 buckets a device, 10 500 a page, no second search —
  (halved, down to 100, when a page's answer is over `memory::report_page_bytes`, or when it is
  over the response cap — `response_too_large` is asked again smaller, not a failure). Each
  bucket's `top_hits 1` (newest by arrival) brings the arrival, **every** event-time candidate
  and the extras in `_source`; a document is read by the first candidate it carries, as text or
  epoch milliseconds. Every bucket is a reading; unreadable times give `delay_minutes: null`.
  One page's answer is held at a time and dropped once read; the run keeps the readings
  (a few hundred bytes a device: 25 000 devices ≈ 10 MB), never the answers.
* **Clusters together.** A run reads its clusters at the same time, up to the job's governor lane
  (Jobs › requests at once, 4 by default); what each read gave is applied and written one cluster at
  a time as it ends. A cluster that is slow or down holds up no other, and one cluster's read ends
  after 20 min (`CLUSTER_READ_MAX`) with what it has. Every cluster of a run reads the same window.
  What the timer's run could not read (whole or in part) is read **once more 5 min after it ended**
  (`RETRY_AFTER_MS`), over the `everyHours` before that moment; what fails again waits for the next
  run. Nothing is read again after a cancel, a disarm or the emergency stop, and a cluster read
  before a disarm but not kept yet is not written after it.
* **After a start** the timer's first run waits (at most 10 min, `LIST_WAIT_MAX_MS`) until Zabbix's
  clusters have been read once and every cluster named in the schedule is known; before that a
  run would measure none of them and report success.
* **The window** is absolute: `[now − everyHours, now]` in epoch ms, fixed when the run starts,
  so every page reads the same documents however long the run takes.
* **Max devices per run** (`DELAY_SINK_SET config.maxDevices`, *Max devices per run*): 1–100 000,
  default 20 000 for a new config (a saved one keeps its value). It bounds a run's length and
  what it keeps, not a request. Reaching it is said: the run's note names the clusters, the
  cluster's `lastRead.truncated` is true with `maxDevices`, and the devices after the cap (by
  name) are **not** turned silent — the list was not complete, so nobody it did not read is.
* **A page that fails** (shards failed or timed out in a 200: asked again twice; an HTTP error,
  refusal or unreachable cluster: not asked again) ends the cluster's read: what was read is
  kept and applied as an incomplete list (nobody else turned silent), the run is `failed` and
  says how many devices were read.
* **No device name**: the first page also counts the window's documents without one
  (`lastRead.noDevice`) — they are in no bucket, so they are said, not dropped. The boards say it
  once (0.3.77): Dashboard and Summary one line summed over the clusters in view
  (`noDeviceTotal`, `noDeviceLine`: "12,404 documents in 9 clusters have no device name …"), each
  cluster's count in its board's "Last run read" line. A device name
  longer than the keyword's `ignore_above` (256 by default) is not indexed as a keyword and
  cannot be in any aggregation: those documents count here too.
* Per cluster, how the last run read it is kept with the tracker as `lastRead`:
  `{at, from, to, devices, pages, complete, truncated, maxDevices?, noDevice?, error?}`.
* **Silent**: a device in the tracker not in this run's buckets, whose last arrival is
  ≥ `silentAfterHours` ago → `silent`; a silence record opens (`from` = last arrival). The
  first arrival after ends it with what came back (`burstDocs`, `burstMinutes`). A device not
  seen for 7 days is forgotten (its open period is kept unsolved).
* **Which event time**: each reading keeps the name of the candidate it was measured from
  (`eventField`, 0.3.89): device rows, the device board, the CSV and the measurement document
  (`event_field`) say it, because two devices measured from different fields are not the same
  figure.
* **A run that could not read a cluster at all** is kept with it (`Tracker.last_failed`) until one
  succeeds: its figures are then the run before's and say so (`notMeasured`, `lastRunAt`).

**Switched off for a cluster** (Edit cluster › Collection, docs/JOBS.md "Per-cluster switches"):
the scheduled run does not ask that cluster — it is a `skipped` part of the run ("skipped — log delay
switched off for this cluster (Edit cluster › Collection)"), never a failure, and the run keeps its
interval; *Fetch now* for it is refused (`switched_off`) before anything starts. The Log Delay page
says which clusters are switched off.

## Which devices — live, now, in the range (one definition)

The one query above is every measurement's: the timer's, `DELAY_SINK_RUN` and *Fetch now*. The
pages count devices three ways, side by side, from the store (`summary::device_counts`,
`byCluster[].counts`, `LOGDELAY_CLUSTER.counts`):

| count | which devices | what shows it |
|---|---|---|
| `inLastRun` | sent at least one document in the last run's window (`everyHours`) — what a live check sees | "live", after *Fetch now*; `DeviceRow.inLastRun` |
| `now` | every device the tracker holds: those plus the silent ones (seen in the last 7 days) | `totals.devices`, the tiles |
| `inRange` | measured at any time in the range (a measurement in it, silent included, or a delay period overlapping it) | the device list, the report |

So for one cluster a live check over the last 2 hours and the 30-day report can name different
numbers of devices, and both are right: a device that was late on Tuesday and has sent nothing
since is in the report's range and not in the live window. The device list (`device_rows`) is
filtered to the range: a report for yesterday lists yesterday's devices, not every device the
tracker remembers (it used to list all of them — devices silent or last seen before the
range were in it). `devicesInRange` and `devicesInLastRun` sit beside `devicesTotal` in
`LOGDELAY_SUMMARY`.

**The browser's live check** (`ui/js/core/log-delay.js` `measureDelay`: the Logs & Delay page's
*Fetch*, Play's wall, the headless scrape) is a different query: one `terms` aggregation of at most
500 devices (the display link's gate, `auth.rs` `delay_search_body`, allows no more), over 24 h by
default. Its "Devices across the fleet: 500 device(s)" was that cap; the devices past it are in
`sum_other_doc_count`, not in the list. It also read each cluster's devices by **one** event-time
field — the first candidate the index pattern's mapping has anywhere — so every device whose
logs carry another candidate (or epoch-millisecond numbers) was "error": in a fleet where some
log types carry `ingested_time` and others `event_created`, about half the devices. It now reads
every candidate per document, as the core does. The cap stays the browser's; the Log Delay page
reads the store (*Fetch now* below), which has none.

## Fetch now — `JOB_RUN {jobId: "logdelay.measure", clusterIds: [one], devices?: "late"|"all", device?}`

The page's *Fetch now*: the scheduled measurement, now, by the same code and query
(`run_delay_sink` → `logdelay_collect`), into the same store and destination — for **one cluster**.

* `clusterIds` names **exactly one** cluster (owner's rule: a person never runs every cluster by
  hand; the automatic run reads every device of every cluster every 2 hours). Missing, empty or
  more than one: `bad_request` with the reason in plain words; an unknown id `not_found`.
* `devices: "late"` (the default) re-measures only that cluster's devices whose stored state at
  the run's start is **late** — `delay` (30–60), `critical` (above 60) or `part_delay`, by the cluster's own
  levels (the one definition, "Levels") on the time-zone-corrected delay; never a figure of its
  own — in one `terms` filter on the device field (above `LATE_FILTER_MAX` = 10 000
  late devices the whole cluster is read instead, and the note says so). None late at the start:
  nothing is read, the run completes with 0 and the note says why. **Silent devices are covered
  only by `all` and by the automatic run**: a late-devices run cannot hear from them.
* `devices: "all"` re-measures every device of the cluster, as the automatic run does (it is a
  complete run of that cluster: silences, forgetting and the zone's detection apply).
* `device` (one device name as the measurement lists it: no `*`/`?`, ≤ 256 characters,
  `bad_request` otherwise) re-measures that device alone, by a `term` filter; `devices` is then moot.
* A narrowed run (late devices, one device) reads part of the list, so it turns nobody silent and
  leaves the cluster's `lastRunAt`/`lastRead` as the whole run's. Every person's run leaves the
  schedule's own state (`lastRunAt`, `nextDueAt`, back-off) alone. Its periods, points and daily
  totals are written as any run's; the destination gets the same mirror, under the same gates (a
  sink cluster while the config is read-only: `blocked_readonly`).
* Administrator who sees every cluster (docs/JOBS.md "Controls"); hosted only (`unsupported`).
* One run at a time with the timer and `DELAY_SINK_RUN`: a second press answers
  `already_running` with the open run's id.
* Answer `{ok, jobId, runId, started}` at once; the run goes on in the background. In
  `JOBS_LIST` (`jobId: "logdelay.measure"`) it is `manual:<user>`, `done`/`total` = **devices**
  read of the devices set out for (the late list, or the cluster's devices as last known; ended,
  both are the devices that answered), `progress` the percent, `records` = devices read so far
  (updated after every page) and, once ended, the rows written; `note` names the cluster and the
  scope — `fetch now: prod-logs-eu, late devices (18 of 1 240 at the start)`, `…, whole cluster`,
  `…, device fw-7` — and any cut at *Max devices per run*; `scope` keeps
  `{clusterIds, device, devices}` so `JOB_RETRY` runs the same scope again.
* Refused before it starts (nothing primed, no destination, the history store closed): the run
  is `skipped` with the reason, as the timer's.

## Where it is kept

### Built-in store (always; `logdelay/store.rs`)

```text
<data>/logdelay.json                          settings
<data>/logdelay/clusters.json                 directory name → cluster id (a directory name is a file-safe rendering of the id)
<data>/logdelay/<cluster>/tracker.json        per-device state, open period, open silence, 31 days of points as [t, m, s]; solved periods and silences (90 days); per log type 8 days of points as one text (`<ms since the last> : <minutes><state letter>`), its periods 31 days
<data>/logdelay/<cluster>/daily.json          day → totals (90 days)
<data>/logdelay/<cluster>/m/YYYY-MM-DD.ndjson one measurement document per device per run (90 days), its log types in it
<data>/logdelay/findings.json                 the fixes as last matched (last 7 days)
```

Kept **90 days** (Storage board); pruned after every run. A tracker is parsed once and held
in memory, replaced when the run writes it; the pages never re-read the file. Days are **server-local** days
(`TZ`, IST on our stacks): daily totals, windows, "today", "14:00–18:00".

### Elasticsearch (history store or sink cluster; `logdelay/docs.rs`)

`<prefix>` = `<history prefix>-delay` (store; default `elasticpro-history-delay`) or the sink's
`indexPrefix` (`elasticpro-log-delay`). Every document carries `record`.

| record | index | `_id` | fields |
|---|---|---|---|
| `measurement` | `<prefix>-YYYY.MM` (as before) | `cluster\|device\|hour` — a rerun in the hour overwrites | `@timestamp` (hour bucket), `measured_at`, `cluster`, `device`, `docs`, `arrival_time`, `event_time`, `event_field`, `delay_minutes` (null = can't measure), `state`, `extras.{…}`; 0.3.90: `log_type` (the one its figures are of; null = its newest document's), `late_types[]`, `types[]` `{log_type, no_type?, state, delay_minutes, raw_gap_minutes, docs}` (null = not read by log types), `types_truncated` |
| `period` | `<prefix>-episodes-YYYY` | `cluster\|device\|started` — solving overwrites the open one | `@timestamp` (started), `cluster`, `device`, `started`, `solved` (null while open), `ended` / `ended_why` (ended unsolved), `last_measured`, `open`, `lasted_minutes`, `worst_minutes`, `worst_state`, `last_minutes`, `last_state`, `measurements`, `pattern`, `extras`; a log type's: `log_type` / `no_type`, `_id` `cluster\|t\|<sha256 of [device, kind, type, started]>` |
| `daily` | `<prefix>-daily-YYYY` | `cluster\|day` — every run rewrites today; the first run of a new day rewrites yesterday complete | `@timestamp` (day), `day`, `cluster`, `clusterName`, `devices`, `measured`, `onTime`, `little`, `delayed`, `critical`, `clockAhead`, `silent`, `unmeasured`, `noDelay`, `lateBeforeSilent`, `startedCount`, `solvedCount`, `lateHours`, `medianMinutes`, `p95Minutes`, `complete`, `writtenAt` |

* An `_id` over Elasticsearch's 512 bytes (a long device name) is `cluster\|d\|<sha256>` for a period,
  `cluster\|m\|<sha256>` for a measurement; every other one is as it always was.
* A document Elasticsearch rejects does not stop the others: the run says how many were and why the
  first was, and its part is partial. A request it refuses stops the cluster's write.
* Store template `<history prefix>-delay-template` on `<history prefix>-delay-*`, priority 210
  (above the general 200), mappings only, extras as keywords by dynamic template; created
  `create=true`, verified once per process (`history_ensure_template_for("logdelay")`).
* **Retention on Elasticsearch is not built**: the templates hold mappings only (no ILM —
  `guard.rs` refuses settings), as for every history index; the store owner's ILM applies.
  The Storage board's 13 months / 3 years are documented targets for that policy.
* A template made by an older ElasticPro is not replaced (`create=true`): `log_type`, `late_types`,
  `types`, `partDelayed` and `logTypes` are then in the documents and not searchable until the store's
  owner updates the template. `dynamic: false`, so nothing else changes.
* `HISTORY_QUERY stream:delay` returns measurements only (`must_not record: period|daily`).
* Mirror only: the pages never read Elasticsearch for this report.

## Delay periods, silences, daily totals (`logdelay/state.rs`)

`Tracker::apply(run_ms, readings, levels, silent_after_ms)` is the pure transition; the
tests in `state.rs` are the spec. `state::daily(tracker, day, from, to, now)` makes a day's
totals: each device once by its **last state of the day**; `started`/`solved` by instant;
`lateHours` = overlap of periods with the day, only where the device was measured (`state::measured_spans`); `medianMinutes`/`p95Minutes` of devices'
last measured delay (`null` when nothing measured); `complete` when the day had ended.

## Recommended fixes (`logdelay/fixes.rs`)

Deterministic rules over the stored periods of a range (default last 7 days) and
`ClusterFacts` from the fleet cache (`Shards.threadPools` write `rejected`,
`Policies.slm` last snapshot start/end, `Policies.clusterSettings` high watermark against
`Nodes.alloc disk.percent`). Unknown facts stay unknown and are named in `missing`.

| step | rule |
|---|---|
| `device_time_zone` | devices in `other_tz` now, one finding per offset (*Device clock / parser*): the gap sits at a real offset other than the cluster's two runs running; fix names the parser's `date { timezone => "…" }` with an example zone ("Time zones") |
| `cluster` | the setting is `detect`, over half the measured devices sit at one non-UTC offset (*Cluster*): under the majority, "only x % of its devices agree on one offset … so no correction is applied — check the devices' clocks and the parser's date filter; the zone is taken from the majority once 60 % agree" (devices named); once detected, "nothing to set" (0.3.62: the page offers no chooser; the config's `logTimeZone` stays an admin override) |
| `elasticsearch` | ≥ `max(5, 20 % of devices)` late in the same `everyHours` window(s), spanning ≥ 2 `fwd_tag`s (or no `fwd_tag` at all — then named as missing); evidence: devices, windows, days, forwarders, `writeRejected`, `nodesOverWatermark`, snapshots overlapping the windows (named in the fix) |
| `log_type` | devices part delayed now, one finding per late log type (*Log type path*): only that type is late, so look at its own forwarder input and parser, not the device or the network; steady at a time-zone offset → its parser's date filter |
| `forwarder` | late devices share one `fwd_tag` (else `Zone` when no `fwd_tag` exists): ≥ 2 late, ≥ half of that tag's devices, other tags ≤ 20 % late |
| `parser` | same by `parser_tag`, and the late devices span ≥ 2 forwarders |
| `device_clock` | ≥ 80 % of a device's late measurements (after the cluster's zone is taken out) within 3 min of a real UTC offset (60, 120, 330, 345 …), or clock-ahead readings |
| `device_link` | a silence followed by a first reading ≥ 30 min late |
| `unknown` | the rest: "not enough evidence", with `missing` (`fwd_tag`/`parser_tag` on these devices, more measurements) |

Each finding: `{cluster, step, stepLabel, devices[], group: [field, value] | null, why, fix,
evidence{…numbers}, missing[]}`. Group findings claim their devices in the order above (a device
with a time-zone or log type finding is claimed first); the per-device view (`fixes::per_device`) is each
device's first group. No model, no guess. `LOGDELAY_FIXES` `rules` lists nine rows.

**On every board (0.3.62, `mod.rs` `attach_fixes`)**: `LOGDELAY_SUMMARY` and `LOGDELAY_CLUSTER`
carry the kept findings (`findings.json`, the last 7 days as the last run matched them; matched
now when nothing is kept): every `devices[]` row has `fix` — its own finding (`devices: [itself]`),
`null` when no rule matched it — and every `byCluster[]` entry (a cluster answer: top level) has
`fixes`, that cluster's findings most devices first, the cluster's own time-zone finding among
them. This is the one source of every "i" on the page; the UI writes no cause or fix of its own.

## Messages (`logdelay/mod.rs`)

Roles (`auth::required_role`): `LOGDELAY_SUMMARY|CLUSTER|DEVICE|SEARCH|FIXES` → **User**, on
the clusters the caller sees (`visible_ids`); `LOGDELAY_SETTINGS_GET|SET` → **Admin**;
`SET` is refused `forbidden` for a limited admin. Unauthenticated → `unauthenticated`
(`tools/hosted-check.sh`). No data directory → `kind: no_store`.

Common inputs: `from`/`to` `YYYY-MM-DD` local days (default: last `days`, 30; ≤ 1200),
`clusterIds[]` (optional narrowing). Every answer carries `from`, `to`, `now` (ms).

Every row of every `LOGDELAY_*` answer that names a device — `DeviceRow`, `LOGDELAY_FIXES`
`devices[]`, `LOGDELAY_DEVICE` — carries `zone` and `tag1` (the extra columns `Zone` and `tag1`,
read whatever their case; `null` = the device's logs do not say). Both are always among the
extras measured (`Settings::extras_for` adds them to a list that leaves them out).

### `LOGDELAY_SUMMARY {from?, to?, days?, clusterIds?, maxDevices?}` — Main board

```json
{ "ok": true, "from": "2026-10-06", "to": "2026-11-04", "label": "6 Oct – 4 Nov", "now": 1762250000000, "everyHours": 2,
  "clusters": 32, "measuredClusters": 32,
  "totals": { "devices": 1284, "measured": 1270, "onTime": 1238, "noDelay": 1200, "little": 38, "delay": 25, "critical": 12,
              "clockAhead": 0, "otherTz": 2, "silent": 9, "unmeasured": 5, "late": 37, "pctOnTime": 96.4, "pctLate": 2.9, "pctSilent": 0.7, "pctUnmeasured": 0.4 },
  "reduced": [ { "hours": 2, "n": 4 }, { "hours": 4, "n": 7 }, { "hours": 6, "n": 9 }, { "hours": 12, "n": 15 }, { "hours": 24, "n": 23 } ],
  "newlyLateToday": 6, "solvedToday": 4,
  "yesterday": { "newlyLate": 19, "solved": 23, "averageLastedMs": 6600000 },
  "windows": [ { "from": 0, "to": 0, "label": "00:00–02:00", "newlyLate": 2, "solved": 1, "stillLate": 30, "delay": 21, "critical": 9, "complete": true,
                 "measured": true, "lateAt": 28, "criticalAt": 9 } ],
  "days": [ { "day": "2026-11-04", "devices": 1284, "onTime": 1200, "little": 38, "delayed": 25, "critical": 12, "clockAhead": 0, "silent": 9,
              "unmeasured": 5, "started": 19, "solved": 23, "lateHours": 41.5, "medianMinutes": 4.1, "measured": 1270, "complete": true,
              "onTimeAll": 1238, "late": 37 } ],
  "byCluster": [ { "id": "client-a-prod", "name": "client-a-prod", "devices": 412, "measured": 410, "lateNow": 14, "delay": 9, "critical": 5, "silent": 1,
                   "unmeasured": 1, "otherTz": 2, "timeZone": { "…": "Time zones" }, "below": 396, "belowPct": 96.1, "latePct": 3.4, "belowPctPrevious": 95.2, "newToday": 3,
                   "windows": [ { "…": "today's windows, this cluster alone (Late devices over the day)" } ], "fixes": [ { "…": "Finding + stepLabel, most devices first" } ],
                   "yesterdayWindow": { "from": 0, "to": 0, "label": "08:00–10:00", "measured": true, "lateAt": 5, "criticalAt": 1 },
                   "sparkline": [12, 9, null, 14], "sparklineDays": ["2026-10-06", "…"], "worst": { "device": "fw-dc1-07", "minutes": 94.0, "state": "critical" },
                   "levels": { "noDelayUnder": 15.0, "delayFrom": 30.0, "criticalOver": 60.0 }, "lastRunAt": 1762249000000,
                   "counts": { "inLastRun": 401, "now": 412, "inRange": 418, "lastRead": { "…": "as lastRead" } }, "lastRead": { "at": 0, "devices": 401, "pages": 1, "complete": true, "truncated": false } } ],
  "devices": [ "<DeviceRow>" ], "devicesTotal": 1284, "devicesInRange": 1290, "devicesInLastRun": 1270, "devicesTruncated": false,
  "schedule": { "supported": true, "enabled": true, "everyHours": 2, "destination": "builtin", "lastRunAt": 1762249000000, "state": { "…DELAY_SINK state" } } }
```

Added in 0.3.89 (the JSON above keeps its fields). `totals`: `noDelay` (now on time + silent + can't
measure; before, the strict `no_delay` count), `cantMeasure`, `lateBeforeSilent`, `pctNoDelay`,
`pctOtherTz`, `pctCantMeasure`, `noDelayText`, `pctOf`. `onTime` is the strict
count (no clock ahead). `byCluster[]`: `noDelay`, `onTime`, `cantMeasure`, `clockAhead`,
`lateBeforeSilent`, `noDelayText`, the percentages, `notMeasured` (why there is none), `stale`;
`below` / `belowPct` / `belowPctPrevious` are the No delay figures, `null` when not measured.
`days[]`: `noDelay`, `cantMeasure`, `pctNoDelay`, `noDelayText`, `lateBeforeSilent`; `onTimeAll` has no
clock ahead. `windows[]` do not carry a reading past the stale rule. `DeviceRow`: `ownZone`,
`lastEndedWhy`, `lastMeasuredMs`, `measuredUntilMs`, `stale`, `eventField`, `docsCounted` over
`docsCountedHours` — `docsPerDay` is `null` under 24 h of windows (no extrapolation).

Added in 0.3.90 ("Log types"; an older core sends none of it). `totals`, `byCluster[]`, `days[]`:
`partDelayed`, `pctPartDelayed`, `logTypes {total, late, above} | null`. `byCluster[]` and the cluster
answer: `logTypeField`, `logTypeWhy`, `logTypesNotKept`; `byCluster[].worst.logType`. `windows[]`:
`partDelayed`, `partAt`. `byLogType[] {logType, noType, devices, late, above, silent, worstMinutes | null}`,
worst first (at most 500), in the summary and the cluster answer. `DeviceRow`: `stateText`, `types
{total, measured, late, lateNames[], truncated} | null` (`null`: the field is off, or never read by log
types), `partLateMs`, `delayLogType`.

Board figures (0.3.62): the five tiles = `totals` (`onTime` = below the delay line, `delay`,
`critical`, `otherTz`, `silent` with `unmeasured` named under it); *Devices behind* = `days[]`
(`delayed`, `critical`, `solved`) or, for Today, `windows[]` (`stillLate`, `solved`); *Late devices
over the day* = `byCluster[].windows` (`measured`, `lateAt`, `criticalAt`) and `yesterdayWindow`; *By
cluster* = `byCluster` (`timeZone`, a states bar from `below`/`delay`/`critical`/`otherTz`/`silent`/
`unmeasured`, `lateNow` ("30+ min"), `latePct` ("Late share"), `critical`, `otherTz`, `devices`,
`counts.inLastRun`, `worst`, the "i" from `fixes`; every column sorts, most delayed first by default,
the 5 most delayed shown until *Show all N* — then 30 a page with Previous / Next); *Devices* (its own tab) = `devices` sorted by time late until a column heading
is pressed (every Log delay table sorts by any column, remembered in the browser; a state sorts
worst first, "can't measure" last). `sparkline` entries are `null` for a day without totals —
draw a gap, not zero; a window not `measured` is a gap too. `byCluster[].lastRunAt: null` = never measured — say so. `reduced`,
`yesterday`, `medianMinutes` and the percentages are still answered; the page draws no median,
percentile or average.

`DeviceRow` (every device table, every message):

```json
{ "device": "fw-dc1-07", "cluster": "client-a-prod", "clusterName": "client-a-prod", "state": "critical", "nowMinutes": 94.0,
  "medianMinutes": 6.0, "maxMinutes": 212.0, "episodes": 5, "solved": 4, "lateMs": 67200000, "lastStarted": 1762240500000, "lastSolved": null,
  "lateSince": 1762240500000, "docsPerDay": 41000, "lastArrival": 1762250400000, "lastEvent": 1762244760000, "silentSince": null,
  "zone": "dc1", "tag1": "firewall", "inLastRun": true,
  "rawGapMinutes": 424.0, "tzOffsetMinutes": 330, "deviceTzOffset": null, "clusterTzOffset": 330,
  "fix": { "step": "forwarder", "stepLabel": "Forwarder", "why": "…", "fix": "…", "group": ["fwd_tag", "syslog-dc1-02"], "devices": ["fw-dc1-07"], "missing": [] },
  "extras": { "Zone": "dc1", "tag1": "firewall", "fwd_tag": "syslog-dc1-02", "parser_tag": "fortigate-grok" } }
```

`nowMinutes` is the corrected delay; `rawGapMinutes` − `tzOffsetMinutes` = `nowMinutes`
("Time zones"). A `by cluster` row's `otherTz` and `timeZone` are the cluster's.

`nowMinutes: null` with `state: silent|unmeasured` — show "—" / "can't measure". *Last delay:
started → solved* = `lastStarted` → `lastSolved` (`lateSince` set = "still late", or "not solved ·
last measured 14:00" when the device is `stale`; `silentSince` = "no logs since"). *Time late* =
`lateMs`: only the stretches measured (`state::measured_spans`: from a measurement to the next reading, at most `stale_after_ms` of today's schedule), with how long it was measured; `lateAbout: true` where a delay is older than the points kept (that part from start to end, the period's `measuredMs` is `null`). A period's `lastedMs` is from its start to its end; `measuredMs` is how much of it was measured, `spans` those stretches in the range. *Logs a day* = `docsPerDay` (`null` = fewer than 24 hours
counted: the page gives the count and the hours instead). The event time column is headed by the
field the cluster's event time is read from (`fields.eventTime`, a device's `eventField` when the
core names it).

### `LOGDELAY_CLUSTER {clusterId, from?, to?}` — Cluster board

`{ ok, cluster, name, from, to, label, now, everyHours, levels, fields {pattern, device, arrival, eventTime[], extras[]}, timeZone,
lastRunAt, counts {inLastRun, now, inRange, lastRead}, lastRead, totals{…as above}, started, solved, medianNow, medianPrevious, windows[], days[], devices[DeviceRow] }`.
Tiles (0.3.62): the same five counts as the fleet's; `started`/`solved` in the counts line;
`medianNow`/`medianPrevious` are still answered and not drawn. `fixes` = the cluster's findings
(the head's "i"). Footer: `fields` names.

### `LOGDELAY_BOARD {clusterIds?, days?}` — the half-day board (0.3.94, Play's Log delay slide)

Counts only, no device name, so a display link may send it (`PLAY_READS`). `days` 1–14, default 7.
`{ok, now, days, scheduled, windows: [{from, to, complete}], clusters: [{id, name, state, lastRunAt,
levels, devices, onTime, partDelayed, delay, critical, late, silent, cantMeasure, otherTz, newToday,
solvedToday, windows: [n | null]}]}`. `windows` are the 12 hours (local) of the last `days` days that
have begun; a cluster's `windows[i]` is the devices late at its last measurement inside that window
(`measured_late`, the figure of *Late devices over the day*), `null` when nothing was measured there;
in the running window it is the devices late now. `state`: `ok`, `old` (the last run is past the
stale rule), `failed` (the last run did not read it), `never`; only `ok` has a figure in the running
window. `scheduled`: the scheduled measurement is armed.

### `LOGDELAY_LOGTYPE {clusterId, logType | noType: true, from?, to?}` — Log type board

One log type over the devices that send it (0.3.92): `devices[]` is each device's `series[]` row of
that log type (`LOGDELAY_DEVICE`, the same definition) with `device`, `zone` and `tag1`, worst
first; the first `devicesWithPoints` carry their `points`. `counts` is the log type's `byLogType`
row (`null`: not among the worst 500). `devicesTotal` when the list is cut. From memory: a log
type's points are kept `typeDays` (8); `seriesFromMs` says where they begin when the range is
older. A device that has not sent it for a week is forgotten and not listed; `not_found` when none has.

### `LOGDELAY_DEVICE {clusterId, device, from?, to?}` — Device board

```json
{ "ok": true, "device": "fw-dc1-07", "cluster": "client-a-prod", "clusterName": "…", "from": "…", "to": "…", "label": "…", "now": 0, "everyHours": 2, "levels": {…},
  "state": "critical", "nowMinutes": 94.0, "lateSince": 1762240500000, "silentSince": null, "medianMinutes": 6.0,
  "worst": { "minutes": 212.0, "at": 1760891400000 }, "episodes": 5, "solved": 4, "lateMs": 67200000, "latePct": 2.6, "docsPerDay": 41000,
  "lastSilence": 1761720000000, "extras": {…}, "zone": "dc1", "tag1": "firewall", "inLastRun": true, "lastArrival": 0, "lastEvent": 0, "firstSeen": 0,
  "points": [ { "t": 1762250400000, "m": 94.0, "s": "critical" }, { "t": 0, "m": null, "s": "silent" } ],
  "periods": [ { "started": 0, "solved": null, "ended": null, "lastedMs": 9900000, "worstMinutes": 94.0, "worstState": "critical", "lastMinutes": 94.0, "lastState": "critical",
                 "measurements": 11, "pattern": null, "extras": {…} } ],
  "silences": [ { "from": 0, "to": 0, "burstDocs": 6800, "burstMinutes": 90.0 } ],
  "insights": { "peak": { "minutes": 212.0, "at": 0 }, "average": { "minutes": 9.0, "measurements": 360 },
                "longest": { "lastedMs": 37800000, "started": 0, "solved": 0 }, "solvedIn": { "averageMs": 14400000, "solved": 4 },
                "lateMostOften": { "label": "14:00–18:00", "count": 3, "of": 5 } },
  "finding": { "step": "forwarder", "why": "…", "fix": "…", "evidence": {…}, "group": ["fwd_tag", "syslog-dc1-02"], "devices": ["fw-dc1-07"], "missing": [] } | null,
  "clusters": [ { "id": "…", "name": "…", "lateNow": 14, "sparkline": [..], "days": [..], "peak": 23, "peakDay": "2026-10-19" } ],
  "olderMeasurements": [ { "t": 0, "m": 5.0, "s": "no_delay" } ], "olderTruncated": false }
```

Added in 0.3.89: `lastMeasuredMs`, `measuredUntilMs`, `stale`, `stateText` ("late when last measured
10:05, not measured since"), `measuredMs` and `lateMeasuredMs` — `latePct` is late over **measured**
time of the period, `null` when nothing was —, `docsCounted`, `docsCountedHours`, `eventField`,
`ownZone`, `notMeasured`; each period `endedWhy`, `lastMeasuredMs`, `measuredUntilMs`, `stale`.

`points` is the graph (one per run, 31 days held in the tracker; `m: null` = silent/can't
measure, draw no dot); `periods` are the shaded bands and the *Every delay* table (`pattern`
= "Looks like": `"a whole hour off: time zone"`, `"clock ahead"` or null = "—"); `insights.*`
null = not known (no solved period → no "Solved in"). A period with `solved: null` and
`ended` set ended unsolved when its device was forgotten: not open, not "still late", and it
lasted until `ended`. `olderMeasurements` appears only when
the range reaches past the tracker's 31 days (read from the day files, ≤ 20 000).
`not_found` when the device is not in the tracker (forgotten after 7 days unseen).

Added in 0.3.90: `types`, `partLateMs`, `delayLogType`, `logTypeField`, `logTypeWhy`, `typesSinceMs`,
`periods[].beforeLogTypes`, and `series[]`, worst first: `{logType, noType, state, stateText, delayMinutes,
rawGap, eventField, lastArrival, lastEvent, docs, episodes[] (as periods[]), points[] (as points[]), lateMs,
lastMeasuredMs, stale}`; none → `seriesWhy` ("before log types were measured", or `logTypeWhy`). Points older
than `typeDays` (8) come from the day files, the newest days first up to 1 GB of them: `seriesFromMs` says
from when, when that was not all; `seriesPeriodsFromMs` the same for periods cut by number. A log type
dropped since (a week without a log) is listed where the range still has points or periods of it.

### `LOGDELAY_SEARCH {name?, field?, value?, clusterIds?, from?, to?, max?}`

`name` = device name contains (case-insensitive); `field` + `value` = `device`/`src_*` (the device name), `log_type` (any of its log types) or an extra column, `value` with `*`/`?` wildcards, whole value, case-insensitive;
both apply when both given. `{ ok, matches, truncated, clusters[], devices[DeviceRow], from, to }`.

### `LOGDELAY_FIXES {clusterIds?, from?, to?}` (default last 7 days) — Fix board

Without `from`/`to`/`days`, served from `findings.json` (what the last run matched over its
last 7 days, narrowed to the caller's clusters); with them, matched now. `matchedAt` = when.

`{ ok, from, to, now, matchedAt, findings[Finding + stepLabel + clusterName] (most devices first),
devices: [ { device, cluster, clusterName, state, nowMinutes, zone, tag1, step, stepLabel, why, fix, group } ] (worst first),
rules: [ { pattern, step, readFrom, recommendation } ×6 ] }`.

### `LOGDELAY_SETTINGS_GET` / `LOGDELAY_SETTINGS_SET {settings}` — Storage board (Admin)

```json
{ "ok": true, "supported": true,
  "settings": { "levels": { "noDelayUnder": 15.0, "delayFrom": 30.0, "criticalOver": 60.0 }, "silentAfterHours": 2,
                "fields": { "device": "src_hostname", "arrival": "@timestamp", "eventTime": ["event_created"], "extras": ["tag1", "fwd_tag", "parser_tag", "Zone"] },
                "clusters": { "client-a-prod": { "levels": {…}, "fields": {…} } }, "setBy": "Admin", "setAt": 0 },
  "resolved": [ { "id": "…", "name": "…", "levels": {…}, "levelsFrom": "settings|configFile|default", "fields": { "pattern": "logstash-*", "device": "src_hostname.keyword", "arrival": "@timestamp", "eventTime": [..], "extras": [..] },
                  "logTimeZone": "detect|UTC|Asia/Kolkata", "timeZone": { "…": "Time zones" } } ],
  "timeZones": { "toleranceMinutes": 3.0, "majorityPercent": 60, "steadyRuns": 3, "server": "Asia/Kolkata" },
  "schedule": { "enabled": true, "everyHours": 2, "destination": "builtin|history|cluster", "clusters": [], "maxDevices": 20000, "state": {…}, "blocked": null },
  "builtinStore": { "keepDays": 90, "bytes": 123456, "recentDays": 31, "typeDays": 8, "dir": "logdelay",
                    "sizes": { "bytes": 123456, "trackersBytes": 0, "dailyBytes": 0, "dayFilesBytes": 0, "dayFiles": 0, "clusters": 0 } },
  "extrasDefault": [..], "uiCopy": "…" }
```

A limited admin (Zabbix-group scope) gets `settings.clusters`, `resolved` and
`schedule.clusters` narrowed to the clusters they see; `SET` stays full-admin only.

`SET` takes a partial `settings` object (top-level keys replace: `levels`, `silentAfterHours`
1–168, `fields`, `clusters`); refused `bad_request` naming a bad field name or unknown cluster.
The schedule itself (every N hours, destination, clusters) stays `DELAY_SINK_SET` (Admin).

## Report kind `log_delay` (`report/logdelay_job.rs`, `logdelay/report.rs`)

* `REPORT_RUN {kind: "log_delay", clusterIds, period?, mail?, options?}` → one job for all
  the clusters (like `indices`); reads the built-in store only, so it builds under the
  emergency stop. `REPORT_SCHEDULE_GET|SET {kind: "log_delay", …, options?}`: default daily
  07:00 over **yesterday**, subject `Log delay · {period}` (+ ` · N devices late, M critical`
  on the mail), managed keys `UI_REPORT_LOGDELAY_TO|SCHEDULE|AT`. `REPORT_SEND_NOW {kind}` as
  for the other kinds. `GET` adds `options` (in force) and `optionsChoices`.
* **Options** `{ devices: "delayed"|"little"|"all", groupBy: "cluster"|<extra column>,
  columns: [..], sections: [..], xlsx: bool, csv: bool, pdf: bool, top: 1–100 }`. Columns:
  `device, cluster, nowMinutes, level, startedSolved, median, max, episodes, lateTime, docsPerDay,
  arrival, eventTime, eventField, lateSince` and any extra column. Sections: `summary, lateEvery2h,
  windows, dayByDay, topDelayed, fixes`. Unknown names are refused by name.
* **What each figure rests on** (0.3.89): every cluster's *Last read* and its own levels are in the
  Summary sheet and the mail's *By cluster*; a truncated, failed or stale read, or a cluster never
  measured, is named at the top of mail and text and in the **About** sheet (docs/REPORT-TYPES.md
  "About"). Labels say the lines in force ("30–60 min"), or "between the lines" when clusters differ.
  The CSV ends with `last measured`, `event time field` and `note`.
* **Attachments**: `elasticpro-log-delay-<from>_<to>.xlsx` (`elasticpro-log-delay-<YYYY-MM-DDTHH00>.xlsx`
  for an hour) — sheets *Summary* (with a *Zone · tag1* table: devices, late now, above 60 min,
  silent per pair, the most late first; "—" where the logs do not say), *Devices* (chosen
  columns, group column first when not cluster, + Step/Likely why/Fix, and 0.3.90 Log types / Delay is of
  log type / Time part delayed, in the CSV at the end), *Every N hours*, *Day by
  day*, *Log types* (0.3.90, where a cluster is read by them: one row per delay period of a log type in
  the range — cluster, device, log type, state, delay now, started → solved, lasted, worst; a report of
  all devices also lists the log types without one; at most 200 000 rows, said when cut), *Top
  delayed*, *Fixes* — and `…-devices.csv` (the Devices sheet).
* **Zone and tag1 everywhere**: the Devices sheet and the CSV always carry `Zone` and `tag1`
  (added after the cluster when the chosen columns leave them out); *Top delayed* has both
  columns; *Fixes* names the zones and tag1s of each finding's devices; the mail's *Top delayed*
  has both and its Summary a *By zone and tag1* table (12 pairs, the rest named as in the
  attachment). *Every N hours* and *Day by day* are counts per time window over all devices
  (no device rows): they are not split by zone.
* **Part delayed** (0.3.90) has its own figure beside Late in the Summary, the mail's tile and tables,
  *Every N hours* and *Day by day*, and is in the device list of a "delayed" report; *Top delayed* lists
  fully late devices alone. A cluster not read by log types is named with the reason in *About*; its
  cells say "not read", never 0.
* **No measurement in the period** (an hour between two-hourly runs, a range before the first
  run): the mail and the text say so at the top; the figures shown are the devices' states now.
  **PDF: not built** — there is no PDF writer in the tree; `pdf: true` round-trips and the
  job's `warning` says so.
* **Mail**: `multipart/alternative` text + HTML inside `multipart/mixed` with the files
  (`mail::message_parts`; the volume kinds still send plain text). HTML sections follow the
  Mail board: Summary tiles, *Late devices every N hours* (bar per window: red late, green
  under), *Every N hours* table, *Day by day · last 7 days*, *Top delayed*, *Recommended fixes*
  (top 3 that are not "unknown"), *Open the full report* when `UI_PUBLIC_URL` is set in
  config.txt (`<url>/#/reports/log-delay`, which opens the Log Delay page since 0.3.60). Tables and inline styles only. A state has one
  colour everywhere (`report::state_colour`, owner 2026-11-24): critical light red, delayed light
  yellow, on time light green, part delayed white with a yellow edge, another time zone violet, silent and can't measure grey — with dark
  ink and the word always written.
* Period days are local days; `yesterday`/`last7`/`previousWeek`/`previousMonth`/`{from,to}`
  as every report, and **`lastHour`** (this kind only): the whole server-local hour before now.
* **Hourly** (this kind only; `REPORT_SCHEDULE_SET {kind: "log_delay", schedule: "hourly", at}`,
  `JOB_CREATE {report: "log_delay", schedule: "hourly", …}`, `UI_REPORT_LOGDELAY_SCHEDULE=hourly`):
  every hour, at `at`'s minute past it (`00:10` = ten past), over the whole local hour before —
  next to the daily and monthly schedules (a created schedule each). The period carries `hour`
  (its start, epoch ms) beside `from` = `to` = its local day; its key `<from>..<to>@<hour>` is
  remembered so an hour is sent once, restart or not. *Collect now* for it is *Fetch now* (the
  measurement), then *Send now* (`REPORT_SEND_NOW {kind: "log_delay"}` sends the hour before
  now). The device rows, periods and time late are measured over the hour; with the
  measurement every 2 hours (the default) every other hour has no measurement and says so — set
  *Every (hours)* to 1 for an hourly report with a measurement in every hour. The other report
  kinds refuse `hourly` and `lastHour` (`bad_request`).

## Reports — date-wise, weekly, trend (0.3.106; `logdelay/late.rs`, `logdelay/late_io.rs`, `report/late_job.rs`, `report/late_xlsx.rs`)

Log Delay › Reports. Everything here is read from the built-in store's day files: no cluster is
asked. The definitions are in one place each, `logdelay/late.rs`:

| Quantity | Definition |
|---|---|
| IST day | 00:00–24:00 Asia/Kolkata (`day_bounds`), whatever the server's zone. Dates are written dd-mm-yyyy (`dmy`). |
| week | Thu 00:00 → Thu 00:00 IST (`week_of`, `week_bounds`). |
| late reading | `late_minutes`: a reading in state `delay` or `critical` by its **corrected** minutes (`delay_minutes`, what the Live tab shows), or one in state `other_tz` (another zone the measurement could not correct) by its raw minutes when they reach the cluster's delay line. A negative raw (a device stamped ahead) never does. A delay or critical reading with no corrected minutes is neither late nor on time. Uses the stored state, so a device on time is never listed. |
| delay_min | The **average** of the day's late readings of one device and log type, in corrected minutes. An other-zone device's readings are a **row of their own** with raw minutes (e.g. 330.059), never averaged with corrected ones. The level (Delay / Critical) is the average classed by the cluster's levels (`level_of`). A device read at 40 corrected minutes on a zone offset of 330 (raw 370) is 40, Delay. |
| event_created | The event time of the day's newest late reading (the log type's own when it has one), IST — only when it was read from the cluster's event field (the first of `event_time_fields` that is not an ingest time). An event time from a fallback field (`ingested_time`, when the log was stored) shows —. |
| rows | Only devices late that day (one row per device and log type). The order is longest delay first. Capped at `MAX_ROWS` (20 000) in an answer; the .xlsx has every row. |
| company, branch, device_ip, device, device_status | The fields of that name in the logs (`REPORT_FIELDS`, read with every measurement since 0.3.106). "—" when absent. Readings from before 0.3.106 do not carry them: the answer counts them (`linesBeforeFields`) and the footnote and About sheet say so. |
| devices late (tile) | Distinct (cluster, device) with a row that day. Delay and Critical count each device once, by its highest row. Over a week: distinct devices, each by its highest level in the week (not device-days). With no cluster measured the tile is — ("not known"), never 0. |
| measured / partly / not measured | `coverage`, the one definition the tiles, the trend, the workbooks and the mail use. **Measured:** readings that day, and under `PARTLY_FAILED_PCT` (20 %) of its scheduled tries failed. **Partly measured:** readings, but 20 % or more of the tries failed — its late devices are listed, it is not counted as measured, and the page and workbook name it with "measured in 3 of 24 runs" and why the rest failed. **Not measured:** no reading. A week: measured every day begun = measured; none any day = not measured; else partly. |
| not measured | A cluster with **no reading at all** in the period. It is listed at the end (and below the table in the workbook) with its tries (`<cluster>/t/<day>.ndjson`, recorded since 0.3.106), the failures, the last error's reason, its code and the fix (`jobs::detail::what_to_do`). It is never counted as zero late. The reason is from what was recorded **that day**: the switches (log delay off, not a target, not armed) as the report timer recorded them (`logdelay-reports/facts/<day>.json`), never today's settings for a past day; "reason not recorded" when nothing was kept; "past the 90 days kept" for an older day; "not measured yet today" for today before its first run. |
| delay % | devices late ÷ devices measured in the window (`delay_pct`). **null ("no data") when nothing was measured**, never 0 %. A device counts as measured or late in a window when any of its readings falls in one of the window's IST hours (`Masks`, a bit per hour). |
| trend word | The last 4 days' average delay % against the 4 days before: rising or falling at ±0.5 points, steady otherwise. With fewer than 2 known days in either half the word is not given (—). |
| final | `late_io::final_day`: the IST day ended 40 minutes or more ago **and** no measurement run begun before its end is still writing (each run leaves a marker in `logdelay-reports/inflight/` while it writes; a marker older than 6 h is a stopped process's and is not believed). Only a final day's digest is kept, and only a final period is built by the schedule. |

**Digests.** A final day is read once into `<cluster>/digest/<day>.json` (the late aggregates, and the
bytes read of each day file) and `.masks.json` (the hourly bits). Its step counts are kept in `steps.json`
and its week counts in `weeks.json`. If a day file grows after (a line written late), the new part is
read: a line of that day has the day read again; lines of other days leave the digest as it is. Today is
read incrementally (only the lines added since the last look). A digest is rebuilt when the cluster's
delay level changes. The trend's answer spends at most 8 s reading days it has no digest of yet; any days
left are `pending`, shown as "still being read" (a cluster's devices as "pending"), never zero. The report
timer digests two days per cluster per minute, while nobody is waiting. Digests are pruned with the day
files (90 days).

**Timeouts and tries (0.3.106 raised the defaults).**
- `ELASTICPRO_LOGDELAY_PAGE_TIMEOUT_SECONDS` sets the time limit per page read: **300 s** by default (was 120), 30–600. One request is still bounded by the gate's `ELASTICPRO_ES_MAX_TIMEOUT_MS` (115 s by default): raise that too for a page to wait longer than 115 s.
- A page is tried 3 times.
- A cluster that failed is tried again on its own: `ELASTICPRO_LOGDELAY_RETRY_MINUTES`, **`5,30,90`** by default (was `5,30`), so each slot has four tries. Up to four waits, each 1–120 minutes; an entry left out (not a number, out of range, past the fourth) is named as a warning in every measurement run's note on the Jobs page.

### Schedule (hosted; jobs `logdelay.report.datewise`, `logdelay.report.weekly`, worker)

- Date-wise: at 01:00 IST, the day before. Weekly: Friday 01:00 IST, the week that ended Thursday 00:00. Each only once its period is **final** (above): a run still writing holds the build until it ends.
- The first tick after an upgrade only records where the schedule starts, so no build and no mail. **Mail starts only if the log delay report's mailed schedule (Reports › Exports & schedules) is on and has recipients**; otherwise each file is kept with "not mailed" and why.
- A period is marked handled **only once its file is kept** (the entry and the mark are one write). A build that fails is tried again after the retry waits (5, 30, 90 min, then every 90 min) and the run is Failed on the Jobs page with the next try's time.
- Periods missed while the server was down are built, oldest first, one per minute, back to `CATCH_UP_DAYS` (7 days). Each is "built late" (its mail says "Built late, at HH:MM IST"). Older ones are named in the run's note, to build by hand.
- The mail's state is kept apart from the build (`mail {status: pending|sending|sent|failed|off, attempts, nextAt, at, to, error}`). Each try is written to the list **before** the send, and claimed with a marker only one process can create (`logdelay-reports/mail/<id>.<try>`), so a restart or a second process never sends one try twice. A failed mail is tried again after the retry waits; the run is Failed while the mail fails, though the file is kept. A try cut off mid-send (the process stopped) may have gone, so it is not sent again and says so. Since 0.3.108 the send goes stage by stage: a failure before the message begins to go (MAIL FROM, RCPT TO, DATA) is "not sent" and is tried again; once it began, only the server's 4xx/5xx refusal of it is "not sent" — no answer in time, or a connection that ends or breaks before the server's answer, may have gone and is not sent again. A try whose marker could not be written sends nothing: the mail stays pending with why and is tried again 5 minutes later (`nextAt`), and the run that met it ends Failed with "mail not tried". Since 0.3.109 each such try in a row waits twice as long as the one before, up to 2 hours (`notTried` counts them; for each waiting mail about sixteen failed runs in the first day — at 0, 5, 15, 35, 75 and 155 minutes, then every 2 hours — and twelve a day after), and a try still "sending" after 15 minutes with no marker never began: it goes back to pending as not sent, never "may have gone".
- Subject and text say "no cluster measured" when no cluster in the period was measured — never "0 devices late".
- Kept in `<data>/logdelay-reports/` with `index.json` for 90 days (`KEEP_DAYS`). This is separate from the report queue's 7 days.
- **An `index.json` that cannot be read stops every write**: nothing is built, kept or mailed, and the list answers `index_unreadable`; the file is left as it is. An admin who sees every cluster rebuilds it from the kept files' names (`LOGDELAY_REPORT_REINDEX`, All reports › Rebuild the list): the unreadable file is set aside as `index.json.unreadable-<ms>`, the entries' clusters and figures are not known (only people who see every cluster get them; figures show —), and the schedules start again from now.
- A scheduled file covers the log delay report's mailed schedule's clusters.
- "+ Generate new report" (operator, not limited to some clusters; hidden from others) builds and keeps any day or week, every cluster. It is never mailed. A period not final is built "**so far, until HH:MM IST — not final**": the workbook's first row and About sheet say so, the file name ends `-so-far-HHMM`, and it never gives the period a Built pill or a calendar dot (the schedule still builds the final one). In a split deployment it is forwarded to the worker (`/run`).

### Messages (auth.rs: reads a user's on the clusters they see)

- `LOGDELAY_REPORT_DAY {day?: YYYY-MM-DD|DD-MM-YYYY, clusterIds?}` (yesterday by default; a day not begun is refused) returns `{day, date, tiles {devicesLate, devicesMeasured, delay, critical, criticalOtherTz, clustersMeasured, clustersPartly, clusters}, rows [...], rowsTotal, notMeasured [{cluster, name, when, days, tries, failed, reason, code, todo}], partly [same], perCluster [{cluster, name, measured, coverage, runs, lateRows, devicesLate}], linesBeforeFields, levelsText, built {id, at, by, scheduled} | null, builtPeriods [...], today, settled, until, indexError}`. `built` and `builtPeriods` count only final builds whose file is kept and whose clusters the caller all sees. `settled` is `final`; `until` (`HH:MM`) when not.
- `LOGDELAY_REPORT_WEEK {week?, clusterIds?}` (any day of the week) returns `{week, label, tiles, days [{day, date, label, devicesLate, delay, critical, clustersMeasured, clustersPartly, notMeasured, partly}] (the days begun), byDay [...], byDevice [... daysLate, weekAvg, highest, highestOn], rowsTotal, devicesTotal, notMeasured, partly, perCluster, levelsText, built, builtPeriods, settled, until}`.
- `LOGDELAY_TREND {step: 2h|6h|12h|day|week, days: 1..90, series?: [ids ≤ 8], detail?: id, clusterIds?}` returns:
  - `table` [{id, name, devices, coverage, runs, h2, h6, h12, today, yesterday, week, lastWeek, trend, days[8]}], highest on the last day with data first. Each window is `{late, measured, pct|null}`; `devices` null = not read yet (pending); `coverage` and `runs` are today's (`coverage`; null with `devices` when not read yet), and a partly measured cluster carries a "partly" pill naming its runs (the trend workbook's *By cluster* sheet says the same after its name).
  - `series {step, points [{from, to, label}], clusters [{id, name, values [{…}|null]}]}`. The four highest on the last day with data are used when no series is named.
  - `detail {row, topToday, lateToday}`, `pending` and `levelsText`.
- `LOGDELAY_REPORT_XLSX {report: datewise|weekly|trend, day|week | step+days+series, clusterIds?}` returns `{name, mime, base64, partial}`. Only .xlsx exists: there is no csv anywhere.
- `LOGDELAY_REPORT_LIST` returns:
  - `schedules {datewise, weekly: {job, hosted, paused, nextAt, last, mail, failing {period, attempts, nextAt, error} | null}}`.
  - `reports [...index entry (mail, partial, until, late, rebuilt), fileKept, mayDownload, builtAtText, untilText]`, newest first, only those whose clusters the caller all sees. A rebuilt entry's clusters and figures are null.
  - `fileKept: false` means the file is gone (pruned or removed) and gets no Download.
  - `notListed: [clusterId]` (0.3.109): the report's clusters that are no longer in the cluster list (a Zabbix host gone, or no sync since the start). The row says "also covers …" so All reports and Date-wise agree on what a file holds. Since 0.3.110 "listed" means listed, not polled: a cluster switched off, or a Zabbix host whose password could not be read, is in the list (Config › Clusters, Config › Zabbix) and is not named.
  - `index_unreadable` when the list cannot be read.
- `LOGDELAY_REPORT_FILE {id}` returns base64. The caller must see every cluster in the file. If the file is gone the answer is `file_gone`.
- `LOGDELAY_REPORT_GENERATE {report, day|week}`: Operator. It builds and keeps the file, and returns `{report: entry}`.
- `LOGDELAY_REPORT_REINDEX {force?}`: Admin, not limited. Only when the list cannot be read (or `force`). Returns `{found}`.

### Workbooks (`report/late_xlsx.rs`)

- Date-wise: sheets *Date-wise* (the eleven columns; below the table, the clusters not measured and partly measured) and *About*.
- Weekly: sheets *By day* (the same lists below it), *By device*, *Day by day* (with the clusters partly measured and not measured each day) and *About*.
- Trend: sheets *Delay %*, *By cluster* and *About*. A cluster whose devices were not read yet reads "pending", never 0.
- A period not final has a first row "SO FAR, until HH:MM IST — not final", and its About says so.
- Dates are real dates formatted dd-mm-yyyy and delay_min is a number with three decimals. Delay cells are yellow and Critical cells red.
- The About sheet holds:
  - the definitions above, and the levels the figures are by (each cluster's own);
  - who built the file and when (and "built late" for a missed run caught up);
  - the clusters it covers, and why those: the schedule's list ("The log delay report's clusters"), "Clusters you can see (N of M)" for a person limited to some, the clusters chosen, or every cluster — only those actually in it, by name;
  - the clusters measured, partly measured and not measured.

## Not built / notes for the UI agent

* Elasticsearch-side retention (ILM) — the store owner's; documented above.
* PDF attachment — no writer in the tree.
* "Each cluster's own index" (Storage board, second option) is the existing `cluster`
  destination: one sink cluster receives every measured cluster's records. Per-client
  splitting is not built; the recommended destination is the dedicated store, the default
  for a fresh config stays `cluster` (an existing file keeps working).
* `HISTORY_QUERY stream:delay` and `DELAY_SINK_GET` are unchanged in shape; `DELAY_SINK_RUN`
  answers `opened`, `solved`, `destination` as well.
* The measurement now writes **every** device of a run (silent and can't-measure included);
  `measured` in `DELAY_SINK_RUN` counts rows written.
* `DELAY_SINK_RUN` answers `read` (devices read), `pages`, `window {from, to}`, `maxDevices`,
  `truncated` (cluster ids cut at the cap), `scope` and `note` beside `measured`.
* **Hard limits** (Elasticsearch's, not ours): `search.max_buckets` (65 536 by default) is per
  answer, and a page is at most 1000 device buckets with one `top_hits` each — far under it;
  `index.max_result_window` and `max_inner_result_window` do not apply (`size 0`, `top_hits 1`);
  a device name longer than the keyword's `ignore_above` is in no aggregation (counted in
  `noDevice`, never listed); a page is asked within 120 s (`collect::PAGE_TIMEOUT_MS`). The
  ceiling is ours: 100 000 devices per cluster per run, said when reached. The tracker keeps 31
  days of points per device in memory: 25 000 devices at a 2-hour interval is about 9 million
  points (some 300 MB) — the next thing to make smaller if fleets that size are measured.
* One run at a time (docs/JOBS.md): `DELAY_SINK_RUN` while a run goes — the timer's or another
  person's — answers `{ok: false, kind: "already_running", runId}` and measures nothing. Every
  run, the timer's and the pressed ones, is in the run log (`JOBS_LIST`, job `logdelay.measure`).

## The Log Delay page (UI, 0.3.60; redesigned 0.3.62)

The boards moved from Reports › Log delay to a top-level page of their own, **Log Delay** (it was
*Logs & Delay*, the live tail and the in-browser delay view). Reports › Log delay is a link there.
In 0.3.62 the page took the approved redesign: four tabs, the three configured levels and nothing
else (no little-delay band, no median, percentile or average anywhere), an "i" on every row.

| route | view | |
|---|---|---|
| `#/log-delay` | **Dashboard**: the fleet (Main board) — the figures' time ("as of 14:02", which clusters are older or were not measured), five count tiles (No delay with its split, N–M, Above M, Other time zone, Silent; each opens Devices on that level; a cluster never measured has no tiles, charts or bar, only why), the three chart panels over the period, *By cluster* with a states bar and an "i" per cluster, *Late devices over the day*, the clusters the last run did not measure | `ui/js/logdelay/boards.js` |
| `#/log-delay/cluster/<id>` | one cluster (Cluster board), under the Dashboard tab: the same tiles and chart, its devices (the delayed ones until *Show all devices*) | |
| `#/log-delay/summary[/<cluster>]` | **Summary** (second tab; the fleet view of Reports › Log delay before 0.3.60, back on the owner's word): four tiles from `totals` (total devices; with delay at the last run, split by the two late levels; No delay and its split in devices; the No delay share with its split, and delayed), *Delay reduced* (`reduced`, 2 h to 24 h, green bars), *Day by day* (`days[]` stacked: No delay, the delay band, above the critical line, another time zone; at least the last 7 days — `dayChartDays`: a shorter page range asks one more `LOGDELAY_SUMMARY` for the 7 days ending today (`maxDevices: 1`), a Custom range of 7+ days is its own days; the header says which ("Last 7 days · 11 Nov – 17 Nov"); each tick its own date; only this card widens) and *Delayed devices by cluster* (a ring per cluster from `byCluster` `delay`/`critical`/`latePct` — All clusters first, then worst first, never measured last as an empty ring; a ring opens the cluster on Dashboard; its arcs are the states' colours: red above the critical line, yellow the delay band, green No delay — until 0.3.88 a ring above 2 % delayed was red whole). One cluster chosen: its tiles, its days, its own ring. Documents without a device name: one summed line under the cards, not a note per cluster. The core's totals for every zone: no time-zone chip on this tab | `ui/js/logdelay/summary.js` |
| `#/log-delay/devices[/<cluster>]` | **Devices**: the delayed devices of the period (the delay band and above the critical line) until *Show all devices* (never remembered, each visit starts on the delayed ones), a search box, level chips with counts over every device (a level that is not delayed shows every device's set; a chip pressed again lets go), zone and tag1 selects, CSV; each row ends in "i" and *Open in logs* | |
| `#/log-delay/device/<cluster>/<device>` | one device (Device board) beside the short list of its cluster's devices (the delayed ones; a device opened by a link that is not delayed is listed too, with a line saying why): facts (no median), the Recommendation (the core's finding — the same words as the row's "i"), the graph, every delay. A device not measured since is said to be "late when last measured …, not measured since" — never still late; the graph ends at its last measurement (hatched after it), a window without a measurement is a gap | |
| `#/log-delay/live[/<cluster>[/<device>]]` | **Live** (Live Watch and Live logs as one tab since the merge; see *Live* below): "Delayed now" — the cluster chosen in the top bar measured from the browser on **Fetch**, one device watched — above "Logs", its documents on **Search**. Nothing runs until pressed. `#/log-delay/watch` (the old Live Watch) opens it; a device address puts the device in the Logs filters and waits for Search | `ui/js/logdelay/watch.js`, `ui/js/logdelay/live-logs.js` |

The old addresses open the matching view (`ui/js/reports/route.js` `movedPath`):
`#/reports/log-delay[/…]` (the mail's link), `#/logs` (Live), `#/log-delay/watch` (Live) and `#/log-delay/fixes[/<cluster>]`
(the Recommended fixes tab, gone in 0.3.62: Devices).

### Log types on the page (0.3.90)

Drawn only where the core says them (an older core, or a cluster whose mapping has no `log_type`: the
page is as it was, and the cluster's board says "Not measured per log type: log_type is not in the
mapping" — the figure is "—", never 0). Words and arithmetic: `ui/js/core/log-types.js`; the rule
`delay-levels.js` (`stateFromTypes`, `figuresOfType`: the core's `State::of_types`, `device_by_types`).
Log types are the logs' own text: text nodes only, and a real "(no log type)" is written “(no log type)”.

* **Part delayed**: a yellow outline pill, drawn in the yellow let through, never red or solid yellow. A
  sixth tile (Dashboard, cluster, Summary) with its devices and the log types late; its own arc, bar
  part, filter chip and line in the percentages. Neither Delayed nor No delay.
* **Lists**: a *Log types* column after the state ("1 of 3 late: threat", the rest in the title);
  *Delay now* is the worst late log type's, named in its title (`delayLogType`); *Time late* with "part
  late 2 h 10 min" beside it. CSVs: `log_types`, `log_types_measured`, `log_types_late`,
  `late_log_types`, `delay_log_type`, `part_late_ms` (blank: not measured).
* **A device** (`ui/js/logdelay/device-types.js`): a headline ("1 of 3 log types late: threat — the other
  2 are on time"; with more log types than were read it says so), the graph with a line per log type
  (six at most, worst first; a chip per log type draws or drops its line, the rest behind "+N"; light
  green, blue, pink and orange lines, dashed from the fifth — a line's colour says which log type, never how bad),
  every log type's delay at a measurement under the pointer and by the arrow keys ("threat 46 min ·
  traffic 2 min"), starts and solves in the line's colour, the measurements before log types in grey.
  *Log types of this device*: one row each, its *Open in logs* narrowed to that exact value
  (`?log_type=`) or to the documents without one (`?no_log_type=1`). *Every delay* has a Log type
  column: "whole device", "whole device, before log types were measured", or the log type. Measurements
  not read (`seriesFromMs`), periods not all kept (`seriesPeriodsFromMs`) and log types not kept
  (`logTypesNotKept`) are said. *Search by* has `log_type`.
* **A cluster**: *By log type* — devices, late, above the critical line, no logs, worst delay; ten rows
  until *Show all*.
* **Live**: the same search carries the log types (`types` and `no_type` under each device; no second
  request); part delayed devices are in *Fetch delayed devices*, after the delayed ones. Logs has a
  `log_type` filter and column where the cluster has the field.
* **The alert** `log-delay`: "… · 2 part delayed (log types: threat, audit)" beside the delayed devices,
  which alone decide its level; part delayed devices on their own are a warning. It rests on the newest of
  the browser's measurement (Live, Play; good 2 hours) and the server's own last run (`loadServerRuns`:
  `LOGDELAY_SUMMARY {days: 1, maxDevices: 1}` at most every 5 minutes for a signed-in person, never a
  display link; `byCluster` as sent, "as of last run 14:02 GMT+5:30", good until the next run is due and
  the core's grace is over, never once it is `stale`). An older one never replaces a newer one, but a server run by log types stands over a newer measurement without them (Play's). The Overview card
  says them too. The Live report (.xlsx) has a *Log types* sheet.
* **Play** asks for no log types: its display links' search is unchanged and reads the newest document.

### Live (the merged Live Watch and Live logs)

One tab, **Live** (`#/log-delay/live`), approved on the plan canvas: Dashboard · Summary · Devices ·
Live. **Nothing is fetched by default** — no preflight, measurement, log search, live tail or
re-measure is sent on arrival, on a tab change, on a range change or by a timer; the empty states
say so ("Nothing fetched yet … Nothing runs until you press it.", "Nothing searched yet …"). The
time range is `LIVE_RANGES` (5m … 12h; no Custom, no From/To since 0.3.105). The title bar's core Fetch now is not
drawn on Live (Live's Fetch is the browser's).

* **Delayed now** (`ui/js/logdelay/watch.js`): head "Delayed now" with what is shown ("4 of 412
  devices · mock-lab fetched 14:02 · last 1 hour", or "… · not fetched"), an "i" about the view
  (the 500-devices-per-cluster limit), **Fetch** — a split button whose main part runs the choice
  last made and whose ▾ offers *Fetch delayed devices* (the default: devices at the delay level or
  above), *Fetch all devices* (every device that sent logs in the range) and *Fetch all devices in
  cluster* (also the devices silent in the range: the 7 days before it, `buildSeenSearchBody` /
  `measureSeenIn`, one terms aggregation with a max, no documents; such a device is a silent row,
  no delay figure) — *Report (.xlsx)* and *Schedule…*. Fetch measures **only the cluster chosen in
  the top bar** (a preflight, then one aggregation; `FAN_OUT` 3 at a time, aborted on leaving).
  With **All clusters** chosen it sends nothing to Elasticsearch and shows a warning instead:
  every cluster would be searched from this browser, and the server already measures every
  cluster on its schedule — interval and last run as the core says them (`scheduleOf` on one
  small `LOGDELAY_SUMMARY`: "every N h, last run HH:MM", "interval not known yet", or that the
  server does not run it / it is switched off) — with *Open Dashboard*, *Pick one cluster* (the top
  chooser) and *Fetch N clusters anyway*, the one way to start it. The list is delayed first
  (critical, delayed, clock ahead, silent …), columns Device · (Cluster, when several) · zone ·
  tag1 · the address field · Delay now (a bar against the worst in the table, and the minutes) ·
  Level · "i" and **Watch**. A cluster that could not be measured is named in a coverage card.
* **What a Fetch did not read is said** (`answerGaps` in `core/log-delay.js`): shards that failed, a
  search that timed out, or more devices than the limit — a banner above the list, beside the count
  and in the CSV; no device is called silent from an answer that was cut. The CSV holds the rows
  shown, with the filter and the zone in its notes.
* **Watch** on a row draws the device strip at the top of the Logs card — Delay now (the
  measurement's), Late since (the core's store, one `LOGDELAY_DEVICE` read; "not known" when the
  store has not seen the device), Measured — with **Re-measure** (the measurement's own search,
  that one device named; only on press), *Device details ›* and *Stop watching*, and narrows the
  Logs filters to the device (its name in the device field, an address in the address field). No
  search is sent until Search or Re-measure.
* **Logs** (`ui/js/logdelay/live-logs.js`): head "Logs" ("Logs · fw-core-02" when watching), the
  cluster, the filter in words and the zone the times are in; *Start live tail* (off until pressed;
  searches again every refresh interval until stopped; not for a custom range) and *Export CSV*.
  The tail **stops by itself** (0.3.77): when the Live tab or the page is left (another tab, another
  page, `pagehide`), and after `IDLE_MS` — three minutes, `core/activity.js`, the same idle the menu
  rail folds on, one listener set for both — with no mouse, key, wheel or touch anywhere in the
  app; then the card says "Live tail stopped after 3 min without activity · Start again". Browser
  checks shorten it with `window.__EP_TAIL_IDLE_MS` (the rail's is `__EP_RAIL_IDLE_MS`).
  Filters: Source (the tenant in the index name), the device field, the address field, tag1 and a
  Query — **Search** sends one search, nothing before. The field names are the cluster's configured
  log fields (`logFilterFields`: `delayFields.device`, the address field where `deviceFieldsFor`
  looks an address up — the first address-like context field, else `src_ip` — and tag1); a filled
  filter whose field the indices do not map (one `_field_caps`, on the first Search that needs it)
  is refused in words and nothing is searched. A value is one exact value (quoted), a pattern with
  `*`/`?`, or for the address an `a.b.c.d/n` range (`logFilterClause`). Then the documents over time
  (a time axis) and the table Arrived · Event time · src_hostname · src_ip · tag1 · (log_type) · Delay · Message;
  a row opens the whole document. With All clusters chosen the card follows one cluster, picked in
  its Cluster select.

* **The title bar** carries the name, the tabs and, at the right end, **Fetch now**
  (`ui/js/logdelay/fetch-now.js`): a split button. The main click re-measures the late devices
  (`devices: "late"`, named with the configured level: "30 min or more behind") of the cluster on
  screen; ▾ offers *Late devices* / *Whole cluster* (`devices: "all"`, silent devices too) and ends
  in a non-clickable note "Automatic · every 2 h, all devices / last … · next …". Progress shows on
  the button ("3 of 8…" and a thin fill); what finished or was refused is a toast — nothing sits
  beside the button. With All clusters it asks to pick one (`fetchNowAllowed`). The device board's
  *Fetch this device* uses the same path (`fetchNowPress`).
* **The cluster is the app's one chooser**, in the top bar (`#cluster-select`): the page has no
  cluster select of its own (the owner, 2026-11-14: two controls for one choice). The chooser moves
  the address — All clusters → the fleet / every device, one cluster → its board / its devices, on
  the tab open — and an address that names a cluster (a By cluster link, an alert, a bookmark, Back)
  moves the chooser (`pages/log-delay.js reconcile`, the shell's `select-cluster`). The tabs link
  to the chosen cluster's views. Live reads the chooser itself: its Fetch measures the cluster chosen.
* **One tools row** under the bar, every control on one line at 30 px: at the left the time-zone
  chip (below) or, on Live, the zone the times are in; at the **right end** the **time range**
  behind its toggle — a clock and the range chosen ("⏱ 1h ▴", a button with `aria-expanded` and
  `aria-controls`), which folds the group away to that chip ("⏱ 1h ▾") and shows it again; the
  choice is one for every tab, kept per browser (`elasticpro.logdelay.rangeShown`, read in a
  try/catch; shown until folded; 0.3.77). The range is one
  button group, in two sets that each keep their own choice (`core/log-range.js`; default 1h for
  both, remembered per browser in one entry `{boards, live}`; on the boards Custom opens From /
  To in the server's zone and Apply). **The boards** (Dashboard, Summary, Devices, the cluster and device
  views; `BOARD_RANGES`): `30m · 1h · 2h · 4h · 8h · 12h · More ▾ · Custom`, *More* a menu of
  `1d · 3d · 7d · 15d · 30d · 60d` — whole local days ending today (7d is today and the 6 days
  before; 1d is Today) — the button reading the day range chosen ("7d ▾", pressed). **Live**
  (`LIVE_RANGES`, measured from the browser, so nothing longer):
  `5m · 10m · 30m · 1h · 3h · 12h` and nothing else — no Custom, no dates (the owner, 0.3.105; a
  Custom kept for Live by an earlier release reads as the default, 1h). A 30d board never becomes
  a 30-day live measurement.
  A range kept from before there were two (one `{id}`) seeds both, each read in its own set: the
  shortest range that covers as much, else the set's longest (a 5m board is 30m, a 7d live tab is
  12h), said nowhere. Live reads its range as minutes; the boards ask the store
  for the local days theirs touches (`from`/`to` `YYYY-MM-DD`, so a window inside one day is
  Today's measurement windows; 60d is far inside the core's 1200-day limit, and a custom range
  over it is refused at Apply, not sent) and, where the window is after the last scheduled run,
  say so in words ("No scheduled measurement in the last 30 minutes — last run 11:40"), never
  zeros; the fleet board's *Send now* covers those days (since 0.3.78 the boards have no *Build report* or *Report covers*: Config › Reports' *Download now* builds a report, with its own clusters and period). Summary's *Day by day* is a day range's own
  days from 7d up (7d, 15d, 30d, 60d), and the last 7 days for anything shorter. The **time zone** chip — never a chooser
  (the owner's rule; Edit cluster › Log time zone stays an admin override in the config), and no
  counts in the chip: "Time zone +05:30" is the majority zone of the devices in view
  (`timeZoneChipText`). **It is drawn only when it has a zone to say** (`zoneChipShown`, 0.3.77): a
  device in view whose cluster zone is set or detected, or the zone filter on. "Not detected" on
  every cluster is the normal state of logs stamped in UTC whose newest documents arrive more than
  `TOLERANCE_MINUTES` (3) after their event, or of devices that do not agree — no single offset,
  UTC included, holds `MAJORITY_PERCENT` of the measured devices for `STEADY_RUNS` complete runs —
  and then nothing is corrected, so a chip that only ever said "not detected" was noise (the owner
  saw it on every cluster). The per-cluster state stays in By cluster's *Time zone* column
  ("not detected · 41 % agree"), and the setting in Config-Management › Clusters › Edit cluster ›
  Log time zone. **The chip is the
  button** ("Time zone +05:30 ▾", `aria-expanded`): it opens the zones with their device counts, majority first — "+05:30 · 24 devices · majority",
  "+08:00 · 16 devices", "not detected · 6 devices · under 60 % agree, no correction"
  (`devicesByZone`; a device's zone is its own steady offset when it sits in another zone, else
  its cluster's detected offset, `zoneOfRow`). Esc and a click outside close it. **A zone is a
  filter**, kept in the address like the other filters (`?tz=480`, `?tz=none`; `tzOfHash`,
  `ldHash(view, cluster, device, {tz})`): every view follows it — the tiles and By cluster are
  counted from the devices in that zone (`tileCounts`, `matchesZone`), Devices and Live list
  them, the chip reads "Time zone +08:00 · only these devices" and the panel gains "Show all time
  zones". Devices behind and Late devices over the day are the core's totals for every zone; a note says
  so while the filter is on. By cluster's *Time zone* column reads "+05:30 · 12 of 13 devices" or
  "not detected · 41 % agree" (`timeZoneCell`). Live shows the time range (Last
  5 min … 12 h, or a custom from/to) and the zone every time is written in — the server's (PING
  `tz`), else the browser's.
* **Levels from the config, never a figure of the page's own**: the tile names, the chips, the
  chart legend and the Fetch now menu read `levels` (`delayFrom`, `criticalOver`) from the
  answers; levels the core has not said read as words ("Below the delay line").
* **Three chart panels** (`behindSeries`; the owner's rule, prototype v25), one row, one shared y
  scale: *30–60 min behind* (light blue), *Above 60 min behind* (blue) and *Resolved log delays*
  (green: devices that came back below the delay line in the bucket) — one bucket per day of the
  period (`days[]` `delayed`, `critical`, `solved`) or per measurement window for Today
  (`windows[]` `delay`, `critical`, `solved`; the split is each device's last stored state at the
  window's end, added in 0.3.62, `summary::windows`). No stacking, no overlay line; a bar's title is
  the bucket and its one value, a click opens Devices on that level. A bucket without a figure is
  a hatched gap, never zero. Order: tiles, the state bar, the charts, By cluster, then *Late
  devices over the day* and the not-measured line (both below).
* **Late devices over the day** (0.3.82, replaces the *Hourly Delay Status* heat map, which
  carried a window's last reading into the windows after it — so whole rows looked the same):
  one row per cluster, the name column kept in view while the grid scrolls sideways, then *Late
  now*, *vs yesterday* ("▲ 18", "▼ 2", "="), one cell per measurement window of today — as many
  as the interval gives (12 at 2 h, `windowsPerDay`) — and *Measured k/n*: of the windows that
  ended so far (and the one in progress once it has a reading; "—" before the first ends). A cell is the devices
  late at that window's own measurement (`lateAtWindow`): the core's `windows[].lateAt` (the delay
  band and above the critical line, as By cluster's *Late now* and *Change* count late) or
  `criticalAt` with the toggle on *Above 60 min*. The core counts each device by its last reading
  inside the window (`summary::measured_late`); a window with no measured delay (no run, or no logs from any device) is `measured: false` and
  drawn hatched "not measured" — never an earlier reading carried forward. The window in progress
  (`complete: false`) with no reading yet is *pending*, light dots, its tooltip giving when the next
  measurement is due (the last run plus the interval): runs are not aligned to windows, so this is
  not a miss and is not counted in *Measured*. A window not begun yet is blank. *Late now* is the
  last measurement (the last run); from midnight until today's first run that is yesterday's last,
  marked "yday" with a tooltip saying so — no row reads "not measured today". *vs yesterday* is
  Late now less the count at the measurement a day earlier of the same window as the last run
  (`yesterdayWindow`, `vsYesterday`); unknown when that window was not measured. Rows are worst first (Late now, then the worst window); *Worst 10* by default, *All N*
  on one click; a cluster never measured last, saying so. Each row is shaded on its own scale
  (`gridShade`: its worst window strongest; the hue is the state's, `gridHue`) so a quiet
  cluster's rise still shows. A cell opens the cluster's board at that window: a line on the
  board names the window and its count (`lateAtWindow` of the cluster's own answer).
* **Clusters not measured in the last run** (0.3.82, replaces the card *How the last run read
  each cluster*): one line, only when the last finished log delay run did not fully measure every
  cluster — "4 of 71 clusters not measured in the last run", then per cluster its name, why
  (`partReason`: "no index matches logstash-*", "timed out (30 s)", "part read (2 shards
  failed)", "busy — deferred", …) and its fix where the core names one ("set log index" opens the
  cluster's settings), and *Run details in Jobs ›*. It is read from the same per-cluster results
  Jobs keeps (`JOBS_LIST {jobId: "logdelay.measure"}`, the last run that measured — not one
  still going, paused or skipped — then
  `JOB_RUN_DETAIL`; `notMeasured` in `ui/js/core/job-detail.js`), so the two never disagree;
  naming only clusters the viewer may see (the page keeps to the clusters it knows). Nothing is
  shown when every cluster was read, or when the details cannot be read (a guest, a core before
  0.3.81) — and so not to an administrator limited to some clusters: the run is fleet-wide, and a
  run covering clusters they cannot see is not theirs to read (`run_view`, as Jobs). The per-cluster read counts stay on each cluster's board.
* **The "i"** (`ui/js/logdelay/fix-popover.js` `fixButton`, `fixesFor`): one popover for every
  button, the core's own words (`DeviceRow.fix`, `byCluster[].fixes`, a device board's `finding`,
  Live's `LOGDELAY_FIXES` `devices[]` joined by cluster and device): title = `stepLabel`,
  cause = `why`, fix, where = the step, a cluster's grouped by finding with the device count. A
  device the core has no finding for says exactly that. Clicking "i" never triggers the row; Esc,
  × or a click outside closes it and Esc gives the focus back.
* **Colours** (the owner, 2026-11-24; the states' tokens every page uses, `--state-ok / -late / -crit`
  in `ui/css/app.css`): green No delay, yellow the delay band, red above the critical line; violet
  another time zone, grey silent or can't measure (`--ld-tz`, `--ld-silent`). Each state has a soft
  chart fill, an ink (text on a page), a ground (`-bg`) and a pill (`-pill` / `-on`: a yellow pill is
  dark ink on yellow in every theme). The threshold lines are the same hues a step stronger. Late
  devices over the day: green at 0, yellow late, red when a device was above the critical line at
  that measurement (`gridHue`), stronger on the row's own scale. A colour is never alone: the word
  or the figure is there.
* **One device row** (`ui/js/logdelay/rows.js`) for every device table — Devices, a cluster's
  devices, Live. A device Live measured is turned into a board row (`liveDeviceRow`; one silent in
  the range, `silentDeviceRow`); what one measurement cannot know reads unknown. The row's actions
  are buttons at its right end: "i" and *Open in logs* on the boards, "i" and *Watch* on Live.
* **zone and tag1** are columns of every device and log table (`extraOf`: the row's extras or
  meta, any case). Live asks for them in the measurement's `_source`. Live's documents table has
  tag1 and the device and address fields, as approved.
* **Drawing**: each card is kept until what it shows changed (`lib/keyed.js`); each view's
  requests carry an AbortController that leaving the view aborts; an answer for a view no longer
  shown redraws nothing. The chart's hover is CSS only (`<title>` per bar), so a parked pointer
  replaces nothing. `tools/flicker-check.mjs` holds every view to zero replacements under a parked
  pointer, with the LOGDELAY_* answers slowed or failing (`--ld-delay`); `tools/fit-check.mjs`
  measures the Devices tab with an "i" popover open (`log-delay/devices/popover`).
