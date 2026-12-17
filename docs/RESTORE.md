# Restore

How to get a hosted ElasticPro back after losing the server, the data volume or a bad change, and
how to prove once a quarter that you can. The message contract of backups is in docs/HANDBOOK.md
("Backup and restore — the message contract"); this page is the procedure.

## What to protect, and where

Three things, kept in **three different places**. Any two of them together open every secret, so
never keep the key with either of the others.

| What | Where it is | How it is copied | Who can read it |
|---|---|---|---|
| ElasticPro backups (`.epbak`) | `<data>/backups/` (daily at 02:00, the last 14) | `BACKUP_EXPORT_DIR` copies every kept backup off this host | the credentials inside are sealed under the server key |
| The data volume (accounts, sessions, tokens, caches) | the Docker volume | a volume archive before every upgrade (below) | secrets on it are sealed; account passwords are hashes |
| The key file | `deploy/secrets/cluster-secret/key` on the host (mounted at `/run/elasticpro-cluster-key/key`) | copy it once to your password manager or vault, and again after every rotation | opens every sealed secret |

A backup does **not** hold accounts, sessions, API tokens, the Zabbix API token or display links
(docs/HANDBOOK.md). Accounts come back from the volume archive; the rest is issued again.

## Targets

| | Target | How it is met |
|---|---|---|
| **RPO** (data you can lose) | 24 hours of settings | the daily backup, copied off-host by `BACKUP_EXPORT_DIR`. Cluster data is not lost: it is re-read from the clusters |
| **RTO** (time to serve again) | 2 hours | a new host, `deploy.sh`, the key file, one restore. The first full poll of every cluster takes minutes after that |

Activity log: its own target. It is forwarded off-host as it is written (container stdout, 12
months retention at the log store); the copy on this host is not restored.

## Before an upgrade

`deploy.sh --upgrade` archives the data volume before it changes anything (builder A, 0.3.113):

```bash
docker run --rm -v <compose-project>_core-data:/data:ro -v "$PWD/backups":/out busybox \
  tar -czf "/out/pre-upgrade-$(date +%Y%m%d-%H%M%S).tgz" -C /data --exclude=./cache --exclude=./sessions.json .
chmod 600 backups/pre-upgrade-*.tgz
```

The archive leaves out the fleet cache (re-read from the clusters) and open sessions (people sign
in again). Its secrets are sealed under the key, which is not in it.

## Restore on a new host

1. Install as for a new server (`deploy/README.md`), **without starting it yet**.
2. Put the key file back: `deploy/secrets/cluster-secret/key`, mode 0440, group the install's
   `ELASTICPRO_GID` (the core runs as uid 999 and reads it through that group). Do this before
   the first start: without the file the compose entrypoint does not point the core at a key
   file, and the core falls back to `cluster-secrets.key` in the data volume — which a restored
   volume holds only if it was archived before that copy was removed (docs/HANDBOOK.md, "The
   copy left in the data volume after an upgrade") — or makes a new one, under which none of the
   restored secrets opens. With `ELASTICPRO_CLUSTER_SECRET_KEY_FILE` set explicitly, a missing
   or unreadable file stops the start instead, on purpose.
3. If you have a volume archive: restore it into the new volume before the first start:
   ```bash
   docker run --rm -v <compose-project>_core-data:/data -v "$PWD/backups":/in busybox \
     tar -xzf /in/pre-upgrade-<stamp>.tgz -C /data
   ```
   That brings accounts, roles, tokens and every setting back. Skip step 5 if it is recent enough.
4. Start: `./deploy.sh`. Check the key id is the one you expect (`SECRET_KEY_STATUS`).
5. Sign in as an administrator. System › Backup & restore › upload the newest `.epbak` from the
   export directory › **Preview** (writes nothing; it says per section what would be added or
   changed) › **Restore**, mode *Replace* for a new host, *Merge* to bring back one bad change.
   A kept backup's credentials open only with this server's key, which you put back in step 2; a
   downloaded one asks for the backup password it was made with.
6. Pair Zabbix again (Config › Zabbix): the token is never in a backup.

## Verify a restore

After every restore, and in the quarterly test:

- System › Health shows every cluster green or explains why not; Clusters lists the count the
  backup's preview said.
- A cluster that uses a kept credential answers (its row is not "credential needed").
- `SECRET_KEY_STATUS` names the key id you expect; the health payload (`SYSTEM_HEALTH`,
  `core.audit`) says the activity log is writable; `ACTIVITY_VERIFY` (docs/ACTIVITY-LOG.md) passes.
- The activity log has a `backup restored` event naming who restored which file.

## Quarterly restore test

Once a quarter, on a spare host or a throw-away stack (`tools/dtest.sh` style, an isolated compose
project), do steps 1–5 from the newest off-host backup and the key from where it is kept, run the
checks above, and record date, backup name, key id and the time taken against the RTO. That record
is the evidence an auditor asks for. The automated half of it runs in CI: `tests/backup.rs` proves
a backup round-trips (every section out, sealed, back in, equal) on every change.

## After a key rotation

`SECRET_KEY_ROTATE` seals every secret on the server under a new key, including the kept backups.
Backups **already exported** stay under the old key: keep the old key with them until they age
out, or make a new backup and export it. Copy the new key file to where keys are kept.
