# Organisational evidence: what the product cannot provide

A SOC 2 Type II report covers the **organisation** operating ElasticPro, not only the
software. The items below come from people and process. ElasticPro supplies data for several
of them, and each section says which screen or command gives it. For each item:
- **Purpose**: what an auditor wants to see;
- **Owner**: a role;
- **Frequency**;
- **Template**: an outline to fill in.

Keep the filled-in records outside this repository (in a GRC tool or a controlled document
store) with their dates. An auditor samples them across the report period.

## 1 Information security policy (CC1, CC2, CC5.3)

- **Owner:** CISO or security lead. **Frequency:** reviewed yearly; acknowledged by staff at
  hire and yearly.
- **Template:**
  1. Purpose and scope (systems, including the ElasticPro host and the clusters it reaches).
  2. Roles: security owner, system owner, operators, administrators.
  3. Acceptable use; least privilege; separation of duties.
  4. References to: access control (§3), change management (§4), incident response (§5),
     BC/DR (§6), vendor management (§7), vulnerability management (§8), logging (§10), key
     management (§11), data classification (§12), HR security (§13), host hardening (§14).
  5. Exceptions process: links to docs/RISK-REGISTER.md for product exceptions.
  6. Approval, version, date; staff acknowledgement record.

## 2 Risk assessment (CC3)

- **Owner:** security lead. **Frequency:** yearly and on major change.
- **Template:**
  1. Asset list. Take ElasticPro's from docs/DATA-INVENTORY.md: accounts, sealed cluster
     credentials, the activity log, cached cluster metadata, backups.
  2. Threats and vulnerabilities per asset.
  3. Likelihood × impact, and treatment (mitigate, accept, transfer).
  4. Accepted product risks: import docs/RISK-REGISTER.md, with owner sign-off.
  5. Fraud risk consideration (CC3.3); change impact (CC3.4).
  6. Approval and date.

## 3 Access review (CC6.2, CC6.3)

- **Owner:** system owner. **Frequency:** quarterly.
- **ElasticPro data:**
  - **Accounts page** (admin): every account, role, cluster scope, last sign-in, locked or
    disabled state, break-glass flag *(0.3.113)*. Export with a screenshot or the account
    list message.
  - **API tokens** on the Accounts page: owner, role, created, last used, expiry *(0.3.113:
    default 90 days)*.
  - **Activity log**, for the quarter: user and role changes, `token_*`, sign-ins by `via`.
    Example:
    `grep -E '"action":"(user_|token_|login)' activity.jsonl* | jq -c '{t:."@timestamp",a:.event.action,u:.user.name,via:.elasticpro.via}'`.
  - With OIDC *(0.3.113)*: the IdP group membership that maps to ElasticPro roles
    (docs/OIDC.md).
- **Template:** reviewer, date, account list attached, one line per account (keep / change /
  remove, with reason), changes made (tie them to activity-log lines), sign-off.

## 4 Change management (CC8.1)

- **Owner:** engineering lead. **Frequency:** continuous; evidence sampled per period.
- **Evidence:**
  - Pull-request list for the period, each with approvals and green checks:
    `gh pr list --state merged --search "merged:2026-01-01..2026-12-31" --json number,title,mergedAt,reviews,author`.
  - The required checks (names unchanged since 0.3.112):
    - `core — test & clippy`
    - `ui — syntax, unit, render & hosted contract`
    - `ui — behaviour`
    - `hosted stack — image & compose trial`
    - `dependency advisories`
    - `is this a release`
    - `prebuild amd64`
    - `prebuild arm64`

    Recommended additions *(0.3.113)*:
    - `cargo-deny — advisories, licences, bans, sources`
    - `gitleaks — secrets`
    - `trivy — dependencies`
    - `trivy — image nginx`
    - `trivy — image redis`
    - `scan prebuild image`
  - The release record: the tag, its workflow runs (`build`, `docker`), the release assets
    and their signatures (docs/RELEASE-SIGNING.md).
  - Deployment records: the `deploy.sh --upgrade` output per host ("signature verified",
    pre-upgrade snapshot name), and `--rollback` runs.
  - Emergency changes: same PR flow, approval after the fact within 2 business days, noted
    in the PR.

## 5 Incident response plan (CC7.3–CC7.5)

- **Owner:** security lead. **Frequency:** plan reviewed yearly; tabletop drill yearly.
- **Template:**
  1. Definitions and severity levels.
  2. Contacts and on-call (Zabbix alert routing).
  3. Detection sources: the Zabbix "ElasticPro security" template triggers *(0.3.113)*, the
     SIEM (activity log via `logship`), GitHub security alerts.
  4. Containment playbooks for ElasticPro:
     - disable or lock an account; end its sessions; revoke API tokens;
     - set `LOCAL_LOGIN=break-glass-only`; restrict `ALLOWED_UI_IPS`;
     - rotate the cluster-secret key (`SECRET_KEY_ROTATE`, *0.3.113*) and the Elasticsearch
       credentials it protects;
     - verify the audit chain (`ACTIVITY_VERIFY`);
     - preserve the activity log and the off-host copy.
  5. Eradication and recovery (docs/RESTORE.md).
  6. Communication (customers, regulators); the vulnerability disclosure (SECURITY.md).
  7. Post-incident review template: timeline, root cause, actions, owners, dates.

## 6 Business continuity / disaster recovery (CC9.1, A1.2, A1.3)

- **Owner:** system owner. **Frequency:** plan reviewed yearly; **restore test quarterly**.
- **Product commitment** (RISK-REGISTER R-10): single node, **RPO 24 h**, **RTO 2 h**.
- **Template:**
  1. Scope and dependencies (host, Docker, Docker Hub, the clusters it watches).
  2. Backups:
     - the schedule (UI → Backup: daily 02:00, keep 14);
     - the off-host export directory (`BACKUP_EXPORT_DIR`, *0.3.113*);
     - where the cluster-secret key is escrowed, which is separate from the backups.
  3. The restore runbook: docs/RESTORE.md.
  4. **Restore-test record** (quarterly):
     - date, operator, backup used;
     - host restored to;
     - start and end times (measured RTO);
     - data age (measured RPO);
     - checks done: sign-in, clusters visible, credentials work, activity log continues;
     - issues found and actions.
  5. Approval.

## 7 Vendor management (CC9.2)

- **Owner:** procurement and security. **Frequency:** yearly.
- **Vendors to assess:**

  | Vendor | What for | Evidence to keep |
  |---|---|---|
  | GitHub | source, CI, releases, attestations | SOC 2 report (GitHub Trust Center), 2FA enforcement, plan |
  | Docker Hub | image registry | SOC 2 / security page, token scopes, repository visibility |
  | Sigstore (public good) | Fulcio certificates and the Rekor log for signatures | Sigstore security model, status page; minisign fallback (RELEASE-SIGNING.md) |
  | Hosting provider | the VM / server | SOC 2 / ISO 27001 report, disk-encryption option |
  | IdP (if OIDC is used) | MFA, groups | SOC 2 report, MFA policy |
  | SIEM / log store | the off-host activity log | retention ≥ 12 months, access controls |

- **Template:** vendor, service, data shared, report reviewed (type, period, exceptions),
  complementary user-entity controls you operate, risk rating, next review.

## 8 Vulnerability management (CC7.1)

- **Owner:** security lead. **Frequency:** continuous; reported monthly.
- **SLA** (matches SECURITY.md): Critical 7 days, High 30, Medium 90, Low at the next release.
  The clock starts at triage.
- **Evidence:**
  - GitHub Security → Code scanning and Dependabot alerts, with open and close dates;
  - `security` workflow weekly runs;
  - the risk register for anything accepted;
  - for deployed hosts, the upgrade dates (§4) showing fixes reached production in time.

## 9 Penetration test (CC4.1, CC7.1)

- **Owner:** security lead. **Frequency:** yearly, and after major architecture changes.
- **Template:**
  - **Scope:** the hosted stack's public endpoint (nginx 443) with and without the `oidc`
    profile, the Zabbix SSO routes, and the role boundaries (guest/user/operator/admin), using
    test accounts.
  - **Rules of engagement.**
  - **Findings, severity and fix tracking** under §8.
  - **Retest evidence.**

## 10 Log review and retention (CC7.2)

- **Owner:** security operations. **Frequency:** alerts in real time; manual review weekly.
- **Requirements:**
  - The `logship` profile (or an equivalent forwarder) is enabled.
  - The off-host store keeps the activity log for **at least 12 months**, with access limited
    to security staff.
  - The Zabbix "ElasticPro security" triggers route to on-call.
- **Weekly review template:**
  - period;
  - reviewer;
  - failed sign-ins and lockouts;
  - role and token changes, matched to approved requests;
  - write unlocks and writes;
  - trust decisions (certificates, host keys);
  - "checks disabled" notices;
  - audit drops and the chain-verify result;
  - anomalies and follow-up.

## 11 Key management (CC6.1, C1.1)

- **Owner:** security lead. **Frequency:** reviewed yearly; rotation per the schedule below.
- **Keys and secrets in scope:**

  | Key | Where | Rotation |
  |---|---|---|
  | Cluster-secret key (AES-256) | `secrets/cluster-secret/key`, outside the data volume *(0.3.113)*. Fresh installs: no key in the data volume. Upgraded installs: a copy stays in the volume (`cluster-secrets.key`) until it is removed — record the date it was removed; volume archives made before then hold the key and are kept as key material (docs/HANDBOOK.md, "The copy left in the data volume after an upgrade") | yearly and on staff change or suspicion: `SECRET_KEY_ROTATE` (audited). Escrow a copy in the password manager. |
  | TLS certificate and private key | `deploy/tls/` (0400 key) | before expiry (Zabbix warns at 30 days, *0.3.113*); yearly |
  | Redis password | `secrets/redis/` | yearly |
  | Initial admin password | `secrets/admin/` (deleted after first use, *0.3.113*) | one-time |
  | API tokens | hashed in the data volume | expire by default after 90 days *(0.3.113)* |
  | Zabbix API token / SSO secret | sealed in the data volume *(0.3.113)* | yearly, on Zabbix admin change |
  | Release signing | none for cosign (keyless); the minisign key if used (RELEASE-SIGNING.md) | per RELEASE-SIGNING.md |
  | Docker Hub token | GitHub secret `DOCKERHUB_TOKEN` | yearly; scope Read/Write to the three repositories only |

- **Template:** key, custodian, location, generation method, last rotation, next rotation,
  escrow location, revocation procedure.

## 12 Data classification (C1.1)

- **Owner:** data owner. **Frequency:** yearly.
- **Input:** docs/DATA-INVENTORY.md lists what ElasticPro stores, where, and for how long.
  Classify each item:
  - **Restricted:** credentials and keys;
  - **Confidential:** the activity log, cluster names, index names, host names;
  - **Internal:** settings.
- **Template:** data item, classification, owner, storage, retention, disposal method (the
  audited purge of a removed cluster, *0.3.113*), sharing rules.

## 13 Onboarding, offboarding and training (CC1.4, CC2.2, CC6.2)

- **Owner:** HR and the system owner. **Frequency:** per event; training yearly.
- **Template:**
  - **Joiner:**
    - role requested and approved;
    - IdP group assigned (OIDC), or a local account created with a temporary password that
      must be changed;
    - policy acknowledgement;
    - security training.
  - **Mover:** role change approved; activity-log line for the change.
  - **Leaver:**
    - IdP account disabled the same day; ElasticPro account disabled and sessions ended;
    - API tokens revoked; shared secrets they knew rotated (§11);
    - activity-log lines attached.
  - **Training record:** name, course, date.

## 14 Host hardening and disk encryption (CC6.1, CC6.4, CC7.1)

- **Owner:** infrastructure. **Frequency:** at build; checked quarterly.
- **Baseline:** deploy/PRODUCTION.md, "Host baseline (CIS L2)" *(0.3.113)*. It covers:
  - the `daemon.json` example;
  - firewall rules: only 443 (`LISTEN`) and SSH from admin networks;
  - auditd rules for Docker;
  - **full-disk encryption** of the volume that holds `/var/lib/docker` and the deployment
    directory;
  - time synchronisation;
  - OS patching cadence;
  - root and SSH access limited to named administrators;
  - no `docker exec --privileged` in operations.
- **Evidence:**
  - `deploy.sh --preflight` output, kept per host per quarter;
  - CIS-CAT or `docker-bench-security` output;
  - a disk-encryption screenshot or command output (`lsblk -o NAME,TYPE,FSTYPE,MOUNTPOINT`,
    `cryptsetup status`).

---

## GitHub and Docker Hub settings to export

Export these at the start and end of the report period (screenshots or API output), and
whenever they change.

**GitHub repository**

1. **Branch protection / ruleset for `main`:**
   - pull request required, at least 1 approval, dismiss stale approvals;
   - required status checks: the 8 names in §4, plus the recommended `security.yml` jobs;
   - branches up to date before merge;
   - no force push, no deletion;
   - administrators included.

   `gh api repos/<owner>/<repo>/branches/main/protection` and
   `gh api repos/<owner>/<repo>/rulesets`.
2. **Tag protection / ruleset for `v*`:** only maintainers may create tags; no updates and no
   deletion (tags are immutable). Releases are signed per tag, so a moved tag breaks
   verification by design.
3. **Actions settings:**
   - workflow permissions "Read repository contents" by default; each workflow asks for more
     explicitly *(0.3.113)*;
   - "Allow GitHub Actions to create and approve pull requests" off;
   - fork pull-request workflows need approval.
4. **Secrets inventory** (names only):
   - `DOCKERHUB_USERNAME`, `DOCKERHUB_TOKEN`;
   - `MINISIGN_SECRET_KEY`, if used;
   - who can read them (admins).
5. **Security features:**
   - Dependabot alerts and security updates on;
   - code scanning on (`security.yml` uploads SARIF);
   - secret scanning and push protection on;
   - private vulnerability reporting on.
6. **Members and access:** collaborators and teams with their roles; organisation 2FA
   required.
7. **Audit log** (organisation): sample for the period.

**Docker Hub**

1. Repositories `elasticpro-core`, `-nginx`, `-redis`:
   - visibility;
   - collaborators;
   - **tag immutability** where the plan offers it (otherwise rely on signature verification
     by digest: RELEASE-SIGNING.md).
2. Access tokens: the CI token's scope (Read/Write, these repositories only), creation date,
   last used; no personal-password use in CI.
3. Account 2FA on.
