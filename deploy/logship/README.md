# deploy/logship — shipping the activity log off the host

`deploy/deploy.sh --apply-config` writes `fluent-bit.conf` here from `LOGSHIP_TARGET` in
`deploy/config.txt` and turns on the `logship` compose profile; an empty `LOGSHIP_TARGET` removes
the profile again (the file stays, unused). Do not edit `fluent-bit.conf` by hand: the next
`--apply-config` replaces it.

What runs: fluent-bit (`logship` service, image pinned by digest), as uid 4998 with group 4999,
read-only root, no capabilities. It mounts:

| Mount | What | Access |
|---|---|---|
| `activity-log` volume at `/app/activity` | the activity log the core and the worker write (`activity.jsonl`, files 0640, folder 2750, group 4999) | read-only |
| `./logship` at `/fluent-bit/etc/elasticpro` | this folder: the config | read-only |
| `logship-state` volume at `/state` | where it stopped (`tail.db`) and its disk buffer | read-write, its own |

It does **not** mount the core's data volume: the sealed cluster passwords, the session store and the
other credential files there are out of its reach.

Targets:

- `syslog+tls://host:6514` — RFC 5424 over TLS (recommended); `syslog+tcp://host:514` and
  `syslog+udp://host:514` for a collector on a trusted network.
- `https://host[:port]/path` — JSON lines, one per activity entry, by POST.

`LOGSHIP_TLS_VERIFY=false` stops it checking the target's certificate (a lab collector with a
self-signed certificate); leave it empty in production.

While the target is away it buffers on disk (up to 512 MB in `logship-state`) and retries without
limit; after a restart it goes on from the line it stopped at, so nothing is sent twice or lost.

What it does not ship: the containers' own logs (`docker compose logs`). Send those with the
Docker daemon's log driver (`/etc/docker/daemon.json`, `"log-driver": "journald"` or `syslog`) —
see `deploy/PRODUCTION.md`, Host baseline. Keeping 12 months of the activity log is the operator's
side: the collector's retention, not this host's.

Check it: `docker compose logs logship` shows each flush; `docker compose exec core tail -1
/app/activity/activity.jsonl` is the newest line the collector should receive.
