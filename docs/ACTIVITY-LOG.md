# Activity log

ElasticPro records what people do, reads included, as JSON lines in ECS field names, so a
SIEM can ingest the file as it is. Administrators see the latest of it on the Accounts
page under "User activity".

Since 0.3.113 it is **on by default** on the hosted build and it is the one record: the short
`audit` line on stdout for a change (writes only, kept short on purpose) is derived from the same
event, so the two cannot disagree. Every event is also mirrored to stdout
(`ACTIVITY_LOG_STDOUT`, on), so the container log — and a log forwarder reading it — carries a
copy off the host. Keeping **12 months off the host** is an operator requirement (SOC 2 CC7.2,
CIS 8.10): forward stdout or the file (see Forwarding) to a store that keeps a year.

## What is recorded

Every message a person sends to the server except background polling (PING, WHOAMI,
FLEET_STATE, EVENTS_TICKET, REQUEST_STATS, NOTIFY_LIST, POLICY_GET, TUNNELS,
ZABBIX_METRICS, SILENCE_LIST, CLUSTER_DATASET, PINS, BADGE, ACTIVITY_LIST). Since 0.3.113
`NOTIFY_PUT`, `PLAY_SHARE_PUT` and `ABORT_REQUESTS` are recorded: they change something.
Sign-ins carry `elasticpro.auth_method`: `password`, `proxy` (nginx in front signed the person
in), `zabbix-sso` or `token`.

Single sign-on through the authenticating proxy (docs/OIDC.md) has no sign-in message of its
own, so the server records it (`elasticpro.via` and `auth_method` `proxy`, `source.ip`, the
account name the proxy sent — never another header's contents, a group name or a token):

| `event.action` | When |
|---|---|
| `login` (success) | the proxy vouches for a name it had not vouched for within the vouch window (`ELASTICPRO_PROXY_AUTH_REVALIDATE_MINUTES`, 15 by default): once per visit, not per request |
| `proxy_account_created` | the account made at a person's first identity-provider sign-in, with its role and `elasticpro.detail.groups` = how many groups mapped it |
| `proxy_signin_refused` (failure) | a name with no usable account, groups that map to no access, a local account's name, an identity header sent twice (`duplicate_identity_header`, `detail` = how many of each), or a sign-in message while single sign-on is on and the proxy vouched for nobody (`detail.msgType`). The same name and reason at most once per vouch window, except the last, which is every time |

`proxy_signin_refused` counts in the failed sign-ins the security push sends to Zabbix
(`failedLogins`), and `proxy_account_created` in the role changes.

Also recorded, by the server itself (`user.name` `system`): `activity_log_anchor` (below),
`compliance_notice` / `compliance_enforced` once per start when a setting that turns a check off is
in force, `secret_key_migrated` when the start re-seals secrets under a configured key, and
`cluster_data_purged` when a removed cluster's cached data is deleted.
That includes every Elasticsearch request, GET and search included, sign-ins and sign-outs
(password, API token, Zabbix sign-in), account and token changes, configuration changes,
and requests the server refused (wrong role, locked guard, unknown cluster).

Never recorded: request bodies, passwords, API tokens, session ids, or the `text`,
`password` and `secret` fields of any message. For a failed sign-in the name that was typed
is recorded (first 64 characters), because a run of them against one name is the signal.

## Fields

| Field | Meaning |
|---|---|
| `@timestamp` | RFC 3339, UTC, milliseconds |
| `event.kind` | always `event` |
| `event.category` | `authentication`, `iam` (USER_*, TOKEN_*), `configuration`, `database` (ES), or `process` |
| `event.action` | the message type, lowercase: `es`, `login`, `user_add`, `sso_zabbix` ... |
| `event.outcome` | `success` or `failure` |
| `event.reason` | why it failed (failures only) |
| `error.code` | the `EP-nnn` code (failures only, see ERROR-CODES.md) |
| `user.name`, `user.roles` | who, and their role |
| `user.target.name` | the account an administrator acted on (USER_* only) |
| `source.ip` | the client address, honouring `X-Real-IP` from trusted proxies (see below) |
| `elasticpro.cluster` | cluster id |
| `elasticpro.via` | how the caller proved who they are: `session`, `token`, `proxy`, `sso`, `none` |
| `elasticpro.edition` | `hosted`, `installed` or `portable` |
| `http.request.method`, `url.path`, `url.query` | the Elasticsearch request (ES only) |
| `service.name`, `service.version` | `elasticpro` and the server version |

Absent fields are left out, not null. Example (one line in the file):

```json
{"@timestamp":"2026-10-16T09:14:03.512Z","event":{"kind":"event","category":["database"],"action":"es","outcome":"failure","reason":"this role may only read (EP-110)"},"error":{"code":"EP-110"},"user":{"name":"asha","roles":["user"]},"source":{"ip":"10.20.0.7"},"http":{"request":{"method":"PUT"}},"url":{"path":"/orders"},"elasticpro":{"cluster":"prod","via":"session","edition":"hosted"},"service":{"name":"elasticpro","version":"0.3.16"}}
```

## File, rotation, settings

Where the file is: the path `ACTIVITY_LOG` names; else, on the hosted build, `/app/activity/activity.jsonl`
when the audit volume is mounted at `/app/activity` (0.3.113 compose: a volume of its own, group
of the log shipper, setgid `2750`), so the log shares no disk, copy or permission with the files
that hold secrets; else `activity.jsonl` in the data directory, as before. Its directory is made
when missing. **Mode:** `0640` in `/app/activity` (the shipper reads it by group; the directory's
setgid gives every new file that group), `0600` anywhere else, `ACTIVITY_LOG_MODE`
(`ELASTICPRO_ACTIVITY_LOG_MODE`, octal, at most `0640`) to choose. The mode is set on every open,
after creation, so neither the process umask nor an init step's `chmod` can leave a rotated
file unreadable to the shipper. At the size limit it is renamed to `activity.jsonl.1`, older ones shift up (`.2` …
`.40`), and the oldest is deleted. A write error is warned about once and, unless
`ACTIVITY_LOG_FAIL=closed`, never fails the request.

| config.txt | Variable | Default | |
|---|---|---|---|
| `ACTIVITY_LOG` | `ELASTICPRO_ACTIVITY_LOG` | `<data>/activity.jsonl` | a file path, or `off`. The portable build has it off unless a path is set |
| `ACTIVITY_LOG_MAX_MB` | `ELASTICPRO_ACTIVITY_LOG_MAX_MB` | `50` | size at which the file rotates |
| `ACTIVITY_LOG_KEEP` | `ELASTICPRO_ACTIVITY_LOG_KEEP` | `40` (0.3.113; was 5) | rotated files kept: 40 × 50 MB = 2 GB at most, a year at up to ~12 000 events a day |
| `ACTIVITY_LOG_KEEP_DAYS` | `ELASTICPRO_ACTIVITY_LOG_KEEP_DAYS` | `365` (0.3.113) | housekeeping deletes rotated files older than this; a rotation that must drop a younger one says so (`retentionShort` in the health payload) |
| `ACTIVITY_LOG_STDOUT` | `ELASTICPRO_ACTIVITY_STDOUT` | **on** (0.3.113; was off) | each event also on stdout, target `activity`; `false` turns it off |
| `ACTIVITY_LOG_FAIL` | `ELASTICPRO_ACTIVITY_LOG_FAIL` | `open` | `closed`: while the file cannot be written, refuse every change (an Elasticsearch write, a configuration, account, role or token change, a jump host's passphrase or password) with `audit_unavailable` (EP-316); reads and sign-ins carry on. A message type not listed as a read is a change. `PRIME` (each page load) goes through only when it repeats what the core holds, judged by the state it would leave: one that carries a credential, takes one away (`sharedAuthHeader: ""` while a shared one is held, a cluster's `authHeader: ""` unless it is already connected without one), changes any field of any cluster (address — as sent, only a trailing `/` aside, so host case or an explicit default port is a change —, route, certificate setting, name, Zabbix groups, log fields, time zone, collection switches), the read-only switch, the certificate switch (`acceptAllCertificates`, on a core without a config file of its own) or the jump hosts is a change |

## Tamper evidence: the hash chain

Every line the server writes carries two more fields at its end: `prev_hash`, the previous
line's `hash`, and `hash`, the SHA-256 (hex) of the line's own bytes up to and including
`"prev_hash":"…"` closed with `}`. The first line of a new log has `prev_hash` of 64 zeros. An
edited, removed or inserted line breaks the chain at that line.

**Anchor lines** (`event.action: activity_log_anchor`, `elasticpro.detail.reason`) are written by
the server so that what it did itself never looks like tampering:

| reason | when | what it says |
|---|---|---|
| `start` | every start | continues the chain from the last complete line of the file (or of `.1`) |
| `rotation` | first line of a new file after a rotation | its `prev_hash` is the rotated file's last `hash` |
| `dropped` | after the queue was full | `lost`: how many events are missing from the file (the Accounts page and stdout still have them) |
| `write_error` | after a write failed (disk full) | `lost`: how many; a torn half line before it is reported as torn, not as an edit |

**What the check refuses besides an edited, removed or inserted line:**

- a file whose head was cut: its first chained line continues from a hash that is not in the
  file. Only a `rotation` anchor may begin a file that way, and only with the file before it
  (`.1`) there to continue from — or the server's note that it removed it (below). A `start`,
  `dropped` or `write_error` anchor there means the lines before it were cut;
- a file that begins with a rotation whose previous file is gone with nothing recording its
  removal (`previousMissing: true`);
- a file that does not continue from the rotated file before it (`continuesPrevious: false`):
  the head was cut, or the file was replaced by another (a fresh log starts from zero);
- unchained lines anywhere except before a chain whose first line is a `start` anchor from
  zero hash (what a version before 0.3.113 wrote, before its first start);
- a file with lines and no chain at all.

**Files the server removes itself.** A rotation pushes the oldest kept file out
(`ACTIVITY_LOG_KEEP`; with 0 it deletes the file it rotates), and housekeeping deletes rotated
files older than `ACTIVITY_LOG_KEEP_DAYS`. Before each removal the server adds the removed file's
last `hash` to `activity.jsonl.link` (`{removed: [{file, lastHash, at, by}]}`, the last 200), and
the check of the file that followed it continues from there. A file whose predecessor is gone
with no such note fails (`previousMissing`). Ship the note with the log.

**What a chain does not catch.** The hash is a plain SHA-256, not keyed: someone who can write
the file can rewrite **all** of it — every line after the one they changed, re-hashed — and the
chain verifies. Lines cut off the **end** of the file are not detectable from the file either.
Both are what the off-host copy is for: ship the file as it is written (see Forwarding) to a
host the ElasticPro host cannot write to, and compare. A keyed chain (HMAC) would need a key the
log writer holds and an attacker with file access does not; inside one container the two are
the same person, so it is not offered. The file's own protection is its mode (0640 in
`/app/activity`, a directory of its own) and the volume it sits on.

**Checking it.** An administrator sends `ACTIVITY_VERIFY` (no arguments). The answer
`{ok, verify: {ok, file, lines, legacyLines, chained, anchors, statedLost, torn, firstBroken?:
{line, reason}, startsFrom, continuesPrevious, lastHash, checkedAt}, log}` names the first line
that breaks the chain (`continuesPrevious`: whether the file's first chained line follows the
last line of `.1`; null when there is no `.1` to compare with). The core also checks once an hour
when it pushes its security figures to Zabbix (item `elasticpro.security[audit_chain_ok]`). From
the host, with an API token of an administrator:

```bash
curl -s -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"type":"ACTIVITY_VERIFY"}' https://<elasticpro>/bridge | jq .verify
```

Offline, on a copy (`docker compose cp core:/app/activity/activity.jsonl .`, or a file the forwarder
kept), with nothing but Python:

```python
import hashlib, json, re, sys
prev = None
for n, line in enumerate(open(sys.argv[1], encoding="utf-8"), 1):
    m = re.search(r',"hash":"([0-9a-f]{64})"}\s*$', line)
    if not m:
        print(n, "not chained"); continue
    covered = line[:m.start()] + "}"
    if hashlib.sha256(covered.encode()).hexdigest() != m.group(1):
        print(n, "edited"); break
    p = json.loads(line)["prev_hash"]
    if prev is not None and p != prev:
        print(n, "a line before it was removed or inserted"); break
    prev = m.group(1)
else:
    print("chain intact, last hash", prev)
```

Lines written before 0.3.113 carry no hash and are reported as not chained; the chain starts at
the first `start` anchor. The script checks edits and the links between lines only: it does not
refuse a cut head, a replaced file or a missing link to `.1` the way `ACTIVITY_VERIFY` does —
for those, compare the first line's `prev_hash` with the last `hash` of the file before it.

Writing is done by a background thread fed through a queue of 10,000 lines, so a slow disk
never slows a request. If the queue ever fills, further lines are dropped from the file
(not from the Accounts page) and a warning is logged at most once a minute.

**Whose `X-Real-IP` is believed.** `source.ip` comes from the `X-Real-IP` header nginx sets,
believed only from a trusted proxy: the compose service `nginx`, looked up by name (again every
30 s, and when a header comes from an address it does not know), and any IP or CIDR in
`ELASTICPRO_TRUSTED_PROXIES` (comma separated). From anyone else the header is ignored and the
TCP peer is recorded, so a container that reaches the core without going through nginx cannot
put an address of its choosing in `source.ip`. (Before 0.3.82, an unset list believed the header
from any peer.) A proxy of your own that talks to the core directly needs its address in
`ELASTICPRO_TRUSTED_PROXIES`; one in front of nginx needs nothing.

The Accounts page reads the last 1000 events, held in memory since the server started;
the file is the complete record. `ACTIVITY_LIST` says what it covers: `covers {held, max,
since (ms, when the server started), rolledOut, oldest (once events rolled out), notInFile}` — an
empty list is "none since then", never "none".

## Forwarding

The simplest is stdout: every event is on the core container's log (`ACTIVITY_LOG_STDOUT`,
on), so a Docker log driver or a forwarder reading container logs ships it with no mount. Keep
it 12 months.

To ship the file instead: since 0.3.113 the file is `/app/activity/activity.jsonl` in the core
container — a directory of its own (mode 2750, setgid), on a volume of its own, never next to the
files in `/app/data` that hold secrets — or the path `ACTIVITY_LOG` names. The core picks
`/app/activity` by itself when that directory exists; otherwise it stays at
`/app/data/activity.jsonl`. Files there are written 0640, so a forwarder that runs with the
directory's group can read them and nothing else. Give the forwarder read-only access to that
volume, for example by mounting it at `/var/log/elasticpro:ro` in a Filebeat or Fluent Bit service
in the same compose project (declare it as the existing volume). Alternatively set
`ELASTICPRO_ACTIVITY_LOG` to a path on a bind mount.

Filebeat:

```yaml
filebeat.inputs:
  - type: filestream
    id: elasticpro-activity
    paths: [/var/log/elasticpro/activity.jsonl]
    parsers:
      - ndjson:
          target: ""
          add_error_key: true
```

Fluent Bit:

```ini
[INPUT]
    Name   tail
    Path   /var/log/elasticpro/activity.jsonl
    Parser json
    Tag    elasticpro.activity
```

rsyslog:

```
module(load="imfile")
input(type="imfile" File="/var/log/elasticpro/activity.jsonl" Tag="elasticpro-activity:" Severity="info")
action(type="omfwd" Target="siem.example.com" Port="514" Protocol="tcp")
```

Rotation renames the file; filestream, tail and imfile follow that.
