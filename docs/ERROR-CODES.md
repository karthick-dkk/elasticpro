# Error codes

Every failure ElasticPro shows ends with a code in brackets, for example
`that username and password do not match an account (EP-102)`. Quote the code when you
report a problem: it names the failure exactly, whatever the wording around it.

| Range | Raised by | Defined in |
|---|---|---|
| EP-1xx to EP-5xx | the ElasticPro server (core) | `crates/elasticpro-core/src/errors.rs` |
| EP-6xx | the ElasticPro page in the browser | `ui/js/core/error-codes.js` |
| EP-7xx | the ElasticPro module inside Zabbix | `zabbix/embed-module/views/elasticpro.embed.php` in the modules project, [integration-zabbix-elasticpro](https://github.com/karthick-dkk/integration-zabbix-elasticpro) |
| EP-999 | anything not given a code yet | |

A code keeps its meaning once it is given out. A new kind of failure gets a new code.

## Signing in and sessions (1xx)

| Code | Kind | What it means | What to do |
|---|---|---|---|
| EP-101 | `unauthenticated` | No session, or it ended. | Sign in again. |
| EP-102 | `bad_credentials` | The name and password do not match an account. | Check both. After 5 wrong passwords in a row the account locks for 15 minutes (the last admin is slowed instead, see EP-107). |
| EP-103 | `must_change_password` | The account still has its shipped password. | Set a new one. |
| EP-104 | `needs_bootstrap` | No account exists yet. | Create the first administrator. |
| EP-105 | `disabled` | The account is blocked. | An administrator unblocks it on the Accounts page. |
| EP-106 | `locked` | The account is locked, by an administrator or after too many wrong passwords. | An administrator unlocks it on the Accounts page; a self-lock also clears after 15 minutes. |
| EP-107 | `rate_limited` | Too many sign-in requests, or the last admin after 5 wrong passwords (one try per 30 seconds). | Wait, then try again. |
| EP-108 | `no_access` | An administrator set this account's role by hand to **No access** (Config → Zabbix, Zabbix users). Refused at sign-in and on every request. | An administrator presses Reset or sets a role on that row. |
| EP-109 | `last_admin` | The role map would leave nobody able to sign in as an administrator, so it was not saved. | Keep a group that makes an administrator who has signed in, pin a person as admin, or keep a local admin; a Zabbix admin who last signed in before 0.3.55 counts only after signing in again. |
| EP-110 | `forbidden` | Your role may not do this, or the cluster is not one you may see. | Ask an administrator for the access. |
| EP-111 | `no_token` | An API call without a token. | Send the token. |
| EP-112 | `session_expired` | The session timed out. | Sign in again. |

## The request (2xx)

| Code | Kind | What it means |
|---|---|---|
| EP-201 | `bad_request` | Something in the request is missing or not allowed; the message says what. |
| EP-202 | `bad_message` | The server does not know this request. Usually a page newer or older than the server. |
| EP-203 | `malformed` | The request could not be read. |
| EP-204 | `bad_method` | Not an HTTP method the server sends. |
| EP-205 | `unsupported`, `not_supported` | This build does not do that (for example accounts in the portable build). |
| EP-206 | `not_found` | No such cluster, account or file. |
| EP-207 | `name_taken` | That name is already used. |
| EP-208 | `aborted` | The request was cancelled. |
| EP-209 | `blocked_readonly` | A write while the cluster is read-only or the write guard is locked. |
| EP-214 | `overloaded` | ElasticPro already holds as many requests waiting for a cluster as it allows (`ES_QUEUE_MAX`, or `ES_QUEUE_PER_USER` for one person). Nothing was sent. The reply carries `retryAfterMs`, and the page asks once more by itself after that long. |
| EP-215 | `queue_timeout` | The request waited `ES_QUEUE_WAIT_MS` (or its own timeout, if shorter) for a free connection and got none. Nothing was sent. The Request Centre shows what holds the connections. |
| EP-216 | `response_too_large` | The cluster's answer is larger than `ES_MAX_RESPONSE_MB` (a page's request) or `ES_MAX_FLEET_RESPONSE_MB` (the poller's), or than the memory the core may spend on answers at once. It was not read, and nothing of it is shown. Narrow the request (`filter_path`, a smaller `size`, fewer indices) or raise the limit. |
| EP-217 | `too_many_clusters` | A report that collects per cluster was asked for more clusters than it runs at once (volume by host: 5). Nothing was queued; ask for fewer. |
| EP-218 | `worker_unavailable` | The core (role `core`) could not reach the report worker (docs/WORKER.md) to hand it a report run, a send, a stop or a collection — or did not try, because the worker's heartbeat (`worker/status.json`) is 30 s old or more (`detail` says which). Nothing was queued. Monitoring is not affected; scheduled reports and collections resume when the worker is back. `lastHeartbeatAt` says when it was last seen. Check `docker compose ps worker` and `docker compose logs worker`; both containers must share the data volume (the shared token is in it). |
| EP-219 | `worker_version` | The report worker runs another ElasticPro version than the core, and refuses work until both are the same, so a half-upgraded stack never mixes record formats. Finish the upgrade: `deploy/deploy.sh` moves both together (`docker compose up -d core worker`). |
| EP-220 | `already_running` | A job was asked to run while a run of it is still going (docs/JOBS.md, one run per job at a time): a log delay *Run now* during the timer's run, housekeeping during housekeeping, a Zabbix sync when the one going has not ended within a minute. Nothing was started. `runId` names the run that is going; it shows on the Jobs list (`JOBS_LIST`). Wait for it to end. |
| EP-221 | `retry_limit` | `JOB_RETRY` of a run that was already tried again as often as the retry limit allows (`JOB_SETTINGS_SET overall.retryLimit`, 3 by default; docs/JOBS.md "Retry"). Nothing was started. Run the job afresh (`JOB_RUN`), or raise the limit. |
| EP-222 | `retry_wait` | `JOB_RETRY` within the wait between two tries of the same run (`overall.retryWaitMinutes`, 5 by default). Nothing was started; `retryAt` says when it may be tried again. |

## Config, storage and secrets (3xx)

| Code | Kind | What it means |
|---|---|---|
| EP-301 | `no_config` | The server was started without a config file (`ELASTICPRO_CONFIG`). |
| EP-302 | `parse_error` | The config file does not parse. |
| EP-303 | `io_error`, `io` | A file could not be read or written on the server. |
| EP-304 | `bad_master` | The master password is wrong. |
| EP-305 | `no_creds` | No credential for this cluster. |
| EP-306 | `not_configured` | A feature that needs setting up first (Zabbix sign-in, Vault). |
| EP-307 | `fleet_off` | The fleet cache is turned off. |
| EP-308 | `weak_password` | A backup password needs at least 12 characters (docs/HANDBOOK.md, "Backup and restore"). Leave it empty to make a backup without credentials. |
| EP-309 | `bad_password` | The backup password is not the one this file's credentials were sealed with. Nothing was restored. |
| EP-310 | `password_needed` | This backup's credentials are sealed with a backup password and none was given. Type it, or restore with `skipCredentials: true` (the settings alone; the clusters ask for their credentials again). |
| EP-311 | `server_key`, `no_server_key` | The backup's credentials are sealed under another server's key (a scheduled or before-restore backup from another install): the settings restore, the credentials cannot. `no_server_key`: this server has no key to seal a kept backup's credentials with (`cluster-secrets.key` could not be made). |
| EP-312 | `not_a_backup` | The file is not an ElasticPro backup (`.epbak`, `format: elasticpro-backup`). |
| EP-313 | `newer_format` | The backup was made by a newer ElasticPro whose format this server does not read. Upgrade first; a restore never guesses at a format it does not know. |
| EP-314 | `corrupt`, `tampered` | The file's digest does not match its contents (damaged or edited), or its credentials belong to another backup. Nothing was restored. |
| EP-315 | `too_large` | The backup file is over 16 MB. |
| EP-316 | `audit_unavailable` | `ACTIVITY_LOG_FAIL=closed` and the activity log cannot be written (disk full, volume read-only, log off): changes are refused until it can. Reads and sign-ins carry on. Free the disk, or set `ACTIVITY_LOG_FAIL=open` (docs/ACTIVITY-LOG.md). |
| EP-317 | `compliance_refused` | `COMPLIANCE_MODE=strict` refuses this setting: certificate or host-key checks turned off, an `http://` cluster with credentials, an unencrypted mail server, or the Zabbix API's `ZABBIX_API_INSECURE` override (docs/HANDBOOK.md, "Compliance mode"). |
| EP-318 | `key_rotation_failed` | The cluster-secrets key could not be rotated; nothing was changed, the old key still opens everything. The message says which step failed (the key file not writable, a secret that does not open). |
| EP-319 | `address_refused` | The cluster address is not allowed: a link-local address (169.254.0.0/16, fe80::/10 — cloud metadata lives there) or outside `ALLOWED_CLUSTER_CIDRS`. |

## Reaching a cluster (4xx)

| Code | Kind | What it means |
|---|---|---|
| EP-401 | `timeout` | No answer in time. |
| EP-402 | `tls_untrusted` | The certificate is not trusted and not pinned yet. |
| EP-403 | `tls_pin_mismatch` | The certificate changed since it was pinned. The credential was not sent. |
| EP-404 | `tls_error` | The TLS handshake failed. |
| EP-405 | `connection_refused` | Nothing listens on that port. |
| EP-406 | `dns` | The host name does not resolve. |
| EP-407 | `unreachable` | No route to the address. |
| EP-408 | `connection_reset` | The connection closed before an answer; often HTTP sent to an HTTPS port. |
| EP-409 | `network` | Could not connect for another reason. |
| EP-410 | `tunnel_error` | The jump host tunnel is down. |
| EP-411 | `hostkey_unknown` | The jump host's SSH key is not trusted yet. |
| EP-412 | `hostkey_mismatch` | The jump host's SSH key changed. |
| EP-413 | `http_error` | Elasticsearch answered with an error status. |
| EP-414 | `client_error` | The request could not be sent. |

## Zabbix (5xx)

| Code | Kind | What it means |
|---|---|---|
| EP-501 | `zabbix_error` | The Zabbix API refused or failed. |
| EP-502 | `not_zabbix` | The address does not answer as Zabbix. |
| EP-510 | `bad_signature` | Zabbix sign-in: the two sides' pairing secrets differ. Re-pair under Administration → ElasticPro. |
| EP-511 | `stale` | Zabbix sign-in: the request is too old; the two hosts' clocks disagree. |
| EP-512 | `replayed` | Zabbix sign-in: that request was already used. |
| EP-513 | `no_role` | Zabbix sign-in: the role map gives this person no role — a Zabbix guest, a Zabbix role mapped to none, or (with the unmapped rule *no access*) a person in none of the mapped user groups; the message names their groups. |

## In the browser (6xx)

| Code | Kind | What it means |
|---|---|---|
| EP-601 | `worker_error` | The page could not reach the ElasticPro server, or got no JSON back. |
| EP-602 | `no_answer` | The server answered with nothing usable. |
| EP-603 | `no_clusters` | You are signed in and no cluster is visible to your account. |
| EP-604 | `sso_failed` | A Zabbix sign-in code could not be traded for a session. |
| EP-605 | `parse_error` | The cluster list arrived but does not parse. |
| EP-606 | `proxy_rate_limited` | nginx refused: this browser sent more requests per second than allowed. The page retries by itself; it shows only if that keeps happening. |
| EP-607 | `core_unavailable` | nginx could not reach the ElasticPro core (restarting or stopped). |
| EP-608 | `core_timeout` | The core did not answer within nginx's 120 s. |

## Inside Zabbix (7xx)

The module is the modules project's `embed-module`, shipped at the commit in
`deploy/zabbix/MODULES_REF`. The codes reached it after modules 2.1.2: modules 2.1.2 shows the
same three messages without the code in brackets.

| Code | What it means |
|---|---|
| EP-701 | The ElasticPro module is not paired with ElasticPro yet. |
| EP-702 | ElasticPro refused to sign this Zabbix user in. Its own code follows the reason. |
| EP-703 | ElasticPro lost the session three times in a minute and stopped retrying; usually the pairing secret differs. |
