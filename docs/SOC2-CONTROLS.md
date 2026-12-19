# SOC 2 Trust Services Criteria: controls and evidence

This maps the 2017 Trust Services Criteria (revised points of focus 2022) to what ElasticPro
does. For each control it says:
- **Control**: what the product does;
- **Where**: the code or configuration that implements it;
- **Observe**: how an auditor can see it working;
- **Evidence**: what to export for the sample period.

Scope: the hosted Docker stack (core, nginx, optional Redis, worker, logship and oidc
profiles), its CI/release pipeline, and the Zabbix modules as far as they authenticate to the
core.

Criteria that only the operating organisation can meet are marked **ORG**. Their templates are
in [ORG-EVIDENCE.md](ORG-EVIDENCE.md). A Type II report needs evidence that a control *operated
across the period*, not only that it exists. The Evidence column says what to collect
repeatedly.

Marked *(0.3.113)*: ships in 0.3.113, which builders A–C implement; verify on the installed
version.

Conventions:
- `AL` = activity log, `/app/activity/activity.jsonl` *(0.3.113)*, previously
  `/app/data/activity.jsonl`.
- `AL query` = `docker compose exec core sh -c 'grep "<action>" /app/activity/activity.jsonl'`,
  or the off-host copy shipped by the `logship` profile.
- Accounts page = Settings → Accounts (sign-in attempts, activity, tokens).

---

## CC1 Control environment

| ID | Control | Where | Observe | Evidence |
|---|---|---|---|---|
| CC1.1–1.5 | ORG: code of conduct, board oversight, structure, competence, accountability | — | — | ORG-EVIDENCE §1, §13 |
| CC1.3 | Product roles separate duties: `guest` < `user` < `operator` < `admin`. Operators cannot manage accounts, secrets or config. | `crates/elasticpro-core/src/auth.rs` (`Role`, `required_role`), docs/ROLES.md | Sign in as an operator; Accounts and Config are refused (EP-110) | Role matrix (docs/ROLES.md); quarterly account export |

## CC2 Communication and information

| ID | Control | Where | Observe | Evidence |
|---|---|---|---|---|
| CC2.1 | Every action a person takes is recorded with who, from where, what and outcome (ECS fields) | `activity.rs`, docs/ACTIVITY-LOG.md | Accounts → Activity; AL file | Sample of AL lines across the period |
| CC2.2 | Security model and responsibilities published to users | SECURITY.md, docs/COMPLIANCE.md | Repository | Versioned copies |
| CC2.3 | Vulnerability reporting channel and SLA | SECURITY.md "Reporting" | GitHub → Security → Advisories | Advisory list, response times |
| CC2.2 | ORG: security policy, training, staff communication | — | — | ORG-EVIDENCE §1, §13 |

## CC3 Risk assessment

| ID | Control | Where | Observe | Evidence |
|---|---|---|---|---|
| CC3.1–3.4 | ORG: risk assessment, fraud risk, change impact | — | — | ORG-EVIDENCE §2 |
| CC3.2 | Accepted product risks have an owner, a review date and compensating controls; scanners cannot ignore a finding without a register row | docs/RISK-REGISTER.md, `tools/ci/check-advisory-ignores.sh`, `.github/trivy/ignore.yaml` (entries expire) | CI job `cargo-deny`; the register's git history | Register PRs (the review record), CI runs |

## CC4 Monitoring activities

| ID | Control | Where | Observe | Evidence |
|---|---|---|---|---|
| CC4.1 | Weekly scheduled vulnerability, secret and SAST scans; results in code scanning | `.github/workflows/security.yml` (`schedule`) | Actions → security → scheduled runs; Security → Code scanning | Run list for the period; alert history |
| CC4.1 | *(0.3.113)* Audit-log integrity verified hourly and on demand (hash chain) | `activity.rs` (`prev_hash`/`hash`), `ACTIVITY_VERIFY` message | Admin runs ACTIVITY_VERIFY (docs/ACTIVITY-LOG.md); Zabbix item for the chain result | Zabbix history of the chain item |
| CC4.2 | ORG: deficiencies communicated and tracked | — | — | ORG-EVIDENCE §2, §10 |

## CC5 Control activities

| ID | Control | Where | Observe | Evidence |
|---|---|---|---|---|
| CC5.1 | Default deny: an unknown message type needs admin; only admin may send non-read ES requests | `auth.rs` `required_role` (final arm `Role::Admin`), `authorize()` | Send an unknown type as a user → refused | Unit tests in `auth.rs`; CI `core` job |
| CC5.2 | Writes gated twice: config `readOnly:false`, or (admin unlock **and** a request a person made by hand) | `guard.rs` `Writes::decide`, `bridge.rs` chokepoint | Try a write without unlocking → refused and recorded | AL `refused` events; unlock events |
| CC5.3 | ORG: policies and procedures deployed | — | — | ORG-EVIDENCE §1 |

## CC6 Logical and physical access

| ID | Control | Where | Observe | Evidence |
|---|---|---|---|---|
| CC6.1 | Hosted mode needs an account for every request. Passwords use PBKDF2-HMAC-SHA512 (600 000 rounds). Sessions are random 32-byte tokens, stored only as hashes. | `auth.rs`, `bin/bridge.rs` | `curl -sk -XPOST https://host/bridge -d '{"type":"WHOAMI"}'` → not signed in | `tools/hosted-check.sh` output (CI) |
| CC6.1 | *(0.3.113)* MFA through the organisation's IdP: the `oidc` profile (oauth2-proxy). IdP groups map to roles. `LOCAL_LOGIN=break-glass-only`. | `deploy/docker-compose.yml` (profile `oidc`), docs/OIDC.md | Sign in → IdP prompt; AL `login` events show `via: proxy` | IdP MFA policy export; AL sign-ins by `via` |
| CC6.1 | *(0.3.113)* Password policy: minimum 14 characters, common-password deny list, optional history and maximum age | `auth.rs`; settings `PASSWORD_MIN_LENGTH`, `PASSWORD_HISTORY`, `PASSWORD_MAX_DAYS` | Set a 10-character password → refused | Accounts page "effective settings"; config.txt |
| CC6.1 | Encryption of secrets at rest: AES-256-GCM, key outside the data volume *(0.3.113)*, rotation *(0.3.113)* | `cluster_secrets.rs`, `crypto.rs`; `ELASTICPRO_CLUSTER_SECRET_KEY_FILE` | `ls -l secrets/cluster-secret/`; `SECRET_KEY_STATUS` shows `besideData: false, migrating: false`. A fresh install has no key in the data volume. An install **upgraded** to 0.3.113 still has the old copy (`cluster-secrets.key`) in the volume until it is removed (docs/HANDBOOK.md, "The copy left in the data volume after an upgrade"; `deploy.sh` is gaining that step) — until then volume archives carry both halves and are kept as key material. AL `secret_key_rotated` | Rotation records (ORG-EVIDENCE §11) |
| CC6.2 | Accounts are created and removed only by admins (audited). IdP accounts are provisioned on first sign-in with least privilege *(0.3.113)*. | `auth.rs` user_* handlers | AL `user_create`, `user_remove`, role changes | AL extract per quarter |
| CC6.2 | *(0.3.113)* The first admin password is random and shown once. A hosted core without one refuses to start. | `deploy/initial-admin.sh`, `auth.rs` (first-seed refusal) | Start without the file → refusal message | Install log |
| CC6.3 | Role changes, disabling and demotion end that account's sessions at once | `auth.rs` `end_all_for` | Demote a user → their next request is refused | AL role-change events |
| CC6.3 | ORG: quarterly access review | — | Accounts page export + AL | ORG-EVIDENCE §3 |
| CC6.6 | Edge: TLS 1.2/1.3 with ECDHE-AEAD ciphers, HSTS, `server_tokens off`, unknown SNI rejected, rate and connection limits, optional IP and host allow-lists *(0.3.113 hardening)* | `deploy/nginx/nginx.conf` | `testssl.sh https://host` / `nmap --script ssl-enum-ciphers`; `curl -skI` | Scan reports (annual pen test, ORG §9) |
| CC6.6 | *(0.3.113)* Login throttle per source address before any hash; account lockout after 5 failures | `auth.rs` | Repeated wrong passwords → throttled and locked; AL | Zabbix "failed sign-ins" item history |
| CC6.6 | Only nginx publishes a port; core, worker and Redis are internal | `deploy/docker-compose.yml` | `docker compose ps`, `ss -ltnp` | `deploy/trial.sh` output (CI `hosted stack` job) |
| CC6.7 | Data in transit encrypted: TLS at the edge; TLS to ES with pinning; SSH host-key pinning. *(0.3.113)* `COMPLIANCE_MODE=strict` refuses insecure TLS, SMTP without TLS, and credentials over `http://`. | `tls.rs`, `ssh.rs`, `cluster_save.rs`, `report/mail.rs` | Health payload "checks disabled" flag; AL | Zabbix item for disabled checks |
| CC6.8 | Supply chain: signed images and release checksums, SBOMs, pinned actions, digest-pinned bases, Dependabot *(0.3.113)*. Malware or untrusted code in builds is prevented by `cargo deny` sources/bans and `npm ci --ignore-scripts`. | `.github/workflows/*`, `deny.toml`, docs/RELEASE-SIGNING.md | `cosign verify …` (RELEASE-SIGNING.md) | Release assets; Rekor entries; Dependabot PRs |
| CC6.4/6.5 | ORG: physical access, media disposal (hosting provider) | — | — | ORG-EVIDENCE §12, §14 |

## CC7 System operations

| ID | Control | Where | Observe | Evidence |
|---|---|---|---|---|
| CC7.1 | Vulnerability management: Trivy (dependencies and images, HIGH/CRITICAL fails), cargo audit, cargo deny, CodeQL, gitleaks, on every PR and weekly. Images are scanned before a release tag moves. | `security.yml`, `ci.yml` (`audit`), `docker.yml`, `images.yml` | Security → Code scanning; Actions runs | Scan history; SLA tracking (ORG §8) |
| CC7.1 | *(0.3.113)* Host and daemon checks against CIS L2: `deploy.sh --preflight` | `deploy/deploy.sh` | Run it; WARN lines | Preflight output per host, kept with change records |
| CC7.2 | Security events recorded: sign-ins (success and failure, with `via` *(0.3.113)*), lockouts, role changes, write unlock, config changes, trust decisions, refusals | `activity.rs` | AL query by `event.category` | AL extract |
| CC7.2 | *(0.3.113)* Alerting: security counters pushed to Zabbix with 12 triggers (failed sign-ins, lockouts, role changes, write unlocks, audit drops, chain result, TLS expiry, disabled checks) | `zbx_push.rs`, `deploy/zabbix/template-elasticpro-alerts.yaml` | Zabbix → host → Latest data / Problems | Zabbix problem history; alert routing proof |
| CC7.2 | *(0.3.113)* Audit lines never lost silently: drops are counted and stated in the file; `ACTIVITY_LOG_FAIL=closed` refuses changes when the log cannot be written | `activity.rs` | Health payload drop counter | Zabbix item history |
| CC7.2 | *(0.3.113)* Off-host log copy: `logship` profile (Fluent Bit → syslog/HTTPS); stdout mirror on by default | `deploy/logship/`, `docker-compose.yml` | SIEM shows events within minutes | SIEM retention setting ≥ 12 months (ORG §10) |
| CC7.3–7.5 | ORG: incident response, containment, recovery, lessons learned | — | — | ORG-EVIDENCE §5 |
| CC7.4 | Product support for response: lock or disable an account, revoke tokens, end sessions, rotate the secret key *(0.3.113)*, compliance mode | Accounts page; `SECRET_KEY_ROTATE` | Perform in a drill | Drill record (ORG §5) |

## CC8 Change management

| ID | Control | Where | Observe | Evidence |
|---|---|---|---|---|
| CC8.1 | Every change goes through a pull request that runs 8 required checks (core tests and clippy, UI syntax/unit/render/hosted contract, behaviour, hosted-stack trial, advisories, release prebuild) plus `security.yml` | `.github/workflows/ci.yml`, `images.yml`, `security.yml` | PR page → Checks | Branch-protection export; PR list with approvals (ORG §4) |
| CC8.1 | Releases are reproducible and traceable: the version agrees across files (`tools/version.sh --check`); the tag builds the images; SLSA provenance (`mode=max`) and GitHub attestations link each image to its commit and workflow run *(0.3.113)* | `build.yml`, `docker.yml`, `tools/version.sh` | `gh attestation verify oci://…`; `imagetools inspect --format '{{json .Provenance}}'` | Attestations page; release assets |
| CC8.1 | Upgrades verify before running: release assets checked against signed `SHA256SUMS.txt`; pre-upgrade data snapshot; `--rollback` *(0.3.113)* | `deploy/deploy.sh` | `deploy.sh --upgrade` output ("signature verified") | Upgrade logs; `backups/pre-upgrade-*.tgz` |
| CC8.1 | Configuration changes are versioned (last 20) and audited | `vault_files.rs` (config history), AL `config_*` | Config → Versions | AL extract |

## CC9 Risk mitigation

| ID | Control | Where | Observe | Evidence |
|---|---|---|---|---|
| CC9.1 | Business continuity: backups, restore runbook, RPO/RTO | docs/RESTORE.md, `backup/` | UI backup list; restore test | Restore-test records (ORG §6) |
| CC9.2 | Vendor risk: third-party code is licence-checked (`cargo deny`) and listed (NOTICE, SBOMs). Vendors (GitHub, Docker Hub, Sigstore, hosting) are ORG. | `deny.toml`, `NOTICE` | CI `cargo-deny` | ORG-EVIDENCE §7 |

## A1 Availability

| ID | Control | Where | Observe | Evidence |
|---|---|---|---|---|
| A1.1 | Capacity: memory, CPU and pids limits per container *(0.3.113 for nginx, Redis, scrapers)*; request-gate metrics pushed to Zabbix | `docker-compose.yml`, `zbx_push.rs` | `docker stats`; Zabbix request items | Zabbix trends |
| A1.2 | Recovery: healthchecks; `restart: unless-stopped` (R-05); scheduled sealed backups (daily 02:00, keep 14); off-host export `BACKUP_EXPORT_DIR` *(0.3.113)*; pre-upgrade snapshot *(0.3.113)* | `backup/mod.rs`, `docker-compose.yml`, `deploy.sh` | `docker inspect --format '{{.State.Health.Status}}'`; backup list | Backup listing per month; export directory listing |
| A1.2 | Single-node commitment: RPO 24 h, RTO 2 h (RISK-REGISTER R-10) | docs/RESTORE.md, RISK-REGISTER R-10 | — | BC/DR plan (ORG §6) |
| A1.3 | Recovery tested quarterly | docs/RESTORE.md "restore test" | — | Restore-test records (ORG §6) |

## C1 Confidentiality

| ID | Control | Where | Observe | Evidence |
|---|---|---|---|---|
| C1.1 | Confidential data identified: what is stored, where, sensitivity, retention | docs/DATA-INVENTORY.md *(0.3.113)* | — | The inventory, reviewed yearly |
| C1.1 | Secrets never leave the server: no API returns a stored password; logs exclude bodies, passwords, tokens and session IDs; backups seal credentials | `cluster_secrets.rs`, `activity.rs` (named-field list), `backup/` | Read CONFIG_VIEW output → credentials redacted | Code review records |
| C1.1 | Least data: the guest role sees no index or snapshot names; accounts can be scoped to clusters | `auth.rs` `guest_may_read`, `scope_allows` | Sign in as a guest | Role matrix |
| C1.2 | Retention and disposal: AL 365 days on the host *(0.3.113)*; cache files expire; *(0.3.113)* audited purge of a removed cluster's cache, history, notes and secrets; backups rotate (keep N) | `housekeeping.rs`, `fleet/store.rs`, `backup/` | AL `cluster_data_purged`, housekeeping events | AL extract; housekeeping runs |

---

## Not covered by the product

These need the organisation's own evidence (templates in [ORG-EVIDENCE.md](ORG-EVIDENCE.md)):
- governance and HR (CC1);
- the risk assessment (CC3);
- incident response execution (CC7.3–7.5);
- vendor management (CC9.2);
- physical security;
- the host OS hardening and disk encryption under the containers;
- SIEM retention of the off-host log copy.
