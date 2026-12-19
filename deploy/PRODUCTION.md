# Deploying to production — Cluster Management, jump hosts, DL alerts and reports

For the people rolling ElasticPro's Zabbix side out to production: the Zabbix admin, and
whoever holds Docker and Vault access on the ElasticPro host. Zabbix 7.0 is assumed.

What this deploys (commit `0d0ecd8` and later on `main`):

- **Cluster Management** page: client status (active, maintenance, disabled, decommissioned),
  setup checks, Test connection, clone, hosts removed or changed outside Zabbix, over-purchase and
  proxy-down flags, read-only view for Zabbix Admins.
- **Windows jump host (SSH), no proxy**: Elasticsearch asked with `curl.exe` on a Windows jump
  host by the Zabbix server, and the log archive check through it.
- **Problems by email to the cluster DL** and a **weekly PDF report** per client.
- **Client capacity** widget: *ES Full In* column.
- **ElasticPro core**: finds clusters behind a Windows jump host from Zabbix.

Not for production: `deploy/zabbix/jump-sim/` (a simulated jump host, a fixture cluster and a mail
catcher) is for testing only.

---

## 0. Before you start

1. Plan a short window: the Zabbix frontend and the ElasticPro core container each restart once.
2. Back up:
   - the Zabbix database (`pg_dump`, or your usual backup);
   - the Cluster Management data folder, if it already runs: `$EP_DATA_DIR`, by default
     `/var/lib/elasticpro-zabbix` (Docker stack: the `ep-data` volume);
   - ElasticPro's `deploy/.env` — note the `ELASTICPRO_IMAGE` it names.
3. These templates must already be in Zabbix (step 4 names any that are missing):
   `Elasticsearch Cluster by HTTP EP`, `Linux by Zabbix agent -EP`,
   `ElasticPro client plan`, `ElasticPro alerts`, `ElasticPro log delay`.
   The first two are only defaults — if yours carry other names, set
   `ELASTICPRO_ZABBIX_CLUSTER_TEMPLATE` / `ELASTICPRO_ZABBIX_LINUX_TEMPLATE` to them instead of
   renaming anything in Zabbix (`deploy/zabbix/setup/README.md`, "Which templates").

## 1. Build and check

On a build machine:

```bash
git clone <repo> && cd ElasticPro-portable-win64
git checkout main && git log -1 --oneline          # 0d0ecd8 or later
npm i jsdom
node tools/check-ui.mjs && node tools/unit-check.mjs
cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings
# the modules project has its own tests (node --test, php spec); run them there, at the pinned commit
```

All must pass (the PHP spec prints `… passed, 0 failed`). Do not continue on a failure.

## 2. ElasticPro core — `deploy/deploy.sh`

On the ElasticPro host, one command:

```bash
deploy/deploy.sh --upgrade                   # the latest release's published images
deploy/deploy.sh --upgrade=0.3.16            # one release's published images
deploy/deploy.sh --pull                      # git pull, build, switch, wait for healthy
deploy/deploy.sh --image <registry>/elasticpro-core:0.1.0   # or run an image built elsewhere
```

`--upgrade` needs no build: it moves the core, nginx and Redis images to one
published version through `.env`, pulls them all before changing anything, and on an unhealthy
core puts the previous `.env` back. An older version needs `--force`.

From 0.3.113 on, the release's own files (`deploy.sh`, `docker-compose.yml`, `nginx.conf`) are taken
only from its release assets, each checked against `SHA256SUMS.txt`, and that list against the
release workflow's cosign signature for that very tag. **cosign must be installed on the host**
(https://docs.sigstore.dev/cosign/system_config/installation/); without it, or without a signature
that verifies, the upgrade stops with nothing changed. `--allow-unverified` goes on regardless and
says NOT VERIFIED — use it only when you have checked the files another way.

It backs up `.env`, builds `elasticpro-core:<version>-<commit>`, points `ELASTICPRO_IMAGE` at it,
restarts only the core and waits for its health check. If the core is not healthy in time it
switches back to the image that ran before, by itself, and exits with an error. `--dry-run` shows
what it would do; `--all` restarts the whole stack; `--timeout` (default 180 s).

The Rust build is long on a small server; build the image on a build machine and use `--image`.

**First sign-in on a new host:** the account is `Admin`. On a fresh install `deploy.sh` makes a
random password for it (`deploy/secrets/admin/initial_admin_password`) and prints it once at the
end, on the terminal; sign in, set your own on the Accounts page, delete the file. A file that is
set but unusable stops the core rather than falling back to `elastic` — see `deploy/README.md`,
"First sign-in". Redeploying or upgrading an existing host changes nothing: its accounts are kept
and no password is made.

**Rollback later:** `deploy/deploy.sh --rollback` — back to the images before the last deploy
(`ELASTICPRO_IMAGE_PREVIOUS` in `.env`, and after an `--upgrade` the nginx and Redis
`*_PREVIOUS` too).

**The PostgreSQL container goes:** the stack no longer has the unused `db` service. The first
`--upgrade` past 0.3.76 replaces a compose file that still has it (as a release shipped it) and
removes the container; the `db-data` volume is kept, and the upgrade prints how to delete it by
hand. `--rollback` brings the db back. See `deploy/README.md`, "Upgrading from a release with the
PostgreSQL container".

A cluster behind a Windows jump host now appears in ElasticPro's Zabbix listing. ElasticPro
reaches it through its own jump host with the same address and port (`jump_hosts` in the config);
until one is configured, the listing says which to add.

**Settings in one file:** everything a host needs to be told that is not a secret or a cluster
(the port, who may open the UI and under which name, rate-limit exemptions, the Zabbix link,
logging, performance, the UI defaults) lives in `deploy/config.txt`. Edit it, then
`deploy/deploy.sh --apply-config` (nginx reloads, the core restarts, nobody is signed out).
`deploy/README.md`, "Settings: config.txt", has the rules and the key table.

**Rolling this out against 100-300 clusters:** a new install fetches only when a page asks (the
"Client basis" request policy); for the core to poll in the background rather than only while a page
is open, pick Automatic or Background in Config → Requests. nginx got a keepalive pool to the core, gzip and two
request limits sized for that traffic — see `deploy/README.md` ("Scaling to a large
fleet") for the `ELASTICPRO_POLL_*` / `ELASTICPRO_CACHE_MB` knobs and the optional Redis cache layer.
Nothing here needs it: the core works, and stays warm across a restart, with only the disk
cache under `$ELASTICPRO_DATA_DIR/cache`.

## 3. Zabbix server prerequisites

Only for the features you use.

### 3a. SSH key — clients behind a Windows jump host

The Zabbix server signs in to jump hosts with its own key pair.

Docker stack (`deploy/zabbix/stack`): the compose file mounts an `ssh-keys` volume read-only at
`/var/lib/zabbix/ssh_keys`. Create the key once, owned by the zabbix user (uid 1997):

```bash
docker compose up -d server          # creates the volume
docker run --rm -v zabbix_ssh-keys:/k alpine:3.22 sh -c '
  apk add --no-cache openssh-keygen >/dev/null
  [ -f /k/id_ed25519 ] || ssh-keygen -q -t ed25519 -N "" -C zabbix-server -f /k/id_ed25519
  chown -R 1997:1995 /k && chmod 700 /k && chmod 600 /k/id_ed25519 && chmod 644 /k/id_ed25519.pub
  cat /k/id_ed25519.pub'             # the public key, for step 7
```

Package install:

```bash
sudo -u zabbix mkdir -p /var/lib/zabbix/ssh_keys
sudo -u zabbix ssh-keygen -t ed25519 -N "" -f /var/lib/zabbix/ssh_keys/id_ed25519
# zabbix_server.conf:  SSHKeyLocation=/var/lib/zabbix/ssh_keys
systemctl restart zabbix-server
```

### 3b. Weekly PDF reports

**If the Zabbix web service (`zabbix_web_service`, port 10053) already runs, use it — do not
install another.** Make sure `zabbix_server.conf` has `WebServiceURL=http://<its host>:10053/report`
and `StartReportWriters=1` or more, and that the web service's `AllowedIP` includes the Zabbix
server. Otherwise:

Docker stack: the compose file has a `web-service` container and sets `ZBX_STARTREPORTWRITERS=1`
and `ZBX_WEBSERVICEURL` on the server.

```bash
docker compose up -d web-service server
```

Package install: install `zabbix-web-service`, then in `zabbix_server.conf`:

```
StartReportWriters=1
WebServiceURL=http://localhost:10053/report
```

and restart zabbix-server.

Either way, set **Administration → General → Other → Frontend URL** to an address the web service
can open — production's real Zabbix URL.

### 3c. Email

**Alerts → Media types**: configure and enable a real **Email** media type. DL alerts and weekly
reports use the first active one; without it, saving a client with those options says so.

## 4. Zabbix modules — `deploy/zabbix/install-modules.sh`

*Versions.* The modules carry their own version, shared by all of them and separate from
ElasticPro's, and a release ships the modules commit pinned in `deploy/zabbix/MODULES_REF` together
with the version it carries (`# modules X.Y.Z`); see "Modules versioning" in
`deploy/zabbix/README.md`. The release archive's installer, `zabbix-modules-install.sh`, prints
which modules version and build it installs; **ElasticPro → Settings** in Zabbix shows what is
installed. This section's `install-modules.sh` copies all eight from the modules project
(`--modules-src`, a checkout at the commit in `MODULES_REF`; this repository keeps no copy of any)
and writes the same `BUILD` file into each.

One command, on the Zabbix frontend host, from a checkout of this repo:

```bash
git clone https://github.com/karthick-dkk/integration-zabbix-elasticpro ../modules-src
git -C ../modules-src checkout "$(grep -v '^#' deploy/zabbix/MODULES_REF | head -1)"

# Zabbix from packages:
ZABBIX_URL=https://zabbix.example.com ZABBIX_TOKEN=<super admin API token> \
  sudo deploy/zabbix/install-modules.sh --modules-src ../modules-src

# The Docker stack in deploy/zabbix/stack:
ZABBIX_URL=https://zabbix.example.com ZABBIX_TOKEN=<token> deploy/zabbix/install-modules.sh --docker --modules-src ../modules-src
```

It:

1. copies the eight modules — `elasticpro`, `ep_clients`, `ep_capacity`, `ep_resources`,
   `ep_volume`, `ep_tophosts`, `ep_overview`, `ep_play` — into Zabbix's modules folder (`/usr/share/zabbix/modules`), without tests and
   tool scripts. What was there first goes to `/var/backups/elasticpro-zabbix/<date>/`. Each
   module's folder is refilled, never replaced, so Docker's bind mounts keep working, and a
   `config.php` in it is kept;
2. makes the page's writable data folder, `/var/lib/elasticpro-zabbix`, owned by the user PHP
   runs as (found from php-fpm, else nginx / www-data / apache; `--web-user` to say it).
   Not with `--docker`: the stack's `ep-data` volume is that folder;
3. with `ZABBIX_URL` and `ZABBIX_TOKEN` (or `ZABBIX_USER` + `ZABBIX_PASSWORD`): registers and
   enables the modules and creates the host groups and report dashboards
   (`master/import.py` in the modules project). Without them: **Administration → General → Modules
   → Scan directory**, then enable the eight.

Options: `--modules-src` (required), `--modules-dir`, `--data-dir` (then set `EP_DATA_DIR` for PHP), `--web-user`,
`--backup-dir`, `--insecure` (self-signed `ZABBIX_URL`), `--dry-run`.

Then reload PHP so its opcode cache drops the old code: `systemctl reload php-fpm` (or
`php8.x-fpm`). It changes no Zabbix configuration file.

**Rollback:** copy the folders from `/var/backups/elasticpro-zabbix/<date>/` back into the modules
folder.

## 5. Templates

1. **Log archive template** (`ElasticPro log archive S3`). It is kept outside this repo, in
   the `elasticpro-zabbix/ulm` folder. Import the current version:
   ```bash
   cd elasticpro-zabbix/ulm
   ZABBIX_URL=https://zabbix.example.com ZABBIX_TOKEN=<token> python3 import.py
   ```
2. In Zabbix: **ElasticPro → Cluster Management → Write master template**. This writes the
   client master, *Elasticsearch via SSH jump host*, *log archive ES via SSH jump host* and
   *cluster devices* templates. The banner asking for it disappears.
3. Optional, **ElasticPro's own request gate** (`ElasticPro request gate by Zabbix trapper`, in
   the Zabbix modules repository at `zabbix/templates/template-elasticpro-request-gate.yaml`).
   Import it, create a host for it (for example `ElasticPro`, in a host group of its own), and
   re-pair once (Config → Zabbix → Pair with Zabbix). With Zabbix modules 2.1.2 the pairing
   role *ElasticPro sync* allows `history.push`, and re-pairing updates an existing role. Then
   set `ZABBIX_METRICS_HOST=ElasticPro` in `config.txt` and run `deploy/deploy.sh --apply-config`.
   Be aware that the role is of the Super admin type, so the paired token can then write a value
   into any trapper item in Zabbix, though it still cannot change configuration. To avoid that,
   remove `history.push` from the role and give the core a push-only token in
   `ELASTICPRO_ZABBIX_METRICS_TOKEN_FILE`. Both are in `deploy/README.md`, "The request figures in
   Zabbix". Nothing is pushed while `ZABBIX_METRICS_HOST` is empty.

## 6. Secrets and macros

### Elasticsearch API key — per client behind a jump host

A read-only key, created on the cluster:

```json
POST /_security/api_key
{
  "name": "zabbix-monitor",
  "role_descriptors": {
    "monitor": {
      "cluster": ["monitor", "read_ilm", "read_slm"],
      "indices": [
        { "names": ["*"],          "privileges": ["monitor", "view_index_metadata"] },
        { "names": ["logstash-*"], "privileges": ["read"] }
      ]
    }
  }
}
```

Store the answer's `encoded` value in Vault; the client form takes the `path:key`:

```bash
vault kv put secret/elasticpro/<client> apikey=<encoded>
# form: ES API key = secret/elasticpro/<client>:apikey
```

(`logstash-*` stands for the log indices: `{$EP.DEVICE.INDEX}` / `{$ULM.ES.INDEX}`.)

### Log archive check through a jump host

Only for clients behind a jump host that have an archive bucket. The check reads Elasticsearch's
answers from the Zabbix API, so:

1. Create a Zabbix user with **read** on the clients' ULM hosts (e.g. the *Log archive* host
   group), and an API token for it.
2. **Administration → Macros**, two **global** macros (not template macros — a template default
   would hide them):
   - `{$ULM.ZABBIX.API.URL}` — the API as the Zabbix server reaches it,
     e.g. `https://zabbix.example.com/api_jsonrpc.php`;
   - `{$ULM.ZABBIX.API.TOKEN}` — the token, type **Secret text**.
3. The branch field (`{$ULM.ES.BRANCH.FIELD}`, default `branch.keyword`) must be set.

## 7. Each Windows jump host

PowerShell, as administrator:

```powershell
Add-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0
Start-Service sshd
Set-Service sshd -StartupType Automatic
curl.exe --version            # Windows 10 1803+ / Server 2019+
```

1. Create the user Zabbix signs in as, e.g. `elasticpro`.
2. Put the Zabbix server's public key (step 3a) in `C:\Users\elasticpro\.ssh\authorized_keys` — for
   an administrator account, in `C:\ProgramData\ssh\administrators_authorized_keys` instead.
3. Allow TCP 22 from the Zabbix server only.
4. If the cluster's certificate comes from a private CA, copy the CA file there (e.g.
   `C:\certs\es-ca.pem`) and choose *Check it against a CA file on the jump host* on the client
   form. *Do not check* is for self-signed clusters only: the API key then goes to whatever
   answers at the ES URL.

On the client form: **Monitored by** = *Windows jump host (SSH), no proxy*; jump host, port, SSH
user, key file (`id_ed25519`), ES API key (Vault `path:key`), ES certificate. The ES URL is the
address **as the jump host sees it**.

## 8. Verify

1. **Cluster Management** opens; existing clients show their Setup checks.
2. On a client page, **Test connection**: every line ✓, or it names what fails.
3. Add or edit one jump-host client. Within a few minutes Setup shows *SSH to the jump host* ✓
   and *Elasticsearch answers* ✓; the ES figures and the Client capacity row fill in.
4. A client with **Alerts** ticked: a warning reaches its cluster DL (**Reports → Action log**
   shows it sent).
5. A client with **Weekly report** ticked: **Reports → Scheduled reports → ElasticPro: <client>
   weekly → Test** — the PDF arrives.
6. Signed in as a Zabbix **Admin** (not Super admin): the page is read-only, with only the clients
   whose hosts that user may read.
7. No PHP warnings in the frontend log (`docker logs zabbix-web-1 | grep -i "php "`, or php-fpm's
   log).
8. If you set `ZABBIX_METRICS_HOST`: the Request Centre's *Zabbix* line says when the last push
   landed, and the host's **Latest data** shows the *Request gate* items. If the line says it is
   failing, hover it (or read `zabbix push failed` in the core log): Zabbix's reason is given as is.

## 9. Host baseline (CIS L2)

ElasticPro's own containers are hardened by the compose file (0.3.113): every service drops all
capabilities, runs with `no-new-privileges`, a read-only root and a process limit, and none runs
as root except the one-shot `*-init` services, which only `chown` a volume (capability `CHOWN`
alone) and exit. nginx runs as uid 101 on 8443 inside; Redis as 999 with its password only as a
hash in an ACL file; the scrapers as `node`. The host is yours. `deploy/deploy.sh --preflight`
checks the points below and only reports (exit 0, nothing changed).

**Docker daemon** — `/etc/docker/daemon.json`:

```json
{
  "icc": false,
  "live-restore": true,
  "userland-proxy": false,
  "no-new-privileges": true,
  "log-driver": "journald",
  "userns-remap": "default"
}
```

`userns-remap` changes which host uids own volume files: turn it on before the first install, or
expect to `chown` the volumes once (the uids inside stay 999, 101, 4998, 1000). Restart Docker after
editing (`systemctl restart docker`; with `live-restore` the containers keep running).

**Firewall** — only the HTTPS port (`LISTEN_PORT`, default 443) from the networks your users are on,
and SSH from your admin network. Docker writes its own iptables rules for published ports, which
bypass `ufw`: bind the edge to one address with `LISTEN_ADDR` in `config.txt`, and restrict sources
with `ALLOWED_UI_IPS` (nginx answers 403) and in the `DOCKER-USER` chain.

**auditd** — watch Docker's files (CIS Docker 1.1.3–1.1.18):

```
-w /usr/bin/dockerd -k docker
-w /var/lib/docker -k docker
-w /etc/docker -k docker
-w /usr/lib/systemd/system/docker.service -k docker
-w /usr/lib/systemd/system/docker.socket -k docker
-w /etc/default/docker -k docker
-w /etc/docker/daemon.json -k docker
-w /usr/bin/containerd -k docker
-w /opt/elasticpro/deploy/secrets -k elasticpro-secrets
```

**Disk encryption** — the data volume (`/var/lib/docker/volumes`) and `deploy/` hold sealed cluster
passwords, the session store and keys: put them on an encrypted volume (LUKS, or the cloud provider's
encrypted disks). The data snapshots in `deploy/backups/` (0600) and any copy of them are as
sensitive as the volume (since 0.3.113 without the cluster-secrets key; older ones with it).

**Log shipping** — set `LOGSHIP_TARGET` in `config.txt` (`deploy/logship/README.md`): the activity
log goes to your SIEM as it is written. Keeping it **12 months off this host** is an operator
requirement — the collector's retention. Container logs go through the daemon's log driver above.

**Certificates and keys** — `tls/fullchain.pem` and `tls/privkey.pem`; the key `0440` (or `0640`)
with this install's group (`ELASTICPRO_GID` in `.env`, which nginx is given), never readable by
others — `deploy.sh` sets that on every run, without sudo. Replace the trial certificate
(`CN=elasticpro.trial`, self-signed, 365 days) with one from your CA before production; `--preflight`
warns about the trial certificate and about one that expires within 30 days. OCSP stapling is
configured and works with a CA-issued certificate (it does nothing with a self-signed one).
The cluster-secrets key is `secrets/cluster-secret/key`, out of the data volume since 0.3.113: 0660
with this install's group (0640 owned by uid 999 when installed as root), because the core rewrites
it in place on a key rotation. Its folder belongs to you (root, as root), 0750: the core reads it
but can create, replace or link nothing there, and `deploy.sh` refuses a link or a folder where the
key should be. Back the key up with `deploy/secrets/`, separately from the volume snapshots. After
an upgrade `deploy.sh` removes the old copy from the data volume once the core is seen using the
file; if it says it kept it, fix what it names and run `deploy/deploy.sh --remove-old-key`. Data
snapshots made from 0.3.113 on leave the key out (restoring one needs `secrets/cluster-secret/key`);
older ones still hold it, and `deploy.sh` names them once the volume copy is gone. The core also reads `tls/fullchain.pem` (never the
key) to alert before the certificate expires: after renewing it, run `deploy.sh` so the core is
recreated and sees the new file.

**Backups off this host** — `BACKUP_EXPORT_DIR` in `config.txt` copies every kept backup (`.epbak`,
credentials sealed under the server key) to a directory on other storage. It is a path **inside the
core**: mount your share there in `docker-compose.override.yml` (never edit the shipped compose file),
writable by uid 999 or by `ELASTICPRO_GID`:

```yaml
services:
  core:
    volumes:
      - /mnt/backup-share/elasticpro:/backup-export   # an NFS or SMB mount on the host
```

with `BACKUP_EXPORT_DIR=/backup-export`, then `deploy.sh --apply-config`. Nothing is mounted for it by
default (the core's root is read-only, so a path with no mount cannot be written); `deploy.sh` warns
when `BACKUP_EXPORT_DIR` names a path no compose file mounts. Keep the key (`deploy/secrets/`) apart
from that share: the copies are only as safe as the key is far from them.

**Files** — `deploy.sh` runs with `umask 027`; `.env` and `config.txt` are 0640, `secrets/`, `tls/`
and `ssh/` 0750, and `config/` gives others nothing. `.env` holds no secrets (image names, ports, the
group). Backups of `.env`, the compose file and `nginx.conf` are pruned to the last 5.

**Availability (single node)** — ElasticPro is one host. Recovery point: the last data snapshot
(`deploy/backups/pre-upgrade-*.tgz`, taken before each upgrade) or your own backup of the
`core-data` volume and `deploy/` — take one daily, off the host, to have an RPO of 24 h. Recovery
time: a fresh host with Docker, `tools/install.sh` with the same version, `deploy/` and the volume
restored (`deploy/deploy.sh --restore-data <snapshot>`) — under an hour. The monitored clusters do
not depend on ElasticPro being up; Zabbix keeps alerting while it is down.

**Exceptions** (accepted, with the reason):

| Control | What ElasticPro does instead |
|---|---|
| X-Frame-Options | Not sent: the pages are framed by the Zabbix frontend. The core sends `Content-Security-Policy: frame-ancestors` naming the paired frontend (`FRAME_ANCESTORS`), the modern control. |
| HTTP → HTTPS redirect | There is no port 80 listener at all: nothing to redirect, nothing served in clear. HSTS (6 months) keeps browsers on HTTPS. |
| TLS inside the stack | nginx → core and core → Redis are plain on the internal Docker network, which has no published port and no other members. TLS ends at nginx. |
| `restart: unless-stopped` | Kept instead of `on-failure:5` (CIS Docker 5.15): a monitoring service must come back after a host reboot; a crash loop is visible in health checks and alerts. |
| File ownership | The install folder belongs to the operator and this install's group (0640/0750), not root:root: the containers read it through that group. No secrets in `.env`. |

## 10. Single sign-on (OIDC, with your identity provider's MFA)

Off by default. With it, nginx asks oauth2-proxy (the `oidc` compose profile) who each person is
before any page or API call reaches the core; your identity provider does the sign-in, with its own
multi-factor rules. The one exception is an ElasticPro API token (`Authorization: Bearer
elasticpro_…`, exactly that format) on `/bridge`: nginx sends it to the core without the browser's
cookies and passes no cookie back, so the core checks the token and nothing else, and no session
can be made that way. Any other Bearer header is refused at the edge. Pages and the event stream
always need the identity provider.

1. Register an application at the identity provider: redirect URI
   `https://<your ElasticPro name>/oauth2/callback`, scopes `openid email profile`, a groups claim if
   you map groups to roles.
2. `printf '%s' '<client secret>' > deploy/secrets/oidc/client_secret` (no newline).
3. In `config.txt`: `OIDC_ISSUER_URL`, `OIDC_CLIENT_ID`, `OIDC_REDIRECT_URL` (and
   `OIDC_EMAIL_DOMAINS`, `OIDC_GROUPS_CLAIM` if needed), `PROXY_AUTH_HEADER=true`,
   `PROXY_AUTH_GROUPS_HEADER=X-Auth-Groups`, and `PROXY_AUTH_ROLE_MAP` for your groups
   (docs/OIDC.md). Leave `TRUSTED_PROXIES` **empty**.
4. On the Accounts page, tick **Break-glass** on one local administrator (long password, kept in
   your vault), then set `LOCAL_LOGIN=break-glass-only` — `deploy.sh` reminds you of this whenever
   it is set.
5. `deploy/deploy.sh --apply-config` — it checks all of the above first (and refuses
   `PROXY_AUTH_HEADER=true` without `OIDC_ISSUER_URL`: nginx would send `X-Auth-User` empty and
   nobody could sign in), makes the cookie key (`secrets/oidc/cookie_secret`, 0440), writes
   `nginx/auth/oidc-*.inc`, starts oauth2-proxy and reloads nginx.

nginx hands the core the person's e-mail in `X-Auth-User` and their groups in `X-Auth-Groups`, and
always overwrites both, so a client cannot send its own. The core believes them only from nginx
itself, which it finds by its compose service name — not from an address range. Do **not** put the
internal network in `TRUSTED_PROXIES`: every container on it could then send a name of its choosing
and be believed. Inside a Zabbix frame the session cookie needs `OIDC_COOKIE_SAMESITE=none` in
`.env` (the default `lax` is not sent in a cross-site frame).

**Break-glass** (the identity provider is down): set `PROXY_AUTH_HEADER=false` and run
`--apply-config`, leaving the `OIDC_*` settings in place. nginx stops asking the identity provider,
oauth2-proxy is stopped, the core stops believing `X-Auth-User`, and the flagged local administrator
signs in with the password form. `PROXY_AUTH_HEADER=true` and `--apply-config` turn single sign-on
back on. To turn single sign-on off for good: empty `OIDC_ISSUER_URL` **and** set
`PROXY_AUTH_HEADER=false` (`deploy.sh` refuses `true` without single sign-on), then
`--apply-config`.

## Rollback

| What | How |
|---|---|
| Modules | copy the folders from `/var/backups/elasticpro-zabbix/<date>/` back, or disable them in **Administration → General → Modules** |
| Templates | re-import the previous versions, or restore the Zabbix DB backup |
| Data folder | restore it from the backup |
| ElasticPro core | `deploy/deploy.sh --rollback` |

Existing clients need nothing undone: the new macros and Zabbix objects (DL user group, user,
action, report dashboard, scheduled report) appear only for clients where the new options were
chosen, and the page removes them when those options are unticked.

## More detail

- modules project, `zabbix/clients-module/README.md` — the page, statuses, jump host, alerts and reports
- `deploy/zabbix/README.md` — the Zabbix stack and the ElasticPro side
- modules project, `zabbix/README.md` — every module and how they are installed
