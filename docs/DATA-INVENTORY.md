# Data inventory

What a hosted ElasticPro install keeps, where, for how long, and how it is protected. Written
for an auditor (SOC 2 CC6.1/CC6.7/C1.1, CIS "inventory of sensitive data") and for the operator
who has to answer one. Checked against the code in 0.3.113; when a store is added, add its row.

**Not here:** Elasticsearch data. ElasticPro reads clusters; it does not copy their documents
anywhere except the bounded caches below (aggregate figures, index and node listings).

## Where things live

| Place | What it is | Mounted from (deploy) |
|---|---|---|
| `/app/data` | the data volume: settings, accounts, caches, backups | a Docker volume |
| `ELASTICPRO_CLUSTER_SECRET_KEY_FILE` (`/run/elasticpro-cluster-key/key`) | the key every secret at rest is sealed under | `deploy/secrets/cluster-secret/key` on the host, **not** the data volume — but an install upgraded to 0.3.113 still has a copy at `/app/data/cluster-secrets.key` until it is removed (docs/HANDBOOK.md, "The copy left in the data volume after an upgrade") |
| `ACTIVITY_LOG` (default `/app/activity/activity.jsonl` when `/app/activity` exists, else `/app/data/activity.jsonl`) | the activity log, hash-chained, mode 0640 | a volume of its own at `/app/activity` (hosted), else the data volume |
| `/run/elasticpro-tls/fullchain.pem` | the certificate nginx serves (public), read for its expiry date | `deploy/tls/fullchain.pem`, read-only; the private key is never mounted into the core |
| Redis (hosted, optional) | a copy of the fleet cache for other tools on the box | the `redis` service |
| `BACKUP_EXPORT_DIR` (optional) | copies of kept backups, off this host | an NFS/SMB mount the operator provides |

## Secrets

Everything in this table is sealed at rest under the cluster-secret key (AES-256-GCM, the key id
in front: `enc:v1:kid:<id>:…`) unless the row says otherwise. Since 0.3.113 none of them is kept
in plain text on the data volume; a plain copy an older version wrote is sealed at the first start.

| Secret | File | Sealed | Retention |
|---|---|---|---|
| Cluster passwords and API keys kept on the server, the shared credential | `cluster-secrets.json` | yes | until the cluster or credential is removed |
| SMTP password | `mail.json` | yes, bound to its server | until changed |
| History store credential | `history-store.json` | yes | until changed |
| Zabbix API token, Zabbix sign-in (SSO) secret | `zabbix-link.json` | yes (0.3.113) | until unpaired |
| Uploaded jump-host private keys | `keys/<name>` | yes (0.3.113), opened in memory to connect | until deleted on the Jump hosts page |
| Report worker's shared token | `worker/token` | yes (0.3.113) | the life of the install |
| Account passwords | `users.json` | PBKDF2-HMAC-SHA512 hashes, never the password | until the account is deleted |
| Sessions | `sessions.json` | kept by the token's hash | 8 h idle / 24 h absolute (builder B, 0.3.113) |
| API tokens | `tokens.json` | hashes only | until revoked or expired (+30 days, then deleted) |
| Display (Play) links | `play-links.json` | link secrets hashed | until revoked |
| Kept backups | `backups/*.epbak` | credentials sealed under the server key (or a backup password for a download) | the last 14 (1–90) |
| A Zabbix-push token (optional) | `ELASTICPRO_ZABBIX_METRICS_TOKEN_FILE` | a file the operator mounts; read, never written | operator's |

The key file holds one key, or two during a rotation (`SECRET_KEY_ROTATE`, docs/HANDBOOK.md
"Credentials kept on the server"). Whoever holds both the data volume and the key file can open
every secret above; that is why they are mounted from different places and must be backed up to
different places (docs/RESTORE.md).

## Personal data

| Data | Where | Retention |
|---|---|---|
| Account names, roles, cluster scopes | `users.json` | until deleted |
| Sign-in history (who, when, from which address, how: password / proxy / zabbix-sso / token) | activity log | `ACTIVITY_LOG_KEEP_DAYS` (365) on this host; 12 months off-host is the operator's requirement (log forwarder) |
| Every change and every Elasticsearch write, with user, address and cluster | activity log | as above |
| Per-user page settings | `user-prefs.json` | until the account is deleted |
| Contacts per cluster (lead, distribution list) | the cluster config | until edited |

## Cluster data (copies of what clusters said)

| Data | Where | Retention |
|---|---|---|
| Fleet cache: health, nodes, ILM errors and policies, snapshots, index and shard listings | memory; disk `cache/<cluster>/` (0700/0600); Redis `elasticpro:ds:<cluster>:<dataset>` with a TTL | replaced on every poll; **removed with the cluster** (below) |
| Daily volume and index figures, host lists, log-delay measurements | `volume/`, `hosts/`, `logdelay/` on the data volume | Housekeeping retention (docs/HANDBOOK.md "Housekeeping") |
| Generated reports (xlsx, html) | `reports/`, `logdelay-reports/` | Housekeeping retention |
| History store (optional) | a separate Elasticsearch the operator names | that cluster's ILM |

**A cluster that is removed takes its data with it.** When a cluster leaves the configuration the
fleet poller drops its cached datasets from memory, from the disk cache and from Redis, and records
one activity event per cluster (`cluster_data_purged`, user `system`, the cluster's id). Reports
already generated and daily figures stay until their own retention removes them: they are records
of what was true then.

## Logs

| Log | Where | Retention |
|---|---|---|
| Activity log | `ACTIVITY_LOG`, rotated at `ACTIVITY_LOG_MAX_MB` (50) × `ACTIVITY_LOG_KEEP` (40) | 365 days by default; see docs/ACTIVITY-LOG.md |
| Container log (stdout) | Docker's log driver; carries every activity event (`ACTIVITY_LOG_STDOUT`, on) | the log driver's settings; forward it off-host |
| Job runs, request traces | `job-runs/`, `worker/requests.jsonl` | bounded rings |
