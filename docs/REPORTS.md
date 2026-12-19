# Reports (0.3.53)

Developer contract for the page that replaces **Volume report**. The approved design is the
canvas "ElasticPro Reports" (boards 1 to 10, approved 2026-11-04). This file says what each part
does and where each figure comes from; the build follows it. Where this file and the canvas
disagree, this file wins and the difference is a bug in one of them: fix it.

## Principles

- **One size: `event_logsize`.** Every size on Reports — tiles, tables, charts, per-day rate,
  planning input — and every export (CSV, XLSX, report layout, mailed and generated reports) is
  the sum of the `eventSize` field (`event_logsize` by default) from the daily record. Index
  store size appears in one place only: the Measure size comparison. The per-day rate is
  defined once (`core/volume-daily.js`, `perDayEventBytes(record, days)`) and every caller uses
  it; the old index-list rate (`dailyVolume()` in `core/volume.js`) is no longer shown.
- **Disk means data nodes.** Every disk total, used and free on Reports counts only nodes
  whose `roles` include a data role (`data`, `data_content`, `data_hot`, `data_warm`,
  `data_cold`, `data_frozen`), filtered explicitly by role from the node list joined to
  `_cat/allocation`. One function (`dataNodeDisk(data)` in `core/volume.js`); the Clusters page
  and Play keep their current figures unless they already mean data nodes.
- **Unknown is not zero.** A figure that cannot be read says *not measured* / *not set* /
  *needs a policy* in amber and, where a setting would fix it, names it. A planning value not
  set in a template says `[set]` and totals leave it out and say how many they left out.
- **Compact density**, 32 px rows, ElasticPro tokens (`ui/css/app.css`). No new colours.
- **A mail before 09:00 can carry a day that is not final** (0.3.105). Mailed reports keep their
  own schedule (`at`), apart from the collection windows (docs/JOBS.md "Windows"). Index days are
  UTC days and the newest becomes final at 05:30 IST; the 03:00–05:00 volume run reads it live and
  the 08:00–09:00 retry window makes it final. A mail sent before the retry window has run can
  carry such a day with its figure as read so far, not final; the next mail, or the page after
  09:00, has the final one. Send mails after 09:00 for final days only.
- **A scheduled mail never collects** (owner's decision 2026-12-04). The schedule's own job
  (`by: "(schedule)"`, the built-in schedules and the ones people created) asks no cluster: not
  the emergency stop, nor heavy-job hours, nor anything else decides that — it builds from what the
  record and the hosts day files already hold, and sends. Each cluster the record is short of says
  "\<cluster\> not collected — a scheduled mail never asks the cluster (collections run in their
  windows): it sends what is already held" (`report::SCHEDULED_SENDS_HELD`, one definition), and
  the mail's *Not complete* lines and the file's About sheet name, per cluster, the days missing
  ("N of M days not measured …: days") and not final ("N of M days not final: days"); the hosts
  file's notes name its days not collected and not final the same way. The scheduled indices mail
  sends the `_cat/indices` listing a volume collection last read of each cluster
  (`<data>/volume/<cluster>/listing.json`) and says when: "\<cluster\>: indices as listed at
  2026-12-04 03:12 (server time)"; one more than 24 h old ends the job with a warning and puts
  a line naming its time at the top of the mail; with none held it says "no listing held: …"
  (`report::indices::NOTHING_HELD`) for that cluster, and a listing read at another address,
  route or index pattern than the cluster's now is not sent ("listing not sent: …",
  `report::indices::LISTING_MOVED`). A person's **Send now**
  and **Run now** still collect what is missing first.

## The page

- Tab label **Reports** (was *Volume report*). Route `#/reports`, sections
  `#/reports/overview` (default), `/daily`, `/capacity`, `/measure`, `/planning`, `/exports`.
  `#/volume` and `#/volume/...` keep working (alias to `#/reports`), so the Zabbix menu entry
  `elasticpro.volume` and saved links still open the page.
- Header: title *Reports*, subtitle "What each cluster takes in, what it keeps, and whether its
  storage holds it." Section nav in this order: **Overview · Daily & monthly · Capacity &
  retention · Measure size · Planning · Exports & schedules**.
- Reports is an evidence page like Indices/Snapshots: the cluster chooser shows; Overview,
  Capacity and Measure are fleet-wide (one row per cluster), Daily & monthly and Volume by host
  are one cluster: the one in the top bar's chooser, and only that one (since 0.3.83 there is
  no second picker on these sections; the chooser offers no "All clusters" there and opens on
  the cluster last chosen, else the first, as Nodes & shards does — `singleCluster` in
  `ui/js/pages/reports.js`). Overview's *Daily ›* on a row chooses that cluster.

### Overview (board 1)

- Five tiles: *Ingested yesterday* (event_logsize, with ▲/▼ % against the 7 days before it),
  *7-day daily average*, *Month so far* (days counted), *Disk runs out within 6 weeks*
  (clusters, N within 2 weeks), *Backups that do not fit*. **What a figure covers** (0.3.89,
  `fleetTiles` / `tileTexts`): every tile says "N of M clusters"; a tile no cluster could be
  measured for reads *not measured* (backups then name what is missing: backupCapacity,
  snapshotRetention, a repository, event_logsize), never 0, and a month that is not measured
  has no day count; a month short of days says "46 of 115 cluster-days measured"; a day that is
  not final is counted beside the figure. A row's 7-day average and month over fewer days say
  "3/7 d". The CSV and xlsx end with *Yesterday final*, *7-day avg days measured*, *Month days
  measured* and *Not measured because*.
- Two cards (0.3.106, board 4). **Daily volume** is a ring of event_logsize over the period
  chosen (7 d / 30 d / Month, 30 d by default): every cluster is its own slice — no "N others" —
  coloured by the cluster (a hash of its id over the series colours), never by its rank, so a
  cluster keeps its colour from one day to the next. The eight largest are named on leader lines;
  every slice names itself on hover or focus (size, share, rank, days measured, days not final). A
  cluster with no daily record in the period is named under the ring as "no daily record", and one
  whose record could not be read is named apart with the error; neither is drawn as a zero slice.
  The period's figure is `periodVolume` (`core/volume-daily.js`), a sum: the Month slice is the By
  cluster table's *Month so far* (`eventMonthSoFar`); the 7 d slice is the total of the 7 days whose
  mean is the table's *7-day avg* (`eventWindow`), so it is not the same figure as that column; the
  30 d slice has no column in the table. On a phone the ring is followed by a short list (the eight largest, *Find a
  cluster*, *Show all N clusters*). **Top 10 changes in the 7-day average** (`avgChange` /
  `topChanges`): the newest 7 complete days (measured and final) against the 7 complete days
  before them, found in the last 28 finished days; a day not measured or not final (often
  yesterday) is left out and named, never counted as 0. A line over the list says which days are
  compared; when clusters compare different days, a row that left days out says "N days left out" (its
  tooltip names them). When the 14 newest finished
  days are all complete its "7 complete days avg" equals By cluster's *7-day avg*; with a day not
  final they differ, and the column's name and tooltip say which days it averages. Per cluster the bar, the 7-day average, the change per day in GB (▲ more,
  ▼ less) and the change in %; ranked by the size of the change in GB/day, the ten largest shown,
  ⤢ for all. A cluster with fewer than 14 complete days in the 28 is not ranked and is named under
  the list with its count ("x (9 of 14)"; past eight names, "and N more", all in the tooltip); a
  cluster whose record could not be read is named apart, with the error in the tooltip. How long the free disk lasts
  (`DISK_LASTS_BASIS`) is the By cluster table's *Disk lasts* column and the Capacity section.
- *By cluster* table: Cluster, Type (CI/DI/On-Prem), Yesterday, 7-day avg, vs avg, Month so
  far, Data-node disk used, Disk lasts, Live retention (fits / short by / not set), Backups,
  link to Daily. Columns menu (below) and Export CSV.
- No freshness strip, no "today not final" pill, no Read-all button on this section.

### Daily & monthly (boards 2, 3) — moved from Indices › Summary

- The Indices page loses its *Summary* tab (Indices | Templates remain) and shows one line:
  "Daily and monthly summary is now in Reports › Daily & monthly ›" (board 7). Since 0.3.71
  Indices has a *Summary* tab again — the **index size** per day (design "Indices › Summary",
  `ui/js/ui/indices-summary.js`, from the same record) — and that line is gone; Daily &
  monthly here stays the event_logsize view.
  `ui/js/ui/volume-summary.js` moves under the Reports page; its state, polling and collection
  rules are unchanged (docs/VOLUME.md).
- Controls: Daily | Monthly, Source, Average over, Collect now, Export CSV. No source line
  (no "Indices logstash-* · day from…"), no table captions.
- **Collect now** (`ui/js/reports/collect.js`, the one definition, also behind Measure size):
  `VOLUME_RUN` answers at once and the collection runs on the server. The page says what the
  answer was — collecting (with the run id), already collecting (that run is followed), collected
  less than a minute ago, unreachable, the emergency stop, not one of your clusters — and follows
  the run in `JOBS_LIST {jobId: "volume.daily"}` every 3 s for as long as it runs (at most two
  hours), whatever page is open; the toolbar shows the cluster's days done of total. When it
  ends: *Collection finished · N days searched*, or failed / deferred / cancelled with the run
  log's error and *Try again*. A run the caller may not read in the run log (it also covers a
  cluster they do not see) is followed through the cluster's own status. A run already going
  when the section opens (the timer's, another person's) is followed too.
- **An empty record says why** (`core/volume-daily.js recordEmptyWhy`, the one definition for
  Daily and Overview): a collection running (days done of total), no index of the chosen source
  in these days, never collected (and when the timer runs), the last collection did not finish
  (its error, and where the record ends), no index matches the pattern (with skipped names), or
  every matching index older than the window ("the record ends on …"); on Overview also
  "event_logsize is not measured on this cluster". Never only "nothing recorded".
- **A source chosen on another cluster** (or another visit) that the cluster shown has no index
  of in these days is not kept as a filter that empties the page: Daily shows all sources and
  says "Source X has no index on <cluster> in these days: showing all sources".
- Daily: four tiles (Yesterday, 7-day average, Peak day, Month so far — all event_logsize,
  docs in the detail line; the average says its dates and how many of its days were measured or
  are not final, and what yesterday is compared with: "+7.1 % yesterday against the 7 days before
  it (16–22 Nov: 14 GB)" — the day is never in its own average), *Log size per day* line chart with 7-day average, *Day by day*
  table: Day, Indices, Documents, event_logsize, vs 7-day avg, Status (final / "today so far, as of HH:MM" in
  the server's zone / "N of M shards failed · asked again" / not measured).
- Monthly: *Month by month* (Month, Days, Documents, event_logsize with a mini bar, Peak day,
  vs previous) beside *Breakdown* (By field, Period, Top N, Export CSV; horizontal bars with
  share %, "N other hosts", "no <field>"). No explanatory note under the breakdown.

### Capacity & retention (board 4)

One table, *Storage plan*, one row per cluster, a grey group band (**Live** / **Archival /
snapshot / backup**) over the headers, hidden when a reorder mixes the two groups.

| Column | Definition |
|---|---|
| Cluster | always first, cannot be hidden. The ▦ button beside the name opens the log availability map (docs/HANDBOOK.md); it is amber when the newest live index is more than 7 days old |
| Per day | event_logsize per day, 7-day average |
| 30% buffer | per day × (1 + `volumeHeadroomPercent`/100), default 30 |
| Live retention | days of live indices held now: from the first day of the current run of dated indices to today, both counted (a gap of more than 7 days with no index ends the run; older days are named beside it, "+1 older day left out"; the walk starts at the newest day up to today, so an index dated ahead does not move it), or the ILM delete age. The CSV adds *Live retention from* and *Live retention older days left out* |
| Live retention policy | `liveRetention` set on the cluster by a person, shown as typed; *not set* in amber |
| Live disk (data nodes) | horizontal bar used/total, **bold %** next to the bar, label "4.75 TB of 5.20 TB, 0.45 TB avail"; coloured as every disk is (`core/alert-tuning.js` diskState, the disk levels): green, yellow from 80 %, red from 85 %, dark red from 90 % |
| Required live disk | per day × policy days × buffer; *needs a policy* when no policy |
| Live disk shortfall | required − total; amount in red, *none* in green |
| Backup policy | `snapshotRetention` (and ULM bucket for CI/DI: "ULM · S3 · 90 days"), as typed |
| Backup disk (repository) | bar: repository size against `backupCapacity`, only when every snapshot was measured (a run asks at most 60 snapshots of a repository; the rest on the next press): until then "measured 60 of 212 snapshots: at least 4.1 TB"; ULM → *in S3*; no capacity → *not measured · set backupCapacity* |
| Required backup disk | per day × backup days × buffer |
| Backup disk shortfall | required − total; *none* / amount / *ULM · S3* / *not set* |

- The *Plan / Every parameter / Client plan* switch stays above the table.
- **Columns menu** (also on Overview's By-cluster table): tick to show/hide, drag handle and
  ▲/▼ buttons to reorder, Cluster locked first, *Reset to default*, *Save for everyone*
  (shared layout through the existing `VOLUME_LAYOUT_GET/SET`, new tables `capacity` and
  `overview`; an operator arranges once for everybody, as for the daily/monthly tables).
  CSV follows the columns on screen.
- No "Will the indices fit?" / "Will the backups fit?" cards, no per-cluster detail row.

### Measure size (board 9)

- Period (Last 7 days | Last 30 days | Yesterday), *measured N ago*, legend, **↻ Measure
  size** (sends `VOLUME_RUN` for the clusters shown, the same as Collect now; it never sends a
  new kind of request).
- *Per cluster*: Cluster, Index size per day (`priBytes` of the record's days, averaged),
  event_logsize per day (`eventBytes`, averaged), Difference (index − event_logsize, signed),
  Ratio (index ÷ event_logsize, 2 decimals), two thin bars (blue index, orange
  event_logsize). A cluster without the field: *not measured · field not in mapping*.
- *<cluster> · day by day* for the selected row: Day, Indices, Index size, event_logsize,
  Difference, Ratio, bars.

### Planning (board 8) and Plan templates (board 10)

Planning sizes a new or existing cluster from a **plan template**. Templates are shared
server-side settings (admins edit, everyone plans).

- Inputs: Template, Based on (a new cluster | an existing cluster, which fills daily volume
  from its 7-day event_logsize and the policy from its settings), Daily volume (GB = 1024³ bytes,
  as every size on Reports; a volume under 1 GB stays what it is; a TB of disk is 1000 GB, as
  bought), Live
  retention policy **hot days + warm days**, Backups go to (**/backup disk | S3 | ULM → S3**),
  Backup retention (days), Buffer (%), Replicas.
- Output: tiles (Servers, CPU, RAM, /live disk, backup) and a bill of materials: Role, Sizing
  rule, Count, CPU each, RAM each, / disk each, /live disk each, /backup disk (only when backups
  go to disk), CPU total, RAM total, plus a Total row. Export CSV. No explanatory note.
- Disk sizes (/live disk each, /backup disk, the S3 / ULM size, the tiles, the CSV) are shown
  as they are bought: **rounded up** to a whole TB from 1 TB, a whole GB below (2.79 TB → 3 TB,
  19.5 TB → 20 TB), never down. The /live disk tile and Total are the rows' sum, count × each
  node's rounded disk (7 × 3 TB = 21 TB), so the tile never disagrees with the table.
- Template = name + backup target + roles. A role: on/off, name, sizing rule, per-server
  capacity or count, CPU, RAM (GB), / disk (GB), notes. Sizing rules:
  1. **Scales with daily volume** — count = ⌈volume ÷ GB/day per server⌉, at least 1.
  2. **Fixed count**.
  3. **Live retention policy (hot / warm)** — nodes in a tier = ⌈volume × tier days × (1 +
     buffer) × (1 + replicas) ÷ tier node size⌉; 0 days → no nodes; one data node in total
     holds every role.
  4. **Added when data nodes reach N** — count C once hot + warm data nodes ≥ N, else 0 and
     the row says the data nodes keep the role.
  5. **Follows another role** — ⌈that role's count ÷ N⌉.
  6. **Backup target** — used only when backups go to it: S3 bucket / ULM archive = volume ×
     backup days; /backup disk = volume × backup days × (1 + buffer) (primaries only, shared
     repository, carried on the hot row).
- Built-in template **Standard** (seeded, editable, from the owner's rules): Forwarder and
  Parser (150 GB/day each, 8 CPU, 16 GB), Elasticsearch hot (8 TB/node, editable stand-in),
  Elasticsearch warm ([set] TB/node), Elasticsearch master (3 from 3 data nodes), Elasticsearch
  coordinating (2 from [set] data nodes), Engine, AI/ML (1), ULM (backup target), S3 backup
  (backup target, a bucket), Other servers. Every CPU/RAM/disk the owner has not given is
  `[set]`. A second seeded template **Small / lab**: Forwarder ×1, Elasticsearch hot, S3 backup.
- Core: `PLAN_TEMPLATES_GET` (any signed-in user) → `{ok, templates:[…], managed?}`;
  `PLAN_TEMPLATES_SET {templates}` (admin, limited admins refused like other fleet-wide
  settings, audited `plan_templates`) validates names unique, numbers ≥ 0 or null, rule kinds
  known. Stored in the data directory (`plan-templates.json`); a missing file reads as the two
  seeded templates. Desktop: kept in the browser like other desktop-only settings.
- Config › **Reports** (was *Volume fields*): the index pattern card (below), the existing
  volume fields, mail schedule, and **Plan templates** (list: New, Duplicate, Delete, Save;
  role table as above with amber `[set]` inputs; *+ Add server role*; the rules legend).

## Which indices count (board 6)

- New setting `indexPattern` (`UI_VOLUME_INDEX_PATTERN`), default **`logstash-*`**, one or
  more comma-separated patterns, no date part needed. The day rule: an index whose name carries
  `YYYY.MM.DD` counts on that day in full (as today); an index without a date in its name is
  split into days by its documents' time field (`timeField`, default `@timestamp`; a
  `date_histogram` with `calendar_interval: 1d` in the collector's time zone, UTC as today,
  inside the same per-day search). Optional *Always from the time field* switch
  (`dayFrom: "name" | "time"`, default `name`).
- For a day built from the time field: documents and event_logsize are measured; disk size per
  day is **not measured** (Elasticsearch reports size per index) and the record says so
  (`priBytes`/`totalBytes` null for those indices, Measure size shows *not measured* for them).
- `UI_VOLUME_INDEX_FORMAT` keeps working: when set (and `UI_VOLUME_INDEX_PATTERN` is not), it
  is read as before; the settings page shows which one is in force. Existing records are not
  rewritten.
- The Config card shows a live preview: indices matched, dated by name (with an example),
  split by time (with an example), and says so when the pattern matches nothing.

## Zabbix modules

The menu entry **Reports** is `elasticpro.reports` since modules 2.1.21 (embed module `Module::PAGES`).
`elasticpro.volume`, the entry until then, still opens the page, so links keep working.

## Tests

- check-ui, unit-check (new: per-day rate, data-node disk, planning rules, column layout),
  render-check (Reports with every section, Indices without Summary), behaviour-check
  (section nav, Columns menu, Measure size button sends VOLUME_RUN, Planning recalculates,
  backup target hides the /backup column), fit-check (no sideways scroll at 1920 and 3840).
- Rust: index pattern parsing, the dated/undated split, `dayFrom`, legacy format, plan
  template validation and storage, auth for the new messages.
- docs/VOLUME.md updated for the pattern and day rule; HANDBOOK for the new messages.
