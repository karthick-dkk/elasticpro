# Play: the NOC wall display (0.3.47)

Developer contract. The approved design is the canvas "ElasticPro Play" (boards 1 to 9).
This file says what each part does and where each figure comes from; the build follows it.
The pages were drawn again in 0.3.94 (four: Fleet, Log delay, Backups, Volume and capacity).

## Principle

**The TV runs the same UI code as everyone else.** Every figure on a slide comes from the
function the normal pages already use (`alerts()`, `mergedAlerts()`, `healthState()`,
`diskBalance()`, `measureDelay()`/`summarise()`, `volumeDaily()`, the snapshot rows …).
Nothing is computed a second way for Play. The core adds only what does not exist yet:
display links, Play settings, node-name history, shared acknowledgements and a shared
measurement cache (below). "Unknown is not zero" holds on every slide: a figure that cannot
be read says "no data" / "not measured", never 0.

## The page

- Route `#/play` (`ui/js/pages/play.js`), one module per slide under `ui/js/play/`.
  Full screen: no app chrome (no top bar, nav, strip, toasts or bell); `html.play` class like
  `.embedded`. Dark TV theme (`.tv` tokens), text in `rem` scaled from the viewport so 1080p
  and 4K look the same; never a scroll bar.
- Who opens it: any signed-in user (a "▶ Play" button in the top bar), or a TV through a
  **display link** (below). Inside Zabbix (modules 2.1.15): the **ElasticPro › Play** menu entry
  and the **ElasticPro Play** dashboard widget (`ep_play`) open the same page as the signed-in
  Zabbix user, through the embed's one-use sign-in.
- Data: the existing fleet engine (`startAutoRefresh`, SSE). Play marks the datasets its
  slides need as watched (`askForPage`) so a hybrid-mode fleet (>25 clusters) has them.
  Toasts/notifications are off on this page.

### Browser full screen

"Full screen" above means no app chrome; the browser's own full screen is separate and
`ui/js/core/fullscreen.js` owns it.

- **Button.** Clicking "▶ Play" calls `requestFullscreen()` inside the click (the user gesture
  the browser demands), then routes to `#/play`. A refusal, or a browser without the API
  (old Safari: `webkitRequestFullscreen` is tried), never shows an error: Play opens in the window.
- **On the page.** A ⛶ button in the controls ("Full screen" / "Leave full screen", state follows
  `fullscreenchange`) and the **F** key toggle it. Esc leaves full screen and Play keeps running
  (a second Esc exits Play). Leaving Play exits full screen only if Play entered it.
- **TVs.** A display link loads with no click, so the browser will not allow full screen by
  itself. Recommended: run the browser in kiosk mode. Otherwise Play shows a one-time hint
  ("Press F or click ⛶ for full screen — or run the browser in kiosk mode") for 10 s, only
  when not already full screen; dismissing it is remembered in `localStorage`.
- **Embedded in Zabbix.** Works only when the Zabbix iframe has `allow="fullscreen"` (the modules
  patch adds it). Where `document.fullscreenEnabled` is false the ⛶ button is not drawn.

### Slide engine

- Slides in the display's order; each stays `dwellSec` (default 20). A thin bar shows time left;
  dots show position. A slide with nothing to show is skipped, except Fleet.
- Keys / TV remote: ← → change slide, Space pauses, + / − zoom. A mouse move shows the
  controls for 5 s.
- **Zoom** − / + in the top bar, 80 %…150 % in steps (0.8, 0.9, 1, 1.1, 1.25, 1.5). Everything
  below the bar is laid out again at that size (no scroll bar). Remembered per display:
  saved with the display's settings on the server (display link) or in localStorage (a person).
  Config can fix it per display.
- **Critical takeover** (default on): a newly opened critical alert brings Fleet to the screen with a
  dark yellow top bar, its cluster first, and holds it until that alert clears, is acknowledged
  (shared acks, below) or 5 min pass. High never takes the screen.
- Burn-in: the picture shifts a few px every 10 min. Stale: a figure older than 2× its
  refresh turns its "as of" amber; no answer at all = "no data".
- Header right side: "last fetched HH:MM:SS" (oldest of the slide's sources) and the IST
  clock (server TZ). No explanatory grey lines.
- **Excluded clusters** (Config › Play, with a reason) are left out of every slide, count and
  total on every display. The rest of ElasticPro still shows them.

### Slides

1. **Fleet** (0.3.94): what is wrong now, one layout for any number of clusters. Four figures:
   clusters with a Critical or High problem, open Critical and High alerts (as the Alerts page
   counts them, acknowledged ones left out), devices by log delay (the Log delay slide's own rows,
   "31 of 32 clusters"), and the fullest data node of each of the five fullest clusters at or past the High disk line. Then the
   clusters with a problem: three large, four half as high, the rest first among the small tiles;
   Critical before High, and within a level the **fleet order** (below). Each says the problem, why
   it matters, since when and "+N more". Every other cluster is a small tile (fullest disk, late
   devices of all its devices). A figure not read says "not read"; with no problem the page says so.
   A cluster's problems (`status.js clusterStatus`) are its open or acknowledged Critical and High
   merged alerts, and three facts that hold with no alert: not answering and red health
   (Critical), a node that left (High). Silenced alerts and warnings are not problems here.
   A cluster that is not answering has one dimmed line for the alerts **held** behind it (worked
   out from its last cached data, see HANDBOOK "Unreachable clusters and held alerts"): "2 older
   alerts held, not current · as of 14:02", the same words as the Alerts page (`heldLine`,
   `core/alert-groups.js`). They are in no count and never take the screen. When the cluster
   answers again, one this display already showed open before the outage does not take the screen
   a second time; one it was never shown does, as any new critical alert: held keys are kept in
   what the display has seen, never added to it. Their times run on (held keys go with
   `PLAY_STATE.open`).
2. **Log delay** (0.3.94): the scheduled measurement's record (`LOGDELAY_BOARD`, docs/LOGDELAY.md),
   all clusters of the display together, no single device. Top half: one line, the devices still
   late (late − solved) in each 12 hours of the last 7 days — a period that is over holds the
   devices late at its last measurement, the last point is now. A period nobody measured is a gap
   ("not measured"); one where fewer clusters were measured than now says how many. Under it: all
   devices now (donut) with today's new, solved and late now; the three most delayed clusters of
   each of the last six periods; every cluster (16 a page) with late, new and solved.
   **Part delayed devices count as on time on this slide** (owner, 2026-11-25): the Log Delay page
   and the reports keep them apart. Silent devices are blue, also when they were late before. A
   cluster whose last run failed, is old (`Tracker::stale_after`) or never ran is in no figure of
   now and its row says when it was read. With no record at all (the scheduled measurement is off)
   the devices now are Play's own measurement, today's figures read "–" and the graph says why.
3. **Backups** (0.3.94): a donut of the clusters by backup state, each cluster in one group: last run
   failed or partial, late (no good snapshot in 26 h), no repository set up, not read, ULM, good.
   A cluster is *not read* when its missing good snapshot may be in a repository that could not
   be read. Good and failed clusters per day, 14 days. Per cluster (problems first, 14 a page):
   the last 14 days (`availability()`, the days the Snapshots page draws; striped = none listed:
   no run, or removed by retention), age of the last good backup against the 26 h line, data
   inside up to, backup size. ULM clusters with SLM not used read "ULM · s3 <bucket>".
4. **Volume and capacity** (0.3.94): the daily volume record of every cluster (`VOLUME_DAILY`, 30
   days), finished days only. Logs per day of all clusters, 14 days, with the 7-day average; the
   change of each day against the day before, over the clusters that have both days; the biggest
   changes per cluster of the last day, in size; who sends most; the eight clusters that use most
   of their disk. A sum over fewer clusters than the display has says how many ("30 of 32
   clusters"), the average is drawn only where every cluster of the bar has one, a missing day is
   "not known". A day read less than 24 hours after it ended is drawn, as the Reports page draws
   it, and said to be "not final". There is no "days until full".

### Retired in 0.3.94 (owner, 2026-11-25)

The slides Alerts and Cluster spotlight, every blink, and the settings `nodeBlink`, `spotlight`
(`UI_PLAY_NODE_BLINK`, `UI_PLAY_SPOTLIGHT_WHEN`, `_LEAVE_MIN`, `_SECONDS`) and `spotlightAll`. A saved
file, a display's slides or a config.txt that still names them loads as before: the retired part
is left out (`play/settings.rs drop_retired`, `settings.rs RETIRED_KEYS`, a warning when the key has a
value). The Alerts page of the main menu is untouched.

### Colours

Light only, on the dark background: strong yellow = Critical, failed, over the critical delay;
light yellow = late; blue = High, silent, ULM; green = fine; grey = unknown. The word is always
written beside the colour. Nothing blinks or moves.

### Since when

The server keeps when each problem opened, one record for every display and browser
(`<data>/play/open-since.json`): when one of them first showed it open **at its level**, so a High
that becomes Critical opens again as Critical. `openSince` holds it only when that time is **known**:
a display had been telling the server about that cluster for at least 10 min with no gap over 3 min,
and that display had been reading the data the problem comes from for at least 10 min without a
break over 3 min (`play/opened.js`). For log delay that data is the reading the cluster's alert rests
on (`state.js delayReadingOf`); one out of date is not being read. Otherwise the wall says "since: not known". Snapshots that fail say
"failing 3 d", from the first failed run. An acknowledged, silenced or held problem stays open and
keeps its time. One seen open by nobody for 3 min is closed and forgotten without a click; the same
problem later is a new one. Durations are against the server's clock. At most 200 problems per
cluster are kept. The report is taken at its word: whoever holds a display link to a cluster could
say a problem of it opened earlier than it did.

### Where each figure comes from (all existing unless marked NEW)

| Figure | Source |
|---|---|
| health, nodes, unassigned | `health` dataset → `healthState()` |
| disk per node, fullest; its level | `nodes` dataset → `diskBalance()`; `core/alert-tuning.js diskLevel` (Warning 80, High 85, Critical 90 by default: `UI_DISK_WARN_PERCENT`, `_HIGH_`, `_CRIT_`; on the wall in Play's own palette, on the app's pages yellow / red / dark red) |
| open alerts, severity, merged | `alerts()` → `mergedAlerts()` |
| acknowledged by / since | NEW shared acks (core) |
| since when | failing snapshots: the first failed run; else `openSince` (the server's, "Since when" above) |
| a Fleet card's devices | its row of the scheduled record; where that has none read lately, the reading its log delay alert rests on, with its time |
| cluster log delay, delayed devices, top devices | `measureDelay()` + `summarise()` + `classify()` (thresholds from Play watch rules, default 30/60), in two tiers per cluster — a full check every 2 h, the late devices every 15 min (below) — **shared through the core cache** so N TVs measure once |
| node left | NEW core node-name history (24 h) |
| last good snapshot, failures in 24 h | snapshot rows (`d.snapshots`): NEW small helpers in `ui/js/play/snapshots.js` (filter by status / end time) |
| backup size | the core's kept figure, `REPO_SIZE_GET sizeOnly` (measured when a person presses Measure: Snapshots › Backup disk, Reports › Capacity, Jobs); "≥ …" when only "at least"; "not measured" when none |
| volume per day, 7-day avg | volume record (`VOLUME_DAILY` rows: `finishedDays`, `dayBasis`) |
| disk used of a cluster | `nodes` dataset → `disk.percent`, as the Clusters page |

**The one new cluster load:** device-delay measurement (Log Delay › Live Watch's query, 24 h window,
terms on the device field) runs per cluster **only while a Play display is open**, in two
tiers, and at most once per tier per cluster across all displays (shared cache). Everything
else is what the fleet poller already fetches, at Play's own pace (next section).

### What Play keeps going (the request policy's "While Play runs", 2026-11-01)

Play tells the core what it shows once a minute — `REFRESH {clusterIds, datasets, watcher:
"play"}` (state.js `watchForPlay`) — and the core keeps each dataset coming at the policy's
Play interval for as long as a display keeps saying so (three minutes after the last one). It
fetches at once only what it never had. Nothing on the wall decides an age itself.

| What | Every (shipped) | config.txt |
|---|---|---|
| health | 5 min | `POLL_PLAY_HEALTH_SECONDS` |
| nodes (a node that left, disk) | 5 min | `POLL_PLAY_NODES_SECONDS` |
| SLM / ILM (`policies`, `ilm_errors`, `ilm_assign`) | 4 h | `POLL_PLAY_LIFECYCLE_SECONDS` |
| snapshots (`snapshots`, `snapshots_full`) | 2 h | `POLL_PLAY_SNAPSHOTS_SECONDS` |
| index list (`indices`) | 1 h | `POLL_PLAY_INDICES_SECONDS` |
| log delay, full check | 2 h | `POLL_PLAY_DELAY_FULL_SECONDS` |
| log delay, late devices | 15 min | `POLL_PLAY_DELAY_LATE_SECONDS` |

Each is editable in Config › Requests › While Play runs (an admin's `POLICY_SET`), and locked
there — "managed by config.txt" — when its key is set. The watchers are kept per dataset: a
person's page that watches the same dataset at the same time (the existing watch window, at
the policy's own interval) wins while it is open — the faster of the two — and the
duplicate-request gap (Config › Requests › Duplicate requests, 60 s) floors both. Under the
Background mode (and Automatic with a small fleet) the schedule already keeps everything at
the policy's intervals, and Play does not slow it.

**Per cluster per hour with a wall open (2 repositories, Client basis):** health 2 requests
every 5 min (24), nodes 2 every 5 min (24), SLM/ILM 9 every 4 h (2.25), snapshots 2 listings of
2 repositories every 2 h (2), index list 1 every hour (1), log delay 1–4.5 (a full check —
`_field_caps` and the search — every 2 h, and one request every 15 min while any device is
late; none when none is) — about 54–58, from about 95.

### Log delay in two tiers

- A **full check** — preflight (`_field_caps`) and the measurement (every device, today's
  query, up to 500) — every 2 h per cluster.
- Devices at or past the yellow line (`classify` on Play's watch rules: 30 min by default, the
  one definition) go on the **late list**, re-checked every 15 min with **one** request naming
  only them: the measurement's body with one more filter, `{"terms": {<device field>: [names]}}`
  (`log-delay.js` `buildLateSearchBody`). A device that has caught up leaves the list.
- A device that goes quiet between full checks shows up at the next full check (up to 2 h;
  accepted). So the slide says when each tier last ran: "last full check 14:00 · late devices
  re-checked 14:45" — the oldest of each across its clusters — and the header's "last fetched"
  is the full check's time.
- The shared record carries both: `data.fullAt` (the last full check) and `data.lateAt` (the
  late list's last re-check), with `data.late` (the names); the record's `measuredAt` is the
  newer. The core checks them (no later than `measuredAt`, a re-check not before its full
  check, ≤ 500 names) and hands them back as `fullAt` / `lateAt`. One display measures; every
  display reads the same times.

## Core (Rust)

### Display links

- `PLAY_LINK_CREATE {name, clusters: "all"|{group}|[ids], allowFrom: [cidr]?, expires:
  "permanent"|days}` (Admin) → `{link: {id, name, url, …}, secret}` (secret shown once).
  `PLAY_LINK_LIST` (Admin) → links with `lastSeen {at, from}`; `PLAY_LINK_REVOKE {id}` (Admin);
  `PLAY_LINK_SET {id, settings}` (Admin). Default expiry: **permanent** (until revoked).
- The TV opens `https://<host>/#/play?display=<secret>`; the UI exchanges it
  (`PLAY_EXCHANGE {secret}`, no session needed) for a session cookie whose caller is
  `display:<name>` with role User for reads, **scope `play_only`** and the link's cluster
  scope. A `play_only` caller may send only `PLAY_READS` (FLEET_STATE, CLUSTER_DATASET,
  EVENTS_TICKET, REFRESH of watched datasets, VOLUME_DAILY/MONTHLY/MONTHLY_ALL, LOGDELAY_BOARD,
  SILENCE_LIST, ACK_LIST, PLAY_STATE, PLAY_SHARE_GET/PUT, PING, CONFIG_VIEW, ES only for the
  delay-measurement `_search` and `_field_caps`) — everything else is refused
  (`forbidden`, "a display link only shows Play"). Read-only always (`Writes::decide` never
  unlocks for it).
- The `ES` gate (`auth::play_es_shape`): the target is the cluster's own `logIndexPattern`, the
  query string only `ignore_unavailable` / `allow_no_indices` (and `fields` for `_field_caps`),
  and the `_search` body exactly `buildSearchBody`'s — `size: 0`, `query.bool.filter` holding one
  `range`, the `devices` terms aggregation (≤ 500, one newest document each). Since 2026-11-01
  one more shape, the late list's re-check: that same body with a **second** filter element
  after the range, `{"terms": {"<the aggregation's terms.field>": ["name", …]}}` — the same
  field, 1–500 values, each a string of at most 256 characters with no `*`, `?` or control
  character, and nothing else in it. A different field, more than 500 values, a number, a
  wildcard, extra keys (a `boost`, a terms lookup), two terms filters, `terms.include` or a
  script are refused. A display link's request is never treated as typed by a person: the
  duplicate-request gap holds it like any page's, whatever `purpose` or origin it names.
- Every field the body names is the cluster's own delay configuration (`auth::DelayShape`):
  the terms field is its device field as aggregated (`aggregatableName`), the range and the
  sort are on its arrival timestamp (`timeField`, else config.txt's `UI_TIME_FIELD`, else
  `@timestamp`), and `_source` holds only that, its event-time and its metadata fields —
  resolved as the UI resolves them (`auth::DelayShape::resolve`, config.js `normalize`): the
  cluster's own (`timeField`, `delayFields`, which the admin's `PRIME` carries), else the
  clusters file's `defaults:` with config.txt's `UI_TIME_FIELD` over it, else the shipped
  values. A Zabbix host names none of its own, so the clusters file's defaults decide it. The window is
  `now-<N>h` (N ≤ 24) to `now`. What reaches the cluster is the body the gate checked, written
  out again, so a key given twice cannot say one thing to the gate and another to the cluster.
- `allowFrom`: the session is refused from any other address (`source_of` / trusted proxies).
  Revoke ends its sessions at once. Hosted only; `UI_PLAY_ENABLED=false` turns links off.
- Stored in `<data>/play-links.json` (secret hashed like API tokens).

### Play settings

- `<data>/play.json` `{watch: {delayYellowFromMin: 30, delayRedAboveMin: 60, nodeExpected:
  "seen24h"|"pinned", nodeCheckSec: 60}, exclude: [{clusterId, reason, by, at}], displays: {<linkId>: {slides, dwellSec, criticalTakesScreen, theme, sound,
  zoom, fleetOrder}}, defaultDisplay: {…}}`.
- **Fleet order** (`fleetOrder`, per display; Config › Play › Edit): one to three distinct
  keys, default `["critical", "logDelay", "volume"]`, an old file without it reads as the
  default, and a person opening Play without a display link uses the default. Each key sorts
  **largest first** (`name`: A to Z); the next key breaks a tie and the cluster name breaks the
  last one. The core refuses an empty list, more than three, an unknown key or a repeat.

  | Key | Figure (one definition, reused) |
  |---|---|
  | `critical` | The status rank of `play/status.js` (Critical, High, then warnings and yellow health, no data, nothing) |
  | `logDelay` | The median delay of the cluster's measured devices, not its worst: `tileDelayMinutes` |
  | `volume` | Volume used yesterday: the record's "Yesterday" card of the cluster (`cardsOf`) |
  | `disk` | The fullest disk %: `status.fullest`, the tile's disk figure |
  | `alerts` | The cluster's open alerts |
  | `name` | The cluster name, A to Z |

  **Unknown last**: a cluster with no figure for a key (log delay not measured, no volume
  record, disk not read) goes after every cluster that has one for that key, never as 0; a
  measured 0 beats not measured. The slide header shows the order as a chip (short labels, full wording in its title).
- `PLAY_CONFIG_GET` (User: reads; Admin sees links) / `PLAY_CONFIG_SET` (Admin). Exclude needs
  a non-empty reason. config.txt keys lock fields ("managed by config.txt"):
  `UI_PLAY_ENABLED`, `UI_PLAY_DELAY_YELLOW_MIN`, `UI_PLAY_DELAY_RED_MIN`,
  `UI_PLAY_NODE_EXPECTED`, `UI_PLAY_NODE_CHECK_SECONDS`,
  `UI_PLAY_EXCLUDE` (comma list of cluster ids; reason "set in config.txt").

### Node-name history

- From every `nodes` dataset entry the poller completes, the core records node names per
  cluster with last-seen time; kept 24 h (or the pinned list), persisted
  `<data>/play/nodes.json`. "Left" = expected name absent from the current list while the
  cluster answers. `PLAY_NODE_FORGET {clusterId, node}` (Operator) for a node removed on
  purpose. No new requests to the clusters.

### Shared acknowledgements (hosted)

- `ACK_LIST` (User) / `ACK_SET {key, note?}` (User) / `ACK_CLEAR {key}` (User):
  `<data>/acks.json` `{key → {by, at, note}}`, keyed exactly as `acks.js` keys today.
  Hosted UI reads and writes acks through the core; desktop keeps IndexedDB. Existing
  browser acks are not migrated (they were per person). Audit line per set/clear.

### Shared measurement cache

- `PLAY_SHARE_PUT {kind: "delay", clusterId, measuredAt, data}` (User, play_only allowed) /
  `PLAY_SHARE_GET {kind, clusterIds?}` → newest per cluster. Size-capped (delay records ≤ 2,000
  per cluster), kept 48 h, memory-light (on disk, `<data>/play/share/`). Cluster visibility
  applies. `delay` is the only kind since 0.3.104: a repository size is not relayed through here.
- **Backup size**: Play reads the core's kept figure, `REPO_SIZE_GET {clusterId, sizeOnly: true}`
  (in `PLAY_READS`; a display link may send nothing else of it, and never `REPO_SIZE_RUN`), every
  10 minutes, for the clusters it shows — the same figure Snapshots and Reports show, with when
  it was measured (`size.at`), so no copy can outlive or contradict it. A display link gets its
  own answer, exactly `{ok, clusterId, running, queued, size}` with `size` null (never measured)
  or exactly `{def, at, bytes, atLeast, counted, of, why}`: never who measured (`by`), the
  repositories, snapshot names, the last run, the counts or the per-run cap — the link is held by
  a TV and by whoever was given it. `why` is empty when the figure is whole, else one fixed text
  per kind of reason with no snapshot, repository or user name (`repo_size::play_reason`); the
  reasons with names stay on Snapshots › Backup disk. `size.def` must be `REPO_SIZE_DEF` (4 since
  0.3.104's review; docs/HANDBOOK.md "Snapshot sizes"): a figure of another definition is "not
  measured". `bytes` when whole, else "≥ atLeast" with the reason in the hover; "not measured"
  when there is none.

### PLAY_STATE

`PLAY_STATE {open?: ["<alertKey>|<level>"], sure?: [the same]}` (User / play_only) → `{settings (watch + this display's), excluded:[ids],
nodes: {clusterId: {expected:[…], present:[…], left:[{node, since}]}}, openSince:{"<alertKey>|<level>":
at}, now}` — one small call per minute.

## Cluster type and ULM (its own PR)

- Per cluster: `type` CI | DI | On-Prem, `ulm {enabled, bucket}`, `slm` expected | none.
  Defaults: CI / DI → ULM on, SLM none; On-Prem → ULM off, SLM expected.
- Hosted: one core store `<data>/cluster-meta.json` for every cluster (Zabbix ones too),
  `CLUSTER_META_GET` (User) / `CLUSTER_META_SET` (Admin). Seed for a Zabbix cluster with no
  entry: host tag `elasticpro:type`. Desktop: the clusters file keys `type`, `ulm`, `slm`.
- Effect: with ULM on and SLM none, the rules `slm-*` and snapshot "none / stale" do not raise
  for that cluster (Nodes & shards, Alerts, Play); a failing SLM policy that exists still raises.
  Backups shows "ULM · s3 <bucket>". Only the bucket name is kept; the archive is checked by
  the Zabbix log archive (S3) template. Badges CI / DI / On-Prem on the Clusters page and Fleet
  tiles; filter by type.
- UI helper (one definition): `ui/js/core/cluster-kind.js` →
  `clusterKind(cluster) = {type, ulm: {enabled, bucket}, slmExpected}` and
  `slmExempt(cluster)`.

## Checks

render-check and behaviour-check for `#/play` (each slide, engine keys, zoom, takeover,
exclusion, display-link session refused outside PLAY_READS); fit-check at 1920×1080 and
3840×2160 (no scroll bar); hosted-check lines for every new message; Rust tests for links
(scope, allowFrom, revoke, expiry), node history, acks, share cache, settings locks; a 24 h
run on the test VM watching core memory.
