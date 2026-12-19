# Risk register: accepted risks and documented exceptions

Every finding ElasticPro accepts instead of fixing is listed here. Each entry has:
- the **owner** (a role, not a person; the organisation fills in the name in its own records);
- the **review date**;
- the **compensating controls**;
- the **evidence** that the controls exist.

Scanner ignore lists point back here, and the CI checks hold them to it:
- `.cargo/audit.toml` and `deny.toml`: `tools/ci/check-advisory-ignores.sh` fails CI when an
  accepted advisory has no row here.
- `.github/trivy/ignore.yaml`: every entry names its row and carries an expiry date.

Roles used below:
- **Product security owner** — ElasticPro maintainer accountable for the code and release.
- **Release owner** — whoever cuts tags.
- **Operator** — the organisation running the hosted stack.

Last full review: **2026-12-17** (0.3.113). Next scheduled review: **2027-03-17** (quarterly), or
earlier when a listed trigger fires.

| ID | Risk | Type | Owner | Review by |
|---|---|---|---|---|
| R-01 | `rsa` timing side channel (RUSTSEC-2023-0071) | dependency vulnerability | Product security owner | **Closed 2026-12-20** (0.3.114) |
| R-02 | `chrono` / `chrono-tz` unmaintained | dependency maintenance | Product security owner | 2027-03-17 |
| R-03 | HIGH findings in `node:22-alpine` (optional scraper/plan containers) | third-party image | Product security owner | 2027-03-17 |
| R-04 | busybox CVE-2026-38754 in the Alpine-based images | image vulnerability, fix pending upstream | Product security owner | **2027-01-17** (ignore expires) |
| R-05 | Container restart policy `unless-stopped` (CIS Docker 5.15) | CIS exception | Product security owner | 2027-03-17 |
| R-06 | No `X-Frame-Options` header (CIS NGINX 5.3.1) | CIS exception | Product security owner | 2027-03-17 |
| R-07 | No HTTP→HTTPS redirect (CIS NGINX 4.1.1) | CIS exception | Operator | 2027-03-17 |
| R-08 | Plain HTTP nginx→core; no TLS to Redis (CIS NGINX 4.1.x upstream, Redis) | CIS exception | Operator | 2027-03-17 |
| R-09 | Deployment files owned by the host user's group, not root (CIS Docker 3.x) | CIS exception | Operator | 2027-03-17 |
| R-10 | Single-node deployment: no automatic failover | availability (SOC 2 A1) | Operator | 2027-03-17 |
| R-11 | Write unlock is core-wide, not per session | design limitation | Product security owner | 2027-03-17 |
| R-12 | Trust on first use for certificates and SSH host keys an operator accepts | design choice | Operator | 2027-03-17 |
| R-13 | Lab-only "insecure" TLS switch exists | design choice | Operator | 2027-03-17 |

---

## R-01 — `rsa` timing side channel (RUSTSEC-2023-0071, CVE-2023-49092, medium) — CLOSED

**Closed 2026-12-20 in 0.3.114.** russh 0.66.2 accepts `rsa 0.10.0`, the stable release the
advisory lists as fixed (`patched = [">= 0.10.0"]`: the move to `crypto-bigint` and constant-time
operations). `Cargo.lock` now holds `rsa 0.10.0` and no release candidate; `cargo tree -i rsa`
shows it only under russh and ssh-key 0.7.0. The ignore entries are deleted from
`.cargo/audit.toml` and `deny.toml`, and the SECURITY.md disclosure is removed. RSA jump-host
keys keep working (russh feature `key-rsa`).

History, for the record:
- **What.** The "Marvin Attack": an attacker who can measure many RSA private-key operations
  precisely may recover the key.
- **Why it was accepted (0.3.113).** `russh 0.65.1` required `rsa 0.10.0-rc.18`; no fixed
  release was reachable.
- **Exposure while open.** Only when a jump host was authenticated with an RSA key, at SSH
  connect, from a network position between the core and the jump host.
- **Evidence of closure.** `Cargo.lock` (`rsa 0.10.0`, `russh 0.66.2`); CI `dependency
  advisories` (cargo audit) and `cargo-deny` pass with no vulnerability ignored;
  docs/release-notes/0.3.114-d.md.

## R-02 — `chrono`, `chrono-tz` marked unmaintained (RUSTSEC-2026-0543, RUSTSEC-2026-0555)

- **What.** An informational advisory. No vulnerability is known.
- **Why accepted.** These are direct dependencies (log time zones, report schedules). The
  advisory says no safe upgrade exists yet.
- **Compensating controls.**
  - Any future *vulnerability* advisory against either crate still fails CI. Only the
    "unmaintained" notice is accepted, by ID.
  - Weekly scheduled scans.
- **Evidence.** `deny.toml` (`reason = "unmaintained: …"`). cargo audit reports both as warnings.
- **Checked 2026-12-20 (0.3.114).** Both advisories still list no patched version
  (`patched = []`, "all versions are affected"). The latest releases, chrono 0.4.46 (taken in
  0.3.114) and chrono-tz 0.10.4 (already in use), are still covered. russh no longer pulls chrono
  in (russh-util 0.66 dropped it), so the only users are the core's own time-zone and schedule
  code. The advisory suggests `jiff` or `time` as replacements.
- **Trigger.** The advisory names a fixed release, or a maintained successor or fork is
  published. Otherwise migrate to `jiff` or `time` in a planned release.

## R-03 — HIGH findings in `node:22-alpine` (optional scraper and plan containers)

- **What.** The upstream Node image carries HIGH advisories in the npm CLI's bundled
  dependencies. `node:24-alpine` removes none of them.
- **Exposure.** Only the optional Zabbix scraper and plan overlays
  (`deploy/zabbix/compose.scraper.yml`, `compose.plan.yml`) use this image. They run
  `node <script>.mjs` and never invoke npm, so the vulnerable code is present but never run.
- **Compensating controls** *(0.3.113, builder A)*:
  - `user: node`, `cap_drop: ALL`, `no-new-privileges`;
  - pids/CPU limits, read-only root;
  - a healthcheck;
  - no published port.
- **Evidence.**
  - `security.yml` → job `trivy — image scraper-base`, weekly, report only.
  - SARIF in code scanning under category `trivy-image-scraper-base`.
- **Trigger.** Upstream clears the findings, or a slim image without npm becomes available.
  Then gate it like the others.

## R-04 — busybox CVE-2026-38754 (HIGH, DoS) in the Alpine-based images

- **What.** A heap overflow in busybox ash `ifsbreakup()`. It is present in `elasticpro-core`
  (alpine:3.22), `elasticpro-nginx` and `elasticpro-redis`, including the 0.3.112 images
  already shipped.
- **Why accepted.** Trivy lists fixed builds (r22 / r32 / r33). On 2026-12-17, however, the
  Alpine repositories did not serve them, so the `apk upgrade` in every Dockerfile stays on the
  vulnerable build. There is nothing to upgrade to yet.
- **Exposure.** The bug needs attacker-controlled input to a busybox shell. No service passes
  external input to a shell:
  - the core is a static Rust binary started directly;
  - the healthcheck uses busybox `wget` with fixed arguments;
  - the nginx and Redis entrypoint scripts read only their own configuration.
- **Compensating controls** *(0.3.113)*:
  - read-only root file systems;
  - `cap_drop: ALL`, `no-new-privileges`, non-root users;
  - pids limits, which bound a fork or memory DoS.
- **Evidence.** `.github/trivy/ignore.yaml` (`expired_at: 2027-01-17`). After that date the
  weekly scan fails until someone reviews this row again.
- **Trigger.** Alpine publishes the fixed busybox. Rebuild, and delete the ignore entry.

## R-05 — Restart policy `unless-stopped` (CIS Docker 5.15 recommends `on-failure:5`)

- **Decision.** Keep `unless-stopped` on every service.
- **Why.** An OOM-killed core must come back without a person. Production has hit the memory
  limit before (a 1 GB core limit, 2026-10-19). `on-failure:5` would leave the stack down after
  the fifth kill. The benchmark's concern is a crash loop hiding a fault.
- **Compensating controls.**
  - healthchecks on every service *(0.3.113)*;
  - memory and pids limits;
  - Zabbix monitoring of the core (cluster-health template, security template);
  - container restarts are visible in `docker ps` / `docker events`, and in the logs shipped by
    the `logship` profile.
- **Evidence.** `deploy/docker-compose.yml` (comment at each `restart:`), and the PRODUCTION.md
  section "Host baseline (CIS L2)".

## R-06 — No `X-Frame-Options` header

- **Decision.** Framing is controlled by `Content-Security-Policy: frame-ancestors`, sent by the
  core on every response.
  - The value is `'none'` unless a Zabbix frontend is paired.
  - When paired, it is that Zabbix origin, because the Zabbix modules embed ElasticPro.
  - `X-Frame-Options` cannot express "this one origin" in current browsers.
- **Compensating controls.** CSP `frame-ancestors`, which all supported browsers honour and
  which takes precedence over `X-Frame-Options`. *(0.3.113)* A full CSP is added
  (`default-src 'self'`, `object-src 'none'`, `base-uri 'none'`, `form-action 'self'`).
- **Evidence.** `curl -skI https://<host>/ | grep -i content-security-policy`, and
  `crates/elasticpro-core/src/bin/bridge.rs` (CSP block).

## R-07 — No HTTP→HTTPS redirect

- **Decision.** Port 80 is never published and nginx has no plain-HTTP listener, so there is
  nothing to redirect.
- **Compensating controls.**
  - HSTS `max-age=15768000` on every response *(0.3.113)*;
  - the only published port is TLS;
  - `ssl_reject_handshake` rejects unknown names *(0.3.113)*.
- **Evidence.** `docker compose port nginx 8443`; `ss -ltn` on the host shows no :80 from
  ElasticPro.

## R-08 — Plain HTTP nginx→core; no TLS to Redis

- **Decision.** Traffic between containers stays on one host, on a user-defined bridge network
  that publishes no ports.
- **Exposure.** An attacker who can sniff this network is already root on the host, and could
  read the volumes too.
- **Compensating controls.**
  - The core trusts the identity header only from nginx, found by its compose service name
    (and from `TRUSTED_PROXIES`, which deploy.sh never sets and the docs say to leave empty).
    nginx overwrites it on every request.
  - Redis requires a password (ACL user, *(0.3.113)* no password on any command line) and
    holds only cached cluster datasets, never accounts, sessions or secrets
    (docs/DATA-INVENTORY.md).
  - The host baseline requires disk encryption and restricted root access (docs/ORG-EVIDENCE.md).
- **Evidence.**
  - `docker network inspect <project>_internal`;
  - `deploy/docker-compose.yml` (no `ports:` on core, worker or redis);
  - `tools/hosted-check.sh` / `deploy/trial.sh` (the core is unreachable from outside).
- **Trigger.** A multi-host deployment. That would need mTLS or a service mesh first, and is
  not supported.

## R-09 — File ownership by the host user's group (CIS Docker 3.x expects root:root)

- **Decision.** The deployment directory belongs to the operator's account and group, not root.
  The core runs as uid 999 with `group_add` of the host group, so `deploy.sh` needs no sudo and
  the shared `./config` stays editable by the operator.
- **Compensating controls** *(0.3.113, builder A)*:
  - `umask 027` in `deploy.sh` and `install.sh`;
  - `.env` and `config.txt` at 0640; `secrets/`, `tls/`, `ssh/`, `config/` at 0750;
  - no secrets in `.env` (secrets are files under `./secrets`, mounted read-only);
  - old `.env` / compose backups pruned to the last 5.
- **Evidence.** `stat -c '%a %U:%G %n' deploy/.env deploy/config.txt deploy/secrets/* deploy/tls/*`,
  and the `deploy.sh --preflight` output.

## R-10 — Single-node deployment, no automatic failover

- **Decision.** ElasticPro runs as one Docker host. The availability commitment is
  **RPO 24 hours** (the daily scheduled backup; shorter when the operator sets a more frequent
  schedule or uses volume snapshots) and **RTO 2 hours** (restore on a new host, per
  docs/RESTORE.md).
- **Why accepted.** ElasticPro is a monitoring and evidence tool, not in the data path of the
  clusters it watches. An outage delays visibility; it does not stop Elasticsearch.
- **Compensating controls.**
  - `restart: unless-stopped` plus healthchecks;
  - the pre-upgrade data snapshot and `deploy.sh --rollback` *(0.3.113)*;
  - scheduled sealed backups, with an off-host copy via `BACKUP_EXPORT_DIR` *(0.3.113)*;
  - a quarterly restore test (docs/RESTORE.md);
  - Zabbix alerting when the core stops reporting.
- **Evidence.** Restore-test records (docs/ORG-EVIDENCE.md, BC/DR), the backup listing in the
  UI, and `ls backups/`.

## R-11 — The write unlock is core-wide

- **What.** When an administrator unlocks writes (*Allow writes*), the flag is held in the
  core's memory for the whole core, not per browser session.
- **Exposure.** Every write still needs an `admin` session *and* the request marked as one an
  operator made by hand (`Writes::decide`), so a non-admin can never write. Two administrators
  working at the same time share the unlocked state.
- **Compensating controls.**
  - The unlock is audited (who and when).
  - It never touches disk and is cleared at restart.
  - Every write is audited under the person's name.
  - *(0.3.113)* The write-unlock counter is pushed to Zabbix with a trigger.
- **Trigger.** If several administrators routinely work at the same time, move the flag onto
  the session (a planned change, not a fix).

## R-12 — Trust on first use for certificates and SSH host keys

- **What.** A cluster certificate that the system and Mozilla roots do not trust, or an SSH
  host key seen for the first time, is shown to an administrator. If accepted, it is pinned
  (SHA-256).
- **Exposure.** An attacker in the path *at first contact* could get their key accepted by an
  administrator who did not check the fingerprint.
- **Compensating controls.**
  - Acceptance is explicit, admin-only and audited (`TRUST_CERT` / host-key events).
  - After pinning, any change is refused before credentials are sent.
  - Operators are expected to compare fingerprints out of band (docs/ORG-EVIDENCE.md, key
    management).
- **Evidence.** `pins.json` in the data volume; activity log events.

## R-13 — The lab-only "insecure" TLS switch exists

- **What.** `defaults.tls: insecure` (or per-cluster `tls: insecure`) turns certificate and
  host-key checking off.
- **Compensating controls.**
  - Off by default; only an admin can set it.
  - *(0.3.113)* `COMPLIANCE_MODE=strict` refuses it, along with the other check-disabling
    settings.
  - With compliance mode off, each one is recorded once per start and pushed to Zabbix as a
    standing notice.
- **Evidence.**
  - `COMPLIANCE_MODE` in `config.txt`;
  - the health payload;
  - the Zabbix item for disabled checks;
  - the activity log.

---

## Review procedure

1. Quarterly, or when a trigger fires, the product security owner walks every row:
   - Is the reason still true?
   - Do the controls still exist? Check the evidence column.
   - Has a fix appeared?
2. Fixed items: delete the row, the ignore entries and the SECURITY.md table line in one
   pull request.
3. Still accepted: update "Review by" and the "Last full review" date at the top. The pull
   request approval is the review record.
4. A new acceptance needs a row before its ignore entry. CI enforces this for Rust advisories;
   reviewers enforce it for the rest.
