# Index volume: per day, per month, by field

Developer contract for the daily volume record (0.3.45). The plan was approved on the
design canvas "Index volume plan". This file is the one place that says what each figure
means; the core implements it, and the UI, the CSV, the .xlsx and the mails show the
core's answers. None of them works a figure out again.

## What counts

Since 0.3.53 (docs/REPORTS.md "Which indices count") the indices are named by
**`indexPattern`**: one or more comma-separated index patterns, default **`logstash-*`**, no
date part needed (`logstash-*,app-*,-app-test-*`: a later pattern may exclude). Every index
`_cat/indices` lists for the pattern counts — data streams' backing indices included — and
each one counts in one of two ways:

- **Dated by name.** An index whose name carries `YYYY.MM.DD` (the first real date in the
  name that is not part of a longer run of digits: `logstash-linux-2026.10.20`,
  `.ds-logs-app-2026.10.20-000001`) counts **on that day in full**, as before: its sizes from
  `_cat/indices`, all of its documents on that day.
- **Split by time.** An index with no date in its name (`logstash-app`,
  `logstash-linux-2026.10`) is split into days by its documents' **time field** (`timeField`,
  default `@timestamp`): a document counts on the UTC day of its time field — the buckets of a
  `date_histogram` with `calendar_interval: 1d` in UTC, the day the collector has always used.
  Its documents, event bytes and sub size per day are measured; **its size per day is not**
  (Elasticsearch reports size per index, not per day): the record says so
  (`unmeasuredSizeIndices`, `priBytes`/`totalBytes` `null`), and nothing shares the index size
  out over its days.
- **`dayFrom: time`** (default `name`) splits **every** index by time, dated ones too.
- **The source** of an index is its name less the date, a data stream's `.ds-` and rollover
  generation (`-000001`) and the literal start of the pattern that names it (`logstash-*` →
  `logstash-`): `logstash-linux-2026.10.20` is `linux`, as under the format;
  `logstash-app` is `app`. A name with nothing left is its own source.
- **Legacy `indexFormat`** (`logstash-*-YYYY.MM.DD`: `*` the source, `YYYY.MM.DD` the day)
  still works: when the later layer that sets either sets `indexFormat` (for config.txt:
  `UI_VOLUME_INDEX_FORMAT` set and `UI_VOLUME_INDEX_PATTERN` not), the collector behaves
  exactly as before 0.3.53 — only names that fit count, the rest are listed by name as
  "skipped", a day's search names its indices in the path (`logstash-*-2026.10.20`), and no
  time field is asked about. One layer that sets both means the pattern. `patternSource`
  (`VOLUME_SETTINGS`, `VOLUME_FIELDS_CHECK`, and in `settings`) says which is in force:
  `"format"`, `"pattern"`, or `"default"` (the built-in pattern). `dayFrom: time` under the
  format splits the names that fit by time.
- **A day is final** when it was read at least 24 hours after it ended (UTC midnight;
  `schedule::FINAL_AFTER_MS`, the one number, since 0.3.89): documents keep arriving after
  midnight. Until then its figures are shown as "not final: read <time>" (`readAt`, `notes`), and
  the daily run reads it again — yesterday and the day before, one search each. Records written before 0.3.53 are read
  as they are and never rewritten.
- **Final means complete** (0.3.105, `Day::final_blocked`, the one rule): late enough is not
  enough. A day is final only when that read reached **every index of the day** and answered
  whole. It is **not final**, says why, and is never counted as final in a total, a month or a
  file while any of these holds:
  - the answer had failed shards or timed out — asked again on every run (and the retry); this
    alone is a failed run;
  - an index of the day is **red** (a primary shard with no copy): `_cat` gives a partly red
    index the size and count of only the shards it still has (Elasticsearch 8.15.3: 5 of 10
    documents, the missing shard simply left out), so the listing's `health` decides, not the
    size; the search counts the missing shards as failed (`no_shard_available_action_exception`)
    — asked again on every run. A red index is the day's, not the run's: the run succeeds, the
    prune goes on, and it is the next scheduled run that reads the day again. Indices split by time
    are read for `health` too: a red one keeps every day its search covers from being final — for
    as long as it stays red: an index split by time that is never repaired (and never deleted)
    keeps those days not final for good, each saying so;
  - an index **split by time is closed** (0.3.105): it may hold documents of any day, so every day
    read while it is closed is not final; the status names it and says to open it — read again on
    the first run that finds it open (the Volume by host day files the same);
  - an index of the day is **closed**: its documents are in no figure, and the search with
    `ignore_unavailable` skips it with no failed shard (8.15.3), so only the listing tells; the
    status says how many,
    and to open it (`POST /<index>/_open`) — read again on the first run that finds it open;
  - indices of the day were **deleted before the final read** (retention) — seen once the day is
    over by 24 hours (`schedule::final_from`): the day keeps what was measured while they were all
    there (`goneBeforeFinal`, or `live: false` when all went), is not searched again — a read now
    would count only what is left — and is not final. Not for good on one listing's word: a later
    listing that has every index the day recorded (`indexNames`) again — a short `_cat` answer, an
    index pattern edited and put back — clears it, and the day is read as any day. An index deleted before that (today,
    yesterday) does not freeze the day: the ones left are the day, read on as any day's, and it
    says how many went and when (`deletedIndices`, `deletedAt`: "1 index of this day was deleted
    (03 Dec 09:05 server time)", on today's status too; one wording, `deleted_early_note`, sent as
    `deletedNote` for the status line).
  Which indices went and which appeared is told **by name** (`indexNames`, the dated indices of
  the day as the last listing taken into it had them, 0.3.105; `collect::Diff`), never by the
  day's count, where one deleted and one created cancel out. A record of before 0.3.105 has no
  names: it is compared source by source, never less than by count.
  A **final** day keeps the figures of its final read: an index of it closed, red or deleted since
  is counted (`goneIndices`) and never read in place of what was measured; it stays final. An
  index that appears on it later (created or restored) is counted (`appearedAfterFinal`, "in no
  figure") and, once every index the listing has for the day can be read and no index split by
  time is red or uncounted, read again into a copy that replaces the day only when that read is
  whole and final; a read that is not leaves the day as it was (a failed search too: the run says
  it, the day keeps its words). Never while an index its final read had is gone or unreadable: that
  read would lack it, whoever asks (the backfill too). The read that makes a day final writes
  `readWhole` (0.3.105). A final day without it was made final by an older version, which did not
  record whether that read had every index — `sizedWhole` is the last listing's, not the read's,
  and 0.3.103 made days final over a red index `_cat` still sized — so it stays final with its
  figures and says "final (read by an older version; whether every index was read is not
  recorded)" (`Day::read_by_older`) — until the **backfill proves it**: a day of the backfill
  window (`backfillDays`) whose indices are all still there — none gone, none appeared, every one
  open and not red, no index split by time closed, red or uncounted — is read again, a few a run
  within `backfillPerRun`, oldest first, while the cluster is calm, into the same copy that is kept
  only when whole; kept, the day is final with `readWhole` and the label goes. A day that cannot
  be proven (an index of it deleted, closed or red since; or outside the window) keeps the label
  and is not searched. After the upgrade an auditor sees the label on every final day at first,
  then on fewer each run, oldest first — `backfillPerRun` days a run, 7 by default — until it is
  left only on days that cannot be proven. One that also lacked indices when read
  (`unreadableIndices` above 0) stays a warning, not "final", as before.
  Until 0.3.105 a final day's word `sizedWhole` was taken for this; it is the last listing's, not
  the read's.
  Documents that carry **no event_logsize** (or sub size) are not a shortfall of the read: that is
  what the data holds, and the sum over the documents that carry it is exact. Such a day is final
  and says so plainly: "final · 3 documents have no event_logsize" (`eventMissingDocs`), with the
  same words in the notes and every file; nothing is estimated for the rest.
  Every record is read by the rule in force wherever it is read (`Day::settle`: the month files,
  the history store's read-back): a day 0.3.103 left not final in its words ("its indices went
  before…") gets the words of now; a final day whose record says its final read was whole and also
  that it left indices out — which no version writes — is not final. A month summary made before
  (`rule` 0) is worked out again from its file until the next run writes it. The history store's
  copy of a day the read-back settles is written back once, as it now reads — only from a full
  read (Daily): the Monthly views read without the per-source figures (`light`), and a document
  written from that would replace the stored one with none.
  **Volume by host** day files are judged by the same rule (`Reach::short_of`, one definition with
  `Day::final_blocked`): the file's header keeps what its read reached (`reach`: closed, red and
  time-split red indices of the listing it was read from, and the daily record's
  `goneBeforeFinal`, or that it has the day not final with none of its indices left, `allGone`);
  read late but short, the day is not final in the view, the workbook, the CSV and the mail, and
  says why (`notFinalWhy`, with `notFinalCause`: `early`, `gone`, `closed`, `unreadable`). A day
  with no index left that the daily record has as not final is no empty final day. A checkpoint
  resumes only on the reach it began with. A held day not final for a closed or red index is read
  once more after 6 hours (`REFRESH_WAIT_MS`), one whose indices were deleted never.
- **When the final read comes, against retention**: the final read of day D is the first run at
  or after D+2 00:00 UTC — with `collectAt` 06:00 IST that is the daily run at 00:30 UTC on D+2,
  24 h 30 min after the day ended (with the clusters' spread, up to the end of the job's window).
  A cluster whose retention deletes D's indices before then (keeps less than about two days of
  dated indices, or deletes at the start of D+2 UTC) can never have D final: such days read
  "not final · indices deleted before the final read (last read …)". With a longer retention a day
  goes before it is final only when no whole read was possible in all that time (closed, red, the
  search timing out every run, the run failing or the backfill paused for query pressure); the
  backfill asks such days oldest first, the ones retention takes next.

| Figure | Source | When it cannot be read | Kind |
|---|---|---|---|
| Primary size per day | `_cat/indices` `pri.store.size` of the day's indices, summed | an index split by time counts on the day → `null` in every derived figure (the record keeps the dated part) | measured |
| Total size per day | `_cat/indices` `store.size` (with replicas) | as above | measured |
| Indices per day | count of the day's dated indices + time-split indices with documents on it | — | measured |
| Documents per day | `hits.total` of the day's `_search` (`track_total_hits`) | day not aggregated yet → `null` | measured |
| Event bytes | `sum` of the Event size field (default `event_logsize`, then `event_log_size`), with a `value_count` beside it | no numeric field in the mapping, or no document of the day carries it → `null`, shown "not measured" (Elasticsearch's sum over nothing is 0, which is not a size). Some documents without it → the sum, and how many (`eventMissingDocs`, `subMissingDocs`) | measured |
| Sub size | `sum` of the Sub size field (default `sub_size`, then `fwd_log_size`) | as above | measured |
| Documents per value | `terms` on the resolved field within the day's indices (`shard_size` 500) | field not found → `error`, never 0 | measured; `errorBound` (Elasticsearch's `doc_count_error_upper_bound`) above 0 → "approximate ±N" |
| Primary size per value | Σ over days of (value docs ÷ day docs) × day primary size | — | **estimate**, always labelled "est." |

`null` is "not measured". It is never rendered as 0.

## Settings (`defaults.volume` in the clusters file)

```yaml
defaults:
  volume:
    indexPattern: logstash-*            # one or more comma-separated patterns (0.3.53)
    dayFrom:     name                   # name | time: where a dated index's day comes from
    timeField:   "@timestamp"           # splits the indices with no date in their name
    # indexFormat: logstash-*-YYYY.MM.DD   legacy: in force when a later layer sets it
    tag:         [ tag1, labels.tag1, tags ]
    forwarder:   [ fwd_tag, fwdtag, observer.name ]
    sourceHost:  [ src_hostname, host.name ]
    sourceIp:    [ src_ip, source.ip, host.ip ]
    eventSize:   [ event_logsize, event_log_size ]
    subSize:     [ sub_size, fwd_log_size ]
    extra:       { name: Dataset, fields: [ event.dataset, log_type ] }
    sizeBasis:   primary        # primary | total | eventSize: what the graph and cards plot
    topValues:   25             # 5..100, values kept per field per day
    keepMonths:  13             # 1..36
    collectAt:   "06:00"        # retired in 0.3.105: still read, decides nothing (docs/JOBS.md "Windows")
    backfillDays:   30          # 0..366, 0 = off: how far back a run fills missing days ("Backfill")
    backfillPerRun: 7           # 1..31: the most such days one run fills for one cluster
    overrides:                  # per cluster, by cluster id; any subset of the keys above
      prod-eu: { forwarder: [ fwdtag ] }
```

- Each field row is tried left to right; the first name `_field_caps` knows on the
  day-index glob wins. A `text` field uses `<name>.keyword` when that is a keyword.
  Sum fields must be numeric.
- A cluster entry may also carry `volume: {…}` in `clusters[]`; it counts like an override.
  Entries in the file have no `id`: the core finds a cluster's entry by the id the UI primes
  it under (`core/config.js`; in the core `cluster_save::config_ids`): `_id` when set, else
  the slug of `name` (of the URL's host when there is no name), and an id already taken gets
  `-<position>` appended (`_index`, else the entry's index) until it is free. The keys of
  `overrides` are those ids too.
- **Legacy** `volumeFields` (defaults or cluster): read only when no `volume` is set (for a
  cluster: neither `clusters[].volume` nor an `overrides` entry).
  `tag1`→tag, `fwd_tag`/`fwdtag`→forwarder, `src_hostname`→sourceHost, `src_ip`→sourceIp,
  the rest→extra fields. The editor writes `volume` on its first save. One conversion
  (`settings::level_layer`) for the file and the desktop message.
- **Precedence**: built-in < `defaults.volume` < cluster override < config.txt. A config.txt
  key locks its row everywhere ("managed by config.txt").
- **Where the core reads them**: hosted, its own config file (ELASTICPRO_CONFIG); the message
  payload is ignored. Built-in settings only when the core has **no config file at all**. A
  config file that is there but cannot be read or parsed is not replaced by built-in
  settings: nothing is collected (the timer marks nothing and retries next tick, each
  cluster's `lastError` reads "the config file could not be read: …", `VOLUME_RUN` and
  `VOLUME_FIELDS_CHECK` answer `kind: "config_unreadable"`, report jobs fail with that
  error); the record is still shown, the replies carrying `configError`.
- **Desktop** (no config file): from the `volume` object the UI sends with each message:
  `{defaults: <defaults.volume>, cluster: <this cluster's override>, clusters: {<id>: <override>}}`.
  A cluster's override is `clusters[id]`; else, in a message about that one cluster
  (`clusterId`, or `clusterIds` naming only it), `cluster`; else `defaults.overrides[id]`.
  `VOLUME_RUN`, `VOLUME_MONTHLY_ALL` and `REPORT_RUN` over several clusters therefore apply
  each cluster's own override. A level may also be sent as legacy `volumeFields`.

### config.txt keys (hosted)

| Key | Kind | Managed name (PING `managedDefaults`) |
|---|---|---|
| `UI_VOLUME_INDEX_FORMAT` | text, must contain `*` and `YYYY.MM.DD` (legacy; in force only without `UI_VOLUME_INDEX_PATTERN`) | `volumeIndexFormat` |
| `UI_VOLUME_INDEX_PATTERN` | text, comma list of index patterns (no spaces, `/`, `\`, `?`, `#`, `"`, `<`, `>`, `\|`, `:`; none starting with `_` or `+`; the first not an exclusion; at most 20) | `volumeIndexPattern` |
| `UI_VOLUME_DAY_FROM` | enum name,time | `volumeDayFrom` |
| `UI_VOLUME_TIME_FIELD` | text, one field name | `volumeTimeField` |
| `UI_VOLUME_TAG_FIELDS` | text, comma list | `volumeTag` |
| `UI_VOLUME_FORWARDER_FIELDS` | text, comma list | `volumeForwarder` |
| `UI_VOLUME_HOST_FIELDS` | text, comma list | `volumeSourceHost` |
| `UI_VOLUME_IP_FIELDS` | text, comma list | `volumeSourceIp` |
| `UI_VOLUME_EVENT_SIZE_FIELD` | text, comma list | `volumeEventSize` |
| `UI_VOLUME_SUB_SIZE_FIELD` | text, comma list | `volumeSubSize` |
| `UI_VOLUME_EXTRA_NAME` | text | `volumeExtraName` |
| `UI_VOLUME_EXTRA_FIELDS` | text, comma list | `volumeExtraFields` |
| `UI_VOLUME_SIZE_BASIS` | enum primary,total,eventSize | `volumeSizeBasis` |
| `UI_VOLUME_TOP_VALUES` | int 5..100 | `volumeTopValues` |
| `UI_VOLUME_KEEP_MONTHS` | int 1..36 | `volumeKeepMonths` |
| `UI_VOLUME_COLLECT_AT` | text HH:MM — retired in 0.3.105: still read, decides nothing | `volumeCollectAt` |
| `UI_VOLUME_BACKFILL_DAYS` | int 0..366 (0 = off) | `volumeBackfillDays` |
| `UI_VOLUME_BACKFILL_PER_RUN` | int 1..31 | `volumeBackfillPerRun` |

## Collection (core, `volume_daily`)

- **When** (0.3.105): hosted only, in the volume window, 03:00–05:00 server local time by
  default, each cluster at its place in the window's first half; again in the retry window,
  08:00–09:00, only for a cluster whose run failed (that run's own three days) or that holds days
  past their finality and not final yet (those days), never a backfill day; at no other time by itself (docs/JOBS.md "Windows"; set on Jobs › Settings).
  A tick every 60 s runs a cluster when its place has come and its window session has not run
  (persisted, so a restart neither repeats it nor skips a missed one). A run still going when
  its window closes stops at its next safe point, `deferred` "window closed". **Collect now**
  (`VOLUME_RUN`) runs it at once at any hour for whoever asks, at most once per 60 s per
  cluster. `collectAt` is retired: still read from older files, it decides nothing.
- **Respects** the emergency stop and unreachable clusters. Stopped at the tick: nothing is
  started or marked. A scheduled run the stop ends later — while it waits for a permit
  (checked after the permit is acquired), before `_cat`, or with days left — gives its day
  back (`lastScheduledDay` is restored), so the first tick after the stop runs that cluster
  again; a scheduled run that completed, or failed for any other reason, counts as today's.
  The day is marked before the run so a crash is not repeated by every restart.
  At most 2 clusters at once, one request at a time per cluster, 60 s for the listing and
  `_field_caps`, 110 s for each day's search and the time split's histogram (`SEARCH_TIMEOUT_MS`;
  a big day behind a jump host takes a minute and more, under the gate's 115 s ceiling),
  `gate::Class::Background`, origin `volume-daily` in the request log (a report job's
  collection: `volume-report`). Searches only: works under read-only.
- **Tried again in the run**: a request that timed out or that a proxy or jump host turned
  away (502, 503, 504) is asked again after 3 s and after 10 s — three tries in all, the stop
  and a person's cancel asked before each (`collect::retryable`, `RETRY_WAITS_MS`). A failure
  after more than one try says how many ("… (3 tries)"). A 429 or a full search queue is not
  pressed again: that cluster is busy, and its run is deferred until it eases (docs/JOBS.md).
- **Never holds a request open**: `VOLUME_RUN` starts the clusters in the background (the
  report worker, on hosted) and answers at once — `{started, already, tooSoon, skipped,
  stopped, runId}` — so no proxy timeout (nginx's 120 s) applies to a collection, however long
  it runs. The page follows the run in the run log (`JOBS_LIST {jobId: "volume.daily"}`) and the
  cluster's `status.progress` (docs/REPORTS.md "Collect now").
- **Requests per run, per cluster**: one `_cat/indices`; when some index is split by time,
  one `_field_caps` and one `date_histogram` search; else one `_field_caps` when any day is
  to be searched; then one search per unfinished day (dated and time-split parts in the same
  search). All sequential, all in the same class and origin. Under the legacy format with
  `dayFrom: name` the requests are the ones before 0.3.53, byte for byte, but for the listing's
  `health` and `creation.date` columns (0.3.105).
- **Each run, per cluster** (`<expr>` is the `indexPattern`, or under the legacy format
  `indexFormat` with `YYYY.MM.DD` → `*`):
  1. `GET /_cat/indices/<expr>?format=json&bytes=b&h=index,status,health,docs.count,pri.store.size,store.size,creation.date`
     (`health` since 0.3.105: a red index is unreadable whatever size it gives; a partly red
     one gives the size of the shards it still has).
     Kept as read (`<data>/volume/<cluster>/listing.json`, with its time, the address and route it
     was read from without any login, and the index expression): the scheduled indices
     mail sends it, since a scheduled mail never asks a cluster (docs/REPORT-TYPES.md). The
     columns are one definition, `collect::CAT_INDICES_COLUMNS`, which the indices report's own
     read uses too.
     A 404 `index_not_found_exception` (a pattern that names an index outright) is an empty
     listing. Each index is dated by name or split by time ("What counts"). Group the dated
     ones by name day; refresh `indices`, `priBytes`, `totalBytes`, `sources` and `live: true`
     for every day that still has indices dated on it or time-split documents on it (step 2);
     days no longer present become `live: false` and are never changed again.
  2. When some index is split by time:
     `GET /<expr>/_field_caps?fields=…,<timeField>&ignore_unavailable=true` first — the time
     field must be a `date`/`date_nanos`, or the histogram would find no day and every
     time-split day would look gone — then one search over the open time-split indices:
     ```json
     { "size": 0, "track_total_hits": false,
       "query": { "bool": { "filter": [ { "terms": { "_index": [ "<time-split names>" ] } },
         { "range": { "<timeField>": { "gte": "<first kept day>", "lt": "<tomorrow>", "format": "yyyy-MM-dd", "time_zone": "UTC" } } } ] } },
       "aggs": { "days": { "date_histogram": { "field": "<timeField>", "calendar_interval": "1d",
                                               "time_zone": "UTC", "min_doc_count": 1, "format": "yyyy-MM-dd" } } } }
     ```
     (a report job: its period). The days it lists have time-split documents. When the time
     field is not a date, `_field_caps` or the histogram fails, or the histogram's answer is
     partial, the split is **unknown** this run: no time-split day is searched or taken for
     gone, and the run's `lastError` says why ("indices split by time not counted: …"). While
     a time-split index is closed, a day missing from the histogram is not taken for gone.
     Otherwise `GET /<expr>/_field_caps?fields=…&ignore_unavailable=true` when a day is to be
     searched, to resolve each row.
  3. For each day within `keepMonths` that is live with an open dated index or time-split
     documents, and is not yet aggregated as final (plus today, every run), one search — except
     the days before the run's own three (today, yesterday, the day before) within `backfillDays`, which are the backfill's (below, "Backfill"):
     at most `backfillPerRun` of them a run, after the run's own days, each only while the
     cluster is not under query pressure.
     Legacy format, `dayFrom: name`:
     `POST /<indexFormat with the date>/_search?ignore_unavailable=true&allow_no_indices=true`.
     Otherwise `POST /<expr>/_search?ignore_unavailable=true&allow_no_indices=true` with the
     body below plus a `query`: the day's dated indices in full and the time-split ones on
     that UTC day (the histogram's bucket bounds):
     ```json
     { "bool": { "minimum_should_match": 1, "should": [
         { "terms": { "_index": [ "<dated on the day>" ] } },
         { "bool": { "filter": [ { "terms": { "_index": [ "<open time-split>" ] } },
           { "range": { "<timeField>": { "gte": "2026-10-20", "lt": "2026-10-21", "format": "yyyy-MM-dd", "time_zone": "UTC" } } } ] } } ] } }
     ```
     (only one of the two parts when the day has only one). The aggregations:
     ```json
     { "size": 0, "track_total_hits": true,
       "aggs": {
         "ev":  { "sum": { "field": "<eventSize>" } },
         "sub": { "sum": { "field": "<subSize>" } },
         "by_index": { "terms": { "field": "_index", "size": 1000 },
                       "aggs": { "ev": {"sum":…}, "sub": {"sum":…} } },
         "f_tag":   { "terms": { "field": "<resolved>", "size": <topValues> },
                      "aggs": { "ev": {"sum":…}, "sub": {"sum":…} } },
         "m_tag":   { "missing": { "field": "<resolved>" },
                      "aggs": { "ev": {"sum":…}, "sub": {"sum":…} } },
         "…": "f_/m_ for forwarder, sourceHost, sourceIp, extra"
       } }
     ```
     `ev`/`sub` aggs are left out when that field is not resolved (the figure is `null`).
     Terms aggs are left out for unresolved rows (the row carries `error`). The `by_index`
     buckets of time-split indices with documents give `unmeasuredSizeIndices` (day and
     source) and the time-split sources (`priBytes`/`totalBytes` `null`).
  4. Prune month files older than `keepMonths` — only after a run that finished without an
     error or a stop, under settings the record may be pruned by: the config file's, a
     desktop message's, or built-in on a hosted core with no config file. A desktop request
     that carried no settings never prunes.
- **A past day that stays `final: false`** is asked again on every later run while it is
  live with an open index (within `backfillDays`: by the backfill, a few a run and only while
  the cluster is calm), and its `error` says why it is not final:
  - the search failed → "the search failed: …; asked again on the next run";
  - the answer had failed shards or timed out → figures kept, "N of M shards failed (…):
    figures may be short; asked again on the next run" (such an answer is never final);
  - `_field_caps` failed → "not aggregated: _field_caps: …; asked again on the next run";
  - all its indices are closed → not searched, "not aggregated: N of its N indices closed: their
    documents are in no figure; open the index to have the day measured (asked again when it is
    open)" (`closedIndices` N);
  - some of its indices are closed → the open ones are counted, the day is never final and its
    sizes are not the day's (`closedIndices`, `unreadableIndices`): "N of its M indices closed: …
    open the index to have the day measured"; a closed index has no size in `_cat`, and that is
    not 0;
  - some of its indices are red → the others are counted, "N of its M indices red (a primary
    shard with no copy): their documents may be in no figure; asked again on the next run"
    (`unreadableIndices`), never final, asked again on every run;
  - some of a final day's indices were deleted or cannot be read any more → the recorded figures
    are kept, the day stays final and says "N of M indices deleted or closed since" (`goneIndices`);
  - some of a day's indices went before it was over by 24 hours → the rest is read on, "N
    index(es) of this day were deleted (time)" (`deletedIndices`);
  - some of its indices went after that, before it was final → `goneBeforeFinal` for good, "not final:
    indices deleted before the final read: N of its M indices; the figures are the last ones
    measured, and a read now would count only what is left", not searched again;
  - all its indices went before it was final → `live: false` for good, "not final: indices
    deleted before the final read: the figures are the last ones measured" (or "…: it was never
    searched; only its sizes were measured"); a record of before 0.3.105 in the old words ("its
    indices went before …") is read in these;
  - a final day lists more indices than its final read had → it stays final, "N index(es) dated
    on the day appeared after its final read: in no figure; read again when every index of the
    day can be read" (`appearedAfterFinal`); searched again into a copy kept only when whole;
  - the time split is unknown this run (above) and the day was searched for its dated
    indices → figures kept, "the indices split by time were not counted: …; asked again on
    the next run" (never final; the last count of time-split indices stands);
  - the time split is unknown and the day has only time-split documents → not searched,
    "not aggregated: …; asked again on the next run";
  - a time-split index is closed and the histogram did not list the day → "not aggregated:
    some of the indices split by time are closed; asked again on a later run while they are
    open".
  A later whole answer makes the day final and clears `error`. A time-split day is final
  under the same rule as a dated one: its first whole answer 24 hours after the day is over.
- **`listedAt`** is set only by a run whose time split is known for every time-split index
  (none closed, none unknown): a day with no record may otherwise still have documents.

### Backfill (0.3.75)

A day the timer did not collect — the run failed, the cluster was busy or unreachable, the core
was down — is a gap in Reports › Daily & monthly although the cluster may still hold that day's
indices. The backfill fills such days on later runs, gently.

- **Which days** (`volume::backfill`, one definition): every day of the **window** — from
  `backfillDays` days before today (UTC) to three days ago, none before the first day
  `keepMonths` keeps — that the record does not hold as **final and measured** (`final: true`
  with a document count). After step 1 of the run every day that has an index on the cluster has
  a record, so each day of the window is one of:
  - *done* — final and measured: never asked again;
  - *fillable* — not final (never searched, the search failed, "N of M shards failed", the time
    split not counted …) or final without a document count, **and** it has an open index dated
    on it or time-split documents on it now (the collector's own day mapping: `Listing`, `Split`);
  - *gone* — not final, and its indices went (`live: false`), or some of them before its final
    read (`goneBeforeFinal`): kept as last measured, not asked again ("indices no longer on the
    cluster"), never shown as 0;
  - *no index* — no record: the cluster has no index on it, so there is nothing to fill it from;
  - *waiting* — its indices are there but all closed, or the time split is not known this run.
  Today, yesterday and the day before (read once more to be final) are the run's own days and are
  collected whatever the pressure.
  Days older than the window keep the rule above (asked every run while not final).
- **When**: in the daily run (the timer) and in Collect now (`VOLUME_RUN`), after the run's own
  days: the oldest fillable days first, at most `backfillPerRun` per cluster per run, so a long
  gap fills over a few runs instead of in one burst. A report job (`REPORT_RUN`) collects its own
  period as before and does no backfill.
- **Only while the cluster is calm**: before each backfill day, one
  `GET /_cat/thread_pool/search?format=json&h=node_name,active,queue,queue_size,rejected`
  (Background class, the run's origin, 30 s). The cluster is **under query pressure** when that
  reading finds a node's search queue over half full or more rejections than the reading before
  (`report::control::pool_pressure`, the hosts collection's rule), or when the one busy definition
  (docs/JOBS.md "Busy clusters") has a `pool` or `429` line for it. `slow` (answers over 8 s) does
  not count here: a day's aggregation over a big day takes that long by itself (it has 110 s), and
  counting it would pause the backfill on its own first search. A reading that fails says nothing.
  Under pressure the backfill stops for that cluster for this run — the run's own days are
  already collected — and its status says `paused`; the next run tries again. Pressure is not an
  error: the run ends `completed`.
- **Status**: the run writes `backfill` to `state.json`, and `status.backfill` in `VOLUME_DAILY`
  / `VOLUME_MONTHLY` carries it (`null` while the backfill is off or before its first run):
  `{at, from, to, missing, fillable, searched, filled, queued, gone, noIndex, waiting, paused}` —
  `missing` = days of the window not final and measured when the run began (`fillable + gone +
  noIndex + waiting`); `searched` / `filled` = backfill days asked this run / final and measured
  afterwards; `queued` = fillable days still not filled (the next runs' work); `paused` = why it
  stopped for pressure, else `null`. Reports › Daily & monthly and Indices › Summary show it in
  one line ("Backfill: N days queued · N with no index on the cluster · paused (query pressure)").
- **Run log**: the run's `note` says it ("backfilled 3 of 10 missing days", "backfill paused:
  cluster under query pressure (…)"); a run over several clusters sums them ("…; 12 days
  backfilled, 1 backfills paused for query pressure"). `records` counts every day searched,
  backfill included.
- **Requests per run, per cluster**, on top of the ones above: at most `backfillPerRun` searches
  and as many thread-pool readings. `backfillDays: 0` is exactly the collection before 0.3.75.

### Shared reads (0.3.82)

The daily volume run and the hosts collection of one cluster ask it two identical things — the log
indices (`_cat/indices` over the volume pattern) and their field mapping (`_field_caps`) — and by
default both start from 06:00, each cluster at the same place of its window. What one read, the
other uses instead of asking again (`volume::shared`):

- **The index list**, by its exact request path (both build it with one function from the same
  settings). The daily volume run always reads it fresh — its sizes are figures it keeps — and leaves
  it for the hosts collection, which uses it only for which indices count on which day and to split
  its pages, never for a figure.
- **The field mapping**: with the hosts collection on for the cluster, the daily volume run asks the
  hosts collection's wider field list (its rows' fields and the hosts metadata fields). `_field_caps`
  answers each field on its own, so the volume rows resolve exactly as from their own question.
- **Fallback**: should the cluster refuse the wider mapping question (a limit on the request
  line, say), the daily volume run asks its own shorter one at once — the hosts fields never cost the
  volume rows.
- **Only when**: the same cluster at the same address and route, the same path, read within 2 hours
  and on the same UTC day, and no
  index of the pattern is split by time (a rollover between the two reads could add a write index —
  such a list, and a mapping asked with the time field, is never kept). Otherwise the hosts
  collection asks the cluster itself, as before. In memory, at most 4 MB an answer and 32 MB in all.
- **Not shared: the heavy searches.** The day search (a `terms` top-N per field with sums) and the
  hosts pages (an exact `composite` of index × host with metadata) are different questions with
  different answers — terms counts are approximate across shards, a composite's exact — so neither is
  computed from the other: every figure and day file stays as it was. What drops is two requests per
  cluster and day.

### Store

`<data>/volume/<escaped cluster id>/YYYY-MM.json.gz`: `{version:1, days:{"2026-10-20": Day}}`,
plus `<data>/volume/<escaped cluster id>/state.json`: run status and month summaries, so
the all-cluster Monthly view reads one small file per cluster. Written tmp + rename,
0600. Nothing is held in memory between requests.

```text
Day = { day, final, live, aggregatedAt|null, totalsAt,
        indices, priBytes|null, totalBytes|null, docs|null, eventBytes|null, subBytes|null,
        unmeasuredSizeIndices, unreadableIndices, closedIndices, goneIndices, goneBeforeFinal,
        deletedIndices, deletedAt|null, appearedAfterFinal, sizedWhole, eventMissingDocs|null, subMissingDocs|null,
        sources: { "<source>": { indices, priBytes|null, totalBytes|null, docs|null, eventBytes|null, subBytes|null,
                                 unmeasuredSizeIndices, unreadableIndices } },
        fields:  { tag|forwarder|sourceHost|sourceIp|extra:
                   { field|null, error|null,
                     top: [ { value, docs, eventBytes|null, subBytes|null } ],
                     otherDocs, missingDocs, errorBound|null, otherEventBytes|null, missingEventBytes|null,
                     otherSubBytes|null, missingSubBytes|null } },
        error|null }
```

- `priBytes`/`totalBytes`: the `_cat/indices` sizes of the indices **dated by name** on the
  day; `null` when it has none (every document came from indices split by time).
- `unmeasuredSizeIndices` (0.3.53; absent, read as 0, on older records): time-split indices
  that had documents on the day, from its search. Their documents and event bytes are in
  `docs`/`eventBytes`/`subBytes`; their size is not in `priBytes`/`totalBytes`. While it is
  above 0 the day's size is **not measured**: every derived figure (rows, totals, month sums,
  cards, CSV, .xlsx) shows `null` for it, never the dated part as the day's size, never 0,
  never an apportioned share (`Day::sizes`, the one definition). Per source the same.
- `unreadableIndices` (0.3.89; absent, read as 0, on older records): dated indices whose size
  `_cat` did not give (closed, red), and since 0.3.105 every red one whatever size it gave. They
  leave the day's size not measured, as above, and the day not final.
- `goneBeforeFinal` (0.3.105; absent, read as 0): dated indices deleted after the day was over by
  24 hours and before its final read. Above 0 the day is never final and not searched again; its
  figures are the last measured.
- `deletedIndices`, `deletedAt` (0.3.105; absent, read as 0 / none): dated indices deleted before
  the day was over by 24 hours, and when that was seen. The rest is read on; said on the status.
- `appearedAfterFinal` (0.3.105; absent, read as 0): indices dated on a final day that its final
  read did not have; in no figure until a whole read takes them in.
- `sizedWhole` (0.3.89; absent on older records): the sizes are of every index dated on the day,
  as the last listing taken into the day gave them. It says nothing of whether a read was whole.
- `readWhole` (0.3.105; absent, read as false): written by the read that made the day final, which
  reaches every index of the day. A final day without it was made final by a version before
  0.3.105 (`readByOlder` in the daily rows: `final && !readWhole`, with at least one index).
- One run at a time writes a cluster's month files: the daily run, Refresh now and a report job's
  collection all take the cluster's one run flag (`volume.runs`, `report_claim`), so no two
  collections interleave a read and a write of the same file, and no copy is kept by one run on
  another's listing.
- `indexNames` (0.3.105; absent on older records): the dated indices of the day as the last listing
  taken into it had them; how indices that went or appeared are told (`collect::Diff`).
- `indices`: dated indices + `unmeasuredSizeIndices`.

### History store: write and read-back (0.3.53, docs/HISTORY.md)

- **Written** (hosted, only while `HISTORY_STORE_WRITES=true` and *Write history* is armed): after
  every collection (the daily run, Refresh now, a report job's) the days it changed — totals
  refreshed, searched, turned `live: false`, or a new `error` — go to the history store's queue as
  one `volume` document each (`_id` `cluster|day`, index `<prefix>-volume-YYYY.MM`). Its sizes are
  the whole-day figure (`Day::sizes`: `null` while the size is not measured), the same per source;
  top values are not kept there. The local record is written first and never waits for the store.
- **Read back** by `VOLUME_DAILY`, `VOLUME_MONTHLY` and `VOLUME_MONTHLY_ALL` for the days the
  local record does not reach: from the first day the view reads (the Daily window, its averages
  and cards; the first of the oldest month shown) to the day before the first day the local
  record covers (`history_store::oldest_local_day`, one definition for both views) — older than
  `keepMonths`, or a data directory that is new. Inside the local record a day without a record
  had no indices: it is not asked for. Paged reads (`<prefix>-volume-*`, 10 000 days a page by
  `search_after`, at most 5 pages, newest first; for `VOLUME_MONTHLY_ALL` one paged read for every
  cluster that needs one), the interactive class with an 8 s timeout, no write gate needed, only
  when a store URL is set, never for a display link. A local day always wins. Days from the store
  go through the same `derive` as local ones; the Monthly views merge **per day** before summing,
  so the month the local record starts in counts the store's earlier days and agrees with Daily.
  Rows: `source: "history"` (wholly from the store), `historyDays: n` (a month partly from it),
  `incomplete: true` (a month on or before the day a bounded read stopped). The reply's `history`
  is `{asked, from, to, reachable, days, truncated, truncatedBefore, templateMissing, message}`. A
  store that cannot be reached adds no day and no zero: `reachable: false`, `message` "in the
  history store · not reachable: …", and it is not asked again for 60 s. A store with no day and
  no ElasticPro template says nothing was ever written there (`templateMissing`).

## Derived figures (core, one definition each)

- **basis(d)**: `priBytes` | `totalBytes` | `eventBytes` per `sizeBasis` — the size ones as
  `Day::sizes` gives them (`null` for a day whose size is not measured).
- **Size not measured** (a day split by time, in whole or in part): left out of every size
  sum, mean and peak, and counted beside it: `sizeUnmeasuredDays` in the totals row, the month
  row (and `MonthSummary`; the size averages divide by `daysWithData − sizeUnmeasuredDays`)
  and the breakdown's totals. A breakdown's size estimate takes nothing from such a day (its
  documents and event bytes still count). Rows carry `unmeasuredSizeIndices`.
- **Average over N days for day d**: mean of basis over the N calendar days before d that
  have a record (d itself excluded). `changeVsAvgPct = (basis(d) − avg) / avg × 100`,
  `null` when there is no earlier day. A row carries how many days were averaged (`avgDays`,
  never assumed to be N) and how many earlier days the record has (`earlierDays`): a file says
  "no earlier day" only when that is 0.
- **Rows say what they rest on** (0.3.89): `readAt` (when the day's figures were read) and `notes`
  (`derive::day_notes`: not final, closed or deleted indices, documents without a size, failed
  shards), the same text in the tables, the workbook, the CSV and the mail.
- **Cards**: yesterday's basis; "Average per day · N days" = mean of the last N finished
  days (yesterday included); "This month so far" = Σ basis of the current month's
  finished days, the rule of the page, the Monthly table, the breakdown, the mail, the Monthly sheet and the hosts file (`days`,
  `daysMeasured`, `notFinal`, and today as of the last run in `todayValue`, beside it, never in it);
  "Event bytes · 30 days" = Σ eventBytes over the last 30
  finished days (`null` if none measured). The cards do not depend on the table's window:
  the record is read from `derive::cards_from(today, N)` (the earliest of the N days before
  yesterday, the first of the month, 30 days back) whatever `days` is; rows, totals and
  `sources` stay limited to the window.
- **Yesterday card change**: yesterday against the N days before it (the row rule). Play's fleet
  change is the same rule over the clusters that have it: each cluster's base is what its own
  change is against, never the average card, which counts yesterday.
- **Totals row** (Daily table): Σ over the days shown; a figure no shown day measured stays
  `null`.
- **Average per month** (Monthly graph's dashed line): mean of the month rows' basis over
  the months shown, the current month left out.
- **Top value** of a field on a day: the first `top` entry, with share = docs ÷ day docs.
- **Month row**: month, daysWithData, partial (current month), Σ priBytes/totalBytes/docs/
  eventBytes/subBytes, `basis`, `basisBytes` (Σ basis), `avgPerDay` (Σ basis ÷ daysWithData;
  eventSize: ÷ days with event bytes measured), `peakDay` `{day, bytes}` (max basis), and
  beside them on primary size whatever the basis: `avgPriPerDay` (Σ priBytes ÷ daysWithData)
  and `peakPrimary` `{day, bytes}`; liveDays/keptDays, top value per field over the month
  (by summed docs). `daysMeasured {docs, eventBytes, size, subBytes}`, `finalDays` and
  `daysInMonth` say how much of the month each figure covers.
- **Breakdown** (field, from, to, top): per value Σ docs, Σ eventBytes (measured),
  Σ estimated primary (rule above; `null`, never 0, when no day of it had a size), `errorBound`
  (days whose record predates it: `errorBoundUnknownDays`), share % of the estimated total, days seen. Rows
  "(not set)" (missing) and "all others" (other) are listed and counted.
- **Source filter**: totals per source come from `_cat` and `by_index`. Top values are kept
  for all sources together; under a source filter they are not available (shown "—").

## Messages

All return `{ok, …}`; failures carry `kind` and `message`. Cluster-scoped ones obey the
caller's cluster visibility. `volume` (desktop only, see above) is accepted on each. When the
config file cannot be read, the read-only replies (`VOLUME_SETTINGS`, `VOLUME_DAILY`,
`VOLUME_MONTHLY`, `VOLUME_MONTHLY_ALL`, `VOLUME_BREAKDOWN`) carry `configError`, and
`VOLUME_RUN` / `VOLUME_FIELDS_CHECK` fail with `kind: "config_unreadable"`.

| Type | Role | Request | Reply |
|---|---|---|---|
| `VOLUME_SETTINGS` | User | `{clusterId?}` | `{settings, patternSource:"format"\|"pattern"\|"default", managed:[names], source:"file"\|"message"\|"builtin", overrides:[clusterIds]}` |
| `VOLUME_FIELDS_CHECK` | User | `{clusterId}` | `{glob, patternSource, dayFrom, indices:{match, days, skipped:[names], skippedCount, dated, timeSplit}, timeField:{field, used, resolved, type\|null, note}, rows:[{key, tried:[..], resolved\|null, type\|null, note}]}` |
| `VOLUME_PATTERN_CHECK` | Admin (a limited admin: only clusters they see) | `{clusterId, indexPattern, dayFrom?:"name"\|"time"}` | `{matched, dated, undated, datedExample\|null, undatedExample\|null, clusterId, indexPattern, dayFrom}`; one `_cat/indices/<pattern>?format=json&h=index`, class `interactive`, origin `volume-pattern-check`, as the caller; matching nothing is `ok: true, matched: 0`; an unknown cluster or an Elasticsearch error is `ok: false` with `message` |
| `VOLUME_DAILY` | User | `{clusterId, days?:14..400, avgDays?:3..180, source?}` | `{settings, status, cards, days:[DailyRow], totals, sources:[names], skipped:[names], matched, timeSplit, newestDay}`; `newestDay` is the local record's newest day (`YYYY-MM-DD`, null when it has none), so a window with no row can say where the record ends |
| `VOLUME_MONTHLY` | User | `{clusterId, months?:1..36}` | `{settings, status, avgPerMonth, months:[MonthRow]}` |
| `VOLUME_BREAKDOWN` | User | `{clusterId, field, from, to, top?}` | `{field, resolved, rows:[..], totals}` |
| `VOLUME_MONTHLY_ALL` | User | `{months?}` | `{clusters:[{clusterId, name, months:[MonthRow]}]}` |
| `VOLUME_RUN` | User | `{clusterIds?}` (absent = every cluster the caller sees) | `{started:[ids], already:[ids], tooSoon:[ids]}` |
| `VOLUME_LAYOUT_GET` | Guest | `{}` | `{layouts:{daily, monthly, capacity, overview}}` |
| `VOLUME_LAYOUT_SET` | Operator | `{table:"daily"\|"monthly"\|"capacity"\|"overview", layout:{order:[keys], hidden:[keys], labels:{key:label}}}` | `{layouts}`; any other table, an unknown key, `cluster` hidden or not first (capacity, overview) → `bad_request` |

`status = {lastRunAt|null, nextRunAt|null, running, progress:{done,total}|null, lastError|null, window, retryWindow, backfill|null}`
(`window`, `retryWindow`: "03:00–05:00", "08:00–09:00", docs/JOBS.md "Windows"; `collectAt` is no longer sent; the
`VOLUME_SETTINGS` answer carries `windows`, as `JOBS_LIST` does)
(`backfill`: "Backfill" above)

`DailyRow = Day totals + {basis, avg, changeVsAvgPct, top:{tag,forwarder,sourceHost,sourceIp,extra: {value, share}|null}}`

Columns (keys) of the Daily table, in their default order (0.3.53: event_logsize first, as
Reports › Daily & monthly shows them; index store size belongs to Measure size): `day,
indices, docs, eventBytes, changeVsAvg` (also available, hidden by default: `topExtra,
topSourceHost, topForwarder, topTag, topSourceIp, subBytes, priBytes, totalBytes`).
Monthly: `month, daysWithData, docs, eventBytes, peakDay` (hidden by default: `topExtra,
topSourceHost, topForwarder, subBytes, from, priBytes, avgPerDay`). This default is what
`VOLUME_LAYOUT_GET` answers while nobody has saved a layout, and what the .xlsx sheets use
then (`volume::DAILY_COLUMNS` / `DAILY_HIDDEN`, `MONTHLY_COLUMNS` / `MONTHLY_HIDDEN`). A
saved layout is kept as saved.
Reports (docs/REPORTS.md), `cluster` locked first and never hidden — Capacity & retention:
`cluster, perDay, buffered, liveRetention, livePolicy, liveDisk, liveRequired,
liveShortfall, backupPolicy, backupDisk, backupRequired, backupShortfall`; Overview:
`cluster, type, yesterday, avg7, vsAvg, monthSoFar, diskUsed, diskLasts, liveRetention,
backups, daily` (`volume::CAPACITY_COLUMNS`, `OVERVIEW_COLUMNS`).

## CSV columns

- daily: `cluster, day, indices, docs, primary_bytes, total_bytes, event_bytes, event_bytes_measured, sub_bytes, change_vs_avg_pct, avg_days, final, read_at_utc, note`
  — one row per day of the period, a day without a record included; `avg_days` is the days averaged
- monthly: `cluster, month, days_with_data, primary_bytes, avg_primary_bytes_per_day, peak_day, peak_primary_bytes, docs, event_bytes, from_kept_record_days, period_from, period_to, days_in_period, docs_days_measured, event_bytes_days_measured, primary_bytes_days_measured, days_not_final`
  — the part of the month inside the report's period, its **final** days only (never today)
  — the primary columns are the month row's `priBytes`, `avgPriPerDay` and `peakPrimary`,
  never the basis figures (`avgPerDay`, `peakDay`), whatever `sizeBasis` is. In the .xlsx
  Monthly sheet the Average per day / Peak day columns follow the basis, as on the page, and
  their headers name it when it is not primary size ("Average per day · event bytes").
- Reports › Exports daily: a cluster with no day in the record has one row, its status saying why;
  monthly by cluster: the clusters chosen, a column per month and `days_note` ("2026-10: 12 of 31
  days", or that the server has no monthly record for it)
- Indices › Summary: `cluster, day, status, indices, docs, size_basis, size_bytes, avg_7d_bytes,
  avg_7d_days_recorded, <tag>=<value>_bytes_estimated…, note`; a value's size is always headed
  "estimated by document share" on the page
- breakdown: `cluster, field, field_resolved, value, period_from, period_to, docs, event_bytes, primary_bytes_estimated, share_pct, days_seen, note`
- Reports › Daily & monthly's own files: the daily one ends in `avg_days` (the days really averaged), `status`,
  `read_at_utc`, `note` (the server's notes, joined); the monthly one in `event_bytes_days_measured,
  docs_days_measured, final_days, note`. The `status` column is the Day by day table's status, word for
  word (`dayStatus`, one definition): *final*; *final · N documents have no event_logsize* (the sum
  over the others is exact; the `note` says "N of M documents have no event_logsize: the sum is over
  the ones that carry it"); *not final* (read before it was 24 h over); *not final · indices deleted
  before the final read (last read 21 Nov 06:00)*; *not final · N of M indices closed — open it to
  measure*; *not final · N of M shards failed · asked again*; *not final · N of M indices unreadable ·
  asked again*. No day is ever *final · incomplete* (0.3.105): a day whose figures leave indices out
  is not final. Not-final days count in the sums as before and are said beside them ("N days not
  final", `days_not_final`, `final_days`); the notes are on hover. The breakdown's notes are
  under its bars and in its `note` column.
- Figures kept on screen after a failed read (0.3.104): a file exported from them — Indices › Summary,
  Daily, Monthly, the breakdown — says so in every row's `note`: "figures from the read at
  <ISO time, UTC>; latest read failed: <reason>" (core/volume-daily.js `keptFiguresNote`), joined
  after the server's own notes. Never kept figures passed off as the latest.

## Reports and mail

This section is the **volume report** kind (`kind: "volume"`, the default). Two more kinds sit
beside it since 0.3.54 — the indices report (`indices`) and volume by host (`hosts`) — with
their own schedules in the same `report-schedule.json` (`{volume, indices, hosts}`; a file
written before 0.3.54 is one object and reads as `volume`): docs/REPORT-TYPES.md. Every
`REPORT_RUN`, `REPORT_SCHEDULE_GET/SET` and `REPORT_SEND_NOW` takes `kind`; each schedule has
a `period` (`cadence` — this section's — `yesterday` or `monthSoFar`). The volume report's
files are built on the report's own blocking slots too, and a file over
`UI_REPORT_MAIL_MAX_MB` (default 20) is not attached to its mail.

### Report jobs (Indices › Summary › Monthly › Generate report)

- `REPORT_RUN` (User) `{clusterIds:[..], period, format:"xlsx"|"csvzip", mail:bool}` queues
  **one job per cluster** (a client is a cluster). `period` is `{from:"YYYY-MM-DD", to}` or a
  preset: `"month:2026-10"` (a current month means "so far"), `"yesterday"`, `"last7"`
  (all from today's UTC date). Reply `{ok, jobs:[Job], refused:[{clusterId, reason}]}`: a cluster
  the caller cannot see is `refused` with `reason: "unknown"` (listed once however often it
  was asked for) and the rest are queued; a refusal of the whole request is a failure
  (`kind`, `message`), below.
- **Bounds**: at most 15 jobs (3 × the highest concurrency) of one person's may be queued
  or running at once, and 200 of everyone's; a request that would pass either is refused
  whole, nothing queued: `kind: "too_many_jobs"` with a message saying how many more fit.
  `REPORT_RUN` with `mail: true` counts one mail per job, at most 10 per person per hour
  (kept apart from the job list, so `REPORT_CLEAR` does not reset it): `kind:
  "too_many_mails"`. `REPORT_SEND_NOW` counts toward the person's 15; the schedule's own
  jobs count toward nothing.
- A job: (1) collects the days of its period that the record is missing (same collector,
  same rules, stoppable between days), (2) builds the file, (3) mails it when `mail` is set
  and SMTP is configured (else the job ends `done` with `mailError`). Progress
  `{done,total}` counts days collected plus one for the file.
- Collection follows the daily run's rules and shares its locks: one collection per cluster
  at a time (the daily run included) and two clusters at once, origin `volume-report`. The
  **emergency stop fails a job** that would have to collect (`error` says so; run it again
  when the stop is over) rather than holding a slot for an end nobody announced. A period
  whose every day is **settled** in the record is built without asking the cluster — under
  the stop too. A day is settled when its record is final, or gone from the cluster
  (`live: false`), or when it has no record and either comes before the oldest day the
  cluster's record keeps or had ended before the last run that applied a whole `_cat`
  listing to every kept month (`listedAt` in `state.json`, set by the daily run / Refresh
  now) — that listing would have given it a record had it had an index. Today never is.
  An unreachable cluster is not asked: the file holds what the record has and the job
  carries `warning`. A config file that cannot be read **fails the job** ("the config file
  could not be read: …"): it is neither collected nor built under built-in settings. On
  desktop each job applies its cluster's override from the message's `volume.clusters[id]`.
- A job's mail goes to the mailed report's `to/cc/bcc` (below), which only an admin sets:
  `REPORT_RUN` takes no addresses, so a user cannot send cluster figures anywhere else.
- At most `concurrency` jobs run at once: `overall.mostAtOnce` (default 4) less the collections
  running, at least one — docs/JOBS.md "Governor"; admin `REPORT_CONCURRENCY_SET {n}` (3..5) writes it;
  the rest wait in FIFO order and start as slots free. Persisted in `<data>/reports/jobs.json`
  (compact, written by a writer thread so no async worker waits on the disk; a burst of
  changes is one write of the last state; at most 200 finished + 200 waiting entries). A
  job running at restart is marked `failed: "the server restarted"`.
- `REPORT_JOBS` (User) `{}` → `{jobs:[Job], concurrency, running, queued, keepFileDays}`: every job the
  caller's visible clusters cover (status is shown to everyone, "for the tool"). `keepFileDays`
  is how long a file is kept (`report::KEEP_FILE_DAYS`); the page says it from there.
- `REPORT_STOP` (**Admin only**) `{id}` or `{all:true}` → stopped jobs end `stopped`.
- `REPORT_CLEAR` (User) `{}` removes finished/stopped/failed jobs **the caller started**
  (admin: all). `REPORT_DOWNLOAD` (User; the starter or an admin) `{id}` →
  `{name, mime, base64}`. Files kept in `<data>/reports/` for 7 days, then pruned; a job outlives
  its file, and then lists `fileKept: false` and its download answers `not_found` (EP-206) —
  both from one check, `Reports::file_on_server`. Removed means not there in a reports folder
  that can be read: with no data directory, or the folder gone or unreadable (a lost volume),
  the job carries no `fileKept` at all and its download answers `io_error`, never "removed".
- `Job = {id, kind:"cluster"|"mailed", clusterId, clusterName, clusterIds:[ids], period:{from,to,label},
  format, mail, by, createdAt, startedAt|null, endedAt|null,
  status:"queued"|"running"|"done"|"stopped"|"failed", progress:{done,total},
  file:{name,bytes}|null, fileKept?:bool, error|null, mailError|null, stoppedBy|null, warning|null,
  stopping:bool, sheets?:[names]}`. `kind: "cluster"` is a job `REPORT_RUN` queued (`clusterIds`
  is its one cluster); `"mailed"` is the schedule's or `REPORT_SEND_NOW`'s: one workbook for
  `clusterIds`, `sheets` the sheets it holds. `warning` is something the file should be read
  with (the cluster was unreachable: only the record is in it). `stopping` is true from the
  moment somebody asked a running job to stop until it ends. `mailStartedAt` (when the mail's
  SMTP session began, so a restart does not send it twice) is kept in `jobs.json` and is
  never in a reply; neither is the desktop's `volume`.

### The file

- `.xlsx`, sheets **Daily**, **Monthly**, **Breakdown** (one block per field: tag,
  forwarder, sourceHost, sourceIp, extra). Daily and Monthly use the shared column layout
  (`VOLUME_LAYOUT_*`: order, names, hidden). Byte columns are numbers (bytes) with a GB
  column beside primary size; `null` cells read "not measured". Breakdown estimate column
  header says "est.". Written by the core (zip + SpreadsheetML), no external tool.
- `.zip` of `daily.csv`, `monthly.csv`, `breakdown.csv` with the CSV columns above, and `about.csv`.
- **About** (0.3.89; every generated file, the last sheet of a workbook, `about.csv` in a zip,
  `report::about`): what it covers, when each cluster's figures were read from Elasticsearch (UTC
  and server time), when and by which version it was built, what the figures mean, and every
  warning — the same warnings stand in the mail's body and on the rows they affect.
- Name: `volume-<cluster>-<from>_<to>.xlsx`.

### Mail server (Config › Volume fields › Mail server (SMTP))

- `<data>/mail.json` `{host, port, security:"starttls"|"tls"|"none", auth:"password"|"none",
  user, from, password (encrypted at rest with the same key as cluster secrets),
  passwordFor}`.
- **A password goes only to the server it was typed for**, as a cluster credential goes
  only to its destination. The stored password is sealed with associated data
  `mail.json:password:{host}:{port}:{security}:{user}` and kept with that destination
  (`passwordFor`). Change host, port, security or user without typing the password again
  and it is not used: `MAIL_SETTINGS_GET` says `passwordSet: false`, `passwordStale: true`,
  `problem: "the mail server changed: type the password again"` (the page says "The mail
  server changed: type the password again." under the password box), and `MAIL_TEST` and every
  report mail stop before connecting (`not_configured`). Editing `passwordFor` by hand does
  not help: the seal does not open for another destination.
- Replies are flat (no `settings` wrapper), admin only:
  - `MAIL_SETTINGS_GET` `{ok, host, port, security, auth, user, from, passwordSet,
    passwordFrom:"stored"|"config.txt"|null, passwordStale, managed:[fields], configured,
    problem|null, canStorePassword, passwordStoreProblem|null}`. Never the password, not even
    its length. `problem` says what stops sending (no host or From, an invalid value, a
    password file without a user, a stale or missing password); `configured` is true when
    host and From are set. `canStorePassword: false` (the edition keeps no key at rest) comes
    with `passwordStoreProblem` saying why; a mail server without authentication still works.
  - `REPORT_SCHEDULE_GET` `{ok, enabled, to, cc, bcc, schedule:"monthly"|"weekly"|"daily"|"manual",
    at:"HH:MM", clusters:"all"|[ids], subject, sheets:[names], lastSent:{at, to, ok, error|null}|null,
    managed:[fields], timer:bool, nextSendAt:ms|null, nextPeriod:{from,to,label},
    mailConfigured:bool}`. `timer` is true on the hosted edition only (the one with a clock
    that sends); without it `nextSendAt` is null, which it is also when the schedule never
    will send (off, nobody to send to, manual). `mailConfigured` is "the mail server has no
    problem".
  - `MAIL_SETTINGS_SET`, `REPORT_SCHEDULE_SET` answer `{ok}` (the schedule's with the same
    `nextPeriod`) or a failure (`kind: "managed"` for a field config.txt holds,
    `"cannot_store_password"`, `"bad_request"`).
- config.txt (lock the field): `UI_SMTP_HOST` text, `UI_SMTP_PORT` int 1..65535,
  `UI_SMTP_SECURITY` enum starttls,tls,none, `UI_SMTP_USER` text,
  `UI_SMTP_PASSWORD_FILE` text (path read at send time, never echoed), `UI_SMTP_FROM` text.
  **`UI_SMTP_PASSWORD_FILE` needs `UI_SMTP_HOST`** (refused when config.txt is read, and by
  deploy.sh), and while it is set port, security and user come from config.txt or their
  defaults (587/starttls; the user must be `UI_SMTP_USER`) and are locked too: a password
  from config.txt goes only to a server config.txt names. `MAIL_SETTINGS_SET` changing any
  of them answers `kind: "managed"`.
- `MAIL_SETTINGS_GET` (Admin) → settings without the password, `passwordSet:bool`,
  `passwordStale:bool`, `managed:[keys]`. `MAIL_SETTINGS_SET` (Admin) (password only when
  typed, sealed for the destination the save ends with; empty keeps it).
  `MAIL_TEST` (Admin) `{to}` → `{ok, steps:[{step:"connect"|"tls"|"auth"|"send", ok, detail}]}`;
  a session that runs out of time fails the step under way (a server that never answers
  fails at "connect").
- "none" security is allowed only with `auth:"none"` (no password over plain text).

### Mailed report (Config › Volume fields › Volume report by mail)

- `<data>/report-schedule.json` `{enabled, to:[..], cc:[..], bcc:[..], schedule:"monthly"|
  "weekly"|"daily"|"manual", at:"07:00", clusters:"all"|[ids], subject:"ElasticPro volume
  report · {period}", sheets:["daily","monthly","breakdown"], lastSent:{at, to, ok, error}|null}`.
- Periods are **UTC dates**, like the days in the index names and `REPORT_RUN`'s presets:
  monthly → the previous calendar month of the UTC date; weekly → the previous Mon..Sun;
  daily → the UTC day before (after that day's scheduled collection finishes). Only the send
  **time** `at` is server local: a period goes out at the first `at` after its last UTC day
  has ended — on the 1st (Monday, the next day) where `at` falls after midnight UTC, which
  is the case from UTC-12 to UTC+7 for 07:00; a day later east of that, so a report never
  goes out before its last day is over. Hosted only, persisted so a restart does not resend.
- Every way a mailed job ends — sent, failed, stopped, or marked failed by a restart — is
  recorded as `lastSent {at, to, ok, error}`. A scheduled job the **emergency stop** cuts
  short gives its period back to the schedule, so the first tick after the stop sends it; one
  a **restart** cut short before its mail began gets one more try per period (one that
  brings the process down is not repeated by every restart; one whose mail had begun is not
  retried — it may have gone out). A cluster that fails to collect does not fail the mailed
  report: its sheets hold what the record has and the job carries `warning`.
- One mail, one attachment: an .xlsx with one sheet set per cluster (sheet names prefixed by
  cluster name, ≤31 chars). Body: per cluster yesterday, average per day (7), month so far ("N of M days
  measured"), when it was read, and every warning.
- config.txt: `UI_REPORT_TO` text (comma list), `UI_REPORT_SCHEDULE` enum
  monthly,weekly,daily,manual, `UI_REPORT_AT` text HH:MM, `UI_REPORT_SHEETS` text.
- `REPORT_SCHEDULE_GET` (and `REPORT_SCHEDULE_SET`'s reply) carries `nextPeriod: {from, to,
  label}`: the period the next scheduled send covers (UTC dates) — the current period while
  it has not been sent, else the next one, whole (next month, week or day); for `manual`, the
  period `REPORT_SEND_NOW` uses by default (the UTC month so far). On or off, the same. The
  page's "Download .xlsx" uses it instead of computing a period of its own.
- `REPORT_SCHEDULE_GET` / `REPORT_SCHEDULE_SET` (Admin), `REPORT_SEND_NOW` (Admin) → runs the
  mailed report for the current settings at once (as a background job). `REPORT_SEND_NOW`
  may name a `period` like `REPORT_RUN`; without one it is the schedule's period, or the
  current month so far for `manual` (both from the UTC date). It does not count as the
  schedule's send (its end is recorded in `lastSent`, but it never gives a period back).
- A missed send (the core was down at `at`) goes out once on the first tick after; saving a
  schedule counts a period whose send moment has already passed as handled, so switching a
  monthly report on on the 20th does not send last month's three weeks late. A cadence or
  `at` changed in config.txt is the same change: the first tick after the start that brings
  it in (the file keeps what it last saw, `seenSchedule`/`seenAt`) counts the passed period
  as handled too.
- Every mail send is an audit line (who, to-count, ok), never the addresses' contents of the
  attachment, never the password.
