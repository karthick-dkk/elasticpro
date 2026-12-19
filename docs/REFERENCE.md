# ElasticPro

**Multi-cluster Elasticsearch dashboard (hosted Docker; the Windows desktop build is deprecated) — reaches clusters behind an SSH jump host, decides certificate trust itself, and never writes to a cluster.**

[![build](https://github.com/karthick-dkk/elasticpro/actions/workflows/build.yml/badge.svg)](https://github.com/karthick-dkk/elasticpro/actions/workflows/build.yml)
[![ci](https://github.com/karthick-dkk/elasticpro/actions/workflows/ci.yml/badge.svg)](https://github.com/karthick-dkk/elasticpro/actions/workflows/ci.yml)
[![docker](https://github.com/karthick-dkk/elasticpro/actions/workflows/docker.yml/badge.svg)](https://github.com/karthick-dkk/elasticpro/actions/workflows/docker.yml)
![Tauri 2](https://img.shields.io/badge/Tauri-2-24C8DB?logo=tauri&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-stable-000000?logo=rust)
![Windows](https://img.shields.io/badge/Windows-x64-0078D4?logo=windows)
![macOS](https://img.shields.io/badge/macOS-arm64%20%7C%20x64-000000?logo=apple)
![Linux](https://img.shields.io/badge/Linux-x64-FCC624?logo=linux&logoColor=black)
![License: MIT](https://img.shields.io/badge/license-MIT-green)

A hosted web app (a small Rust core, vanilla-JS UI, no Node.js; the Tauri desktop shell is deprecated since 0.3.52) that shows
the health, disk, repositories, ILM/SLM state, last snapshot and daily indices of many
Elasticsearch clusters on one screen — including clusters that are only reachable through a
jump host. Read-only towards Elasticsearch by design.

## Why this exists

Browser tools cannot do three things an operator behind a jump host needs:

| Problem | What ElasticPro does |
|---|---|
| The cluster is only reachable via a jump host | Opens its **own SSH connection** with your key file (`via: jumpwin`) — no ssh.exe, PuTTY or SOCKS setup. Host keys are confirmed once and pinned; the tunnel reconnects by itself. |
| Self-signed / internal-CA certificates | Shows the certificate once (subject, issuer, validity, SHA-256) with a **Trust** button, then pins it. A different certificate at the same address is refused. No CA import, no browser policy. |
| "Failed to fetch" | Every failure is named — refused, DNS, timeout, TLS untrusted, pin mismatch, jump host down — with a one-line next step and, where a decision is needed, the button to take it. |

## Features

- **Tables** — every table sorts the same way (`ui/js/core/sort.js`, `ui/js/lib/table-sort.js`): click a column heading, again to reverse, Enter/Space from the keyboard; the order is remembered per table in this browser. Sizes, percentages, durations and dates sort by value, text naturally (node2 before node10), and an unknown — "not measured", "—", "[set]" — sorts last whichever way, never as zero. The sort runs after a filter or search and before paging or Show all, and a layout table's Export CSV comes out in the order on screen. A table with its own order (the request log, the Log delay device lists) returns to it on a third click
- **Clusters** — health, nodes, disk usage, ILM/SLM status, repositories, last snapshot; search by name, URL, tag, jump host, version or repository, and sort by any column (click a heading; again to reverse). Unreachable clusters come first as compact cards (reason, since when, the error, Retry, Diagnose, ▾ for address, jump host, last answer, error code and next try); **Hide** folds them to one line until a cluster newly goes down. The summary is part of the page with its headings pinned under the top bar; **Columns** shows, hides, reorders and renames columns, remembered per user in this browser, and Export CSV follows them. A click on a cluster's row, its ▸ or its name opens its expanded row, whose head has Edit (admins and operators), Summary, Snapshots and Live logs for that cluster (0.3.114; the hover view is gone). Every cluster list is A–Z, numbers in order (es-node-2 before es-node-10)
- **Alerts** — every problem across the fleet on one page, grouped by cluster (worst first, then most alerts, then A–Z; or by alert type, or a flat list), filtered by severity and search. Repeats of one rule on one cluster are one alert listing each node, index, repository or policy; each alert has a **Go to** button for the page that answers it with the problem in view, and a panel with **How to fix** (a likely cause, steps, and REST-console requests prepared but never sent) and **Related** (what else started within an hour, and past occurrences from ElasticPro's own log). The count sits on the nav tab. Alerts can be **acknowledged** and **annotated** — who saw it, what was found, which ticket — kept against the problem rather than its current value, so a note written at 86% disk is still there at 91%
- **Volume report** — per-day ingest, what retention costs, and whether each cluster's storage matches the policy it promises; exportable for the whole fleet as CSV
- **Volume analysis** — daily volume broken down by an ECS field (`tag1`, `src_hostname`), with a spike raised when a value goes more than 40% above its own 7-day average
- **Indices** — daily `logstash-<source>-YYYY.MM.DD` indices with a source / date picker, sizes, health; open, close, delete, move a shard between nodes, change replicas and run maintenance, one index or a ticked selection at a time
- **REST console** — every method (GET/HEAD/POST/PUT/PATCH/DELETE), request bar, **Query | Results** side by side, history with favourites, and ~60 grouped ready-made requests (ILM policies, disk watermarks, replica and shard counts, snapshots, diagnostics)
- **Log Delay** (was Logs & Delay) — the delay boards (fleet, cluster, device, fixes), Live Watch (every cluster measured now, the delayed devices, one device live) and Live logs (the documents over a time range, with device, ClientID, zone, tag1, parser_tag, fwd_tag, log_type and each one's delay, in the server's zone); docs/LOGDELAY.md
- **Snapshots** (with SLM) — the latest 5 snapshots per repository (widened on demand), which days of logs each one actually holds (not just when it ran), a searchable list of the indices inside any snapshot, availability of logstash days, policies and last run; create and delete snapshots, restore with index selection and renaming, free the live indices a snapshot already holds, and add, verify, clean up or remove repositories
- **Summary** (was *Nodes & shards* until 0.3.114; address `#/shards/<cluster>`) — two regions, the nodes' status on top in at most 45 % of the page's height and every shard below, each scrolling inside itself; the nodes one line each (id, IP, roles, version, heap / RAM / CPU / load as bars, disk, uptime) with the cluster's tasks and thread pools; **Shard allocation** (assigned · moving · unassigned with its reasons, shards per node, and the `cluster.routing.allocation.enable` switch — a gated write); **Query pressure** (no pressure / under pressure from rejections, breaker trips and standing queues between the last two polls); **Disk watermark** (low, high and flood stage as numbers, "85 %"; the setting and its scope in each tooltip; a byte value as Elasticsearch reports it); **Disk & dangling indices** (the cluster's disk as one ring: index data, in use but not index data, free; the dangling indices as a count that opens their dialog, "no dangling indices", or why they could not be read — no names on the card); below, the shard table with its search and filters, bulk moves, *Retry failed allocations*, and an "i" on every unassigned shard that asks `_cluster/allocation/explain` for that shard and names the fix
- **Config in the UI** — add clusters, jump hosts, the shared credential and defaults; saved as `config_cluster.json`
- **Security** — read-only guard in the core: a write needs both a session unlock *and* a request the operator asked for by hand, so nothing that refreshes on a timer can write; secrets in the file encrypted (AES-256-GCM, PBKDF2-SHA512 master password); optional Windows Credential Manager; TLS pinning; SSH host-key pinning
- **Portable** — one folder, no installer, no admin rights; runs on the analyst PC and on the jump server itself
- **Zabbix integration** — pair the two web UIs with a one-time code, and Zabbix gets the fleet: five
  frontend modules (Cluster Management plus capacity, resources and volume widgets, and one that embeds
  the dashboard itself), four templates in [deploy/zabbix/](deploy/zabbix/), and
  `tools/elasticpro-scrape.mjs`, which evaluates the same automation rules the Automation page does so
  an alert fires whether or not anyone has the page open
- **Navigation across the top** — the pages are one row of tabs, so wide tables get the whole window
- **Snapshot mode** — render every page from a JSON snapshot file (`schema: "elasticpro/snapshot"`)
  collected out of band, with no network access at all, so no certificate is ever involved. The file is
  validated before it is trusted and one containing a credential is refused. Whatever collects it is not
  part of this repository; the schema the app accepts is in `ui/js/core/snapshot.js`

## Quick start

Hosted (the maintained build): see the README, "One-click installation" —
`install.sh --hosted --yes` brings up the Docker stack. Zabbix modules: attached to every release.

> **Deprecated: desktop builds.** The portable Windows zip, installers, `.dmg`, `.AppImage`, `.deb`
> and `.rpm` ended with [0.3.51](https://github.com/karthick-dkk/elasticpro/releases/tag/v0.3.51). The Windows quick start, the other-platform
> installer modes (`install.sh --portable`, which now exits with a deprecation message) and the
> WebView2 notes were removed from this page; the 0.3.51 tag carries the old text. The `src-tauri/`
> folder was removed from the tree in 0.3.54.

## Configuration

Created and edited in the app (Config page), or hand-written. JSON is what the app writes; YAML from the browser-extension era is accepted as input.

```json
{
  "version": 2,
  "credentials": { "username": "elastic", "password": "enc:v1:pbkdf2-sha512:600000:<salt>:<nonce>:<ciphertext>" },
  "defaults": { "readOnly": true, "autoRefresh": false, "logIndexPattern": "logstash-*", "tls": "auto" },
  "jump_hosts": {
    "jumpwin": { "host": "jump-windows.internal", "port": 22, "user": "elasticpro", "keyFile": "C:\\Users\\me\\.ssh\\id_ed25519" }
  },
  "clusters": [
    { "name": "acme-onprem", "url": "https://203.0.113.50:9200", "via": "jumpwin", "tags": ["onprem"] },
    { "name": "prod-elk",    "url": "https://es-prod-01.internal:9200" },
    { "name": "lab",         "url": "http://192.168.10.25:9200", "tls": "insecure" }
  ]
}
```

| Key | Meaning |
|---|---|
| `credentials` | one credential for every cluster; omit it and the app asks once on start. Per-cluster `username`/`password` override it |
| `password` / `apiKey` / `bearer` | plain, or `enc:v1:…` as written by the app (encrypted with your master password — a hash could not log in) |
| `jump_hosts.<id>` | SSH host, port, user, `keyFile` (OpenSSH format; passphrase is asked in the app, never stored) |
| `clusters[].via` | route through that jump host; the hostname is resolved **on the jump host** |
| `clusters[].tls` / `defaults.tls` | `auto` (OS store, else ask & pin — default), `system` (strict), `insecure` (lab only) |
| `clusters[].indexNameRegex` | named groups `<source>` and `<date>` drive the source picker on the Indices and Live logs pages. A **source** is the tenant inside an index name; a **client** is a whole cluster with its own URL, so one client holds many sources. `<client>` is still honoured for configs written before the rename |
| `defaults.volume` | The daily volume record's settings (0.3.45): `indexFormat` (default `logstash-*-YYYY.MM.DD`), field lists `tag`, `forwarder`, `sourceHost`, `sourceIp`, `eventSize`, `subSize`, `extra: {name, fields}` (each tried left to right, first one in the mapping wins), `sizeBasis` (`primary`, `total`, `eventSize`), `topValues` (25), `keepMonths` (13), `collectAt` (`06:00`, server time), `backfillDays` (30, 0 = off) and `backfillPerRun` (7) — missing days refilled a few a run while the cluster is calm — and `overrides.<cluster id>` (any subset). Edited on Config > Volume fields; the `UI_VOLUME_*` keys in config.txt lock a row. Full contract in [VOLUME.md](VOLUME.md) |
| `clusters[].volumeFields` / `defaults.volumeFields` | Legacy (before 0.3.45): fields the Indices page breaks daily volume down by. Built-in default `tag1, fwd_tag, fwdtag, src_hostname`. Read only while no `volume` is set (converted as in VOLUME.md "Legacy"); Config > Volume fields drops the `defaults` one on its first save. Each must be aggregatable; a `.keyword` sub-field is tried automatically |
| `clusters[].liveRetention` | how long logs stay on the cluster — `30d`, `90 days`, `3M`, `6 months`, `1y`. Drives the Volume report; omit it and the report says "not set" rather than assuming |
| `clusters[].snapshotRetention` | how long snapshots are kept in the repository. Falls back to the SLM policy's `expire_after` |
| `clusters[].backupCapacity` | total size of the snapshot repository — `2TB`, `500GB`, or a bare number of GB. Elasticsearch has no API for this (a repository is a mount point or a bucket), so without it the Volume report shows backup space used and required but leaves *available*, *free* and *Enough backup space?* unset rather than guessing |
| `clusters[].type` / `ulm` / `slm` | Desktop (0.3.47): `type: ci\|di\|onprem`; `ulm: true\|false` or `{enabled, bucket}`; `slm: expected\|none`. CI / DI default to ULM on and SLM none, On-Prem (and no type) to ULM off and SLM expected. ULM on with SLM none stops the no-snapshot and SLM-stopped alerts for the cluster. Hosted keeps these on the server instead (HANDBOOK "Cluster type and ULM") |
| `clusters[].logBucket` | Before 0.3.47: the S3 bucket the cluster's logs are archived to. Still read as `ulm.bucket` when that is not set; the edit dialog moves it there. Nothing in the app reads the bucket — the archive check lives in Zabbix. Also accepted as `log_bucket` |
| `defaults.readOnly` | `true` (default) — the core sends only GET/HEAD and `_search`-family POSTs. A write still gets out if you tick *Allow writes* for the session *and* it is an action you took by hand; `false` allows writes from anywhere |

Command line: `elasticpro-<version>.exe --config C:\path\config_cluster.json` (or `ELASTICPRO_CONFIG`) pre-provisions the file, handy on a jump server.

## Building

No Node.js anywhere: the UI is plain ES modules, the CLI is Rust.

> **Deprecated: desktop builds.** `cargo tauri build` and `tools/build-windows-cross.sh` ended with
> 0.3.52, and both `src-tauri/` and the script were removed from the tree in 0.3.54. The last
> desktop release is [0.3.51](https://github.com/karthick-dkk/elasticpro/releases/tag/v0.3.51); check that tag out to rebuild it.

**Run the UI in a browser** (development, tests):

```bash
cargo run -p elasticpro-core --features bridge --bin elasticpro-bridge -- ui 8765   # http://127.0.0.1:8765/
cargo test -p elasticpro-core --features bridge     # unit + integration (real sockets, real TLS)
cargo clippy -p elasticpro-core --features bridge --all-targets
node tools/check-ui.mjs                        # the UI has no bundler: parse + resolve imports
npm i jsdom && node tools/render-check.mjs     # render every page against a running bridge
```

This works on macOS and Linux as well as Windows — the core, its tests and the whole UI run
anywhere.

`lab/README.md` shows how to stand up a mock 80-cluster fleet and a restricted local `sshd`
to exercise the jump-host path end to end.

## How it is built

```
crates/elasticpro-core/   Rust core — everything with a security consequence
  guard.rs           read-only guard: GET/HEAD + search-family POST, checked before any socket;
                     writes need both the session unlock and a per-request flag
ui/js/core/writes.js the UI's single copy of that unlock, shared by every acting page
  tls.rs             OS trust store → trust-on-first-use pin (SHA-256 per host:port); SSH host-key pins
  ssh.rs             SSH client (russh): key/passphrase/password auth, TOFU host keys, reconnect with back-off
  socks.rs           in-process SOCKS5 on 127.0.0.1 → direct-tcpip channels on the jump host
  http.rs            one HTTP client per cluster (reqwest/rustls), exact error classification
  crypto.rs          AES-256-GCM + PBKDF2-HMAC-SHA512 for secrets in the config file
  vault.rs           OS credential store (Windows Credential Manager) — opt-in
  bridge.rs          the JSON message API the UI talks to
ui/                  the app UI: vanilla ES modules, no bundler
tools/               check scripts, installers, release tooling
docs/                HANDBOOK.md (full operator manual), screenshots
```

The UI never talks to the network. Every request goes through the core, which owns the
read-only guard, the TLS decisions and the tunnels — so no page, console or future code path
can route around them. The write unlock is no exception: it lives in the core, is never
written to disk, and grants nothing on its own — a request must *also* be marked as one the
operator asked for, which only a click does. An automatic refresh cannot write even while
the session is unlocked.

## Security

See [SECURITY.md](SECURITY.md). Short version: read-only towards Elasticsearch, credentials
never in plain text on disk, TLS and SSH host keys pinned on explicit consent, loopback-only
listeners, verify the release archive against `SHA256SUMS.txt`.

## Volume report

Sizing a cluster needs one number — how much it ingests per day — and that number is easy to
get wrong. A plain seven-day mean under-provisions whenever the window catches a quiet weekend
or a collector outage.

So the per-day figure is the **mean of the three heaviest of the last seven complete days**.
Taking the busiest three sizes against days that actually happen, and the report names the
days it used. Today's index is excluded throughout — it is still being written to, and
counting it drags every average down.

From that it derives, per cluster: the daily figure and a +30% planning buffer, live storage
and how long the free space lasts at the current rate, what the stated retention actually
costs and whether the disk can hold it, the 30/90/365-day requirements, the window of days
actually present on the cluster and in the repositories, and the same for the snapshot
repository once its size has been measured.

Repository size is not a number Elasticsearch reports cheaply, so it stays behind a
*Measure* button — one `_status` call per snapshot — and reads "not measured" until asked, or
"measured N of M snapshots: at least X" until every snapshot was read.
Rows that cannot be known say so rather than showing a confident zero.

The page reads as a spreadsheet: **one row per cluster**, every parameter a column, grouped
by what it is about, with the cluster column and the header pinned so a wide row stays
identifiable while scrolling. Any column sorts, YES/NO is coloured, and the CSV export uses
the same column definitions so the file and the screen cannot diverge. A per-parameter
summary view is available too.

It also reports what the cluster **actually enforces**, next to what the config says it
should: the **Applied ILM policy** (read from `_ilm/policy`, resolved to the policy the log
indices are really attached to, with the age its delete phase removes them at) and the
**Applied SLM policy** (its `expire_after`, schedule and counts). Where the two disagree the
report says so, which is how retention drift gets noticed.

The headline figures — per-day size, both retention policies, what the storage must hold and
how long the free space lasts — also appear on the **Summary** page, computed by the
same code so the two cannot disagree.

## Deleting an index safely

Before a live index is deleted, every snapshot repository is checked for it, and **only a
snapshot in state `SUCCESS` with no recorded failure on that index counts** — a `PARTIAL`
snapshot may hold a broken copy, and one still `IN_PROGRESS` has not finished writing it.
The confirmation shows the verdict per index with the newest good copy and where it is.

Indices with no good copy are **unticked by default** and have to be ticked back in on
purpose. "Delete it, it's in a snapshot" is the single most common way to lose log data
when the snapshot turns out to be partial, so the default is the safe one.

The check is one listing per repository, not one call per snapshot, so it is quick even
for many indices. If a repository cannot be read, the dialog says so and treats "not in any
snapshot" as "unknown" for that repository rather than as fact.

The same lookup powers **also search snapshots** on the Indices page: tick it and a name is
looked for both live and inside every snapshot, answering "was it deleted, and can it come
back" without opening two pages.

## Our own load on each cluster

The Request Centre shows how many requests **this app** sent to the whole fleet in the last
five minutes, and the Clusters page shows the figure per cluster with the rate it implies.
The core counts every request the moment it goes out; a request the read-only guard refused
never reached a socket and is not counted. It exists so "are we stressing Elasticsearch" is
a number rather than a worry.

For reference, measured with `tools/request-meter.mjs`: **one full refresh costs a cluster
14 requests** — the `_cat` and `_cluster` GETs behind the Clusters, Alerts, Nodes, Snapshots
and Volume pages, plus one snapshot listing per repository — and opening the Indices page
adds one more. All of them are cheap metadata reads. Auto-refresh is **off by default**; if
you turn it on at the default 30 s that is about 28 requests a minute per cluster. Re-run
the meter after adding a fetch to any page, so the number stays true.

ElasticPro's **own** health is the Request Centre's second tab, **Requests › ElasticPro health**
(`#/jobs/requests/health`, administrators; Jobs › Requests since 0.3.71): memory and CPU of the core and the report worker against
their container limits, OOM kills and CPU throttling, the core's response time per message, the
request gate, the fleet poller, report jobs with their concurrency, the data volume and 24 h
trends, with amber/red checks that each name the setting that fixes them. It reads
`SYSTEM_HEALTH` every 5 s while open and never asks a cluster anything; a dot on the Requests
nav entry turns amber or red when a check does. The contract and the message's shape are in
[HEALTH.md](HEALTH.md); the message is listed in [HANDBOOK.md](HANDBOOK.md).

## Disk balance

With more than one data node, the Nodes page says whether the data is spread evenly and —
the part that matters — whether **moving shards would actually fix it**.

Two different problems get confused here. A cluster can be *skewed*, one node heavy while
others idle, which relocation fixes. Or it can simply be *full*, every node near the
watermark, which relocation cannot fix at all. Telling someone to rebalance a full cluster
sends them down the wrong path for an afternoon, so the verdict distinguishes them and says
`would NOT help — add capacity` when that is the honest answer.

Thresholds come from the cluster's **own** watermark settings rather than assuming
Elasticsearch's defaults, which are routinely changed; when the cluster does not report
them the page says the numbers are assumed.

Alongside the verdict is a list of **suggested requests** — allocation explain, retry failed
allocations, confirm rebalancing is enabled, move a named shard between the two nodes it
identified, clear a flood-stage read-only block, find the oldest indices to delete. Each is
contextual: a flood-stage block is only offered when a node is actually at flood stage. They
open in the REST console prefilled rather than running from the page, because most of them
change cluster settings and should be read first. Anything that writes is labelled.

The verdict also becomes an alert, so it reaches the Alerts page and the nav badge.

## Volume analysis

The index list answers *how much did this cluster take yesterday*. Volume analysis answers
*which device or tag was responsible* — the question asked as soon as the first number moves.

Pick a field (`tag1`, `src_hostname`, or anything else in `volumeFields`) and it aggregates
the last 7–60 days into a daily series per value, with a chart, a sortable table, and CSV
export. Click a value to isolate its trend.

**A value is flagged when its latest complete day exceeds the mean of the previous seven by
more than 40%.** Today is excluded from both sides — it is partial, and counting it would
make every value look like it had collapsed. A value with no history, or a zero baseline, is
never a spike however large it looks. Spikes appear on the page and also become alerts, so
they reach the Alerts page and the nav badge.

One honest limitation: **the size figures are estimates.** Elasticsearch reports store size
per index, never per field value, so a value's share of the day's documents is applied to
that day's index size. The document counts beside them are exact, and the distinction is
stated on screen.

## Indices report and volume by host (0.3.54)

Two report kinds beside the volume workbook, in Reports › Exports and by mail
([REPORT-TYPES.md](REPORT-TYPES.md) is the contract):

- **Indices report** (`kind: "indices"`) — one row per index per day from a fresh
  `_cat/indices` per cluster, dated by the cluster's naming rule, index store size
  (`pri.store.size`) only; indices with no date in their name in a block of their own, days
  whose indices were deleted from the daily record, closed indices without figures. Mailed
  daily at 08:00 over the month so far once an admin turns it on.
- **Volume by host** (`kind: "hosts"`) — collected every day at 06:00 for every cluster: a
  composite aggregation per day × index × source host with event size, forwarded size and
  metadata fields (ClientID, branch, …), kept on the server for three months and read back
  as a workbook, a CSV bundle or the `HOSTS_QUERY` view. It pushes each cluster as hard as
  the cluster answers well (an adaptive limit, thread-pool checks, `Retry-After`), resumes
  where it stopped, and never holds a day or a workbook in memory.

Messages: `REPORT_RUN`, `REPORT_SCHEDULE_GET/SET` and `REPORT_SEND_NOW` take `kind`
(default `volume`); `HOSTS_QUERY {clusterId, period, q, sort, offset, limit}` (User, held to
the caller's clusters). Settings: the `UI_REPORT_INDICES_*`, `UI_REPORT_HOSTS_*`,
`UI_REPORT_CONCURRENCY_*` keys and `REPORT_CPU_SLOTS` in [SETTINGS.md](SETTINGS.md).

### The report worker (0.3.54)

The hosted stack runs the batch work in its own container ([WORKER.md](WORKER.md)): the same
image as the core with `ELASTICPRO_ROLE=worker`, its own memory and CPU cap
(`ELASTICPRO_WORKER_MEM_LIMIT`, default 1g; `ELASTICPRO_WORKER_CPUS`, default 1.0) and its own
request gate. The core (`ELASTICPRO_ROLE=core`) checks who may do what and hands report runs,
sends, stops and collections to it over the internal network; every read (Exports, Reports,
the hosts view, downloads) stays in the core, from the files the worker writes. A worker that is
down never touches monitoring: the core answers those actions `worker_unavailable` (EP-218)
and scheduled work resumes when it is back. A worker of another version refuses work
(`worker_version`, EP-219). The Request Centre shows the worker's requests labelled *worker*;
Requests › ElasticPro health shows its memory, CPU, gate and running jobs.

## Hosted on a server

The same core and UI can run on a Linux server and be used from a browser — three
containers, one exposed port, an authentication gate in front:

```bash
curl -fsSL https://github.com/karthick-dkk/elasticpro/releases/latest/download/install.sh \
  | bash -s -- --hosted                      # add --listen 9443 if something already holds 443
```

It pulls the published core image (`karthickdk02/elasticpro-core`) when the release has one and
compiles only when it does not — a cold build of the core is about twenty minutes. It also generates a
throwaway certificate, valid 30 days, and a starter config, and starts the stack. See
[deploy/README.md](deploy/README.md) for the install by hand and
[docs/HOSTED-DEPLOYMENT-PLAN.md](docs/HOSTED-DEPLOYMENT-PLAN.md) for the plan, the phases and
the decisions behind them.

The one thing to know before anything else: the core's HTTP mode trusts an identity header
that the reverse proxy sets *after* authenticating, so the core must never be reachable
except through that proxy. The compose file publishes nginx alone — on 443, or whatever `--listen`
chose; do not add a port for the core. Every write is audited as a JSON line on stdout with the user's name — the
record that answers "who deleted that index".

## Downloads

Every [release](../../releases) carries the Zabbix modules archive (`elasticpro-zabbix-modules-<ver>.tar.gz`,
its `.sha256`, `zabbix-modules-install.sh`), `install.sh` and `SHA256SUMS.txt`. The Docker images are on Docker Hub as
`karthickdk02/elasticpro-core`, `-nginx` and `-redis`, tagged with the release
(`-postgres` was published up to 0.3.76; the stack no longer has a database).

### Deprecated: desktop packages

The desktop packages (portable Windows zip, NSIS installer, `.dmg`, `.AppImage`, `.deb`, `.rpm`) ended
with [0.3.51](https://github.com/karthick-dkk/elasticpro/releases/tag/v0.3.51). They are not built or released any more; 0.3.51 stays on the releases page.

## Documentation

- [docs/HANDBOOK.md](docs/HANDBOOK.md) — operator manual (its desktop and Windows sections are deprecated since 0.3.52): configuration reference, deployment, what was verified
- [lab/README.md](lab/README.md) — local test bench (mock fleet + restricted sshd)
- [CHANGELOG.md](CHANGELOG.md)

`ES_delay_finder.py` at the repository root is a standalone operator script, not part of the
application: it reports log-delivery delay straight from Elasticsearch and mails a summary. It
shares its definition of a delayed device with the Live logs page (see the comment at
`ui/js/core/log-delay.js:485`), which is why it is kept alongside. It has its own configuration
block at the top of the file, is not covered by the test suite and is unsupported.

## Contributing

Issues and pull requests are welcome. Keep the invariants: no network access from `ui/`, no
new HTTP call site outside `http.rs`, no write that skips `guard.rs`, no secret written to disk
unencrypted, scripts idempotent. Before opening a PR run what CI runs:

```bash
cargo test -p elasticpro-core --features bridge
cargo clippy -p elasticpro-core --features bridge --all-targets
node tools/check-ui.mjs
```

`tools/render-check.mjs` (needs `npm i jsdom` and a running `elasticpro-bridge`) draws every page
and fails on the first exception — the static check cannot see a call to something that was
never imported, and a blank page is the usual symptom.

## License

[MIT](LICENSE)
