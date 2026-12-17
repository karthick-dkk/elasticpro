# CIS Level 2: Docker and NGINX recommendations

The status of the **shipped** ElasticPro stack against the CIS Docker Benchmark (v1.7/v1.8
numbering) and the CIS NGINX Benchmark (v2.x numbering), Level 1 and Level 2, as of
**0.3.113**. Each row gives:
- the exact setting and where it lives;
- the status: **Pass** (the shipped default meets it), **Operator** (a host or daemon
  setting the product cannot make, checked by `deploy.sh --preflight`), **Exception**
  (accepted, with a row in [RISK-REGISTER.md](RISK-REGISTER.md)), or **N/A**.

Most container and nginx items are new in 0.3.113 (builder A). Verify them on the installed
version with the commands in the last column. `deploy.sh --preflight` warns about every
Operator row it can detect. `tools/compose-upgrade-check.sh` and `deploy/trial.sh` assert the
container and nginx properties in CI.

Files: `deploy/docker-compose.yml` (compose), `deploy/nginx/nginx.conf` (nginx),
`deploy/Dockerfile` and `deploy/images/*.Dockerfile` (images), `deploy/PRODUCTION.md`
"Host baseline (CIS L2)" (host).

## CIS Docker Benchmark

### 1 Host configuration — Operator

| Rec | Setting | Status | Check |
|---|---|---|---|
| 1.1.1 | Separate partition for `/var/lib/docker` | Operator | `findmnt /var/lib/docker` |
| 1.1.3–1.1.18 | auditd rules for the docker daemon, files and sockets | Operator; preflight warns when auditd is absent. PRODUCTION.md gives the rules. | `auditctl -l \| grep docker` |
| 1.2.1–1.2.2 | Hardened host, Docker kept up to date | Operator | ORG-EVIDENCE §14 |

### 2 Docker daemon — Operator (example `daemon.json` in PRODUCTION.md)

| Rec | Setting | Status | Check |
|---|---|---|---|
| 2.2 | `"icc": false` | Operator; preflight warns | `docker info` / `daemon.json` |
| 2.3 | Logging level `info` | Operator | `daemon.json` |
| 2.10 | `"userns-remap": "default"` | Operator; preflight warns. Compatible: no service needs host uids beyond the documented group. | `docker info --format '{{.SecurityOptions}}'` |
| 2.13 | Centralised logging | Pass via the `logship` profile (Fluent Bit → syslog/HTTPS) *(0.3.113)*; preflight warns when not in use | `docker compose --profile logship ps` |
| 2.15 | `"live-restore": true` | Operator; preflight warns | `docker info --format '{{.LiveRestoreEnabled}}'` |
| 2.16 | `"userland-proxy": false` | Operator; preflight warns | `daemon.json` |
| 2.18 | `"no-new-privileges": true` (daemon default) | Operator; preflight warns. Also set per container (5.26). | `daemon.json` |

### 3 Daemon configuration files

| Rec | Setting | Status | Check |
|---|---|---|---|
| 3.1–3.22 | Docker's own files (`docker.service`, socket, `/etc/docker`, certs) owned root:root with restrictive modes | Operator (package defaults) | `stat` per file |
| 3.x (applied to the deployment directory) | ElasticPro's files belong to the operator's account and group, not root | **Exception** R-09. Compensating: `umask 027`; `.env` and `config.txt` 0640; `secrets/ tls/ ssh/ config/` 0750; no secrets in `.env` *(0.3.113)* | `stat -c '%a %U:%G %n' deploy/.env deploy/config.txt deploy/secrets deploy/tls` |

### 4 Container images and build files

| Rec | Setting | Status | Check |
|---|---|---|---|
| 4.1 | Run as a non-root user | Pass *(0.3.113)*. core/worker `user: "999"`; nginx `user: "101"` (nginx-unprivileged, listens 8443); redis `user: "999"`; scrapers `user: node`; logship `4998:4999`. Note: `activity-init` and `logship-init` are one-shot `chown` helpers that run as uid 0 with `cap_drop: ALL` plus only `CHOWN, FOWNER`, `no-new-privileges`, `read_only`, `network_mode: none`, and exit. | `docker compose ps -q \| xargs docker inspect --format '{{.Name}} {{.Config.User}}'` |
| 4.2 | Trusted base images | Pass: official images only (`rust:1-alpine`, `alpine:3.22`, `nginxinc/nginx-unprivileged`, `redis:8-alpine`, `fluent/fluent-bit`) | Dockerfiles |
| 4.3 | No unnecessary packages | Pass: the core has `ca-certificates` and `tzdata` only (no curl, no OpenSSL); nginx and Redis get `apk upgrade` and nothing added | `docker run --rm <img> apk info` |
| 4.4 | Scan and rebuild images for security patches | Pass *(0.3.113)*: Trivy gate before every release tag moves (`docker.yml`); on every PR for nginx/Redis and on release PRs for the core; weekly for the published images; `apk upgrade` at build | Security → Code scanning; `security.yml` runs |
| 4.5 | Content trust / signed images | Pass *(0.3.113)* with Sigstore instead of Notary v1: every image is signed (cosign keyless) and attested; verification in RELEASE-SIGNING.md | `cosign verify …` |
| 4.6 | HEALTHCHECK | Pass *(0.3.113)*: core (Dockerfile), worker, redis, nginx, scrapers (state-file age) | `docker inspect --format '{{.State.Health.Status}}'` |
| 4.7 | No `apk update` alone | Pass: `apk --no-cache upgrade` / `add --no-cache` | Dockerfiles |
| 4.8 | Remove setuid/setgid binaries | Partly: `no-new-privileges` on every container makes setuid binaries ineffective (they cannot gain privileges). The busybox binaries are not stripped. | `docker exec <c> find / -perm /6000 -type f 2>/dev/null` |
| 4.9 | `COPY` not `ADD` | Pass | Dockerfiles |
| 4.10 | No secrets in Dockerfiles or images | Pass: secrets are mounted files under `./secrets` at run time; gitleaks on every PR *(0.3.113)* | `docker history --no-trunc <img>` |
| 4.11 | Verified packages only | Pass: apk signatures (Alpine default); crates from crates.io only (`cargo deny` sources) | `deny.toml` |
| 4.12 | Pinned base images | Pass *(0.3.113)*: `FROM image:tag@sha256:…` in every Dockerfile; compose defaults to a versioned core tag, not `:latest` | Dockerfiles, compose |

### 5 Container runtime

| Rec | Setting | Status | Check |
|---|---|---|---|
| 5.1 | AppArmor profile | Pass where the host has AppArmor (Docker applies `docker-default`); Operator otherwise | `docker inspect --format '{{.AppArmorProfile}}'` |
| 5.2 | SELinux options | Operator (SELinux hosts) | — |
| 5.3 | Restrict capabilities | Pass *(0.3.113)*: `cap_drop: [ALL]` on every service; none added back except the two init helpers (`CHOWN, FOWNER`) | `docker inspect --format '{{.HostConfig.CapDrop}} {{.HostConfig.CapAdd}}'` |
| 5.4 | No privileged containers | Pass: no `privileged:` | compose |
| 5.5 | No sensitive host directories mounted | Pass: only the deployment's own `./config`, `./secrets/*`, `./tls`, `./ssh`, mostly `:ro` | `docker inspect --format '{{json .Mounts}}'` |
| 5.6 | No sshd in containers | Pass | — |
| 5.7 | No privileged ports | Pass *(0.3.113)*: nginx listens 8443 inside; the host port comes from `LISTEN` | compose `ports:` |
| 5.8 | Only needed ports open | Pass: only nginx publishes a port; core, worker and Redis publish none | `docker compose ps` |
| 5.9 | Host network namespace not shared | Pass (init helpers use `network_mode: none`) | compose |
| 5.10 | Memory limit | Pass *(0.3.113)*: core `CORE_MEM_LIMIT` (2g), worker 1g, redis 640m, nginx 256m, scrapers | `docker stats --no-stream` |
| 5.11 | CPU priority | Pass *(0.3.113)*: `cpu_shares` on core, worker, nginx, redis, scrapers; `cpus` caps on worker, redis, nginx, scrapers | `docker inspect --format '{{.HostConfig.CpuShares}}'` |
| 5.12 | Read-only root file system | Pass *(0.3.113)*: `read_only: true` everywhere, with tmpfs `/tmp` (nginx also its cache/run dirs) | `docker inspect --format '{{.HostConfig.ReadonlyRootfs}}'` |
| 5.13 | Bind incoming traffic to a specific interface | Pass by explicit choice *(0.3.113)*: `LISTEN_ADDR` in config.txt, default `0.0.0.0`, documented. Set it to one address where the host has several. Preflight warns about `0.0.0.0` with an empty `ALLOWED_UI_IPS`. | compose `ports:` |
| 5.14 | Restart policy `on-failure:5` | **Exception** R-05: `unless-stopped`, so an OOM-killed core comes back | compose |
| 5.15–5.17 | Host PID/IPC/UTS namespaces not shared | Pass | compose |
| 5.18 | Host devices not exposed | Pass | compose |
| 5.19 | Default ulimits | Pass (not overridden) | — |
| 5.20 | Mount propagation not shared | Pass | — |
| 5.21 | Default seccomp profile | Pass: Docker's default profile (no `seccomp=unconfined`) | `docker inspect --format '{{.HostConfig.SecurityOpt}}'` |
| 5.22–5.23 | No `exec --privileged` / `--user=root` | Operator (procedure: ORG-EVIDENCE §14) | auditd |
| 5.24 | cgroup usage confirmed | Pass (default) | — |
| 5.25 | No acquiring extra privileges | Pass *(0.3.113)*: `security_opt: ["no-new-privileges:true"]` on every service | `docker inspect --format '{{.HostConfig.SecurityOpt}}'` |
| 5.26 | Health checked at runtime | Pass *(0.3.113)*: nginx `depends_on` core `service_healthy` | `docker compose ps` |
| 5.28 | PIDs limit | Pass *(0.3.113)*: core/worker 512, nginx 256, redis 128, scrapers 128, init helpers 16 | `docker inspect --format '{{.HostConfig.PidsLimit}}'` |
| 5.29 | Not on the default bridge | Pass: user-defined network `internal` | `docker network ls` |
| 5.31 | Docker socket not mounted | Pass | `docker inspect --format '{{json .Mounts}}'` |

### 6–7 Security operations, Swarm

| Rec | Setting | Status |
|---|---|---|
| 6.1–6.2 | Image and container sprawl | Operator. `deploy.sh` prunes its own backups to the last 5 *(0.3.113)*. |
| 7.x | Swarm | N/A (not used) |

## CIS NGINX Benchmark

| Rec | Setting | Status | Check |
|---|---|---|---|
| 1.1.x | Installed from a trusted source, kept current | Pass: `nginxinc/nginx-unprivileged:1.30-alpine@sha256:…` plus `apk upgrade`; Dependabot proposes new digests | `deploy/images/nginx.Dockerfile` |
| 2.1.x | Only needed modules | Pass (upstream build; no third-party modules) | `nginx -V` |
| 2.2.x | Runs as a non-privileged, locked account | Pass *(0.3.113)*: uid 101 from the first process, no root master | `docker exec <nginx> id` |
| 2.3.x | Files owned by root / restricted | Pass in the image; config mounted `:ro` | `docker exec <nginx> ls -l /etc/nginx` |
| 2.4.1 | Listen only on authorised ports | Pass: 8443 (TLS) and a loopback health listener `127.0.0.1:8081` | `nginx.conf` |
| 2.4.2 | Requests for unknown host names rejected | Pass *(0.3.113)*: a default server with `ssl_reject_handshake on`; `ALLOWED_DOMAINS` returns 421 for unlisted hosts; the installer asks for the domain | `curl -sk --resolve x.invalid:443:<ip> https://x.invalid/` → handshake failure |
| 2.4.3 | `keepalive_timeout` ≤ 10 s | Pass *(0.3.113)*: `keepalive_timeout 10s` | `nginx.conf` |
| 2.4.4 | `send_timeout` ≤ 10 s | Pass *(0.3.113)*: `send_timeout 10s` (`/events` stream 1 h by design) | `nginx.conf` |
| 2.5.1 | `server_tokens off` | Pass *(0.3.113)* | `curl -skI https://host/ \| grep -i server` |
| 2.5.2–2.5.3 | No default pages; hidden files denied | Pass *(0.3.113)*: `location ~ /\.(?!well-known/) { deny all; }` | `curl -sk https://host/.env` → 403/404 |
| 2.5.4 | Proxy hides upstream headers | Pass: `proxy_hide_header X-Auth-User`; the core adds no version headers | `curl -skI` |
| 3.1–3.4 | Detailed access log, error log at info, logs shipped off-host | Pass *(0.3.113)*: JSON access log with `$ssl_protocol`, `$request_id`, `$http_x_forwarded_for`; `$uri` instead of `$request_uri`, so `ticket`/`claim` query secrets are never logged; `error_log … info`; `logship` profile | `docker compose logs nginx` |
| 3.7 | Proxies pass client IP | Pass *(0.3.113)*: `X-Real-IP`, `X-Forwarded-For`, `X-Forwarded-Proto` upstream; the core believes them only from nginx / `TRUSTED_PROXIES` | `nginx.conf` |
| 4.1.1 | HTTP redirected to HTTPS | **Exception** R-07: no port 80 listener exists, so there is nothing to redirect; HSTS covers downgrade | `docker compose port nginx 8443` |
| 4.1.2 | Trusted certificate and chain | Operator: put the CA-issued `fullchain.pem`/`privkey.pem` in `deploy/tls`. The trial certificate is self-signed and preflight warns about it. | `openssl s_client -connect host:443 -showcerts` |
| 4.1.3 | Private key permissions 400 | Pass *(0.3.113)* for the trial key (generated 0400 under `umask 077`); Operator for supplied keys (PRODUCTION.md) | `stat -c %a deploy/tls/privkey.pem` |
| 4.1.4 | TLS 1.2+ only | Pass: `ssl_protocols TLSv1.2 TLSv1.3` | `nmap --script ssl-enum-ciphers -p 443 host` |
| 4.1.5 | Weak ciphers disabled | Pass *(0.3.113)*: explicit ECDHE + AES-GCM / ChaCha20 list (Mozilla intermediate); `ssl_prefer_server_ciphers on`; no DHE | same |
| 4.1.6 | Custom DH parameters | N/A: no DHE suites are offered | — |
| 4.1.7 | OCSP stapling | Pass *(0.3.113)*: `ssl_stapling on; ssl_stapling_verify on` with a resolver. It has no effect with a self-signed certificate (comment in `nginx.conf`). | `openssl s_client -status` |
| 4.1.8 | HSTS | Pass *(0.3.113)*: `Strict-Transport-Security "max-age=15768000" always`, repeated in every location with its own `add_header` (incl. `@bridge_429`) | `curl -skI` |
| 4.1.9 | Upstream mTLS / 4.1.10 upstream TLS | **Exception** R-08: nginx → core is plain HTTP on the internal single-host network | — |
| 4.1.12 | Session resumption limited | Pass *(0.3.113)*: `ssl_session_tickets off` | `nginx.conf` |
| 4.1.13 | HTTP/2 | Pass: `http2 on` | `nginx.conf` |
| 5.1.1 | Allow/deny by IP | Pass when used: `ALLOWED_UI_IPS` (geo allow-list). Default empty = everyone, and preflight warns with a `0.0.0.0` bind. | `config.txt` |
| 5.1.2 | Only approved HTTP methods | Pass in effect: the core accepts `POST /bridge` and `GET` for static files, the event stream and SSO; everything else returns 404/405 from the core | `curl -sk -X PUT https://host/` |
| 5.2.1 | Client timeouts ≤ 10 s | Pass *(0.3.113)*: `client_body_timeout 10s; client_header_timeout 10s` | `nginx.conf` |
| 5.2.2 | Maximum body size | Pass *(0.3.113)*: `client_max_body_size 256k` in `http{}`; 64k/16k on SSO and pairing routes | `nginx.conf` |
| 5.2.3–5.2.4 | Buffer limits, connections per IP | Pass *(0.3.113)*: `limit_conn perip` at server level; `events` 200 per address | `nginx.conf` |
| 5.2.5 | Rate limits | Pass: `/bridge` 500 r/s burst 2000 (flood guard, documented); SSO/pairing per-minute limits; *(0.3.113)* per-address login budget in the core | `nginx.conf`, `auth.rs` |
| 5.3.1 | `X-Frame-Options` | **Exception** R-06: CSP `frame-ancestors` (core) instead, because the Zabbix frontend must embed the UI | `curl -skI \| grep -i content-security` |
| 5.3.2 | `X-Content-Type-Options nosniff` | Pass | `curl -skI` |
| 5.3.3 | Content-Security-Policy | Pass *(0.3.113)*: sent by the core (not nginx): `default-src 'self'; script-src 'self'; … object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors …` | `curl -skI` |
| 5.3.4 | Referrer-Policy | Pass: `no-referrer` | `curl -skI` |
| — | Permissions-Policy | Pass *(0.3.113)*: camera, microphone, geolocation, payment, usb and sensors all disabled | `curl -skI` |

## Summary of exceptions

| CIS | Exception | Register |
|---|---|---|
| Docker 3.x (deployment files) | host-group ownership, 0640/0750 modes, no secrets in `.env` | R-09 |
| Docker 5.14 | `restart: unless-stopped` | R-05 |
| NGINX 4.1.1 | no HTTP→HTTPS redirect (no port 80) | R-07 |
| NGINX 4.1.9/4.1.10 | plain HTTP nginx→core; no Redis TLS | R-08 |
| NGINX 5.3.1 | no `X-Frame-Options` (CSP `frame-ancestors`) | R-06 |

Everything marked Operator is the deploying organisation's responsibility. Collect the
`deploy.sh --preflight` output per host as evidence (ORG-EVIDENCE §14).
