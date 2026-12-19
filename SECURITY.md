# Security

ElasticPro is a hosted Docker product: a Rust core behind nginx, an optional Redis cache and
an optional report worker. It monitors many Elasticsearch clusters, some reachable only
through SSH jump hosts, and has Zabbix frontend modules. This page describes the security
model of that hosted stack as of **0.3.113**. The Tauri desktop build ended with 0.3.51 and is
not covered.

Items marked *(0.3.113)* are new in this release. Mapping to SOC 2 and CIS:
[docs/COMPLIANCE.md](docs/COMPLIANCE.md).

## Reporting a vulnerability

- **How.** Open a private advisory: GitHub → Security → *Report a vulnerability*. Do not file
  a public issue. Include the version (`docker image inspect` or the footer), what you did,
  and what you saw.
- **Our commitment.** We acknowledge within **2 business days** and triage within
  **5 business days**. Fix targets from triage:

  | Severity (CVSS v3.1) | Fix released within |
  |---|---|
  | Critical (9.0–10) | 7 days |
  | High (7.0–8.9) | 30 days |
  | Medium (4.0–6.9) | 90 days |
  | Low | next planned release |

  When no fix is possible in that time, the risk is recorded in
  [docs/RISK-REGISTER.md](docs/RISK-REGISTER.md) with its compensating controls, and the
  reporter is told.
- **Disclosure.** We publish a GitHub Security Advisory (with a CVE where one applies) when
  the fix ships, and credit the reporter unless they ask us not to.

## Supported versions

Only the latest release line gets security fixes, as a new patch release. Upgrade with
`deploy.sh --upgrade`. Versions before 0.3.113 lack the controls listed here; upgrade rather
than harden them by hand.

| Version | Supported |
|---|---|
| latest 0.3.x | yes |
| older 0.3.x | no, upgrade |
| desktop builds (≤ 0.3.51) | no, discontinued |

## Trust boundaries

```
 browser ──HTTPS──▶ nginx (only published port) ──HTTP, internal network──▶ core ──▶ Elasticsearch
                      │                                                     │ └──SSH──▶ jump host ──▶ ES
   (optional) IdP ◀── oauth2-proxy (oidc profile)                           ├──▶ Redis (cache profile)
                                                                            ├──▶ worker (reports)
                                                                            └──▶ Zabbix API
```

1. **Internet / office network → nginx.** TLS 1.2/1.3 only, ECDHE-AEAD ciphers, HSTS.
   - `server_tokens off`.
   - *(0.3.113)* A default server rejects unknown SNI names.
   - Optional allow-lists: `ALLOWED_UI_IPS` (source addresses) and `ALLOWED_DOMAINS` (host names).
   - Per-address rate and connection limits.
   - nginx runs unprivileged (uid 101) on 8443 inside the container, with a read-only root
     file system and every capability dropped *(0.3.113)*.
2. **nginx → core.** Plain HTTP on the private compose network. The core's port is never
   published.
   - nginx overwrites the identity header (`X-Auth-User`) on every request.
   - The core believes that header only when proxy auth is on and the TCP peer is in
     `TRUSTED_PROXIES`.
   - This is an accepted exception, RISK-REGISTER R-08.
3. **core → Elasticsearch / SSH / Zabbix.**
   - TLS is verified against the system and Mozilla roots.
   - A certificate the operator explicitly trusts is pinned by SHA-256. A changed certificate
     is refused before any credential is sent.
   - SSH host keys are pinned after the operator confirms them once.
   - The global "insecure" switch exists for labs. *(0.3.113)* `COMPLIANCE_MODE=strict`
     refuses it, and with compliance mode off it is reported at every start.
4. **Containers ↔ host.**
   - All services: `cap_drop: ALL`, `no-new-privileges`, pids/memory/CPU limits, read-only
     root with tmpfs, non-root users *(0.3.113)*.
   - Data lives in named volumes. Secrets are files under `./secrets` (0640/0750), never in `.env`.

## Authentication

- **Accounts.**
  - Passwords are hashed with PBKDF2-HMAC-SHA512, 600 000 rounds, and a per-account salt.
    Comparison is constant-time.
  - A hash is computed even for an unknown name, so timing does not reveal which names exist.
- **Password policy** *(0.3.113)*:
  - minimum 14 characters (`PASSWORD_MIN_LENGTH`) for new and changed passwords;
  - an embedded common-password deny list;
  - optional history (`PASSWORD_HISTORY`) and maximum age (`PASSWORD_MAX_DAYS`), both off by default;
  - existing passwords are not forced to change.
- **Lockout and throttling.**
  - 5 wrong passwords lock an account for 15 minutes. The last administrator is throttled
    instead of locked.
  - *(0.3.113)* A per-source-address budget applies before any hash is computed, for known
    and unknown names alike.
- **First administrator.**
  - `install.sh` generates a random initial password, shown once, and the account must change
    it at first sign-in.
  - *(0.3.113)* A hosted core started without `ELASTICPRO_INITIAL_ADMIN_PASSWORD_FILE` refuses
    to start rather than seed a public default.
- **Sessions.**
  - Random 32-byte tokens. Only their SHA-256 is stored (`sessions.json`, 0600).
  - Cookie `HttpOnly; Secure; SameSite=Strict`. The token is never visible to page scripts.
  - *(0.3.113)* Idle timeout 8 hours, absolute lifetime 24 hours, both configurable
    (`SESSION_IDLE_HOURS`, `SESSION_MAX_HOURS`). The cookie lifetime matches. Expired sessions
    are rejected and swept.
  - Sessions end on logout, password change, demotion, disablement or removal.
- **API tokens.**
  - Bearer tokens with a role. Only their SHA-256 is stored.
  - *(0.3.113)* Default expiry 90 days, capped by `TOKEN_MAX_DAYS`. The UI warns 14 days before
    expiry.
- **Single sign-on / MFA** *(0.3.113)*.
  - MFA is provided by your identity provider through the `oidc` compose profile
    (oauth2-proxy). The proxy authenticates the user. nginx passes only the verified identity.
  - The core maps IdP groups to roles and creates accounts on first sign-in with the read-only
    role by default.
  - `LOCAL_LOGIN=break-glass-only` limits password sign-in to accounts flagged break-glass.
  - Sign-in events record `via` (password, proxy, zabbix-sso, token).
  - See [docs/OIDC.md](docs/OIDC.md).
- **Zabbix single sign-on.**
  - Requests are signed with HMAC-SHA256, with a ±60 s clock window.
  - Nonces and codes are single use. Allowed source addresses are configurable.

## Authorization

- Four roles: `guest` < `user` < `operator` < `admin`, plus "no access". See [docs/ROLES.md](docs/ROLES.md).
- Every message type maps to a minimum role. An unknown message type needs `admin`
  (default deny).
- Accounts can be scoped to a set of clusters.
- Only `admin` may send a non-read request to Elasticsearch, and only through the write gate below.

## Writes are gated twice

`Writes::decide(read_only, unlocked, requested)` (`crates/elasticpro-core/src/guard.rs`) is
the single chokepoint for every request to Elasticsearch.

- **Read-only.** With `readOnly: true` (the default), a request leaves the core only when it
  is a read: `GET`, `HEAD`, or a fixed list of search-family `POST`s. The path is normalised
  first, so encoding tricks do not change the answer.
- **Writes.** A write needs **both**:
  - the guard unlocked by an administrator (in memory only, cleared on restart), and
  - the request marked as one an operator made by hand.

  A page load, a refresh or a background job can never write. The only unattended writer is
  the scheduled log-delay measurement (`delay_sink.rs`). It is hosted-only and needs two
  decisions people made: the configuration must allow writes, and an administrator must have
  armed it.
- Every write and every refusal is in the activity log.

## Secrets

- **Cluster credentials** are typed once and kept server-side in `cluster-secrets.json`.
  - Sealed with AES-256-GCM. The cluster identity is bound in as associated data.
  - They are never returned through any API.
- *(0.3.113)* Also sealed with the same key: the Zabbix API token, the SSO pairing secret,
  uploaded jump-host keys and the worker token. Plaintext files from older versions are sealed
  on first start.
- *(0.3.113)* **Key.**
  - The key can live in `./secrets/cluster-secret/key`, outside the data volume, so a copy of
    the volume alone opens nothing.
  - If a configured key file is unusable, the core refuses to start.
  - Administrators can rotate the key; rotation is audited and atomic.
- Backups seal their credential section with a backup password or the server key.
- Logs never contain passwords, tokens, session IDs or request bodies.

## Logging and monitoring

- **Activity log** ([docs/ACTIVITY-LOG.md](docs/ACTIVITY-LOG.md)).
  - One JSON line per action a person takes, in ECS fields: who, from where, what, outcome.
  - On by default.
  - *(0.3.113)*
    - Mirrored to stdout by default.
    - Hash-chained: each line carries the hash of the previous one, and an administrator can
      verify the chain (`ACTIVITY_VERIFY`).
    - Lost lines are recorded, never silent.
    - Retained 365 days on the host.
    - `ACTIVITY_LOG_FAIL=closed` refuses changes while the log cannot be written.
- **Off-host copy** *(0.3.113)*. The `logship` compose profile (Fluent Bit) ships the activity
  log to a syslog or HTTPS target. Keeping **at least 12 months off-host** is an operator
  requirement (docs/ORG-EVIDENCE.md).
- **Alerting** *(0.3.113)*. Security counters are pushed to Zabbix, with triggers in the
  "ElasticPro security" template:
  - failed sign-ins and lockouts;
  - role changes and write unlocks;
  - audit drops and the chain verification result;
  - TLS certificate expiry.

## Supply chain

- **Build.** Rust crates come from crates.io only, locked by `Cargo.lock`.
  - `cargo audit` and `cargo deny` (advisories, licences, banned crates, sources) run on every
    pull request.
  - OpenSSL is banned: TLS is rustls with ring.
- **CI** *(0.3.113)*.
  - Every GitHub Action is pinned to a commit SHA. Workflow tokens are least-privilege.
  - Dependabot proposes updates weekly.
  - Test-only npm dependencies install from a lockfile with no install scripts.
- **Scanning** *(0.3.113)*:
  - Trivy (dependencies and images, HIGH/CRITICAL fails);
  - gitleaks (secrets);
  - CodeQL (Rust, JavaScript, workflows).

  These run on every pull request and weekly. Results are in the repository's
  **Security → Code scanning** tab, and in each run of the `security` workflow under
  **Actions**.
- **Images.**
  - Alpine-based: musl core, no curl, no OpenSSL.
  - Base images are pinned by digest.
  - Each release image is scanned before tagging and signed with cosign keyless.
  - SLSA provenance (`mode=max`) and an SBOM are attached; the SBOMs are also release assets.
- **Releases** *(0.3.113)*. `SHA256SUMS.txt` covers every asset and is signed keylessly with
  Sigstore. `deploy.sh --upgrade` and `install.sh` verify it before running anything. See
  [docs/RELEASE-SIGNING.md](docs/RELEASE-SIGNING.md).
- **Licences.** Third-party licences are in [NOTICE](NOTICE), generated from `Cargo.lock` and
  checked in CI. The vendored browser library is in [docs/VENDORED.md](docs/VENDORED.md).

## Known, accepted findings

Accepted findings are in [docs/RISK-REGISTER.md](docs/RISK-REGISTER.md), each with an owner, a
review date and compensating controls. The ones a scanner will show you:

| ID | What | Register |
|---|---|---|
| RUSTSEC-2023-0071 / CVE-2023-49092 (medium) | timing side channel in `rsa`. No fix is reachable: russh pins a release candidate. Only used for RSA jump-host keys. | R-01 |
| RUSTSEC-2026-0543, -0555 | `chrono`, `chrono-tz` marked unmaintained. Not a vulnerability. | R-02 |
| node:22-alpine | HIGH findings in npm's bundled dependencies, in the optional scraper/plan containers, which never run npm | R-03 |
| CVE-2026-38754 (high) | busybox ash DoS in all Alpine-based images. The fix is not yet in the Alpine repositories. The ignore expires 2027-01-17. | R-04 |

Accepted vulnerabilities are listed identically in [`.cargo/audit.toml`](.cargo/audit.toml) and
[`deny.toml`](deny.toml); CI fails when the two disagree or a row is missing from the register.
