# Settings file (config.txt)

A hosted install keeps its server settings in one file, `deploy/config.txt`, mounted into
the core at `/app/config.txt` with `ELASTICPRO_SETTINGS=/app/config.txt`. The keys and their
ranges are documented in `deploy/config.txt.example`; this page is what the **core** does
with them. (`deploy.sh` handles `LISTEN_PORT`, `ALLOWED_DOMAINS`, `ALLOWED_UI_IPS`,
`RATE_EXEMPT_IPS` and `CORE_MEM_LIMIT` itself; the core knows them and ignores them.)

## Precedence

```
config.txt  >  environment variable  >  config_cluster.json / Config page  >  built-in default
```

A key with a value is **managed** and wins. A key that is empty or absent is not managed:
whatever sits below it decides. The UI shows a managed setting as it is in force, locked,
with the note "managed by config.txt" (Config → Defaults, the Zabbix options, the alert
thresholds, the Zabbix connection card) and never writes it to the config file.

## File rules

`KEY=VALUE` per line; `#` starts a comment line; whitespace around key and value is trimmed;
one pair of surrounding quotes is tolerated; the last line for a key counts. Nothing wrong
with the file stops the core from starting:

* missing file, a directory in its place (Docker makes one for a bind mount whose host file
  does not exist), unreadable or not UTF-8: no settings, one warning;
* an unknown key: one warning for that key, ignored;
* a value outside its range or of the wrong type: a warning, and the key is **not managed**
  (the setting falls back as if left empty).

Warnings are in the core log (`docker compose logs core`), target `elasticpro_core::settings`.
Changes are read at start: `deploy/deploy.sh --apply-config` restarts the core.

## What the core does with each key

| config.txt | Applied as |
| --- | --- |
| `TRUSTED_PROXIES` | env `ELASTICPRO_TRUSTED_PROXIES` |
| `PROXY_AUTH_HEADER` (true/false) | env `ELASTICPRO_PROXY_AUTH`: single sign-on. Believe `X-Auth-User` (the person's e-mail address, the account name) from the proxy — nginx by its compose name, or an address in `TRUSTED_PROXIES` — and refuse sign-in and sessions to any request without it; API tokens still stand on their own (docs/OIDC.md). Default off |
| `PROXY_AUTH_GROUPS_HEADER` | env `ELASTICPRO_PROXY_AUTH_GROUPS_HEADER`: set to `X-Auth-Groups`. Unset (default): the older proxy mode, where `X-Auth-User` must match an existing account. Set: identity-provider mode, below. The groups (comma-separated) are always read from `X-Auth-Groups`, the header nginx sets; any other value is logged and read as that |
| `PROXY_AUTH_ROLE_MAP` | env `ELASTICPRO_PROXY_AUTH_ROLE_MAP`: `group=role` pairs, comma-separated (`ep-admins=admin, ep-ops=operator`); roles `admin`, `operator`, `user`, `guest`; the highest a person's groups map to wins. Default: empty |
| `PROXY_AUTH_DEFAULT_ROLE` (`user`, `guest`, `none`) | env `ELASTICPRO_PROXY_AUTH_DEFAULT_ROLE`: the role of a person none of whose groups is in the map. Default `user` (read-only); `none` lets nobody in who is not mapped. `admin` and `operator` are refused here on purpose |
| `PROXY_AUTH_REVALIDATE_MINUTES` (1-1440) | env `ELASTICPRO_PROXY_AUTH_REVALIDATE_MINUTES`: a live-update stream opened on the proxy's word closes when the proxy has not vouched for that person this long, and the page reconnects through the proxy. Default **15** |
| `LOCAL_LOGIN` (`on`, `break-glass-only`) | env `ELASTICPRO_LOCAL_LOGIN`. Default `on`. `break-glass-only`: the sign-in form accepts only local administrators flagged break-glass on the Accounts page; everyone else signs in through the identity provider. The core logs an error at every start while no such account exists |
| `SESSION_IDLE_HOURS` (0-87600) | env `ELASTICPRO_SESSION_IDLE_HOURS`: a session unused this long ends. Default **8**. `0` = idle never ends a session (the lifetime below still does). Wins over `SESSION_IDLE_DAYS` |
| `SESSION_MAX_HOURS` (1-8760) | env `ELASTICPRO_SESSION_MAX_HOURS`: a session this old ends, in use or not. Default **24**. The browser cookie is given the same lifetime |
| `SESSION_IDLE_DAYS` (0-3650) | env `ELASTICPRO_SESSION_IDLE_DAYS`: the older form of `SESSION_IDLE_HOURS`, still read when that is unset (`0` = never). Before 0.3.113 its default was "never"; it is now 8 hours unless set |
| `PASSWORD_MIN_LENGTH` (14-128) | env `ELASTICPRO_PASSWORD_MIN_LENGTH`. Default **14** |
| `PASSWORD_HISTORY` (0-24) | env `ELASTICPRO_PASSWORD_HISTORY`: a new password may not be any of the last N (the current one counts). Default **0** (off) |
| `PASSWORD_MAX_DAYS` (0-3650) | env `ELASTICPRO_PASSWORD_MAX_DAYS`: a local password older than this must be changed at the next sign-in. Default **0** (off) |
| `TOKEN_MAX_DAYS` (1-3650) | env `ELASTICPRO_TOKEN_MAX_DAYS`: the longest an API token may be made for. Default **365**. New tokens default to 90 days (or this, if lower); a token with no end date cannot be made |
| `PUBLIC_URL` | env `ELASTICPRO_PUBLIC_URL` |
| `FRAME_ANCESTORS` | env `ELASTICPRO_FRAME_ANCESTORS` |
| `ZABBIX_URL`, `ZABBIX_API_URL` | env `ELASTICPRO_ZABBIX_URL`, `ELASTICPRO_ZABBIX_API_URL` |
| `ZABBIX_ALLOWED_SOURCES` | env `ELASTICPRO_ZABBIX_ALLOWED_SOURCES` |
| `ZABBIX_SYNC_SECONDS` (30-86400) | env `ELASTICPRO_ZABBIX_SYNC_SECS` |
| `ZABBIX_VERIFY_TLS` | env `ELASTICPRO_ZABBIX_API_INSECURE` = `1` for false, `0` for true |
| `ZABBIX_CLUSTER_TEMPLATE` | env `ELASTICPRO_ZABBIX_CLUSTER_TEMPLATE` |
| `ZABBIX_SCOPE_USERS_BY_GROUP`, `ZABBIX_USE_ELASTICPRO_CREDENTIALS`, `ZABBIX_CREATE_HOSTS`, `ZABBIX_HOST_GROUP` | the config file's `zabbix:` options, overridden in `ZbxOptions::from_config` (every caller, including the Zabbix sign-in scope) |
| `ZABBIX_METRICS_HOST` | env `ELASTICPRO_ZABBIX_METRICS_HOST`: the Zabbix host the request figures are pushed to every 60 s by `history.push` (`zbx_push.rs`). Empty: no push, and no timer. Signed with the Zabbix link's (paired) token, whose role allows `history.push` from Zabbix modules 2.1.2 on, which means it can write to any trapper item in Zabbix. `ELASTICPRO_ZABBIX_METRICS_TOKEN_FILE` (server-only, never in `config.txt`) overrides it with a push-only token, the hardening option |
| `ACTIVITY_LOG`, `ACTIVITY_LOG_MAX_MB`, `ACTIVITY_LOG_KEEP` | env `ELASTICPRO_ACTIVITY_LOG`, `..._MAX_MB`, `..._KEEP` |
| `ACTIVITY_LOG_STDOUT` | env `ELASTICPRO_ACTIVITY_STDOUT` = `1` / `0` |
| `NOTIFY_DAYS` (1-3650) | env `ELASTICPRO_NOTIFY_DAYS` |
| `LOG_LEVEL` | env `RUST_LOG` = `<level>,audit=info` (the audit lines are warnings and stay on at `error`) |
| `POLL_HEALTH_SECONDS` (180-300) | env `ELASTICPRO_POLL_HEALTH_SECS` |
| `POLL_CONCURRENCY` (1-256) | env `ELASTICPRO_POLL_CONCURRENCY` |
| `POLL_MIN_GAP_SECONDS` (30-600) | the request policy's `minGapSec` (Config › Requests › Duplicate requests), read where it is used (`Policy::with_managed`); the field is locked |
| `POLL_PLAY_HEALTH_SECONDS` (60-3600), `POLL_PLAY_NODES_SECONDS` (60-3600), `POLL_PLAY_LIFECYCLE_SECONDS` (900-86400), `POLL_PLAY_SNAPSHOTS_SECONDS` (600-86400), `POLL_PLAY_INDICES_SECONDS` (300-86400), `POLL_PLAY_DELAY_FULL_SECONDS` (1800-86400), `POLL_PLAY_DELAY_LATE_SECONDS` (300-7200) | the request policy's `play.*` (Config › Requests › While Play runs), the same way; each locks its field |
| `ES_CONCURRENCY` (1-1024) | env `ELASTICPRO_ES_CONCURRENCY` |
| `CACHE_MB` | env `ELASTICPRO_CACHE_MB` (empty: a quarter of the container's memory limit) |
| `HOUSEKEEPING_MINUTES` (0-10080), `HOUSEKEEPING_CACHE_DAYS` (1-3650), `ACTIVITY_LOG_KEEP_DAYS` (0-3650) | env `ELASTICPRO_HOUSEKEEPING_MINUTES`, `..._CACHE_DAYS`, `ELASTICPRO_ACTIVITY_LOG_KEEP_DAYS` (`housekeeping.rs`). The housekeeping sessions job applies the session limits above (`auth::SessionLimits`, the same definition every request is checked against) |
| `HOUSEKEEPING_DRY_RUN` | env `ELASTICPRO_HOUSEKEEPING_DRY_RUN` = `1` / `0` |
| `UI_TLS` | the certificate switch (`insecure` = accept every certificate), instead of `defaults.tls` |
| `UI_READ_ONLY` | the core's read-only guard, instead of what a browser sends in PRIME |
| `UI_VOLUME_*` (18 keys) | the daily volume record's settings, over `defaults.volume` and every cluster override (docs/VOLUME.md); also in `managedDefaults`, below. `UI_VOLUME_INDEX_FORMAT` must contain `*` and `YYYY.MM.DD` once; `UI_VOLUME_COLLECT_AT` is `HH:MM` (00:00-23:59) in the core's local time — `TZ` in `deploy/.env`, UTC when unset; `UI_VOLUME_SIZE_BASIS` is `primary`, `total` or `eventSize`; `UI_VOLUME_TOP_VALUES` 5-100; `UI_VOLUME_KEEP_MONTHS` 1-36; `UI_VOLUME_BACKFILL_DAYS` 0-366 (0 = off) and `UI_VOLUME_BACKFILL_PER_RUN` 1-31 (docs/VOLUME.md "Backfill"); the field lists are comma-separated |
| `UI_SMTP_HOST`, `UI_SMTP_PORT` (1-65535), `UI_SMTP_SECURITY` (`starttls`, `tls`, `none`), `UI_SMTP_USER`, `UI_SMTP_PASSWORD_FILE`, `UI_SMTP_FROM` | the mail server for the volume report (docs/VOLUME.md "Reports and mail"), over `<data>/mail.json` field by field; named in `managed` of `MAIL_SETTINGS_GET`, not in PING. The password file is a path inside the core container, read when a mail is sent, and needs `UI_SMTP_HOST` (refused without it, by the core and by deploy.sh): while it is set, port, security and user come from config.txt (or 587/starttls) and are locked on the page, so that password goes only to a server config.txt names; `none` security is accepted only without a password. Server settings, not UI defaults |
| `UI_REPORT_TO` (comma-separated addresses), `UI_REPORT_SCHEDULE` (`monthly`, `weekly`, `daily`, `manual`), `UI_REPORT_AT` (`HH:MM`, server local time; the periods themselves are UTC dates), `UI_REPORT_SHEETS` (`daily`, `monthly`, `breakdown`, comma-separated) | the mailed volume report, over `<data>/report-schedule.json` (its `volume` entry); named in `managed` of `REPORT_SCHEDULE_GET`, not in PING |
| `UI_REPORT_INDICES_TO`, `UI_REPORT_INDICES_SCHEDULE`, `UI_REPORT_INDICES_AT`, `UI_REPORT_HOSTS_TO`, `UI_REPORT_HOSTS_SCHEDULE`, `UI_REPORT_HOSTS_AT` (same forms as `UI_REPORT_*`) | the indices report's and volume by host's schedules (docs/REPORT-TYPES.md), the `indices` and `hosts` entries of `report-schedule.json`; each locks its field, named in `managed` of `REPORT_SCHEDULE_GET {kind}`. `UI_REPORT_HOSTS_AT` is also when volume by host is collected, every day, for every cluster |
| `UI_REPORT_LOGDELAY_TO`, `UI_REPORT_LOGDELAY_SCHEDULE` (`monthly`, `weekly`, `daily`, `hourly`, `manual`), `UI_REPORT_LOGDELAY_AT` | the log delay report's schedule (docs/LOGDELAY.md), the `log_delay` entry of `report-schedule.json`; each locks its field. `hourly` is this report's alone: sent at `AT`'s minute past every hour, over the whole local hour before |
| `UI_REPORT_HOSTS_FIELDS` (comma-separated field names, at most 40), `UI_REPORT_HOSTS_MAX_PAGES` (1-100000, default 2000), `UI_REPORT_HOSTS_KEEP_MONTHS` (1-13, default 3), `UI_REPORT_HOSTS_REQUEST_TIMEOUT_S` (10-600, default 120), `UI_REPORT_HOSTS_PAGE_PAUSE_MS` (0-10000, default 200), `UI_REPORT_HOSTS_MAX_MINUTES` (5-1440, default 120), `UI_REPORT_CLIENT_ID_FIELD` (default `ClientID`), `UI_REPORT_BRANCH_FIELD` (default `branch`), `UI_REPORT_BRANCH_DEFAULT` (default `DC`, at most 60 characters) | volume by host's collection and fill, read where used (`report::hosts::HostsConfig`); shown in `collection` of `REPORT_SCHEDULE_GET {kind: "hosts"}` |
| `UI_REPORT_MAIL_MAX_MB` (1-100, default 20) | the largest report file attached to a mail, every kind; a larger one is not attached and the mail says it is in Reports › Exports |
| `UI_REPORT_CONCURRENCY_START` (1-8, default 2), `UI_REPORT_CONCURRENCY_MAX` (1-8, default 4; kept one under `ES_PER_CLUSTER`), `UI_REPORT_PAGE_TARGET_MS` (100-120000, default 5000), `UI_REPORT_CLUSTERS_AT_ONCE` (1-8, default 4) | how hard the indices and hosts reports push a cluster (docs/REPORT-TYPES.md "Concurrency") |
| `REPORT_CPU_SLOTS` (1-2, default 1) | blocking threads report files are built on, never the runtime's workers (docs/REPORT-TYPES.md "Isolation and failure") |
| `UI_*` (the rest) | `managedDefaults` in the PING reply, below |

### Sign-in rules

One definition each, in `crates/elasticpro-core/src/auth.rs`; the Accounts page shows the
ones in force (`USER_LIST` carries `sessionLimits`, `passwordPolicy`, `identity`,
`tokenMaxDays`, `tokenDefaultDays`, `expiryWarnDays`).

* **Sessions** (`SessionLimits`): 8 hours unused or 24 hours old, whichever comes first. An
  ended session is refused on its next request and removed from `sessions.json` at once; the
  limits are counted from the times stored in that file, so a restart does not reset them.
  A Play display link's session (a TV) is outside both: it lasts as long as its link and ends
  after a day unused. A Zabbix-frame session also ends after a day unused.
* **Passwords** (`PasswordPolicy`): at least 14 characters, and not one of about 1,100 common
  or guessable passwords (`common_passwords.txt`, including `elastic`, `zabbix` and the
  product's name; also checked: the word repeated, keyboard and number runs, fewer than five
  different characters, `1`/`l` swaps). Applies when a password is set or changed, never to
  an existing one at sign-in. Optional history and maximum age, above.
* **Wrong passwords**: 5 in a row lock a local account for 15 minutes (the last usable
  administrator is slowed to one try every 30 seconds instead). Every attempt costs a full hash,
  for a name that exists or not. During the 15-minute lock even the right password gets the
  ordinary "do not match"; an administrator's lock and a block are said only to whoever
  typed the right password. Each client address gets 20 sign-in attempts a minute;
  past that the answer is "rate limited" before any password is checked.
* **API tokens**: 90 days unless another length is chosen, at most `TOKEN_MAX_DAYS`.
  **Play links**: 90 days unless another length, or "permanent", is chosen; a permanent
  link carries a standing notice. Both pages warn from 14 days before an end date.

### First administrator (environment only)

| Variable | Default | What it does |
| --- | --- | --- |
| `ELASTICPRO_INITIAL_ADMIN_PASSWORD_FILE` | unset | a file holding the first administrator's password, read once, when there are no accounts yet. `deploy/initial-admin.sh ensure` makes it. The password must meet the rules above |
| `ELASTICPRO_INSECURE_DEFAULT_ADMIN` | unset | `1`/`true`/`yes`: with no file above, make `Admin` / `elastic` as before 0.3.113, forced to change it at first sign-in, with a warning at every start. For throwaway test instances only |

A hosted core with no accounts, no file and no `ELASTICPRO_INSECURE_DEFAULT_ADMIN` makes no
account and refuses to start (exit 78), naming the file and `deploy/initial-admin.sh`. An
existing install whose `Admin` is still on `elastic` keeps working, but that account must
change its password at the next sign-in.

### The report worker (environment only, docs/WORKER.md)

Set in `deploy/docker-compose.yml` / `deploy/.env`, not in config.txt (they are per container):

| Variable | Default | What it does |
| --- | --- | --- |
| `ELASTICPRO_ROLE` | `all` | `core`: people, the monitoring, every setting — report runs, sends, stops and collections are forwarded to the worker; `worker`: the daily volume collection, the report timer and queue, the hosts collection, report builds and mail, on an internal port only; `all` (unset, or any other word): everything in one process, as before 0.3.54. The shipped compose file runs `core` + `worker`. |
| `ELASTICPRO_WORKER_URL` | `http://worker:8766` | where the core (role `core`) reaches the worker |
| `ELASTICPRO_WORKER_PORT` | `8766` | the worker's internal port (`/run`, `/send-now`, `/stop`, `/queue`, `/health`) |
| `ELASTICPRO_WORKER_GATE_CONCURRENCY` | `16` | the worker's own gate: requests at once, every cluster together (all Background) |
| `ELASTICPRO_WORKER_GATE_PER_CLUSTER` | `4` | per cluster; in the worker the report controller's ceiling may use all of it |
| `ELASTICPRO_WORKER_GATE_PER_JUMP_HOST` | `4` | per jump host |
| `ELASTICPRO_WORKER_MEM_LIMIT` | `1g` | compose: the worker container's memory cap (its memory budget, reports share included, is sized from it) |
| `ELASTICPRO_WORKER_CPUS` | `1.0` | compose: the worker container's CPU cap |

The environment variables are set once, at the top of `main` in the bridge binary, before the
async runtime starts and before anything reads the environment (`std::env::set_var` is only
sound while the process is single-threaded). The desktop app has no settings file.

## What the UI is told

PING (every signed-in caller; nothing in it is secret) carries two objects holding only the
managed keys, under the names of `DEFAULTS` in `ui/js/core/config.js`:

```json
"managedDefaults": { "readOnly": false, "autoRefresh": true, "refreshIntervalSec": 60,
  "requestTimeoutMs": 15000, "diskWarnPercent": null, "diskHighPercent": 80, "diskCritPercent": 90, "snapshotStaleHours": 26,
  "logIndexPattern": "logstash-*", "timeField": "@timestamp", "tls": "auto",
  "liveRedraw": "pending", "defaultScope": "all", "tableRowsPerPage": 50, "maxLogRows": 200,
  "volumeIndexFormat": "logstash-*-YYYY.MM.DD", "volumeTag": "tag1, labels.tag1", "volumeForwarder": "fwdtag",
  "volumeSourceHost": "src_hostname", "volumeSourceIp": "src_ip", "volumeEventSize": "event_logsize",
  "volumeSubSize": "sub_size", "volumeExtraName": "Dataset", "volumeExtraFields": "event.dataset",
  "volumeSizeBasis": "primary", "volumeTopValues": 25, "volumeKeepMonths": 13, "volumeCollectAt": "06:00", "volumeBackfillDays": 30, "volumeBackfillPerRun": 7 },
"managedZabbixOptions": { "useElasticProCredentials": true, "createHosts": false,
  "scopeUsersByGroup": true, "hostGroup": "Elasticsearch clusters" }
```

The `volume*` field lists arrive as the comma-separated text config.txt holds; `VOLUME_SETTINGS`
answers the resolved settings with each list as an array and `managed` naming these keys.

`liveRedraw` (`UI_LIVE_REDRAW`) is how data the core pushes reaches the open page: `pending`
(the default) leaves the page alone while it is being used and draws what landed a few seconds
after the person pauses, with nothing on screen to say it was held; `live` repaints as it
lands; `manual` draws only on Refresh or when another page is opened.

`ui/js/core/managed.js` holds the last set; `effectiveDefaults` (alert-rules.js) and the config
normaliser apply it last, so it wins over the file and over thresholds retuned on the Config
page. The Zabbix connection status adds `managedBy: { field: "config.txt" }` for the link
fields the file sets.
