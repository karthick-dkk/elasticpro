# Compliance: SOC 2 and CIS Level 2

The entry page for auditors and the people preparing an audit. It says what ElasticPro, the
product, does for SOC 2 Type II and CIS Level 2. It also says plainly what it does not do, and
where each piece of evidence is.

Applies to **0.3.113** and later (the hosted Docker stack). Earlier versions lack many of the
controls below; the first step of any audit is `deploy.sh --upgrade`.

## The documents

| Document | What it is for |
|---|---|
| [SECURITY.md](../SECURITY.md) | Security model: trust boundaries, authentication, the write gate, secrets, logging, supply chain, vulnerability reporting and SLA, supported versions |
| [SOC2-CONTROLS.md](SOC2-CONTROLS.md) | Trust Services Criteria (CC1–CC9, A1, C1) → control → where in code/config → how to observe → evidence to export |
| [CIS-L2.md](CIS-L2.md) | CIS Docker and CIS NGINX recommendations: Pass / Operator / Exception, with the exact setting and the check command |
| [RISK-REGISTER.md](RISK-REGISTER.md) | Every accepted risk and CIS exception, with owner, review date and compensating controls |
| [ORG-EVIDENCE.md](ORG-EVIDENCE.md) | What only the operating organisation can provide (policies, reviews, drills, vendor and key management), with templates, and the GitHub/Docker Hub settings to export |
| [RELEASE-SIGNING.md](RELEASE-SIGNING.md) | How releases and images are signed, and the exact commands to verify them |
| [RESTORE.md](RESTORE.md) | Backup and restore runbook, RPO/RTO, the quarterly restore test |
| [DATA-INVENTORY.md](DATA-INVENTORY.md) | What is stored, where, how sensitive, how long, how it is deleted |
| [ACTIVITY-LOG.md](ACTIVITY-LOG.md) | The audit log: fields, hash chain, verification, retention, forwarding |
| [OIDC.md](OIDC.md) | Single sign-on and MFA through the organisation's IdP; role mapping; break-glass |
| [ROLES.md](ROLES.md) | Roles and what each may do |
| [VENDORED.md](VENDORED.md) | Vendored third-party browser code, with version and hash |
| [../NOTICE](../NOTICE) | Third-party licences of the shipped core |
| [../deploy/PRODUCTION.md](../deploy/PRODUCTION.md) | Production install and the host baseline (CIS L2) |

## What the product covers

- **Access control.**
  - Accounts and four roles. Default deny for unknown actions.
  - Password policy: 14 characters, deny list.
  - Lockout, and throttling per source address.
  - Sessions: 8 h idle, 24 h absolute.
  - Expiring API tokens.
  - MFA through the organisation's IdP (`oidc` profile), with a break-glass-only local login
    option.
- **Writes gated twice.** No write reaches Elasticsearch unless the configuration allows it,
  or an administrator unlocked writes and a person made that request by hand.
- **Secrets.** Sealed at rest with AES-256-GCM, with the key outside the data volume.
  Rotation is audited. No secret is readable back through any interface.
- **Audit trail.**
  - Every action a person takes, in ECS JSON.
  - On by default and mirrored to stdout.
  - Hash-chained and verifiable.
  - Drops are counted and stated.
  - 365 days on the host; an off-host forwarder profile is shipped.
- **Monitoring.** Security counters and triggers in Zabbix.
- **Edge and containers.** The CIS NGINX and CIS Docker Level 2 settings that a product can set
  are set in the shipped defaults (CIS-L2.md). Five documented exceptions remain.
- **Supply chain.**
  - Pinned actions and base images.
  - Dependency, licence, secret, SAST and image scanning on every pull request and weekly.
  - Signed images with provenance and SBOMs.
  - Signed release checksums, a reproducible deploy bundle, and verification before install
    or upgrade.
- **Availability.**
  - Healthchecks and resource limits.
  - Scheduled sealed backups, with an off-host export.
  - A pre-upgrade snapshot and rollback.
  - A single-node RPO 24 h / RTO 2 h commitment.
- **Strict mode.** `COMPLIANCE_MODE=strict` refuses every setting that turns a security check
  off. With it off, each such setting is reported at every start and pushed to Zabbix.

## What the product does not cover

Say so in the system description; do not let an auditor find it.

- **Organisational controls** (ORG-EVIDENCE.md): policies, risk assessment, access reviews,
  incident response, BC/DR testing, vendor management, training, HR.
- **The host.** OS hardening, patching, firewall, auditd, full-disk encryption and time sync
  are the operator's. `deploy.sh --preflight` checks what it can see and warns.
- **Off-host log retention.** ElasticPro ships the forwarder. The 12-month store (SIEM,
  syslog server) is the operator's.
- **MFA inside ElasticPro.** There is no native TOTP or WebAuthn. MFA is provided by the IdP
  through the `oidc` profile. Local password accounts are single-factor; restrict them with
  `LOCAL_LOGIN=break-glass-only`.
- **High availability.** Single node only, with no failover (RISK-REGISTER R-10).
- **Encryption inside the host.** nginx→core is plain HTTP and Redis has no TLS, on one host's
  internal network (R-08).
- **The Elasticsearch clusters themselves.** Their security, users, TLS and audit logging are
  out of scope. ElasticPro only reads, unless writes are explicitly allowed.
- **The Zabbix server.** Out of scope, apart from how the ElasticPro modules authenticate to the
  core (signed SSO).
- **Desktop builds** (≤ 0.3.51): discontinued and not covered.

## Open items at 0.3.113

Known gaps, stated plainly:

1. **CI signing steps are untested until the first release tag.** These steps are new and
   only run on a tag: image signing, attestations, SBOM assets, the signed `SHA256SUMS.txt`,
   the draft-then-publish release and the deploy bundle. They were validated with actionlint
   and by review. Watch the first tag's `build` and `docker` runs.
2. **Image tags are not signature-verified at pull time.** The release files are (deploy.sh and
   install.sh accept only `^https://github\.com/<repo>/\.github/workflows/build\.yml@refs/tags/v<version>$`),
   but the compose file names images by tag, and Docker pulls whatever the tag points to. Mitigated
   by Trivy before a tag moves, per-image SBOMs in the signed checksum list, and docker.yml refusing
   a manual run for a released version; Docker Hub tag immutability is owed by the release owner
   (docs/RELEASE-SIGNING.md, "Image tags are not verified at pull time").
3. **The minisign path is off.** `deploy/release-signing.pub` is a placeholder until the
   release owner generates the key (RELEASE-SIGNING.md). Until then releases are verified by
   checksum plus the cosign signature when cosign is installed, and by checksum only when it is
   not.
4. **One accepted image finding carries a date:** busybox CVE-2026-38754, whose ignore
   expires 2027-01-17 (R-04). The `rsa` advisory RUSTSEC-2023-0071 (R-01) was closed in 0.3.114.
5. **Branch protection must be updated by hand** to make the new `security.yml` jobs blocking
   (ORG-EVIDENCE §4). Until then they report but do not block a merge.
6. **The release core image is now always built on the tag.** The prebuilt image from the
   release pull request is no longer reused, because it cannot be trusted for signing. That
   adds up to an hour to a release; it is a deliberate trade.

## How to run an evidence pass

1. `deploy.sh --preflight` on each host. Keep the output (CIS-L2 Operator rows, ORG §14).
2. Verify the installed release and images (RELEASE-SIGNING.md). Keep the output.
3. Export, for the period:
   - the activity-log extracts from the off-host store (SOC2-CONTROLS CC6/CC7);
   - the Zabbix problem history for the "ElasticPro security" template;
   - the backup listing and the restore-test records.
4. Export the GitHub and Docker Hub settings (ORG-EVIDENCE, last section).
5. Walk RISK-REGISTER.md. Every row inside its review date, or reviewed now.
