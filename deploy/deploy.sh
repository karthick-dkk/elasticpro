#!/usr/bin/env bash
# Deploy (or update) hosted ElasticPro in one step, with automatic rollback.
#
#   deploy/deploy.sh                          # build this checkout and run it
#   deploy/deploy.sh --pull                   # git pull first
#   deploy/deploy.sh --image repo/core:0.1.0  # run an image built elsewhere (no build here)
#   deploy/deploy.sh --upgrade                # the latest release's published images
#   deploy/deploy.sh --upgrade=0.3.16         # one release's published images (v0.3.16 works too)
#   deploy/deploy.sh --rollback               # back to the images that ran before the last deploy
#   deploy/deploy.sh --apply-config           # put deploy/config.txt in force, restart the core
#   deploy/deploy.sh --preflight              # check this host against the CIS baseline (changes nothing)
#   deploy/deploy.sh --restore-data FILE      # put a pre-upgrade data snapshot back (backups/)
#   deploy/deploy.sh --remove-old-key         # remove the old cluster-secrets key copy from the data volume
#
# Verified (0.3.113). Everything --upgrade fetches and runs or puts in place — the target
# release's deploy.sh, docker-compose.yml and nginx.conf — comes from that release's ASSETS
# (https://github.com/karthick-dkk/elasticpro/releases/download/v<version>/, or the mirror
# ELASTICPRO_RELEASE_ASSETS_URL names) and must match the release's SHA256SUMS.txt; a mismatch
# stops the upgrade with nothing changed. The checksum list itself is checked against the
# release's signature when there is one and a verifier is installed: cosign (keyless, this
# repository's release workflow) for SHA256SUMS.txt.bundle or .sig + .pem, minisign with
# deploy/release-signing.pub for SHA256SUMS.txt.minisig. Without a verifier it says
# "checksum only". ELASTICPRO_RELEASE_URL (raw files) is used to compare the files here with
# the ones older releases shipped; fetching the TARGET's files from it instead needs
# --allow-unverified, and so does a release that publishes no SHA256SUMS.txt.
#
# Hardened (0.3.113). Every run: umask 027; .env and config.txt 0640, secrets/ tls/ ssh/ 0750,
# config/ without access for others; the TLS key 0440/0640 and readable by this install's
# group (ELASTICPRO_GID) — nginx runs as uid 101 with that group, not as root; old .env and
# compose backups pruned to the last 5. None of it needs sudo or a chown to another user.
# An --upgrade also: snapshots the data volume first (backups/pre-upgrade-<time>.tgz, 0600;
# --rollback names it, --restore-data puts it back); checks the new edge starts with this
# install's files as uid 101 BEFORE switching (nothing changes if it cannot); waits for nginx's
# health as well as the core's, and goes back when either fails; moves the cluster-secrets key
# out of the data volume into secrets/cluster-secret/key (the same key: nothing to re-enter), and
# once the new stack is healthy and the core is seen using that file, removes the old copy from the
# volume (any doubt: kept, and --remove-old-key does it later with the same checks); the snapshot
# leaves the key out once secrets/cluster-secret/key holds the same one. --rollback to a core from
# before 0.3.113 puts the key back into the volume first (and so does --restore-data).
#
# deploy/config.txt is the one settings file (config.txt.example lists every key and the
# rules: KEY=VALUE, empty = not managed, a value = managed and wins). --apply-config checks
# it, reports every problem and changes nothing if there is one; otherwise it renders
# LISTEN_PORT and CORE_MEM_LIMIT into .env and ALLOWED_UI_IPS, ALLOWED_DOMAINS and
# RATE_EXEMPT_IPS into nginx/allow-ui, allow-host and rate-exempt (config-txt.conf in each;
# the operator's own files there are left alone). nginx is checked and reloaded (recreated
# when the port changes), then the core is recreated, because it reads config.txt at start.
# Nobody is signed out. A normal deploy and --upgrade do the same render at the start, and
# restart the core anyway; config.txt is created from the example first when it is missing.
#
# --upgrade moves all three released images together, core, nginx and Redis, to one version,
# through .env (ELASTICPRO_IMAGE, ELASTICPRO_NGINX_IMAGE, ELASTICPRO_REDIS_IMAGE), so
# docker-compose.yml is never edited. Every image is pulled
# before anything changes; a version that is not published fails with nothing touched. The
# images come from Docker Hub's karthickdk02/ unless ELASTICPRO_REGISTRY names another
# namespace. Going to an older version is refused without --force (--rollback is the usual
# way back). An image already on this machine under that name is used as it is (release tags
# are never moved).
#
# With a Zabbix scraper in the stack (zabbix/compose.plan.yml, zabbix/compose.scraper.yml), --upgrade
# also brings its code — ui/ and tools/, out of the core image — to the release (0.3.93).
#
# The script itself (0.3.79): --upgrade first fetches the target release's own deploy.sh (from
# ELASTICPRO_RELEASE_URL, like the compose file below), checks it parses, puts it in place — this
# one kept as deploy.sh.previous — and runs it with the same options, so a release's changes to
# the upgrade itself apply on the way to it. Not on --dry-run (it says it would), not to an older
# version, and when it cannot be fetched this script goes on and says so.
# ELASTICPRO_NO_SELF_UPDATE=1 keeps this script.
#
# The compose file (0.3.54): a docker-compose.yml with no `worker` service runs everything in
# the core (role all, docs/WORKER.md). --upgrade then puts the release's docker-compose.yml in
# place, fetched from ELASTICPRO_RELEASE_URL (default: the GitHub repository's raw files,
# <url>/v<version>/deploy/docker-compose.yml; a mirror or file:///dir works too), keeping the
# old one as docker-compose.yml.bak-<time> and naming it in .compose-previous, so --rollback
# puts it back together with the images. .env and docker-compose.override.yml are never
# touched. Only a file exactly as a release shipped it is replaced (the release running now,
# or the one before it): an edited one stops the upgrade with nothing changed and says what to
# do — --replace-compose replaces it anyway, the backup kept. --dry-run shows the difference.
#
# PostgreSQL (the `db` service) left the stack: ElasticPro never connected to it. A compose file
# that still has it is replaced the same way (as a release shipped it, or with --replace-compose),
# and the stack comes up with --remove-orphans, so the db container stops and goes. Its data
# volume (db-data) is never deleted — the upgrade says how to delete it by hand — and
# --rollback brings the old file, and with it the db, back. An edited file with a db is left as
# it is (the upgrade goes on; a note says the service can be removed).
#
# nginx.conf (0.3.113) goes with the compose file: the release's replaces one exactly as a release
# shipped it (backup nginx/nginx.conf.bak-<time>, named in .nginx-previous for --rollback); an
# edited one that predates the unprivileged edge (no `listen 8443`) stops the upgrade, nothing
# changed — --replace-compose replaces both, keeping the backups.
#
# In order:
#   1. checks: .env and the stack's secrets exist, Docker Compose v2 is there;
#   2. names the new image elasticpro-core:<version>-<commit> (or takes --image), keeping
#      the one running now for rollback, and backs up .env;
#   3. builds it (a Rust build: long on a small server — see --image);
#   4. points ELASTICPRO_IMAGE in .env at it and restarts only the core (and the report
#      worker, the same image, when the compose file has one — docs/WORKER.md);
#   5. waits for the core's health check. Not healthy in time: ELASTICPRO_IMAGE goes back to the
#      previous image, the core is restarted on it, and the script fails.
#
# A fresh install (0.3.82): before anything starts, a random password for the first account is put
# in secrets/admin/initial_admin_password (initial-admin.sh), and shown once at the end. An install
# that has run before is never given one.
#
# The rest of the stack (nginx, Redis) is left running as it is; `--all` restarts it too.
# One exception: when deploy/nginx/nginx.conf differs from the config the running nginx has,
# nginx is recreated — a bind-mounted file is not picked up by a restart or a reload.
# Options: --pull, --image TAG, --upgrade[=VERSION], --force, --replace-compose, --rollback,
#          --all, --apply-config, --preflight, --restore-data FILE, --remove-old-key, --allow-unverified,
#          --timeout SECONDS (default 180), --dry-run
set -euo pipefail
# Nothing this script makes is readable by others (CIS: files under the install folder).
umask 027
cd "$(dirname "$0")"

ORIG_ARGS=("$@")    # as given: the target release's deploy.sh is run with them (self_update)
PULL=0; IMAGE=; ROLLBACK=0; ALL=0; TIMEOUT=180; DRY=0; UPGRADE=; FORCE=0; APPLY=0; REPLACE_COMPOSE=0
ALLOW_UNVERIFIED=0; PREFLIGHT=0; RESTORE_DATA=; REMOVE_OLD_KEY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --pull) PULL=1; shift ;;
    --image) IMAGE=$2; shift 2 ;;
    --upgrade=*) UPGRADE=${1#*=}; [ -n "$UPGRADE" ] || UPGRADE=latest; shift ;;
    # `--upgrade 0.3.16` as well as `--upgrade=0.3.16`, but only when what follows is a version.
    --upgrade) if [ $# -gt 1 ] && printf '%s' "$2" | grep -Eq '^v?[0-9]+\.[0-9]+\.[0-9]+$'; then UPGRADE=$2; shift 2; else UPGRADE=latest; shift; fi ;;
    --force) FORCE=1; shift ;;
    --replace-compose) REPLACE_COMPOSE=1; shift ;;
    --rollback) ROLLBACK=1; shift ;;
    --all) ALL=1; shift ;;
    --apply-config) APPLY=1; shift ;;
    --timeout) TIMEOUT=$2; shift 2 ;;
    --dry-run) DRY=1; shift ;;
    --allow-unverified) ALLOW_UNVERIFIED=1; shift ;;
    --preflight) PREFLIGHT=1; shift ;;
    --remove-old-key) REMOVE_OLD_KEY=1; shift ;;
    --restore-data) [ $# -gt 1 ] || { echo "--restore-data needs a file (backups/pre-upgrade-<time>.tgz)" >&2; exit 2; }; RESTORE_DATA=$2; shift 2 ;;
    -h|--help) sed -n '2,/^set -euo/p' "$(basename "$0")" | sed '$d' | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $1 (see --help)" >&2; exit 2 ;;
  esac
done

[ -z "$UPGRADE" ] || [ -z "$IMAGE" ] || { echo "--upgrade and --image both pick the core image — use one" >&2; exit 2; }
[ -z "$UPGRADE" ] || [ "$ROLLBACK" = 0 ] || { echo "--upgrade and --rollback go opposite ways — use one" >&2; exit 2; }
[ "$REPLACE_COMPOSE" = 0 ] || [ -n "$UPGRADE" ] || { echo "--replace-compose goes with --upgrade" >&2; exit 2; }
if [ "$PREFLIGHT" = 1 ] && { [ -n "$UPGRADE$IMAGE$RESTORE_DATA" ] || [ "$ROLLBACK$PULL$ALL$APPLY" != 0000 ]; }; then
  echo "--preflight only checks — run it on its own" >&2; exit 2
fi
if [ "$REMOVE_OLD_KEY" = 1 ] && { [ -n "$UPGRADE$IMAGE$RESTORE_DATA" ] || [ "$ROLLBACK$PULL$ALL$APPLY$PREFLIGHT" != 00000 ]; }; then
  echo "--remove-old-key only removes the old copy of the cluster-secrets key — run it on its own" >&2; exit 2
fi
if [ -n "$RESTORE_DATA" ] && { [ -n "$UPGRADE$IMAGE" ] || [ "$ROLLBACK$PULL$ALL$APPLY" != 0000 ]; }; then
  echo "--restore-data puts a snapshot back on its own — run it without the other options" >&2; exit 2
fi
if [ "$APPLY" = 1 ] && { [ -n "$UPGRADE$IMAGE" ] || [ "$ROLLBACK$PULL$ALL" != 000 ]; }; then
  echo "--apply-config applies config.txt on its own — run it without the other options (a deploy applies it too)" >&2; exit 2
fi

say() { printf '%s\n' "$*"; }
fail() { say "✗ $*" >&2; exit 1; }
run() { if [ "$DRY" = 1 ]; then say "  would: $*"; else "$@"; fi; }
env_get() { sed -n "s/^$1=//p" .env | tail -1; }
env_set() {   # KEY VALUE — replace the line, or add it
  if [ "$DRY" = 1 ]; then say "  would: set $1=$2 in .env"; return; fi
  if grep -q "^$1=" .env; then sed -i.tmp "s|^$1=.*|$1=$2|" .env && rm -f .env.tmp; else printf '%s=%s\n' "$1" "$2" >> .env; fi
}
env_del() {   # KEY — remove the line if it is there
  if [ "$DRY" = 1 ]; then grep -q "^$1=" .env && say "  would: remove $1 from .env"; return 0; fi
  sed -i.tmp "/^$1=/d" .env && rm -f .env.tmp
}

# The three images a release publishes: the .env key compose reads, and the image's name.
RELEASED="ELASTICPRO_IMAGE:core ELASTICPRO_NGINX_IMAGE:nginx ELASTICPRO_REDIS_IMAGE:redis"
SUPPORT_KEYS="ELASTICPRO_NGINX_IMAGE ELASTICPRO_REDIS_IMAGE"
# Images no release publishes any more (elasticpro-postgres: the stack has no db service now).
# Never pulled or moved; an upgrade that takes the db out of the compose file moves the key from
# .env to <key>_PREVIOUS, so --rollback, which brings the old file back, runs the same image.
RETIRED_KEYS="ELASTICPRO_DB_IMAGE"
# config.txt keys earlier releases had (the core's settings.rs RETIRED_KEYS): blank they are
# passed over, set they are said to do nothing.
RETIRED_CONFIG_KEYS="UI_PLAY_NODE_BLINK UI_PLAY_SPOTLIGHT_WHEN UI_PLAY_SPOTLIGHT_LEAVE_MIN UI_PLAY_SPOTLIGHT_SECONDS"
# The image a key stands for now: .env when it says, else the default in docker-compose.yml.
image_of() {
  local v; v=$(env_get "$1")
  [ -n "$v" ] || v=$(sed -n "s/.*\${$1:-\([^}]*\)}.*/\1/p" docker-compose.yml | head -1)
  printf '%s' "$v"
}
# "0.3.16" from karthickdk02/elasticpro-core:0.3.16 or elasticpro-core:0.3.16-ab12cd3; empty otherwise.
version_of() { printf '%s' "${1##*:}" | sed -n 's/^\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\).*/\1/p'; }
# True when $1 is an older version than $2.
older() { [ "$1" != "$2" ] && [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | head -1)" = "$1" ]; }
# Redis runs only with the cache profile; its image is pulled only then.
redis_used() {
  case ",$(env_get COMPOSE_PROFILES),${COMPOSE_PROFILES:-}," in *,cache,*) return 0 ;; esac
  docker compose ps --status running --format '{{.Service}}' 2>/dev/null | grep -qx redis
}

core_health() {
  local id; id=$(docker compose ps -q core 2>/dev/null)
  [ -n "$id" ] || { echo missing; return; }
  docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{else}}{{.State.Status}}{{end}}' "$id"
}
wait_healthy() {
  local t=0 h
  while [ "$t" -lt "$TIMEOUT" ]; do
    h=$(core_health)
    case "$h" in healthy) worker_check; return 0 ;; unhealthy|exited|dead|missing) [ "$t" -ge 20 ] && return 1 ;; esac
    sleep 5; t=$((t + 5))
  done
  return 1
}

# The services that run the ElasticPro image: the core, and the report worker when this
# compose file has one (docs/WORKER.md). Both always move together — a worker on another
# version than the core refuses its work (worker_version). A compose file from before 0.3.54
# has no worker: its core runs everything (role all), exactly as before.
app_services() {
  if docker compose config --services 2>/dev/null | grep -qx worker; then echo "core worker"; else echo core; fi
}
# The worker's health, said after the core's. Not a reason to roll back: monitoring does not
# depend on it (reports and collection wait for it, and say so in Exports).
worker_check() {
  case " $(app_services) " in *" worker "*) ;; *) return 0 ;; esac
  [ "${DRY:-0}" = 1 ] && return 0
  local t=0 id h
  while [ "$t" -lt 90 ]; do
    id=$(docker compose ps -q worker 2>/dev/null)
    h=$([ -n "$id" ] && docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{else}}{{.State.Status}}{{end}}' "$id" 2>/dev/null || echo missing)
    [ "$h" = healthy ] && { say "✓ report worker healthy"; return 0; }
    sleep 5; t=$((t + 5))
  done
  say "! report worker not healthy ($h) — monitoring is unaffected; reports and collection wait for it: docker compose logs worker"
  return 0
}

# --- the compose file: core + worker (0.3.54) -----------------------------------------------
# A compose file from before 0.3.54 has no worker service, and its core runs everything (role
# all). --upgrade brings in the release's file — only one exactly as a release shipped it, so
# nobody's edits are lost — keeping the old one for --rollback. .env and override files stay.
COMPOSE=docker-compose.yml
COMPOSE_MARK=.compose-previous     # the backup --rollback puts back (one line: its file name)
RELEASE_URL=${ELASTICPRO_RELEASE_URL:-https://raw.githubusercontent.com/karthick-dkk/elasticpro}
COMPOSE_NEW=; COMPOSE_BACKUP=

# --- verified release files (0.3.113) --------------------------------------------------------
# The target release's own files (deploy.sh, docker-compose.yml, nginx.conf) come from its
# release ASSETS and must match its SHA256SUMS.txt; that list must carry the release workflow's
# signature for that tag (FIRST_SIGNED_VERSION below). ELASTICPRO_RELEASE_URL (raw files)
# serves only to compare the files here with the ones older releases shipped, unless
# --allow-unverified says the target's may come from there too.
REPO=karthick-dkk/elasticpro
ASSETS_URL=${ELASTICPRO_RELEASE_ASSETS_URL:-https://github.com/$REPO/releases/download}
# The key for the minisign path (deploy/release-signing.pub). The file shipped until the release
# owner makes the real key pair is a placeholder: it verifies nothing and is never a pass.
SIGNING_PUB=release-signing.pub
COSIGN_ISSUER=https://token.actions.githubusercontent.com
# Releases from this one on are signed (SHA256SUMS.txt.bundle, cosign keyless, by the release
# workflow). For them — and for any release once cosign or minisign is installed here — a missing,
# unfetchable or unverifiable signature refuses the release, unless --allow-unverified.
FIRST_SIGNED_VERSION=0.3.113
fetch() { curl -fsSL --max-time 30 "$1" -o "$2" 2>/dev/null && [ -s "$2" ]; }
sha_of() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }
# 0 when VERSION is at or after the first signed release.
signed_era() { ! older "${1#v}" "$FIRST_SIGNED_VERSION"; }
# The release workflow's certificate for exactly that tag: build.yml, the workflow that signs
# SHA256SUMS.txt (only on a tag push), at refs/tags/v<version> — releases are always tagged with
# the v. A signed list from another release (replayed to bring back an older, vulnerable file), or
# one signed by any other workflow file in the repository, does not verify as this one.
cosign_identity() {   # VERSION
  printf '^https://github\\.com/%s/\\.github/workflows/build\\.yml@refs/tags/v%s$' \
    "$(printf '%s' "$REPO" | sed 's/\./\\./g')" "$(printf '%s' "${1#v}" | sed 's/\./\\./g')"
}
has_verifier() { command -v cosign >/dev/null 2>&1 || command -v minisign >/dev/null 2>&1; }
# The bundle every signed release lists, named with its version: the list must be THIS release's.
deploy_bundle() { printf 'elasticpro-deploy-%s.tar.gz' "${1#v}"; }
SIG_NOTE=
# No signature that can be checked. Before the first signed release and with no verifier here:
# the checksum alone, said so. Otherwise it stops — unless --allow-unverified, said loudly.
sig_missing() {   # VERSION WHY
  if has_verifier || signed_era "$1"; then
    if [ "$ALLOW_UNVERIFIED" = 1 ]; then SIG_NOTE="NOT VERIFIED — $2 (--allow-unverified)"; return 0; fi
    fail "the $1 SHA256SUMS.txt: $2 — refusing every file of that release, nothing changed (--allow-unverified to take it anyway)"
  fi
  SIG_NOTE="checksum only — $2 ($1 predates signed releases)"
}
# Checks DIR/SHA256SUMS.txt against the release's signature. Fails (nothing changed) when a
# signature is there and does not verify, and as sig_missing says when it cannot be checked.
sums_signature() {   # DIR VERSION
  local d=$1 v=$2 base="$ASSETS_URL/v$2/SHA256SUMS.txt" id
  id=$(cosign_identity "$v")
  if fetch "$base.bundle" "$d/SHA256SUMS.txt.bundle"; then
    if command -v cosign >/dev/null 2>&1; then
      cosign verify-blob --bundle "$d/SHA256SUMS.txt.bundle" --certificate-identity-regexp "$id" \
        --certificate-oidc-issuer "$COSIGN_ISSUER" "$d/SHA256SUMS.txt" >/dev/null 2>&1 \
        || fail "the $v SHA256SUMS.txt does not verify against the release workflow's signature for v$v — refusing every file of that release, nothing changed"
      SIG_NOTE="signed by the release workflow for v$v (cosign)"; return 0
    fi
    sig_missing "$v" "it is signed, but cosign is not installed here to check it (https://docs.sigstore.dev/cosign/system_config/installation/)"; return 0
  fi
  if fetch "$base.sig" "$d/SHA256SUMS.txt.sig" && fetch "$base.pem" "$d/SHA256SUMS.txt.pem"; then
    if command -v cosign >/dev/null 2>&1; then
      cosign verify-blob --signature "$d/SHA256SUMS.txt.sig" --certificate "$d/SHA256SUMS.txt.pem" \
        --certificate-identity-regexp "$id" --certificate-oidc-issuer "$COSIGN_ISSUER" "$d/SHA256SUMS.txt" >/dev/null 2>&1 \
        || fail "the $v SHA256SUMS.txt does not verify against the release workflow's signature for v$v — refusing every file of that release, nothing changed"
      SIG_NOTE="signed by the release workflow for v$v (cosign)"; return 0
    fi
    sig_missing "$v" "it is signed, but cosign is not installed here to check it"; return 0
  fi
  if fetch "$base.minisig" "$d/SHA256SUMS.txt.minisig"; then
    if [ -s "$SIGNING_PUB" ] && ! grep -qi placeholder "$SIGNING_PUB" && command -v minisign >/dev/null 2>&1; then
      minisign -Vm "$d/SHA256SUMS.txt" -x "$d/SHA256SUMS.txt.minisig" -p "$SIGNING_PUB" >/dev/null 2>&1 \
        || fail "the $v SHA256SUMS.txt does not verify against $SIGNING_PUB (minisign) — refusing every file of that release, nothing changed"
      SIG_NOTE="signature verified (minisign, $SIGNING_PUB)"; return 0
    fi
    sig_missing "$v" "it is signed (minisign), but minisign or a real $SIGNING_PUB is not here to check it"; return 0
  fi
  sig_missing "$v" "its signature (SHA256SUMS.txt.bundle) could not be fetched"
}
# The release's checksum list, fetched once and its signature checked. 1: there is none.
release_sums() {   # VERSION
  local d
  [ -n "$CFG_TMP" ] || CFG_TMP=$(mktemp -d)
  d=$CFG_TMP/sums-$1
  [ ! -f "$d/ok" ] || return 0
  [ ! -f "$d/none" ] || return 1
  mkdir -p "$d"
  if ! fetch "$ASSETS_URL/v$1/SHA256SUMS.txt" "$d/SHA256SUMS.txt"; then : > "$d/none"; return 1; fi
  sums_signature "$d" "$1"
  # A signed release's list names its own deploy bundle, version and all: a list that does not is
  # some other release's (or none), whatever signed it.
  if signed_era "$1" && ! awk -v n="$(deploy_bundle "$1")" '$2 == n || $2 == "*" n { f=1 } END { exit !f }' "$d/SHA256SUMS.txt"; then
    if [ "$ALLOW_UNVERIFIED" = 1 ]; then SIG_NOTE="$SIG_NOTE; NOT VERIFIED — it does not list $(deploy_bundle "$1") (--allow-unverified)"
    else fail "the $1 SHA256SUMS.txt does not list $(deploy_bundle "$1") — it is not that release's list; refusing every file of it, nothing changed"; fi
  fi
  say "   $1 release files: $SIG_NOTE"
  : > "$d/ok"
}
# A release asset, matching its line in SHA256SUMS.txt. 0 ok; 2 no checksum for it (unverifiable);
# 3 not fetched. A file that does not match its checksum stops everything.
asset_get() {   # VERSION NAME DEST
  local want got
  release_sums "$1" || return 2
  want=$(awk -v n="$2" '$2 == n || $2 == "*" n { print $1; exit }' "$CFG_TMP/sums-$1/SHA256SUMS.txt")
  [ -n "$want" ] || return 2
  fetch "$ASSETS_URL/v$1/$2" "$3" || return 3
  got=$(sha_of "$3")
  if [ "$got" != "$want" ]; then
    rm -f "$3"
    fail "$2 of $1 does not match its checksum in SHA256SUMS.txt (want $want, got $got) — refused, nothing changed"
  fi
}
# A target release file: the verified asset, or — only with --allow-unverified — the raw file
# from RELEASE_URL, said loudly. Returns asset_get's code when neither.
target_file() {   # VERSION ASSET RAWPATH DEST
  local rc=0 t
  asset_get "$1" "$2" "$4" || rc=$?
  [ "$rc" != 0 ] || return 0
  if [ "$ALLOW_UNVERIFIED" = 1 ]; then
    for t in "v${1#v}" "${1#v}"; do
      if fetch "$RELEASE_URL/$t/$3" "$4"; then
        say "! $2 of $1: NOT VERIFIED (--allow-unverified) — taken from $RELEASE_URL/$t/$3"
        return 0
      fi
    done
  fi
  return "$rc"
}
why_unverified() {   # CODE
  case $1 in
    2) printf 'the release has no SHA256SUMS.txt listing it (%s/v…)' "$ASSETS_URL" ;;
    *) printf 'it could not be fetched from %s' "$ASSETS_URL" ;;
  esac
}

# --- the script itself: the target release's deploy.sh does the upgrade (0.3.79) ------------
# A script only knows the releases before it — 0.3.76's still pulled elasticpro-postgres, which
# 0.3.77 no longer published. So --upgrade first fetches the target's own deploy.sh (a verified
# release asset since 0.3.113), checks that it parses, puts it in place (this one kept as
# deploy.sh.previous) and runs it with the same options. Not on a dry run (it says what it would
# do), not to an older release, not when it cannot be fetched or does not parse (this one goes on,
# and says so), and never twice: ELASTICPRO_SELF_UPDATED names the release already switched to.
# A fetched script that does not match its checksum stops the upgrade instead.
# ELASTICPRO_NO_SELF_UPDATE=1 keeps this script.
SELF=$(basename "$0")
self_update() {   # TARGET NOW
  local target=$1 now=$2 new rc=0
  [ "${ELASTICPRO_NO_SELF_UPDATE:-0}" != 1 ] || return 0
  [ "${ELASTICPRO_SELF_UPDATED:-}" != "$target" ] || return 0
  [ -z "$now" ] || ! older "$target" "$now" || return 0
  new=$(mktemp "${TMPDIR:-/tmp}/elasticpro-deploy.XXXXXX")
  target_file "$target" "$SELF" "deploy/$SELF" "$new" || rc=$?
  if [ "$rc" != 0 ]; then
    rm -f "$new"; say "! the $target deploy.sh could not be fetched and verified ($(why_unverified "$rc")) — this one ($SELF) does the upgrade"; return 0
  fi
  if cmp -s "$new" "$SELF"; then rm -f "$new"; return 0; fi
  if ! bash -n "$new" 2>/dev/null || ! grep -q -- '--upgrade' "$new"; then
    rm -f "$new"; say "! the fetched $target deploy.sh is not a deploy script (it does not parse) — this one does the upgrade"; return 0
  fi
  if [ "$DRY" = 1 ]; then
    rm -f "$new"; say "  would: put the $target deploy.sh in place (this one kept as $SELF.previous) and run it with the same options — the plan below is this script's"; return 0
  fi
  cp -p "$SELF" "$SELF.previous"
  # A new file moved over the old one: the shell running this script keeps reading its own copy.
  cp "$new" ".$SELF.new" && chmod 0750 ".$SELF.new" && mv -f ".$SELF.new" "$SELF"
  rm -f "$new"
  say "== deploy.sh: the $target one is in place (the old one kept as $SELF.previous) — it does the upgrade"
  cleanup
  exec env ELASTICPRO_SELF_UPDATED="$target" ELASTICPRO_SELF_VERIFIED="$target" bash "./$SELF" ${ORIG_ARGS[@]+"${ORIG_ARGS[@]}"}
}
# A script put in place by an older one (0.3.112's fetched the raw file, unverified): it checks
# its own bytes against the release's SHA256SUMS.txt (and that list's signature) before doing
# anything. Anything short of a match puts the previous script back and stops, saying which it
# was: no list, a list whose signature fails, a list without deploy.sh, or different bytes.
self_check() {
  local v=${ELASTICPRO_SELF_UPDATED:-} want="" got why
  [ -n "$v" ] || return 0
  [ "${ELASTICPRO_SELF_VERIFIED:-}" != "$v" ] || return 0
  [ -n "$CFG_TMP" ] || CFG_TMP=$(mktemp -d)
  # In a subshell: a refused signature must still put the previous script back.
  ( release_sums "$v" ) || true
  if [ -f "$CFG_TMP/sums-$v/none" ]; then
    why="the $v release publishes no SHA256SUMS.txt ($ASSETS_URL/v$v/) to check it against"
  elif [ ! -f "$CFG_TMP/sums-$v/ok" ]; then
    why="the $v SHA256SUMS.txt was refused (its signature, above)"
  else
    want=$(awk -v n="$SELF" '$2 == n || $2 == "*" n { print $1; exit }' "$CFG_TMP/sums-$v/SHA256SUMS.txt")
    got=$(sha_of "$SELF")
    if [ -z "$want" ]; then why="the $v SHA256SUMS.txt does not list $SELF"
    elif [ "$got" = "$want" ]; then say "== deploy.sh: this script matches the $v SHA256SUMS.txt"; return 0
    else why="it does not match the $v SHA256SUMS.txt (want $want, got $got)"; fi
  fi
  if [ "$ALLOW_UNVERIFIED" = 1 ]; then say "! deploy.sh: NOT VERIFIED against the $v release — $why (--allow-unverified)"; return 0; fi
  if [ -f "$SELF.previous" ]; then cp -p "$SELF.previous" "$SELF"; fi
  fail "this deploy.sh (put in place by the previous one for $v) is not verified: $why — the previous deploy.sh is back and nothing changed. Check the download path, or run again with --allow-unverified"
}
has_worker() { grep -Eq '^  worker:[[:space:]]*(#.*)?$' "$1"; }
# The PostgreSQL service compose files had until it left the stack (nothing ever connected to it).
has_db() { grep -Eq '^  db:[[:space:]]*(#.*)?$' "$1" && grep -q 'elasticpro-postgres' "$1"; }
DROP_DB=0    # 1: this upgrade's compose file takes the db service out
# This install's compose project name (volumes are <name>_<volume>); empty when it cannot be told.
compose_project() { docker compose config 2>/dev/null | sed -n 's/^name: *//p' | head -1; }
# A db container of this project that the compose file no longer has (a file replaced by hand,
# by git or rsync): `up -d --remove-orphans` is what takes it away.
db_leftover() {
  local p; has_db "$COMPOSE" && return 1
  p=$(compose_project); [ -n "$p" ] || return 1
  [ -n "$(docker ps -aq --filter "label=com.docker.compose.project=$p" --filter label=com.docker.compose.service=db 2>/dev/null)" ]
}
# One line: the db's data stays, and how to delete it. Never deleted here — not by `down -v`,
# not by `docker volume rm`.
db_volume_note() {
  local p vol; p=$(compose_project); vol=${p:-<project>}_db-data
  say "   the PostgreSQL data volume $vol is kept (nothing reads it; --rollback uses it) — to delete it by hand once you will not roll back: docker volume rm $vol"
}
# An install whose compose file still has the db but cannot be replaced safely: left as it is.
db_left_note() {
  say "! deploy/$COMPOSE still has the db service (PostgreSQL), which ElasticPro does not use — $1, so it is left as it is and the db keeps running."
  say "  To take it out: delete the db service, the db_password secret and the db-data volume line from $COMPOSE (or move your own changes into docker-compose.override.yml and run this again with --replace-compose), then: docker compose up -d --remove-orphans — the db-data volume is kept either way."
}
release_compose() {   # VERSION DEST — the docker-compose.yml that release shipped
  local t
  for t in "v${1#v}" "${1#v}"; do
    curl -fsSL --max-time 20 "$RELEASE_URL/$t/deploy/$COMPOSE" -o "$2" 2>/dev/null && [ -s "$2" ] && return 0
  done
  return 1
}
# The release a compose file came from, read from its own default image pins
# (elasticpro-nginx/-redis:X.Y.Z, and -postgres in a file from before the db left the stack;
# every release sets them to itself); empty unless they all name the same version. The core's
# line is left out: a comment there names 0.2.0.
pinned_version() {
  local vs
  vs=$(grep -Eo 'elasticpro-(nginx|postgres|redis):[0-9]+\.[0-9]+\.[0-9]+' "$1" 2>/dev/null | sed 's/.*://' | sort -u)
  [ -n "$vs" ] && [ "$(printf '%s\n' "$vs" | wc -l)" -eq 1 ] && printf '%s' "$vs"
}
# The edge became unprivileged in 0.3.113: nginx runs as uid 101, listens on 8443 inside, and
# every service is hardened (cap_drop, read_only, no-new-privileges). A compose file or an
# nginx.conf from before then cannot run that release's images, so an upgrade to it brings both
# in — as the worker was brought in — or stops with nothing changed.
HARDENED_SINCE=0.3.113
is_hardened_compose() { grep -q 'no-new-privileges' "$1"; }
is_hardened_nginx() { grep -Eq '^[[:space:]]*listen[[:space:]]+8443' "$1"; }
target_hardened() { ! older "$1" "$HARDENED_SINCE"; }
# Decides whether this upgrade brings in TARGET's compose file (COMPOSE_NEW, a temporary copy),
# and stops the script, nothing changed, when it cannot do so safely. $1 TARGET, $2 the version
# running now (may be empty). The release's file comes in whenever it differs and the one here is
# exactly as a release shipped it (or with --replace-compose). One edited here is kept — unless
# it lacks what the target cannot run without: the report worker (0.3.54) or the hardened stack
# (0.3.113); then the upgrade stops. A kept file that still has the db service (PostgreSQL, which
# left the stack) is said so, and the upgrade goes on.
compose_plan() {
  local need_worker=0 drop_db=0 need_harden=0 rc=0 lacks=''
  has_worker "$COMPOSE" || need_worker=1
  ! has_db "$COMPOSE" || drop_db=1
  is_hardened_compose "$COMPOSE" || ! target_hardened "$1" || need_harden=1
  [ -n "$CFG_TMP" ] || CFG_TMP=$(mktemp -d)
  local new=$CFG_TMP/compose.release shipped=$CFG_TMP/compose.shipped v matched='' fetched='' what=''
  [ "$need_worker" = 0 ] || lacks="has no report worker"
  [ "$need_harden" = 0 ] || lacks="${lacks:+$lacks and }predates the hardened stack ($HARDENED_SINCE: nginx unprivileged on 8443, read-only non-root containers)"
  target_file "$1" "$COMPOSE" "deploy/$COMPOSE" "$new" || rc=$?
  if [ "$rc" != 0 ]; then
    [ -z "$lacks" ] || fail "deploy/$COMPOSE $lacks, and the $1 release's copy could not be fetched and verified ($(why_unverified "$rc")) — nothing changed. Check the network, set ELASTICPRO_RELEASE_ASSETS_URL to a mirror of the release's assets, or see deploy/README.md (Updating)"
    [ "$drop_db" = 0 ] || db_left_note "the $1 file could not be fetched and verified"
    return 0
  fi
  if cmp -s "$COMPOSE" "$new"; then return 0; fi
  has_worker "$new" || need_worker=0   # that release predates the worker: nothing to bring in
  ! has_db "$new" || drop_db=0         # nor has it taken the db out
  is_hardened_compose "$new" || need_harden=0
  # Edited here? It must be byte for byte what a release shipped: the one running now, the one
  # before it, or the one its own image pins name — a deploy.sh from before 0.3.54 upgraded the
  # images and left the file behind, so an install upgraded several times still has the file it
  # was installed (or last replaced) with.
  for v in "$2" "$(version_of "$(env_get ELASTICPRO_IMAGE_PREVIOUS)")" "$(pinned_version "$COMPOSE")"; do
    [ -n "$v" ] || continue
    case " $fetched " in *" $v "*) continue ;; esac
    release_compose "$v" "$shipped" || continue
    fetched="$fetched $v"
    if cmp -s "$COMPOSE" "$shipped"; then matched=$v; break; fi
  done
  if [ -z "$matched" ] && [ "$REPLACE_COMPOSE" != 1 ]; then
    if [ "$need_worker$need_harden" = 00 ]; then
      if [ "$drop_db" = 1 ]; then
        if [ -n "$fetched" ]; then db_left_note "it differs from the file each of these releases shipped:$fetched (it was edited here)"
        else db_left_note "whether it was edited here cannot be told (the file of the version running now, ${2:-not known}, could not be fetched)"; fi
      else
        say "   $COMPOSE: edited here, so it is kept — the $1 file differs from it (--dry-run shows how; --replace-compose takes the $1 file, keeping yours as $COMPOSE.bak-<time>)"
      fi
      return 0
    fi
    lacks=''
    [ "$need_worker" = 0 ] || lacks="has no report worker"
    [ "$need_harden" = 0 ] || lacks="${lacks:+$lacks and }predates the hardened stack ($HARDENED_SINCE)"
    if [ -n "$fetched" ]; then
      say "✗ deploy/$COMPOSE $lacks, and it differs from the file each of these releases shipped:$fetched — it was edited here." >&2
    else
      say "✗ deploy/$COMPOSE $lacks, and whether it was edited here cannot be told: the file of the version running now (${2:-not known}) could not be fetched." >&2
    fi
    say "  The $1 file would replace it and lose any changes, so nothing was changed. Either:" >&2
    say "   • move your changes into docker-compose.override.yml (compose reads it on top of the main file; deploy.sh never touches it)," >&2
    say "     then run this again with --replace-compose — the current file is kept as $COMPOSE.bak-<time>; or" >&2
    say "   • merge by hand: $ASSETS_URL/v$1/$COMPOSE is the $1 file — put it in place with your changes, then run --upgrade again." >&2
    [ "$need_worker" = 0 ] || say "  Until then the core runs everything itself (role all), as before 0.3.54." >&2
    exit 1
  fi
  COMPOSE_NEW=$new; DROP_DB=$drop_db
  [ "$need_worker" = 0 ] || what="adds the report worker"
  [ "$need_harden" = 0 ] || what="${what:+$what, }brings the hardened stack"
  [ "$drop_db" = 0 ] || what="${what:+$what, }takes out the unused PostgreSQL service db"
  what=${what:-follows the release}
  if [ -n "$matched" ]; then say "   $COMPOSE: as $matched shipped it — the $1 file replaces it ($what)"
  else say "   $COMPOSE: replaced by the $1 file although it was not as a release shipped it (--replace-compose; $what)"; fi
  if [ "$DRY" = 1 ]; then
    say "   the change:"
    diff -u --label "$COMPOSE (now)" --label "$COMPOSE ($1)" "$COMPOSE" "$new" | sed 's/^/     /' || true
  fi
}
# Puts SOURCE in place as the compose file. The current one is kept as $COMPOSE.bak-<time>,
# named in $COMPOSE_MARK for --rollback.
compose_put() {
  COMPOSE_BACKUP=$COMPOSE.bak-$(date +%Y%m%d-%H%M%S)
  run cp -p "$COMPOSE" "$COMPOSE_BACKUP"
  run cp "$1" "$COMPOSE"
  if [ "$DRY" = 1 ]; then say "  would: write $COMPOSE_MARK ($COMPOSE_BACKUP: what --rollback puts back)"
  else printf '%s\n' "$COMPOSE_BACKUP" > "$COMPOSE_MARK"; fi
}
# Takes the file just put in place back out again, when it did not load or the stack it started
# was not healthy.
compose_undo() {
  [ -n "$COMPOSE_BACKUP" ] && [ -f "$COMPOSE_BACKUP" ] || return 0
  cp -p "$COMPOSE_BACKUP" "$COMPOSE"
  rm -f "$COMPOSE_MARK"
  say "   $COMPOSE: the previous one is back (also kept as $COMPOSE_BACKUP)"
}
# A deploy that did not change the compose file: --rollback must not put an older one back.
compose_forget() { [ ! -f "$COMPOSE_MARK" ] || run rm -f "$COMPOSE_MARK"; }

# --- nginx.conf goes with the compose file (0.3.113) -------------------------------------------
# nginx is given its config as a bind-mounted file, which an --upgrade did not touch: the images
# moved and the file stayed. The release's nginx.conf now comes in the same way as its compose
# file: when the one here is exactly as a release shipped it (or with --replace-compose), kept as
# nginx/nginx.conf.bak-<time> and named in .nginx-previous for --rollback. An edited one is kept
# — unless it predates the unprivileged edge (no `listen 8443`), which the new nginx image cannot
# run; then the upgrade stops with nothing changed.
NGINX_CONF=nginx/nginx.conf
NGINX_MARK=.nginx-previous
NGINX_NEW=; NGINX_BACKUP=
release_nginx() {   # VERSION DEST — the nginx.conf that release shipped (for comparing only)
  local t
  for t in "v${1#v}" "${1#v}"; do
    fetch "$RELEASE_URL/$t/deploy/$NGINX_CONF" "$2" && return 0
  done
  return 1
}
nginx_plan() {   # TARGET NOW
  local need=0 rc=0 v matched='' fetched=''
  [ -n "$CFG_TMP" ] || CFG_TMP=$(mktemp -d)
  local new=$CFG_TMP/nginx.release shipped=$CFG_TMP/nginx.shipped
  [ ! -f "$NGINX_CONF" ] || is_hardened_nginx "$NGINX_CONF" || ! target_hardened "$1" || need=1
  target_file "$1" nginx.conf "deploy/$NGINX_CONF" "$new" || rc=$?
  if [ "$rc" != 0 ]; then
    [ "$need" = 0 ] || fail "deploy/$NGINX_CONF predates the unprivileged edge ($HARDENED_SINCE), and the $1 release's nginx.conf could not be fetched and verified ($(why_unverified "$rc")) — nothing changed"
    return 0
  fi
  if [ -f "$NGINX_CONF" ] && cmp -s "$NGINX_CONF" "$new"; then return 0; fi
  is_hardened_nginx "$new" || need=0
  if [ -f "$NGINX_CONF" ]; then
    for v in "$2" "$(version_of "$(env_get ELASTICPRO_IMAGE_PREVIOUS)")" "$(pinned_version "$COMPOSE")"; do
      [ -n "$v" ] || continue
      case " $fetched " in *" $v "*) continue ;; esac
      release_nginx "$v" "$shipped" || continue
      fetched="$fetched $v"
      if cmp -s "$NGINX_CONF" "$shipped"; then matched=$v; break; fi
    done
    if [ -z "$matched" ] && [ "$REPLACE_COMPOSE" != 1 ]; then
      if [ "$need" = 0 ]; then
        say "   $NGINX_CONF: edited here, so it is kept — the $1 file differs from it (--dry-run shows how; --replace-compose takes the $1 file, keeping yours as $NGINX_CONF.bak-<time>)"
        return 0
      fi
      say "✗ deploy/$NGINX_CONF predates the unprivileged edge ($HARDENED_SINCE: nginx as uid 101, listening on 8443 inside), and it differs from the file each of these releases shipped:${fetched:- (none could be fetched)} — it was edited here." >&2
      say "  The $1 nginx image cannot run it, and the $1 file would lose your changes, so nothing was changed. Either:" >&2
      say "   • run this again with --replace-compose — your file is kept as $NGINX_CONF.bak-<time>; put your changes back into the new one after; or" >&2
      say "   • merge by hand: $ASSETS_URL/v$1/nginx.conf is the $1 file — put it in place with your changes, then run --upgrade again." >&2
      exit 1
    fi
  fi
  NGINX_NEW=$new
  if [ -n "$matched" ]; then say "   $NGINX_CONF: as $matched shipped it — the $1 file replaces it"
  elif [ -f "$NGINX_CONF" ]; then say "   $NGINX_CONF: replaced by the $1 file although it was not as a release shipped it (--replace-compose)"
  else say "   $NGINX_CONF: missing here — the $1 file is put in place"; fi
  if [ "$DRY" = 1 ] && [ -f "$NGINX_CONF" ]; then
    say "   the change:"
    diff -u --label "$NGINX_CONF (now)" --label "$NGINX_CONF ($1)" "$NGINX_CONF" "$new" | sed 's/^/     /' || true
  fi
}
nginx_put() {
  NGINX_BACKUP=
  if [ -f "$NGINX_CONF" ]; then
    NGINX_BACKUP=$NGINX_CONF.bak-$(date +%Y%m%d-%H%M%S)
    run cp -p "$NGINX_CONF" "$NGINX_BACKUP"
  fi
  run mkdir -p nginx
  run cp "$1" "$NGINX_CONF"
  [ "$DRY" = 1 ] || chmod 0640 "$NGINX_CONF"
  if [ -z "$NGINX_BACKUP" ]; then run rm -f "$NGINX_MARK"
  elif [ "$DRY" = 1 ]; then say "  would: write $NGINX_MARK ($NGINX_BACKUP: what --rollback puts back)"
  else printf '%s\n' "${NGINX_BACKUP#nginx/}" > "$NGINX_MARK"; fi
}
nginx_undo() {
  [ -n "$NGINX_BACKUP" ] && [ -f "$NGINX_BACKUP" ] || return 0
  cp -p "$NGINX_BACKUP" "$NGINX_CONF"
  rm -f "$NGINX_MARK"
  say "   $NGINX_CONF: the previous one is back (also kept as $NGINX_BACKUP)"
}
nginx_forget() { [ ! -f "$NGINX_MARK" ] || run rm -f "$NGINX_MARK"; }

# --- the Zabbix scrapers' code (0.3.93) ----------------------------------------------------
# zabbix/compose.plan.yml and zabbix/compose.scraper.yml run the app's own modules (ui/, tools/)
# under node, mounted from this install's folders. An --upgrade moved the images and left those
# folders at the release the install came from, so Zabbix went on getting that release's figures.
# The core image carries both (/app/ui, /app/tools); an upgrade with a scraper in the stack copies
# them to scraper/<version>/ and points ELASTICPRO_UI_DIR and ELASTICPRO_TOOLS_DIR there. A folder
# the operator named in those keys is theirs and is left alone.
SCRAPER_DIRS=scraper
SCRAPER_KEYS="ELASTICPRO_UI_DIR:ui ELASTICPRO_TOOLS_DIR:tools"
SCRAPER=        # the version to bring in; empty for nothing to do
scraper_services() { { docker compose config --services 2>/dev/null | grep -xE 'plan-scraper|scraper' || true; } | tr '\n' ' '; }
scraper_have() { [ -f "$SCRAPER_DIRS/$1/ui/js/core/state.js" ] && [ -f "$SCRAPER_DIRS/$1/tools/elasticpro-scrape.mjs" ]; }
# Is there anything to bring in for TARGET ($1)?
scraper_plan() {
  local svc pair v want=0
  svc=$(scraper_services); [ -n "$svc" ] || return 0
  for pair in $SCRAPER_KEYS; do
    v=$(env_get "${pair%%:*}")
    case $v in
      ""|"../${pair#*:}"|"./$SCRAPER_DIRS/"*) ;;
      *) say "! ${pair%%:*}=$v: the Zabbix scraper (${svc% }) runs the code in that folder — bring it to $1 yourself, or remove the line from .env"; return 0 ;;
    esac
    [ "$v" = "./$SCRAPER_DIRS/$1/${pair#*:}" ] || want=1
  done
  scraper_have "$1" || want=1
  [ "$want" = 1 ] || return 0
  SCRAPER=$1
  say "   Zabbix scraper (${svc% }): its code comes to $1 with the images"
}
# Copies TARGET's ($1) code out of the core image ($2). Not in the image (a release before 0.3.93):
# nothing changes, with a note.
scraper_fetch() {
  local id new=$SCRAPER_DIRS/.new
  [ -n "$SCRAPER" ] || return 0
  if [ "$DRY" = 1 ]; then say "  would: copy ui and tools out of $2 to $SCRAPER_DIRS/$1"; return 0; fi
  if ! scraper_have "$1"; then
    rm -rf "$new"; mkdir -p "$new"
    if ! id=$(docker create "$2" 2>/dev/null) || ! docker cp "$id:/app/ui" "$new/ui" >/dev/null 2>&1 \
       || ! docker cp "$id:/app/tools" "$new/tools" >/dev/null 2>&1 || [ ! -f "$new/tools/elasticpro-scrape.mjs" ]; then
      [ -z "${id:-}" ] || docker rm "$id" >/dev/null 2>&1 || true
      rm -rf "$new"; SCRAPER=
      say "! the Zabbix scraper's code could not be taken from $2 — it keeps the code it has, and Zabbix that code's figures (deploy/zabbix/README.md, Upgrading)"
      return 0
    fi
    docker rm "$id" >/dev/null 2>&1 || true
    chmod -R a+rX "$new"
    rm -rf "${SCRAPER_DIRS:?}/$1"; mv "$new" "$SCRAPER_DIRS/$1"
  fi
  # The automation scraper's file named the folders outright until 0.3.93.
  if docker compose config --services 2>/dev/null | grep -qx scraper && grep -q '^ *- \.\./ui:/app/ui:ro$' zabbix/compose.scraper.yml 2>/dev/null; then
    cp -p zabbix/compose.scraper.yml "zabbix/compose.scraper.yml.bak-$(date +%Y%m%d-%H%M%S)"
    sed -i.tmp -e 's|^\( *- \)\.\./ui:/app/ui:ro$|\1${ELASTICPRO_UI_DIR:-../ui}:/app/ui:ro|' \
      -e 's|^\( *- \)\.\./tools:/app/tools:ro$|\1${ELASTICPRO_TOOLS_DIR:-../tools}:/app/tools:ro|' zabbix/compose.scraper.yml && rm -f zabbix/compose.scraper.yml.tmp
  fi
}
# .env names the new folders; the old values are kept for --rollback. (Not the env_set of a dry run: it says so itself.)
scraper_env() {
  local pair key old
  [ -n "$SCRAPER" ] || return 0
  for pair in $SCRAPER_KEYS; do
    key=${pair%%:*}; old=$(env_get "$key")
    [ "$old" = "./$SCRAPER_DIRS/$1/${pair#*:}" ] && continue
    env_set "${key}_PREVIOUS" "${old:-../${pair#*:}}"
    env_set "$key" "./$SCRAPER_DIRS/$1/${pair#*:}"
  done
}
# Code of versions neither running nor the one --rollback goes to is removed.
scraper_tidy() {
  local d keep
  [ -d "$SCRAPER_DIRS" ] || return 0
  keep=" $(env_get ELASTICPRO_UI_DIR) $(env_get ELASTICPRO_UI_DIR_PREVIOUS) $(env_get ELASTICPRO_TOOLS_DIR) $(env_get ELASTICPRO_TOOLS_DIR_PREVIOUS) "
  for d in "$SCRAPER_DIRS"/[0-9]*.[0-9]*.[0-9]*; do
    [ -d "$d" ] || continue
    case $keep in *" ./$d/ui "*|*" ./$d/tools "*) ;; *) rm -rf -- "$d" ;; esac
  done
}
# The scraper's loop carries on over any error: that it can read its code is checked here (a mount
# it may not read, as under SELinux, would leave Zabbix without data and the upgrade none the wiser).
scraper_check() {
  local s
  [ -n "$SCRAPER" ] || return 0
  for s in $(scraper_services); do
    docker compose exec -T "$s" sh -c 'head -c1 /app/ui/js/core/state.js && head -c1 /app/tools/elasticpro-scrape.mjs' >/dev/null 2>&1 </dev/null \
      || say "! $s cannot read its code (deploy/$SCRAPER_DIRS/$SCRAPER) — Zabbix gets no data from it: docker compose logs $s"
  done
}

# --- config.txt: the one settings file ----------------------------------------------------
# config.txt.example is the single definition of the keys (and the rules, in its header);
# config.txt is the operator's copy. The core reads config.txt itself, at start. What only
# this script can do is the part that is not the core's: the port, the core's memory limit,
# and the three nginx include files (who may open the UI, under which name, and who is not
# rate limited). A key left empty is not managed here and nothing is rendered for it.
CONFIG=config.txt
CONFIG_EXAMPLE=config.txt.example
FRAGMENTS="allow-ui:ALLOWED_UI_IPS allow-host:ALLOWED_DOMAINS rate-exempt:RATE_EXEMPT_IPS"
FRAGMENT_NAME=config-txt.conf    # the operator's own files beside it in those directories stay theirs
FRAGMENT_HEADER="# generated from config.txt by deploy.sh — edit config.txt, not this"
CFG_TMP=
BOM=$(printf '\357\273\277')    # UTF-8 byte order mark
cleanup() { [ -z "$CFG_TMP" ] || rm -rf "$CFG_TMP"; }
trap cleanup EXIT

cfg_set() {   # FILE KEY VALUE — only to seed a copy made just now
  sed -i.tmp "s|^$2=.*|$2=$3|" "$1" && rm -f "$1.tmp"
}
CONFIG_SRC=$CONFIG    # what is read: config.txt, or in a dry run that has none yet, a seeded copy
# config.txt has to exist before any `docker compose up`: it is bind-mounted into the core,
# and Docker answers a missing file with a DIRECTORY at that path — which the core then
# reads as "no settings" and the operator cannot edit.
ensure_config() {
  if [ -d "$CONFIG" ]; then
    if [ "$DRY" = 1 ]; then say "  would: remove the empty directory Docker left at $CONFIG"
    else rmdir "$CONFIG" 2>/dev/null || fail "deploy/$CONFIG is a directory with files in it (Docker makes one when the file is missing) — move it away"; say "  removed the directory Docker had made at $CONFIG"; fi
  fi
  [ -f "$CONFIG" ] && return 0
  [ -f "$CONFIG_EXAMPLE" ] || fail "deploy/$CONFIG_EXAMPLE is missing — cannot make $CONFIG"
  local target=$CONFIG v
  if [ "$DRY" = 1 ]; then
    say "  would: create $CONFIG from $CONFIG_EXAMPLE"
    [ -n "$CFG_TMP" ] || CFG_TMP=$(mktemp -d)
    target=$CFG_TMP/config.seeded; CONFIG_SRC=$target
  fi
  cp "$CONFIG_EXAMPLE" "$target"
  # A host that was set up before config.txt existed has its port and memory limit in .env.
  # Carry them over, or the first --apply-config would put the port back to 443 and the
  # memory back to 2g — a settings file must start out saying what is already true.
  v=$(env_get LISTEN); [ -z "$v" ] || cfg_set "$target" LISTEN_PORT "$v"
  v=$(env_get ELASTICPRO_MEM_LIMIT); [ -z "$v" ] || cfg_set "$target" CORE_MEM_LIMIT "$v"
  [ "$DRY" = 1 ] || say "== made deploy/$CONFIG from $CONFIG_EXAMPLE (edit it, then: deploy/deploy.sh --apply-config)"
}

# The certificate chain the core is given (0.3.113: the TLS-expiry alert). A bind-mounted FILE that
# is missing makes Docker create a root-owned DIRECTORY in its place, which nginx then cannot use
# either: an empty one is taken away again, and a missing certificate is said before the start.
ensure_tls_chain() {
  local f=tls/fullchain.pem
  grep -q 'tls/fullchain.pem:' "$COMPOSE" 2>/dev/null || return 0
  if [ -d "$f" ]; then
    if [ "$DRY" = 1 ]; then say "  would: remove the empty directory Docker left at $f"
    else rmdir "$f" 2>/dev/null && say "  removed the directory Docker had made at $f" || say "! $f is a directory (Docker makes one when the certificate is missing) — remove it (as root if needed) and put the certificate chain there"; fi
  fi
  [ -e "$f" ] || say "! $f is missing: nginx cannot serve TLS and Docker would make a directory there — put your certificate chain in deploy/$f (deploy/trial-cert.sh tls makes a throwaway one)"
}

# Address and name checks. Pure bash, so a server needs nothing beyond what this script uses.
is_int() { case $1 in ''|*[!0-9]*) return 1 ;; esac; [ "${#1}" -le 9 ]; }
in_range() { is_int "$1" && [ "$((10#$1))" -ge "$2" ] && [ "$((10#$1))" -le "$3" ]; }   # VALUE MIN MAX
is_v4() {
  local o ip=$1 re='^[0-9]{1,3}(\.[0-9]{1,3}){3}$'
  [[ $ip =~ $re ]] || return 1
  local IFS=.
  for o in $ip; do [ "$((10#$o))" -le 255 ] || return 1; done
}
is_v6() {
  local a=$1 g n=0 re='^[0-9A-Fa-f:.]+$' hex='^[0-9A-Fa-f]{1,4}$' dc=0 two
  [[ $a == *:* ]] && [[ $a =~ $re ]] || return 1
  case $a in *:::*|:[!:]*|*[!:]:) return 1 ;; esac
  two=${a//::/X}; case $two in *X*X*) return 1 ;; *X*) dc=1 ;; esac
  if [[ $a == *.* ]]; then      # ::ffff:192.0.2.1 — the dotted tail stands for two groups
    is_v4 "${a##*:}" || return 1
    a=${a%"${a##*:}"}0:0
  fi
  local IFS=:
  set -- $a
  for g in "$@"; do
    [ -n "$g" ] || continue
    [[ $g =~ $hex ]] || return 1
    n=$((n + 1))
  done
  if [ "$dc" = 1 ]; then [ "$n" -le 7 ]; else [ "$n" -eq 8 ]; fi
}
is_cidr() {   # an IPv4 or IPv6 address, with or without /prefix
  local a=${1%%/*} p=
  case $1 in */) return 1 ;; */*) p=${1#*/} ;; esac
  if is_v4 "$a"; then [ -z "$p" ] || { is_int "$p" && [ "$p" -le 32 ]; }
  elif is_v6 "$a"; then [ -z "$p" ] || { is_int "$p" && [ "$p" -le 128 ]; }
  else return 1; fi
}
is_hostname() {
  local re='^[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?(\.[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?)*$'
  [[ $1 =~ $re ]] && [ "${#1}" -le 253 ]
}
cfg_list() {   # a comma-separated value, one trimmed non-empty item per line
  printf '%s\n' "$1" | tr ',' '\n' | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' -e '/^$/d'
}
cfg_get() { sed -n "s/^$1=//p" "$CFG_TMP/parsed" | tail -1; }

# One rule per key, the same ones the core applies (SPECS in crates/elasticpro-core/src/settings.rs).
# tools/unit/settings-parity.test.mjs fails when the two drift, so change both together.
#   KEY bool | KEY int MIN MAX | KEY enum a,b,c | KEY text | KEY deploy (this script's own key)
# bool and enum compare case-insensitively, as the core does.
CFG_RULES='
TRUSTED_PROXIES text
PROXY_AUTH_HEADER bool
PUBLIC_URL text
FRAME_ANCESTORS text
ZABBIX_URL text
ZABBIX_API_URL text
ZABBIX_ALLOWED_SOURCES text
ZABBIX_SYNC_SECONDS int 30 86400
ZABBIX_VERIFY_TLS bool
ZABBIX_CLUSTER_TEMPLATE text
ZABBIX_SCOPE_USERS_BY_GROUP bool
ZABBIX_USE_ELASTICPRO_CREDENTIALS bool
ZABBIX_CREATE_HOSTS bool
ZABBIX_HOST_GROUP text
ZABBIX_METRICS_HOST text
ACTIVITY_LOG text
ACTIVITY_LOG_MAX_MB int 1 100000
ACTIVITY_LOG_KEEP int 0 1000
ACTIVITY_LOG_STDOUT bool
ACTIVITY_LOG_FAIL enum open,closed
COMPLIANCE_MODE enum off,strict
ALLOWED_CLUSTER_CIDRS text
BACKUP_EXPORT_DIR text
NOTIFY_DAYS int 1 3650
LOG_LEVEL enum error,warn,info,debug,trace
POLL_HEALTH_SECONDS int 180 300
POLL_CONCURRENCY int 1 256
POLL_MIN_GAP_SECONDS int 30 600
POLL_PLAY_HEALTH_SECONDS int 60 3600
POLL_PLAY_LIFECYCLE_SECONDS int 900 86400
POLL_PLAY_SNAPSHOTS_SECONDS int 600 86400
POLL_PLAY_INDICES_SECONDS int 300 86400
POLL_PLAY_NODES_SECONDS int 60 3600
POLL_PLAY_DELAY_FULL_SECONDS int 1800 86400
POLL_PLAY_DELAY_LATE_SECONDS int 300 7200
ES_CONCURRENCY int 1 1024
ES_PER_CLUSTER int 1 1024
ES_PER_JUMP_HOST int 1 1024
ES_BACKGROUND_RESERVE int 0 1023
ES_QUEUE_MAX int 0 100000
ES_QUEUE_PER_USER int 1 100000
ES_QUEUE_WAIT_MS int 100 600000
ES_MAX_TIMEOUT_MS int 1000 600000
ES_READ_CACHE_SECONDS int 0 300
ES_READ_CACHE_MB int 0 65536
ES_MAX_RESPONSE_MB int 1 4096
ES_MAX_FLEET_RESPONSE_MB int 1 4096
ES_TASK_REAPER enum off,orphans,overdue
ES_TASK_MAX_SECONDS int 30 86400
ZABBIX_CONCURRENCY int 1 64
CACHE_MB int 1 1048576
HOUSEKEEPING_MINUTES int 0 10080
HOUSEKEEPING_CACHE_DAYS int 1 3650
HOUSEKEEPING_DRY_RUN bool
SESSION_IDLE_DAYS int 0 3650
PROXY_AUTH_GROUPS_HEADER text
PROXY_AUTH_ROLE_MAP text
PROXY_AUTH_DEFAULT_ROLE enum user,guest,none
PROXY_AUTH_REVALIDATE_MINUTES int 1 1440
LOCAL_LOGIN enum on,break-glass-only
SESSION_IDLE_HOURS int 0 87600
SESSION_MAX_HOURS int 1 8760
PASSWORD_MIN_LENGTH int 14 128
PASSWORD_HISTORY int 0 24
PASSWORD_MAX_DAYS int 0 3650
TOKEN_MAX_DAYS int 1 3650
ACTIVITY_LOG_KEEP_DAYS int 0 3650
HISTORY_STORE_WRITES bool
UI_READ_ONLY bool
UI_AUTO_REFRESH bool
UI_REFRESH_SECONDS int 5 3600
UI_REQUEST_TIMEOUT_MS int 1000 600000
UI_DISK_WARN_PERCENT int 1 100
UI_DISK_HIGH_PERCENT int 1 100
UI_DISK_CRIT_PERCENT int 1 100
UI_SNAPSHOT_STALE_HOURS int 1 2160
UI_LOG_INDEX_PATTERN text
UI_TIME_FIELD text
UI_TLS enum auto,system,insecure
UI_LIVE_REDRAW enum pending,live,manual
UI_DEFAULT_SCOPE enum last-selected,all
UI_ROWS_PER_PAGE int 5 1000
UI_MAX_LOG_ROWS int 10 10000
UI_VOLUME_INDEX_FORMAT text
UI_VOLUME_INDEX_PATTERN text
UI_VOLUME_DAY_FROM enum name,time
UI_VOLUME_TIME_FIELD text
UI_VOLUME_TAG_FIELDS text
UI_VOLUME_FORWARDER_FIELDS text
UI_VOLUME_HOST_FIELDS text
UI_VOLUME_IP_FIELDS text
UI_VOLUME_EVENT_SIZE_FIELD text
UI_VOLUME_SUB_SIZE_FIELD text
UI_VOLUME_EXTRA_NAME text
UI_VOLUME_EXTRA_FIELDS text
UI_VOLUME_SIZE_BASIS enum primary,total,eventSize
UI_VOLUME_TOP_VALUES int 5 100
UI_VOLUME_KEEP_MONTHS int 1 36
UI_VOLUME_COLLECT_AT text
UI_VOLUME_BACKFILL_DAYS int 0 366
UI_VOLUME_BACKFILL_PER_RUN int 1 31
UI_SMTP_HOST text
UI_SMTP_PORT int 1 65535
UI_SMTP_SECURITY enum starttls,tls,none
UI_SMTP_USER text
UI_SMTP_PASSWORD_FILE text
UI_SMTP_FROM text
UI_REPORT_TO text
UI_REPORT_SCHEDULE enum monthly,weekly,daily,manual
UI_REPORT_AT text
UI_REPORT_SHEETS text
UI_REPORT_INDICES_TO text
UI_REPORT_INDICES_SCHEDULE enum monthly,weekly,daily,manual
UI_REPORT_INDICES_AT text
UI_REPORT_HOSTS_TO text
UI_REPORT_HOSTS_SCHEDULE enum monthly,weekly,daily,manual
UI_REPORT_HOSTS_AT text
UI_REPORT_LOGDELAY_TO text
UI_REPORT_LOGDELAY_SCHEDULE enum monthly,weekly,daily,hourly,manual
UI_REPORT_LOGDELAY_AT text
UI_REPORT_HOSTS_FIELDS text
UI_REPORT_HOSTS_MAX_PAGES int 1 100000
UI_REPORT_HOSTS_KEEP_MONTHS int 1 13
UI_REPORT_HOSTS_REQUEST_TIMEOUT_S int 10 600
UI_REPORT_HOSTS_PAGE_PAUSE_MS int 0 10000
UI_REPORT_HOSTS_MAX_MINUTES int 5 1440
UI_REPORT_CLIENT_ID_FIELD text
UI_REPORT_BRANCH_FIELD text
UI_REPORT_BRANCH_DEFAULT text
UI_REPORT_MAIL_MAX_MB int 1 100
UI_REPORT_CONCURRENCY_START int 1 8
UI_REPORT_CONCURRENCY_MAX int 1 8
UI_REPORT_PAGE_TARGET_MS int 100 120000
UI_REPORT_CLUSTERS_AT_ONCE int 1 8
REPORT_CPU_SLOTS int 1 2
UI_PLAY_ENABLED bool
UI_PLAY_DELAY_YELLOW_MIN int 1 1440
UI_PLAY_DELAY_RED_MIN int 1 1440
UI_PLAY_NODE_EXPECTED enum seen24h,pinned
UI_PLAY_NODE_CHECK_SECONDS int 10 3600
UI_PLAY_EXCLUDE text
LISTEN_PORT deploy
ALLOWED_DOMAINS deploy
ALLOWED_UI_IPS deploy
RATE_EXEMPT_IPS deploy
CORE_MEM_LIMIT deploy
LISTEN_ADDR deploy
SNI_STRICT deploy
LOGSHIP_TARGET deploy
LOGSHIP_TLS_VERIFY deploy
OIDC_ISSUER_URL deploy
OIDC_CLIENT_ID deploy
OIDC_REDIRECT_URL deploy
OIDC_EMAIL_DOMAINS deploy
OIDC_GROUPS_CLAIM deploy
'

# Prints what is wrong with VALUE for KEY and returns 1, or returns 0. First the table above
# (what the core also enforces), then what only this script checks.
cfg_check() {
  local k=$1 v=$2 item rule kind a b lower
  if [[ $v == *[[:cntrl:]]* ]]; then echo "contains a control character"; return 1; fi
  rule=$(printf '%s\n' "$CFG_RULES" | awk -v k="$k" '$1 == k { print; exit }')
  if [ -n "$rule" ]; then
    read -r _ kind a b <<< "$rule"
    lower=$(printf '%s' "$v" | tr 'A-Z' 'a-z')
    case $kind in
      bool) case $lower in true|false) ;; *) echo "must be true or false"; return 1 ;; esac ;;
      int)  in_range "$v" "$a" "$b" || { echo "must be a whole number from $a to $b"; return 1; } ;;
      enum) case ",$(printf '%s' "$a" | tr 'A-Z' 'a-z')," in *",$lower,"*) ;; *) echo "must be one of: ${a//,/, }"; return 1 ;; esac ;;
    esac
  fi
  case $k in
    LISTEN_PORT) in_range "$v" 1 65535 || { echo "must be a port number, 1-65535"; return 1; } ;;
    ALLOWED_UI_IPS|RATE_EXEMPT_IPS|TRUSTED_PROXIES|ZABBIX_ALLOWED_SOURCES)
      while IFS= read -r item; do
        is_cidr "$item" || { echo "\"$item\" is not an IPv4/IPv6 address or CIDR (e.g. 10.0.0.0/8, 192.0.2.5, fd00::/8)"; return 1; }
      done < <(cfg_list "$v") ;;
    ALLOWED_DOMAINS)
      while IFS= read -r item; do
        is_hostname "$item" || is_v4 "$item" || is_v6 "$item" || { echo "\"$item\" is not a host name or an IP address"; return 1; }
      done < <(cfg_list "$v") ;;
    CORE_MEM_LIMIT) [[ $v =~ ^[0-9]+[bBkKmMgG]?$ ]] || { echo "must be a size such as 2g or 512m"; return 1; } ;;
    # 0.3.113. These go into .env or an nginx / fluent-bit file, where $, quotes and ; mean something.
    LISTEN_ADDR) is_v4 "$v" || { echo "must be one IPv4 address of this host (e.g. 10.0.0.5); empty = every address"; return 1; } ;;
    SNI_STRICT|LOGSHIP_TLS_VERIFY)
      case $(printf '%s' "$v" | tr 'A-Z' 'a-z') in true|false) ;; *) echo "must be true or false"; return 1 ;; esac ;;
    LOGSHIP_TARGET|OIDC_ISSUER_URL|OIDC_REDIRECT_URL|OIDC_CLIENT_ID|OIDC_EMAIL_DOMAINS|OIDC_GROUPS_CLAIM)
      case $v in *[\$\`\"\'\;{}\\[:space:]]*) echo "must not contain spaces, \$, \`, quotes, ;, { } or \\"; return 1 ;; esac
      case $k in
        LOGSHIP_TARGET)
          [[ $v =~ ^syslog\+(tcp|udp|tls)://[A-Za-z0-9.-]+:[0-9]{1,5}$ ]] || [[ $v =~ ^https://[A-Za-z0-9.-]+(:[0-9]{1,5})?(/.*)?$ ]] \
            || { echo "must be syslog+tls://host:port (or syslog+tcp://, syslog+udp://) or https://host[:port]/path"; return 1; } ;;
        OIDC_ISSUER_URL|OIDC_REDIRECT_URL) [[ $v =~ ^https://[^/]+ ]] || { echo "must be an https:// URL"; return 1; } ;;
      esac ;;
    PUBLIC_URL|ZABBIX_URL|ZABBIX_API_URL)
      [[ $v =~ ^https?://[^[:space:]]+$ ]] || { echo "must be a URL starting with http:// or https://"; return 1; } ;;
    # The same two rules the core applies (settings.rs check_text).
    UI_VOLUME_INDEX_FORMAT)
      case $v in
        *YYYY.MM.DD*YYYY.MM.DD*) echo "must contain YYYY.MM.DD once"; return 1 ;;
        *'*'*YYYY.MM.DD*|*YYYY.MM.DD*'*'*) ;;
        *) echo "must contain * (the source) and YYYY.MM.DD (the day), e.g. logstash-*-YYYY.MM.DD"; return 1 ;;
      esac
      case $v in *[[:space:],/\\?#\"\<\>\|]*) echo "must be one index pattern: no spaces, commas or slashes"; return 1 ;; esac ;;
    # The core's rule (volume::settings::index_pattern_problem), its usual cases: comma-separated
    # patterns, none empty, no spaces, slashes, quotes, ?, #, <, >, | or :, none starting with _ or +.
    UI_VOLUME_INDEX_PATTERN)
      item=$(printf '%s' "$v" | sed -E 's/[[:space:]]*,[[:space:]]*/,/g; s/^[[:space:]]+//; s/[[:space:]]+$//')
      case $item in *[[:space:]/\\?#\"\<\>\|:]*) echo "no spaces, slashes, quotes, ?, #, <, >, | or :, e.g. logstash-*,app-*"; return 1 ;; esac
      case ",$item," in *,,*) echo "has an empty pattern between commas"; return 1 ;; *,_*|*,+*|,-*) echo "a pattern cannot start with _ or +, and the first cannot be an exclusion (-)"; return 1 ;; esac ;;
    UI_VOLUME_TIME_FIELD)
      case $v in *[[:space:],\"*]*) echo "must be one field name, e.g. @timestamp"; return 1 ;; esac ;;
    UI_VOLUME_COLLECT_AT|UI_REPORT_AT|UI_REPORT_INDICES_AT|UI_REPORT_HOSTS_AT|UI_REPORT_LOGDELAY_AT)
      [[ $v =~ ^([01][0-9]|2[0-3]):[0-5][0-9]$ ]] || { echo "must be a time of day HH:MM, 00:00 to 23:59"; return 1; } ;;
    UI_PLAY_EXCLUDE)
      [ -n "$(cfg_list "$v")" ] || { echo "names no cluster id"; return 1; } ;;
    # The core checks these properly (settings.rs check_text); here, the mistakes worth
    # catching before a deploy: a URL for a host, a list that is not addresses.
    UI_SMTP_HOST)
      [[ $v =~ ^[^[:space:]/@?#]+$ ]] || { echo "must be a host name or an address, without a scheme or a path"; return 1; } ;;
    UI_SMTP_FROM)
      [[ $v == *@* ]] || { echo "must be a mail address, e.g. ElasticPro <elasticpro@example.com>"; return 1; } ;;
    UI_REPORT_CLIENT_ID_FIELD|UI_REPORT_BRANCH_FIELD)
      case $v in *[[:space:],\"*]*) echo "must be one field name, e.g. ClientID"; return 1 ;; esac ;;
    UI_REPORT_HOSTS_FIELDS)
      [ -n "$(cfg_list "$v")" ] || { echo "names no field"; return 1; }
      case $v in *[\"*]*) echo "field names only: no quotes or *"; return 1 ;; esac ;;
    UI_REPORT_TO|UI_REPORT_INDICES_TO|UI_REPORT_HOSTS_TO)
      while IFS= read -r item; do
        [[ $item == *?@?* ]] || { echo "\"$item\" is not a mail address"; return 1; }
      done < <(cfg_list "$v") ;;
    UI_REPORT_SHEETS)
      while IFS= read -r item; do
        case $item in daily|monthly|breakdown) ;; *) echo "\"$item\" is not one of: daily, monthly, breakdown"; return 1 ;; esac
      done < <(cfg_list "$v") ;;
  esac
  return 0
}

# Reads $1 into $CFG_TMP/parsed as KEY=VALUE lines, and reports EVERY problem before failing:
# a settings file that is wrong in three places should not take three runs to fix.
config_validate() {
  local src=$1 line n=0 key val msg errs=0 seen=" " known
  [ -n "$CFG_TMP" ] || CFG_TMP=$(mktemp -d)
  : > "$CFG_TMP/parsed"
  known=" $(LC_ALL=C sed -e "1s/^$BOM//" "$CONFIG_EXAMPLE" | sed -n 's/^\([A-Z][A-Z0-9_]*\)=.*/\1/p' | tr '\n' ' ')"
  while IFS= read -r line || [ -n "$line" ]; do
    n=$((n + 1))
    line=${line%$'\r'}
    [ "$n" != 1 ] || line=${line#"$BOM"}    # an editor's UTF-8 BOM; the core skips it too
    line=$(printf '%s' "$line" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')
    case $line in ''|'#'*) continue ;; esac
    if ! [[ $line =~ ^[A-Za-z_][A-Za-z0-9_]*[[:space:]]*= ]]; then
      say "  ✗ $CONFIG line $n: not KEY=VALUE: $line" >&2; errs=$((errs + 1)); continue
    fi
    key=$(printf '%s' "${line%%=*}" | sed 's/[[:space:]]*$//')
    val=$(printf '%s' "${line#*=}" | sed 's/^[[:space:]]*//')
    case $val in    # the core takes one pair of matching quotes off a value
      \"*\"|\'*\') [ "${#val}" -lt 2 ] || val=${val:1:${#val}-2} ;;
    esac
    val=$(printf '%s' "$val" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')
    case " $RETIRED_CONFIG_KEYS " in
      *" $key "*) [ -z "$val" ] || say "  ! $CONFIG line $n: $key is no longer used, ignored" >&2; continue ;;
    esac
    case $known in
      *" $key "*) ;;
      *) say "  ! $CONFIG line $n: unknown key $key — ignored (see $CONFIG_EXAMPLE for the keys)" >&2; continue ;;
    esac
    case $seen in *" $key "*) say "  ✗ $CONFIG line $n: $key is set twice" >&2; errs=$((errs + 1)); continue ;; esac
    seen="$seen$key "
    if [ -n "$val" ] && ! msg=$(cfg_check "$key" "$val"); then
      say "  ✗ $CONFIG line $n: $key=$val — $msg" >&2; errs=$((errs + 1)); continue
    fi
    printf '%s=%s\n' "$key" "$val" >> "$CFG_TMP/parsed"
  done < "$src"
  # A password from config.txt goes only to a mail server config.txt names (the core drops
  # the password file without the host, settings.rs parse — the same rule).
  if grep -q '^UI_SMTP_PASSWORD_FILE=.' "$CFG_TMP/parsed" && ! grep -q '^UI_SMTP_HOST=.' "$CFG_TMP/parsed"; then
    say "  ✗ $CONFIG: UI_SMTP_PASSWORD_FILE needs UI_SMTP_HOST — a password from config.txt goes only to a mail server config.txt names" >&2
    errs=$((errs + 1))
  fi
  # Single sign-on (0.3.113): nginx asks oauth2-proxy who the person is and hands the core the
  # answer in X-Auth-User and X-Auth-Groups. The core takes them only with PROXY_AUTH_HEADER=true,
  # and only from nginx, which it trusts by its compose name (TRUSTED_PROXIES is not needed, and
  # must not name the internal network: every container on it could then name a person). Half a
  # setup would either sign nobody in or sign people in by a name nobody verified.
  local pah; pah=$(cfg_get PROXY_AUTH_HEADER | tr 'A-Z' 'a-z')
  if grep -q '^OIDC_ISSUER_URL=.' "$CFG_TMP/parsed"; then
    for key in OIDC_CLIENT_ID OIDC_REDIRECT_URL; do
      grep -q "^$key=." "$CFG_TMP/parsed" && continue
      say "  ✗ $CONFIG: OIDC_ISSUER_URL needs $key" >&2
      errs=$((errs + 1))
    done
    # true: single sign-on. false: break-glass (docs/OIDC.md) — nginx stops asking the identity
    # provider and the core stops believing X-Auth-User, so a flagged local administrator can
    # sign in with the password form while the provider is down; the OIDC_* settings stay here.
    case $pah in
      true|false) ;;
      *) say "  ✗ $CONFIG: OIDC_ISSUER_URL needs PROXY_AUTH_HEADER=true (the core takes the person nginx names in X-Auth-User) — or false, the break-glass step (docs/OIDC.md)" >&2; errs=$((errs + 1)) ;;
    esac
    if [ "$pah" = true ]; then
      # Identity-provider mode: the groups (and with them the role) come from X-Auth-Groups, the
      # header nginx fills from what oauth2-proxy verified. Without it the core falls back to the
      # older mode, where the name must already be a local account.
      [ "$(cfg_get PROXY_AUTH_GROUPS_HEADER | tr 'A-Z' 'a-z')" = x-auth-groups ] \
        || { say "  ✗ $CONFIG: OIDC_ISSUER_URL needs PROXY_AUTH_GROUPS_HEADER=X-Auth-Groups (the header nginx puts the verified groups in — docs/OIDC.md)" >&2; errs=$((errs + 1)); }
      [ -s secrets/oidc/client_secret ] || { say "  ✗ $CONFIG: OIDC_ISSUER_URL needs the identity provider's client secret in deploy/secrets/oidc/client_secret" >&2; errs=$((errs + 1)); }
    fi
  elif [ "$pah" = true ]; then
    # nginx sends X-Auth-User empty unless single sign-on is on, so the core would let nobody in
    # by the header and refuse every password sign-in: only API tokens would still work.
    say "  ✗ $CONFIG: PROXY_AUTH_HEADER=true needs OIDC_ISSUER_URL (single sign-on) — without it nginx always sends X-Auth-User empty and nobody could sign in. Set OIDC_ISSUER_URL, or PROXY_AUTH_HEADER=false (deploy/PRODUCTION.md, Single sign-on)" >&2
    errs=$((errs + 1))
  fi
  [ "$errs" = 0 ] || fail "$errs problem(s) in $CONFIG — nothing was changed"
}

# The text of one include file, from the list under KEY; nothing when the list is empty.
render_fragment() {   # DIR KEY
  local dir=$1 val item
  val=$(cfg_get "$2")
  [ -n "$val" ] || return 0
  printf '%s\n' "$FRAGMENT_HEADER"
  case $dir in
    allow-ui)
      # The whole address space, as halves: geo's `default 1;` already is 0.0.0.0/0, and a
      # second /0 would only be a duplicate. Listed addresses are more specific, so they win.
      printf '%s\n' '0.0.0.0/1 0;' '128.0.0.0/1 0;' '::/1 0;' '8000::/1 0;'
      while IFS= read -r item; do printf '%s 1;\n' "$item"; done < <(cfg_list "$val") ;;
    allow-host)
      while IFS= read -r item; do
        item=$(printf '%s' "$item" | tr 'A-Z' 'a-z')    # nginx hands $host over in lower case
        if is_v6 "$item"; then printf '"%s" 1;\n"[%s]" 1;\n' "$item" "$item"; else printf '%s 1;\n' "$item"; fi
      done < <(cfg_list "$val")
      printf '%s\n' '~^ 0;' ;;     # whatever is not listed (exact names are tried first)
    rate-exempt)
      while IFS= read -r item; do printf '%s 1;\n' "$item"; done < <(cfg_list "$val") ;;
  esac
}

# --- 0.3.113: the SNI default server, single sign-on, log shipping ---------------------------------
# More files config.txt renders, under nginx/ (the edge reads them) or logship/ (the log
# forwarder does). Each is written only when it should exist and removed when it should not.
EXTRA_FILES="allow-host/config-txt.names allow-host/config-txt.server auth/oidc-server.inc auth/oidc-ui.inc auth/oidc-api.inc auth/headers-server.inc"
LOGSHIP_CONF=logship/fluent-bit.conf
# ALLOWED_DOMAINS lists names only (no IP address: a browser opening https://<IP> sends no name in
# the TLS hello, SNI) and SNI_STRICT is not false: a TLS hello for any other name, or for none, is
# refused before a certificate is shown (CIS nginx 4.1.x, a default server that rejects).
sni_names_only() {
  local item v; v=$(cfg_get ALLOWED_DOMAINS)
  [ -n "$v" ] || return 1
  [ "$(cfg_get SNI_STRICT | tr 'A-Z' 'a-z')" != false ] || return 1
  while IFS= read -r item; do
    ! is_v4 "$item" && ! is_v6 "$item" && is_hostname "$item" || return 1
  done < <(cfg_list "$v")
}
# Single sign-on in force: OIDC_ISSUER_URL set and PROXY_AUTH_HEADER=true (config_validate allows
# only true or false with it). false with the OIDC_* settings kept is break-glass (docs/OIDC.md):
# no auth_request in nginx, no oauth2-proxy, the password form for flagged administrators. The one
# definition: the nginx include files, the oidc profile and the messages all ask this.
oidc_on() { [ -n "$(cfg_get OIDC_ISSUER_URL)" ] && [ "$(cfg_get PROXY_AUTH_HEADER | tr 'A-Z' 'a-z')" = true ]; }
oidc_break_glass() { [ -n "$(cfg_get OIDC_ISSUER_URL)" ] && ! oidc_on; }
render_extra() {   # REL — the text of nginx/REL; nothing when it should not exist
  local item
  case $1 in
    allow-host/config-txt.names)
      sni_names_only || return 0
      printf '%s\nserver_name' "$FRAGMENT_HEADER"
      while IFS= read -r item; do printf ' %s' "$(printf '%s' "$item" | tr 'A-Z' 'a-z')"; done < <(cfg_list "$(cfg_get ALLOWED_DOMAINS)")
      printf ';\n' ;;
    allow-host/config-txt.server)
      sni_names_only || return 0
      printf '%s\n' "$FRAGMENT_HEADER" \
        '# Any TLS hello that names none of ALLOWED_DOMAINS (or no name at all) is refused here.' \
        'server {' '  listen 8443 ssl default_server;' '  http2 on;' '  ssl_reject_handshake on;' '  return 421;' '}' ;;
    auth/oidc-server.inc)
      oidc_on || return 0
      # A variable upstream is looked up per request (resolver in nginx.conf), so nginx starts
      # and serves the sign-in error even while oauth2-proxy is down.
      # A location with its own proxy_set_header inherits none from the server, hence the full list.
      # /oauth2/auth has NO exemption: every browser request, whatever Authorization it carries,
      # is checked by oauth2-proxy. The one way past it is @bridge_token below, for /bridge only.
      printf '%s\n' "$FRAGMENT_HEADER" \
        'location /oauth2/ {' \
        '  set $ep_oidc oauth2-proxy:4180;' \
        '  proxy_pass http://$ep_oidc;' \
        '  proxy_set_header Host $host;' \
        '  proxy_set_header X-Real-IP $remote_addr;' \
        '  proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;' \
        '  proxy_set_header X-Forwarded-Proto https;' \
        '  proxy_set_header X-Forwarded-Host $host;' \
        '}' \
        'location = /oauth2/auth {' \
        '  internal;' \
        '  set $ep_oidc oauth2-proxy:4180;' \
        '  proxy_pass http://$ep_oidc/oauth2/auth;' \
        '  proxy_pass_request_body off;' \
        '  proxy_set_header Content-Length "";' \
        '  proxy_set_header Host $host;' \
        '  proxy_set_header X-Real-IP $remote_addr;' \
        '  proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;' \
        '  proxy_set_header X-Forwarded-Proto https;' \
        '  proxy_set_header X-Forwarded-Host $host;' \
        '  proxy_set_header X-Forwarded-Uri $request_uri;' \
        '}' \
        '# Back to the start page after signing in: a fixed path, never a value from the request.' \
        'location @oidc_sign_in {' \
        '  return 302 /oauth2/start?rd=%2F;' \
        '}' \
        '# /bridge with an ElasticPro API token ($ep_api_token: exactly "Bearer elasticpro_" and 64' \
        '# hex digits, nginx.conf): no identity-provider sign-in, but no browser session either. The' \
        '# Cookie never reaches the core and no Set-Cookie comes back, so the token is the only' \
        '# identity: the core accepts it or refuses the request, and LOGIN cannot mint a session here.' \
        'location @bridge_token {' \
        '  limit_req zone=bridge burst=2000 nodelay;' \
        '  proxy_pass http://core;' \
        '  proxy_read_timeout 120s;' \
        '  proxy_http_version 1.1;' \
        '  proxy_set_header Connection "";' \
        '  proxy_set_header Host $host;' \
        '  proxy_set_header X-Real-IP $remote_addr;' \
        '  proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;' \
        '  proxy_set_header X-Forwarded-Proto https;' \
        '  proxy_set_header X-Request-ID $request_id;' \
        '  proxy_set_header X-Auth-User "";' \
        '  proxy_set_header X-Auth-Groups "";' \
        '  proxy_set_header X-Forwarded-Groups "";' \
        '  proxy_set_header X-Forwarded-User "";' \
        '  proxy_set_header X-Forwarded-Email "";' \
        '  proxy_set_header X-Forwarded-Preferred-Username "";' \
        '  proxy_set_header X-Auth-Request-User "";' \
        '  proxy_set_header X-Auth-Request-Email "";' \
        '  proxy_set_header X-Auth-Request-Groups "";' \
        '  proxy_set_header X-Auth-Request-Preferred-Username "";' \
        '  proxy_set_header X-Remote-User "";' \
        '  proxy_set_header Remote-User "";' \
        '  include /etc/nginx/auth/headers-*.inc;' \
        '  proxy_set_header Cookie "";' \
        '  proxy_hide_header X-Auth-User;' \
        '  proxy_hide_header X-Auth-Groups;' \
        '  proxy_hide_header Set-Cookie;' \
        '}' ;;
    auth/oidc-ui.inc|auth/oidc-api.inc)
      oidc_on || return 0
      printf '%s\n' "$FRAGMENT_HEADER"
      # /bridge only: a request with an API token goes to @bridge_token (above) before the sign-in
      # check. Pages and the event stream never: every person signs in at the identity provider.
      if [ "$1" = auth/oidc-api.inc ]; then
        printf '%s\n' 'error_page 418 = @bridge_token;' 'if ($ep_api_token) { return 418; }'
      fi
      printf '%s\n' \
        'auth_request /oauth2/auth;' \
        'auth_request_set $ep_auth_user $upstream_http_x_auth_request_email;' \
        'auth_request_set $ep_auth_groups $upstream_http_x_auth_request_groups;'
      # /bridge answers its 401 itself (@bridge_unauth, nginx.conf), as JSON.
      [ "$1" = auth/oidc-api.inc ] || printf '%s\n' 'error_page 401 = @oidc_sign_in;' ;;
    auth/headers-server.inc)
      # The groups header the core reads (PROXY_AUTH_GROUPS_HEADER), when it is not one nginx.conf
      # already sets: it gets the verified groups (empty without single sign-on), never the client's.
      local h; h=$(cfg_get PROXY_AUTH_GROUPS_HEADER)
      [ -n "$h" ] || return 0
      if ! [[ $h =~ ^[A-Za-z0-9-]+$ ]]; then say "  ! PROXY_AUTH_GROUPS_HEADER=$h is not a header name — nginx does not set it" >&2; return 0; fi
      case $(printf '%s' "$h" | tr 'A-Z' 'a-z') in
        x-auth-groups) return 0 ;;   # nginx.conf sends the verified groups there already
        x-auth-user|x-forwarded-groups|x-forwarded-user|x-forwarded-email|x-forwarded-preferred-username|x-auth-request-user|x-auth-request-email|x-auth-request-groups|x-auth-request-preferred-username|x-remote-user|remote-user)
          say "  ! PROXY_AUTH_GROUPS_HEADER=$h: nginx always sends that header empty (a client could set it) — set PROXY_AUTH_GROUPS_HEADER=X-Auth-Groups, where nginx puts the verified groups" >&2
          return 0 ;;
      esac
      printf '%s\n' "$FRAGMENT_HEADER" "proxy_set_header $h \$ep_auth_groups;" ;;
  esac
}
# The log forwarder's config (the logship profile): the activity log, tailed from where it stopped
# (the position is kept in the logship-state volume, so a restart neither loses nor repeats
# lines), buffered on disk while the target is away, sent as RFC 5424 syslog or JSON lines.
render_logship() {
  local v verify mode hp host port uri
  v=$(cfg_get LOGSHIP_TARGET); [ -n "$v" ] || return 0
  verify=On; [ "$(cfg_get LOGSHIP_TLS_VERIFY | tr 'A-Z' 'a-z')" != false ] || verify=Off
  printf '%s\n' "$FRAGMENT_HEADER" \
    '[SERVICE]' '    Flush                     5' '    Log_Level                 info' \
    '    storage.path              /state/buffer' '    storage.sync              normal' \
    '    storage.backlog.mem_limit 16M' \
    '[INPUT]' '    Name              tail' '    Tag               elasticpro.activity' \
    '    Path              /app/activity/activity.jsonl' '    DB                /state/tail.db' \
    '    Read_From_Head    On' '    Rotate_Wait       30' '    Refresh_Interval  10' \
    '    Skip_Long_Lines   On' '    storage.type      filesystem'
  case $v in
    syslog+*)
      mode=${v#syslog+}; mode=${mode%%://*}; hp=${v#*://}; host=${hp%:*}; port=${hp##*:}
      printf '%s\n' '[OUTPUT]' '    Name                   syslog' '    Match                  *' \
        "    Host                   $host" "    Port                   $port" "    Mode                   $mode" \
        '    Syslog_Format          rfc5424' '    Syslog_Message_Key     log' \
        '    Syslog_Hostname_Preset elasticpro' '    Syslog_Appname_Preset  elasticpro-activity' \
        '    Retry_Limit            no_limits' '    storage.total_limit_size 512M'
      [ "$mode" != tls ] || printf '%s\n' '    tls                    On' "    tls.verify             $verify" ;;
    https://*)
      hp=${v#https://}; uri=/
      case $hp in */*) uri=/${hp#*/}; hp=${hp%%/*} ;; esac
      host=${hp%:*}; port=443; case $hp in *:*) port=${hp##*:} ;; esac
      printf '%s\n' '[OUTPUT]' '    Name         http' '    Match        *' \
        "    Host         $host" "    Port         $port" "    URI          $uri" \
        '    Format       json_lines' '    json_date_key false' \
        '    tls          On' "    tls.verify   $verify" \
        '    Retry_Limit  no_limits' '    storage.total_limit_size 512M' ;;
  esac
}
# Adds (on) or takes out (off) one profile in .env COMPOSE_PROFILES. 0 when that changed it.
profile_set() {   # NAME on|off
  local cur new p; cur=$(env_get COMPOSE_PROFILES); new=
  for p in ${cur//,/ }; do [ "$p" = "$1" ] || new="${new:+$new,}$p"; done
  [ "$2" = off ] || new="${new:+$new,}$1"
  [ "$new" != "$cur" ] || return 1
  if [ -n "$new" ]; then env_set COMPOSE_PROFILES "$new"; else env_del COMPOSE_PROFILES; fi
}
has_service() { grep -Eq "^  $1:[[:space:]]*(#.*)?\$" "$COMPOSE"; }
# A secret file only its owner and this install's group read (0440); made when missing.
secret_file() {   # PATH — made with a random value when missing
  [ ! -s "$1" ] || return 0
  [ "$DRY" != 1 ] || { say "  would: make $1 (random, 0440)"; return 0; }
  mkdir -p "$(dirname "$1")"; chmod 0750 "$(dirname "$1")"
  ( umask 077; openssl rand -hex 16 | tr -d '\n' > "$1" ) || fail "could not make $1 (openssl)"
  group_own "$1"; chmod 0440 "$1"
}

nginx_running() { docker compose ps --status running --format '{{.Service}}' 2>/dev/null | grep -qx nginx; }

# The host of a URL, lower case, without port or brackets; nothing when it has none.
url_host() { printf '%s' "$1" | sed -E 's#^[A-Za-z][A-Za-z0-9+.-]*://##; s#[/?\#].*$##; s#^.*@##; /^\[/!s#:[0-9]+$##; s#^\[([^]]*)\].*$#\1#' | tr 'A-Z' 'a-z'; }
# Settings that are valid but probably not what was meant: said, never refused.
config_warnings() {
  local v h item listed
  if oidc_break_glass; then
    say "! break-glass: OIDC_ISSUER_URL is set but PROXY_AUTH_HEADER=false — single sign-on is off and the password form is open; set PROXY_AUTH_HEADER=true when the identity provider is back (docs/OIDC.md, Break-glass)"
  fi
  if [ "$(cfg_get LOCAL_LOGIN | tr 'A-Z' 'a-z')" = break-glass-only ]; then
    say "! LOCAL_LOGIN=break-glass-only: only a local administrator ticked Break-glass on the Accounts page can use the password form — without one, nobody can sign in when the identity provider is down (the core logs an error at every start while there is none; docs/OIDC.md, Break-glass)"
  fi
  # Strict SNI (ALLOWED_DOMAINS with names only) refuses a TLS hello for any other name, or for
  # none — the Zabbix server's calls (/sso/zabbix*, /zabbix/pair) included, which go to PUBLIC_URL.
  if sni_names_only && v=$(cfg_get PUBLIC_URL) && [ -n "$v" ]; then
    h=$(url_host "$v"); listed=0
    while IFS= read -r item; do [ "$(printf '%s' "$item" | tr 'A-Z' 'a-z')" != "$h" ] || listed=1; done < <(cfg_list "$(cfg_get ALLOWED_DOMAINS)")
    if is_v4 "$h" || is_v6 "$h"; then
      say "! PUBLIC_URL names an address ($h), but ALLOWED_DOMAINS lists names only, so a TLS hello without a name is refused: Zabbix (sign-in, pairing, /sso/zabbix*) cannot reach ElasticPro there. Use a name in PUBLIC_URL that is in ALLOWED_DOMAINS, or SNI_STRICT=false"
    elif [ "$listed" = 0 ]; then
      say "! PUBLIC_URL's host ($h) is not in ALLOWED_DOMAINS: with names only there, a TLS hello for it is refused — Zabbix (sign-in, pairing, /sso/zabbix*) cannot reach ElasticPro. Add it to ALLOWED_DOMAINS, or SNI_STRICT=false"
    fi
  fi
  # BACKUP_EXPORT_DIR is only a path inside the core: the share has to be mounted there.
  v=$(cfg_get BACKUP_EXPORT_DIR)
  if [ -n "$v" ] && ! { cat "$COMPOSE" docker-compose.override.yml 2>/dev/null || true; } | sed 's/[[:space:]]#.*//; s/^[[:space:]]*#.*//' | grep -F ":$v" >/dev/null; then
    say "! BACKUP_EXPORT_DIR=$v: no mount at that path in $COMPOSE or docker-compose.override.yml — mount the off-host share there for the core (deploy/PRODUCTION.md, Backups off this host), or the copies land nowhere"
  fi
}

# Brings config.txt into force. $1 = restart (also recreate the core, which reads config.txt
# only at start) or keep (a deploy that restarts it anyway). Validates first and changes
# nothing on any error. Nobody is signed out: sessions outlive a restart.
apply_config() {
  local mode=$1 src=$CONFIG_SRC spec dir key f old new changed="" relisten="" listen_new mem_new frag_changed=0 backups check rel nx xchanged="" oidc_off=0 logship_off=0 logship_changed=0
  say "== settings: $CONFIG"
  config_validate "$src"
  listen_new=$(cfg_get LISTEN_PORT); mem_new=$(cfg_get CORE_MEM_LIMIT)

  # What each include file should say now, next to what it says.
  backups=$CFG_TMP/previous; mkdir -p "$backups" "$CFG_TMP/next"
  for spec in $FRAGMENTS; do
    dir=${spec%%:*}; key=${spec#*:}
    f=nginx/$dir/$FRAGMENT_NAME
    render_fragment "$dir" "$key" > "$CFG_TMP/next/$dir"
    old=absent; new=absent
    [ ! -f "$f" ] || old=present
    [ ! -s "$CFG_TMP/next/$dir" ] || new=present
    if [ "$old" != "$new" ] || { [ "$new" = present ] && ! cmp -s "$f" "$CFG_TMP/next/$dir"; }; then
      changed="$changed $dir"; frag_changed=1
    fi
  done

  # The SNI default server and the names it answers to, and single sign-on (0.3.113).
  for rel in $EXTRA_FILES; do
    nx=$CFG_TMP/next/x-${rel//\//_}
    render_extra "$rel" > "$nx"
    f=nginx/$rel
    old=absent; new=absent
    [ ! -f "$f" ] || old=present
    [ ! -s "$nx" ] || new=present
    if [ "$old" != "$new" ] || { [ "$new" = present ] && ! cmp -s "$f" "$nx"; }; then
      xchanged="$xchanged $rel"; frag_changed=1
    fi
  done

  for spec in $FRAGMENTS; do
    dir=${spec%%:*}; key=${spec#*:}
    case " $changed " in *" $dir "*) ;; *) continue ;; esac
    f=nginx/$dir/$FRAGMENT_NAME
    if [ -s "$CFG_TMP/next/$dir" ]; then say "   $key → $f: $(grep -vc '^#' "$CFG_TMP/next/$dir") line(s)"; else say "   $key is empty → $f removed"; fi
  done
  for rel in $xchanged; do
    if [ -s "$CFG_TMP/next/x-${rel//\//_}" ]; then say "   → nginx/$rel"; else say "   → nginx/$rel removed"; fi
  done
  [ -n "$changed$xchanged" ] || say "   nginx include files: already as config.txt says"
  if [ -z "$(cfg_get ALLOWED_UI_IPS)" ] && [ -z "$(cfg_get ALLOWED_DOMAINS)" ]; then
    say "! ALLOWED_UI_IPS and ALLOWED_DOMAINS are both empty: the sign-in page answers any address, under any name — set at least one in $CONFIG (deploy/PRODUCTION.md, Host baseline)"
  fi
  config_warnings

  if [ "$DRY" = 1 ]; then
    for dir in $changed; do
      if [ -s "$CFG_TMP/next/$dir" ]; then say "  would: write nginx/$dir/$FRAGMENT_NAME"; else say "  would: remove nginx/$dir/$FRAGMENT_NAME"; fi
    done
    for rel in $xchanged; do
      if [ -s "$CFG_TMP/next/x-${rel//\//_}" ]; then say "  would: write nginx/$rel"; else say "  would: remove nginx/$rel"; fi
    done
  else
    for dir in $changed; do
      f=nginx/$dir/$FRAGMENT_NAME
      mkdir -p "nginx/$dir"
      [ ! -f "$f" ] || cp -p "$f" "$backups/$dir"
      if [ -s "$CFG_TMP/next/$dir" ]; then cp "$CFG_TMP/next/$dir" "$f"; else rm -f "$f"; fi
    done
    for rel in $xchanged; do
      f=nginx/$rel; nx=$CFG_TMP/next/x-${rel//\//_}
      mkdir -p "$(dirname "$f")"
      [ ! -f "$f" ] || cp -p "$f" "$backups/x-${rel//\//_}"
      if [ -s "$nx" ]; then cp "$nx" "$f"; chmod 0640 "$f"; else rm -f "$f"; fi
    done
  fi

  # Validate in the running nginx, whose directories now hold the new files, before anything
  # is reloaded or recreated. A list that nginx rejects puts the old files back.
  if [ "$frag_changed" = 1 ] && [ "$DRY" != 1 ] && nginx_running; then
    if ! docker compose exec -T nginx test -d /etc/nginx/allow-ui -a -d /etc/nginx/allow-host 2>/dev/null \
       || { case " $xchanged " in *" auth/"*) true ;; *) false ;; esac && ! docker compose exec -T nginx test -d /etc/nginx/auth 2>/dev/null; }; then
      relisten=mounts     # this nginx predates the directories: only a recreate adds the mounts
    elif ! check=$(docker compose exec -T nginx nginx -t 2>&1); then
      for dir in $changed; do
        f=nginx/$dir/$FRAGMENT_NAME
        if [ -f "$backups/$dir" ]; then cp -p "$backups/$dir" "$f"; else rm -f "$f"; fi
      done
      for rel in $xchanged; do
        f=nginx/$rel
        if [ -f "$backups/x-${rel//\//_}" ]; then cp -p "$backups/x-${rel//\//_}" "$f"; else rm -f "$f"; fi
      done
      printf '  %s\n' "$check" | tail -4 >&2
      fail "nginx rejected the lists in $CONFIG — the previous nginx include files are back and nothing was reloaded"
    fi
  fi

  # Single sign-on: oauth2-proxy's settings in .env (the compose file passes them on), its cookie
  # key made once, and the oidc profile on or off.
  if oidc_on; then
    for key in OIDC_ISSUER_URL OIDC_CLIENT_ID OIDC_REDIRECT_URL OIDC_EMAIL_DOMAINS OIDC_GROUPS_CLAIM; do
      new=$(cfg_get "$key")
      if [ -n "$new" ]; then [ "$new" = "$(env_get "$key")" ] || env_set "$key" "$new"; else env_del "$key"; fi
    done
    secret_file secrets/oidc/cookie_secret
    [ "$DRY" = 1 ] || { group_own secrets/oidc/client_secret; chmod 0440 secrets/oidc/client_secret; }
    ! profile_set oidc on || say "   OIDC_ISSUER_URL → single sign-on on (the oidc profile: oauth2-proxy)"
  else
    for key in OIDC_ISSUER_URL OIDC_CLIENT_ID OIDC_REDIRECT_URL OIDC_EMAIL_DOMAINS OIDC_GROUPS_CLAIM; do env_del "$key"; done
    if profile_set oidc off; then
      if oidc_break_glass; then say "   PROXY_AUTH_HEADER=false → single sign-on off (break-glass; PROXY_AUTH_HEADER=true turns it back on)"
      else say "   OIDC_ISSUER_URL is empty → single sign-on off"; fi
      oidc_off=1
    fi
  fi
  # Log shipping: logship/fluent-bit.conf and the logship profile.
  render_logship > "$CFG_TMP/next/logship"
  if [ -s "$CFG_TMP/next/logship" ]; then
    case $(cfg_get ACTIVITY_LOG) in
      ''|/app/activity/activity.jsonl) ;;
      *) say "! LOGSHIP_TARGET ships /app/activity/activity.jsonl, but ACTIVITY_LOG names $(cfg_get ACTIVITY_LOG) — empty it to log where the forwarder reads" ;;
    esac
    if ! cmp -s "$CFG_TMP/next/logship" "$LOGSHIP_CONF" 2>/dev/null; then
      say "   LOGSHIP_TARGET → $LOGSHIP_CONF"; logship_changed=1
      if [ "$DRY" = 1 ]; then say "  would: write $LOGSHIP_CONF"
      else mkdir -p logship; chmod 0750 logship; cp "$CFG_TMP/next/logship" "$LOGSHIP_CONF"; group_own "$LOGSHIP_CONF"; chmod 0640 "$LOGSHIP_CONF"; fi
    fi
    ! profile_set logship on || say "   LOGSHIP_TARGET → log shipping on (the logship profile: fluent-bit)"
  elif profile_set logship off; then
    say "   LOGSHIP_TARGET is empty → log shipping off"; logship_off=1
  fi
  # The address the edge listens on (empty: every address of this host).
  new=$(cfg_get LISTEN_ADDR)
  if [ "$new" != "$(env_get LISTEN_ADDR)" ]; then
    if [ -n "$new" ]; then say "   LISTEN_ADDR → .env LISTEN_ADDR=$new"; env_set LISTEN_ADDR "$new"
    else say "   LISTEN_ADDR is empty → .env LISTEN_ADDR removed (every address)"; env_del LISTEN_ADDR; fi
    relisten=listen
  fi

  # .env: the port and the core's memory limit. Empty in config.txt = not managed (the port)
  # or back to the default (the memory), so a value removed from config.txt does not linger.
  if [ -n "$listen_new" ] && [ "$listen_new" != "$(env_get LISTEN)" ] && { [ "$listen_new" != 443 ] || [ -n "$(env_get LISTEN)" ]; }; then
    [ "$DRY" = 1 ] || { [ -n "${ENV_SAVED:-}" ] || { ENV_SAVED=.env.bak-$(date +%Y%m%d-%H%M%S); cp .env "$ENV_SAVED"; }; }
    say "   LISTEN_PORT → .env LISTEN=$listen_new"
    env_set LISTEN "$listen_new"; relisten=listen
  fi
  if [ -n "$mem_new" ]; then
    if [ "$mem_new" != "$(env_get ELASTICPRO_MEM_LIMIT)" ]; then say "   CORE_MEM_LIMIT → .env ELASTICPRO_MEM_LIMIT=$mem_new"; env_set ELASTICPRO_MEM_LIMIT "$mem_new"; fi
  elif [ -n "$(env_get ELASTICPRO_MEM_LIMIT)" ]; then
    say "   CORE_MEM_LIMIT is empty → .env ELASTICPRO_MEM_LIMIT removed (default 2g)"; env_del ELASTICPRO_MEM_LIMIT
  fi

  # The sidecars, when this compose file has them (an upgrade applies config.txt before the
  # release's compose file is in place; its `up -d` starts them then). oauth2-proxy first, so
  # it answers by the time nginx asks it.
  if has_service oauth2-proxy; then
    if oidc_on; then run docker compose up -d oauth2-proxy >/dev/null || fail "oauth2-proxy did not start — docker compose logs oauth2-proxy"
    elif [ "$oidc_off" = 1 ]; then run docker compose --profile oidc rm -sf oauth2-proxy >/dev/null 2>&1 || true; fi
  fi
  if has_service logship; then
    if [ -s "$CFG_TMP/next/logship" ]; then
      # shellcheck disable=SC2046
      run docker compose up -d $([ "$logship_changed" = 0 ] || echo --force-recreate) logship >/dev/null || fail "the log forwarder did not start — docker compose logs logship"
    elif [ "$logship_off" = 1 ]; then run docker compose --profile logship rm -sf logship >/dev/null 2>&1 || true; fi
  fi

  # nginx: recreate for a new port, reload for new lists (a directory mount shows new files
  # without a recreate). Not running: it reads the files when it starts.
  if [ "$DRY" = 1 ]; then
    [ -z "$relisten" ] || say "  would: docker compose up -d nginx   (the port changes)"
    [ "$frag_changed" = 0 ] || say "  would: check the lists with nginx -t in the running nginx, then nginx -s reload"
  elif nginx_running; then
    if [ -n "$relisten" ]; then
      run docker compose up -d nginx
      say "✓ nginx recreated ($relisten)"
    elif [ "$frag_changed" = 1 ]; then
      if run docker compose exec -T nginx nginx -s reload; then say "✓ nginx reloaded"; else fail "nginx did not reload — docker compose exec nginx nginx -t"; fi
    fi
  fi

  if [ "$mode" = restart ]; then
    say "== restarting the core (it reads $CONFIG at start; nobody is signed out)"
    # The worker reads config.txt at start too.
    # shellcheck disable=SC2046
    run docker compose up -d --force-recreate $(app_services)
    # A group written to .env just now (host_hygiene) is every container's group_add: the rest of
    # the stack (nginx above all, whose files no longer let others read) must be recreated with it.
    [ "$GID_NEW" = 0 ] || { say "   ELASTICPRO_GID is new: the whole stack is recreated with it"; run docker compose up -d; }
    if [ "$DRY" != 1 ]; then
      if wait_healthy; then say "✓ core healthy with the new settings"; else
        docker compose logs --tail 30 core || true
        fail "core not healthy after applying $CONFIG — fix the value above and run --apply-config again${ENV_SAVED:+ (.env before: $ENV_SAVED)}"
      fi
    fi
  fi
  return 0
}

# --- this install's files: group, modes, backups (0.3.113) ------------------------------------
# The containers run as their own users (core 999, nginx 101, Redis 999, logship 4998, oauth2-proxy
# 65532), each given this install's group (ELASTICPRO_GID) as a supplementary group: that is how
# they read the files here that they need — 0640 files, 0750 folders, keys 0440 — while nobody
# else on the host does. No sudo, no chown to another user: only chgrp to a group the operator is in.
# As root in a folder of root's own group there is no operator's group to use: this install gets
# a group id of its own (ROOT_INSTALL_GID, else the next free one above it), never 0 — root's group
# handed to every container — and not the audit group (4999) or the log forwarder's uid (4998).
ROOT_INSTALL_GID=4990
GID_NEW=0
install_gid() {
  local g c; g=$(env_get ELASTICPRO_GID)
  if [ -z "$g" ]; then
    # As root, the folder's group (the operator's), never root's own; otherwise this user's group.
    if [ "$(id -u)" = 0 ]; then
      g=$(stat -c %g . 2>/dev/null || stat -f %g . 2>/dev/null || true)
      if [ -z "$g" ] || [ "$g" = 0 ]; then
        g=$ROOT_INSTALL_GID
        if command -v getent >/dev/null 2>&1; then
          for c in 4990 4991 4992 4993 4994 4995 4996; do getent group "$c" >/dev/null 2>&1 || { g=$c; break; }; done
        fi
      fi
    else g=$(id -g); fi
    [ -n "$g" ] && [ "$g" != 0 ] || return 0
    env_set ELASTICPRO_GID "$g" >/dev/null
    GID_NEW=1
  fi
  printf '%s' "$g"
}
GID_INSTALL=
group_own() {   # PATH... — to this install's group, where that is possible; never fails the run
  [ -n "$GID_INSTALL" ] || return 0
  chgrp "$GID_INSTALL" "$@" 2>/dev/null || true
}
# Keeps the last 5 of each kind of backup, and any a marker names (what --rollback puts back).
prune_backups() {
  local kind f keep
  keep=" $(cat "$COMPOSE_MARK" 2>/dev/null || true) nginx/$(cat "$NGINX_MARK" 2>/dev/null || true) $(cat "$DATA_MARK" 2>/dev/null || true) ${BACKUP:-} "
  for kind in .env.bak- "$COMPOSE.bak-" "$NGINX_CONF.bak-" "$SNAP_DIR/pre-upgrade-"; do
    # shellcheck disable=SC2012
    { ls -1t "$kind"* 2>/dev/null || true; } | tail -n +6 | while IFS= read -r f; do
      case $keep in *" $f "*) continue ;; esac
      rm -f -- "$f"
    done
  done
}
# The group the containers are given (group_add in the compose file): ELASTICPRO_GID, else the
# compose file's own default. Their only way into a file that "others" may not read.
eff_gid() { local g=${GID_INSTALL:-$(env_get ELASTICPRO_GID)}; printf '%s' "${g:-1000}"; }
HYG_SKIPPED=
# Takes "others" away from a path only once its group is the containers' group: a path left in
# another group (root's, an operator's) keeps its mode, and the run says which and why, instead of
# a core or an nginx that cannot read its own config any more.
tighten() {   # MODE PATH...
  local m=$1 p g; shift
  for p in "$@"; do
    [ -e "$p" ] || continue
    group_own "$p"
    g=$(stat -c %g "$p" 2>/dev/null || stat -f %g "$p" 2>/dev/null || true)
    if [ "$g" = "$(eff_gid)" ]; then chmod "$m" "$p" 2>/dev/null || true; else HYG_SKIPPED="$HYG_SKIPPED ${p%/}"; fi
  done
}
host_hygiene() {
  [ "$DRY" != 1 ] || { say "  would: set this install's file modes (.env/config.txt 0640, secrets/ tls/ ssh/ 0750, keys 0440) and keep the last 5 backups"; return 0; }
  local d f
  install_gid >/dev/null    # not in $( ): GID_NEW must survive
  GID_INSTALL=$(env_get ELASTICPRO_GID)
  [ "$GID_NEW" = 0 ] || say "   ELASTICPRO_GID=$GID_INSTALL written to .env — the group every container reads this install's files with"
  HYG_SKIPPED=
  # .env is read by docker compose, as whoever runs it, never by a container.
  [ ! -f .env ] || { group_own .env; chmod 0640 .env 2>/dev/null || true; }
  [ ! -f "$CONFIG" ] || tighten 0640 "$CONFIG"
  [ ! -d secrets ] || chmod 0750 secrets 2>/dev/null || true    # mounted by subfolder, never whole
  # The key folder has its own rule (key_dir_perms, below): never through the loops here.
  for d in tls ssh secrets/*/; do [ ! -d "$d" ] || [ "${d%/}" = "$KEY_DIR" ] || tighten 0750 "${d%/}"; done
  [ ! -d config ] || tighten o-rwx config
  # The TLS key: nginx (uid 101) reads it through the group; nobody else.
  for f in tls/privkey.pem tls/*.key; do [ ! -f "$f" ] || tighten g+r,g-wx,o-rwx "$f"; done
  for f in tls/fullchain.pem tls/*.crt; do [ ! -f "$f" ] || group_own "$f"; done
  # nginx's own files and folders, group-readable for uid 101.
  for d in nginx/allow-ui nginx/allow-host nginx/rate-exempt nginx/auth; do mkdir -p "$d" 2>/dev/null || true; done
  tighten 0750 nginx nginx/allow-ui nginx/allow-host nginx/rate-exempt nginx/auth
  for f in nginx/nginx.conf nginx/htpasswd nginx/*/*.conf nginx/*/*.names nginx/*/*.server nginx/*/*.inc; do
    [ ! -f "$f" ] || tighten g+r,o-rwx "$f"
  done
  # The secrets the containers read through the group (secrets/scraper_token and the other
  # top-level files the Zabbix compose files mount, secrets/redis, secrets/oidc, secrets/admin),
  # jump-host keys and the log forwarder's config: group-readable, nothing for others. As root in a
  # folder of root's group, this is what lets the non-root containers read them at all.
  for f in secrets/* secrets/*/* ssh/* logship/*; do
    case $f in "$KEY_DIR"/*|secrets/.cluster-key.*) continue ;; esac
    [ -f "$f" ] || continue
    tighten g+r,g-wx,o-rwx "$f"
  done
  [ ! -d logship ] || tighten 0750 logship
  # The cluster-secrets key: read and rewritten by the core (a rotation), the same rule
  # ensure_cluster_key makes it with — the folder closed to the core first, the file only then,
  # and only a plain file (key_file_ok).
  key_dir_perms
  if key_file_ok; then key_perms "$KEY_FILE"
  elif [ -L "$KEY_FILE" ] || { [ -e "$KEY_FILE" ] && [ ! -f "$KEY_FILE" ]; }; then
    say "! $KEY_FILE is not a plain file (a link, or a folder) — not touched; look at it and remove it"
  fi
  ! key_dir_ok || key_dir_strays
  if [ -n "$HYG_SKIPPED" ]; then
    say "! left readable by others, because their group is not $(eff_gid) — the group the containers run with (ELASTICPRO_GID in .env):$HYG_SKIPPED"
    say "  To close that: chgrp -R $(eff_gid) on them (or set ELASTICPRO_GID in .env to their group), then deploy again."
  fi
  prune_backups
}

# --- the cluster-secrets key, out of the data volume (0.3.113) -----------------------------------
# The key that seals the cluster passwords Zabbix hands over sat beside them, in the core's data
# volume: one copy of that volume (a backup, a snapshot) was both. It moves to
# secrets/cluster-secret/key (key_perms below), mounted into the core — the SAME key, so nothing is
# re-entered — and the core is pointed at it (the compose file's entrypoint). The copy in the volume
# is removed once the upgraded stack is healthy and the core is seen using the file
# (retire_volume_key); --rollback to a release before this one puts it back first (key_to_volume).
KEY_DIR=secrets/cluster-secret
KEY_FILE=$KEY_DIR/key
# A compose file whose services MOUNT the key folder (a volume line, not a comment or a message that
# names the path): only such a stack reads the key from $KEY_FILE. The one test, used everywhere.
compose_mounts_key() {   # COMPOSE-FILE
  grep -Eq '^[[:space:]]*-[[:space:]]*[^#[:space:]]*secrets/cluster-secret:/run/elasticpro-cluster-key(:ro)?[[:space:]]*(#.*)?$' "$1" 2>/dev/null
}
# The core (uid 999) reads the key and rewrites it on a rotation (SECRET_KEY_ROTATE). The FILE is
# the only thing it can write here: the folder belongs to whoever runs deploy.sh (root, as root),
# 0750, this install's group, so the core can never create, replace or link a name in it — and
# nothing done here by path, as root, can be pointed at another file by a container. A rotation
# then rewrites the file in place (cluster_secrets.rs write_file: atomic only where the folder is
# writable, else in place). As root the file is the core's own, 0640; otherwise this install's
# group with write, 0660. Never readable by others. One rule, used where the key is made and on
# every run (host_hygiene).
key_dir_ok() { [ -d "$KEY_DIR" ] && [ ! -L "$KEY_DIR" ] && [ ! -L secrets ]; }
# The folder is closed to the core: owned by this user (or root), nothing for group or others to
# write. Only then is anything in it touched by path.
key_dir_closed() {
  local s m
  key_dir_ok || return 1
  s=$(stat -c '%u %a' "$KEY_DIR" 2>/dev/null || stat -f '%u %Lp' "$KEY_DIR" 2>/dev/null) || return 1
  case ${s%% *} in "$(id -u)"|0) ;; *) return 1 ;; esac
  m=00${s#* }; m=${m: -2}
  case $m in *[2367]*) return 1 ;; esac
}
# The key itself, a plain file in a closed folder — never a link or a folder put there.
key_file_ok() { key_dir_closed && [ -f "$KEY_FILE" ] && [ ! -L "$KEY_FILE" ]; }
key_dir_perms() {
  key_dir_ok || return 0
  if [ "$(id -u)" = 0 ]; then chown -h 0:"$(eff_gid)" "$KEY_DIR" 2>/dev/null || true; else group_own "$KEY_DIR"; fi
  chmod 0750 "$KEY_DIR" 2>/dev/null || true
}
key_perms() {   # PATH — the key file, once key_file_ok (or a file in a folder of this run's own)
  if [ "$(id -u)" = 0 ]; then chown -h 999:"$(eff_gid)" "$1" 2>/dev/null || true; chmod 0640 "$1" 2>/dev/null || true
  else group_own "$1"; chmod 0660 "$1" 2>/dev/null || true; fi
}
# What is in the key folder besides the key: said, never touched (a leftover, or something a
# container put there while the folder was still open to it).
key_dir_strays() {
  local f out=
  for f in "$KEY_DIR"/* "$KEY_DIR"/.[!.]* "$KEY_DIR"/..?*; do
    [ -e "$f" ] || [ -L "$f" ] || continue
    [ "$f" = "$KEY_FILE" ] || out="$out $f"
  done
  [ -z "$out" ] || say "! not the cluster-secrets key, in $KEY_DIR:$out — nothing there is touched; look at them and remove them by hand"
}
data_volume() { local p; p=$(compose_project); [ -n "$p" ] && docker volume inspect "${p}_core-data" >/dev/null 2>&1 && printf '%s' "${p}_core-data"; }
# Reads one file out of the data volume, read-only, as root with only the right to read.
volume_cat() {   # VOLUME IMAGE FILE
  docker run --rm --network none --user 0 --cap-drop ALL --cap-add DAC_READ_SEARCH --security-opt no-new-privileges:true \
    -v "$1:/d:ro" --entrypoint cat "$2" "/d/$3" 2>/dev/null
}
ensure_cluster_key() {   # IMAGE — one that is on this machine, to read the volume with
  local vol tmpd tmp
  if [ "$DRY" = 1 ]; then
    [ -s "$KEY_FILE" ] || say "  would: put the cluster-secrets key in $KEY_FILE (0660, or 0640 owned by the core as root) — the one in the data volume, or a new one on a fresh install"
    return 0
  fi
  # The folder first, closed to the core; only then anything in it.
  if [ ! -e "$KEY_DIR" ] && [ ! -L "$KEY_DIR" ]; then mkdir -p "$KEY_DIR" 2>/dev/null || true; fi
  key_dir_perms
  if [ -L "$KEY_FILE" ] || { [ -e "$KEY_FILE" ] && [ ! -f "$KEY_FILE" ]; } || { { [ -e "$KEY_DIR" ] || [ -L "$KEY_DIR" ]; } && ! key_dir_ok; }; then
    fail "$KEY_FILE (or its folder) is not a plain file — a link, or a folder; nothing there is touched. Look at it, remove it, and run this again"
  fi
  if [ -s "$KEY_FILE" ]; then
    if key_file_ok; then key_perms "$KEY_FILE"
    else say "! $KEY_DIR is open to others than $(id -un) — the key's mode is not set; as its owner or root: chmod 0750 $KEY_DIR (or chown it to $(id -u)), then deploy again"; fi
    key_dir_strays
    return 0
  fi
  if ! key_dir_closed || [ ! -w "$KEY_DIR" ]; then
    say "! cannot write in $KEY_DIR (Docker makes a missing mount folder as root) — the cluster-secrets key stays in the data volume for now; as root: chown $(id -u):$(id -g) $KEY_DIR && chmod 0750 $KEY_DIR, then deploy again"
    return 0
  fi
  # Made and checked in a folder of this run's own, beside $KEY_DIR (same file system, outside the
  # core's mount), then renamed into place.
  tmpd=$(mktemp -d "secrets/.cluster-key.XXXXXX" 2>/dev/null) || { say "! cannot write in secrets/ — the cluster-secrets key stays in the data volume for now"; return 0; }
  chmod 0700 "$tmpd"; tmp=$tmpd/key
  vol=$(data_volume || true)
  if [ -z "$vol" ]; then
    # A new key only when Docker says, without failing, that this project has no data volume: a
    # project that cannot be told, or a Docker that cannot answer, is not "no volume".
    local proj listed
    proj=$(compose_project)
    if [ -z "$proj" ] || ! listed=$(docker volume ls -q 2>/dev/null) || grep -qxF "${proj}_core-data" <<< "$listed"; then
      rm -rf "$tmpd"
      say "! could not tell whether this install has a data volume (project \"${proj:-?}\") — $KEY_FILE is not made; the core keeps its key where it is"
      return 0
    fi
  fi
  if [ -n "$vol" ]; then
    # Never a new key while the volume may hold the one its passwords are sealed with: any
    # doubt (no image to look with, Docker failing, sealed passwords without a key file) and
    # the key stays where it is, which the core still finds.
    local seen
    seen=$(docker run --rm --network none --user 0 --cap-drop ALL --cap-add DAC_READ_SEARCH --security-opt no-new-privileges:true \
      -v "$vol:/d:ro" --entrypoint sh "$1" -c 'if [ -s /d/cluster-secrets.key ]; then echo key; elif [ -e /d/cluster-secrets.json ]; then echo sealed; else echo none; fi' 2>/dev/null || true)
    case $seen in
      key) ( umask 077; volume_cat "$vol" "$1" cluster-secrets.key | tr -d '[:space:]' > "$tmp" ) || true ;;
      none) ;;
      sealed) rm -rf "$tmpd"; say "! the data volume has sealed cluster passwords but no key file beside them (the key comes from ELASTICPRO_CLUSTER_SECRET_KEY*) — $KEY_FILE is not made"; return 0 ;;
      *) rm -rf "$tmpd"; say "! could not look in the data volume $vol with $1 — the cluster-secrets key stays there for now ($KEY_FILE not made)"; return 0 ;;
    esac
    [ "$seen" != key ] || [ "$(wc -c < "$tmp" | tr -d ' ')" = 64 ] || { rm -rf "$tmpd"; say "! the key in the data volume could not be read whole — it stays there ($KEY_FILE not made)"; return 0; }
  fi
  if [ -s "$tmp" ]; then
    say "   cluster-secrets key: moved out of the data volume into $KEY_FILE (the same key — nothing to re-enter)"
  else
    ( umask 077; { openssl rand -hex 32 2>/dev/null || od -An -N32 -tx1 /dev/urandom | tr -d ' \n'; } | tr -d '[:space:]' > "$tmp" )
    [ "$(wc -c < "$tmp" | tr -d ' ')" = 64 ] || { rm -rf "$tmpd"; fail "could not make a random cluster-secrets key (no openssl, no /dev/urandom)"; }
    say "   cluster-secrets key: made in $KEY_FILE (no sealed passwords yet)"
  fi
  key_perms "$tmp"
  # rename(2) replaces the name itself: never written through whatever is there.
  mv -f "$tmp" "$KEY_FILE" || { rm -rf "$tmpd"; fail "could not put the cluster-secrets key in $KEY_FILE"; }
  rm -rf "$tmpd"
  key_dir_strays
}

# The copy left in the data volume. Until it goes, a copy of the volume (a backup, a snapshot)
# still carries both halves. Removed only when ALL of these hold, else kept and said:
#   - the core is healthy, and its own process runs with ELASTICPRO_CLUSTER_SECRET_KEY_FILE pointing
#     at the mounted file, and logged no key problem since it started;
#   - $KEY_FILE is here, non-empty, and the very same key as the copy in the volume (compared by
#     SHA-256, inside a container for the volume's side — the key itself is never printed).
# Never with a dry run. deploy/deploy.sh --remove-old-key runs the same checks again by hand.
volume_key_state() {   # IMAGE VOLUME — none | empty | the SHA-256 of the key (whitespace out); nothing: unknown
  docker run --rm --network none --user 0 --cap-drop ALL --cap-add DAC_READ_SEARCH --security-opt no-new-privileges:true \
    -v "$2:/d:ro" --entrypoint sh "$1" -c 'f=/d/cluster-secrets.key; if [ -s "$f" ]; then tr -d "[:space:]" < "$f" | sha256sum | cut -d" " -f1; elif [ -e "$f" ]; then echo empty; else echo none; fi' 2>/dev/null
}
key_sha() { tr -d '[:space:]' < "$1" | { if command -v sha256sum >/dev/null 2>&1; then sha256sum; else shasum -a 256; fi; } | cut -d' ' -f1; }
# The running core uses the key file: its PID 1 environment names it (the entrypoint exports it only
# for a readable, non-empty file), and its log since this start shows no key problem. Nothing printed.
core_uses_key_file() {
  local id since logs
  id=$(docker compose ps -q core 2>/dev/null); [ -n "$id" ] || return 1
  docker exec "$id" sh -c 'tr "\0" "\n" < /proc/1/environ | grep -qx "ELASTICPRO_CLUSTER_SECRET_KEY_FILE=/run/elasticpro-cluster-key/key"' >/dev/null 2>&1 || return 1
  since=$(docker inspect -f '{{.State.StartedAt}}' "$id" 2>/dev/null) && [ -n "$since" ] || return 1
  logs=$(docker logs --since "$since" "$id" 2>&1) || return 1
  ! printf '%s' "$logs" | grep -qE 'cluster secrets: ELASTICPRO_CLUSTER_SECRET_KEY|the key does not open|sits in the data directory'
}
retire_volume_key() {   # IMAGE auto|asked
  local vol state mine why=
  vol=$(data_volume || true)
  [ -n "$vol" ] || { [ "$2" = auto ] || say "! no core data volume found for this install — nothing to remove"; return 0; }
  if [ "$DRY" = 1 ]; then say "  would: remove the old copy of the cluster-secrets key from $vol, if the core uses $KEY_FILE and it is the same key"; return 0; fi
  state=$(volume_key_state "$1" "$vol" || true)
  case $state in
    none) [ "$2" = auto ] || { say "✓ the data volume $vol holds no cluster-secrets key"; snapshot_key_note; }; return 0 ;;
    '') why="the data volume could not be read with $1" ;;
    empty) why="the file there is empty, so it cannot be compared with $KEY_FILE" ;;
    *)
      if [ ! -s "$KEY_FILE" ]; then why="$KEY_FILE is missing or empty"
      elif ! key_file_ok; then why="$KEY_FILE is not a plain file in a folder only $(id -un) can write"
      else
        mine=$(key_sha "$KEY_FILE" 2>/dev/null || true)
        if [ "${#mine}" != 64 ]; then why="$KEY_FILE cannot be read here"
        elif [ "$mine" != "$state" ]; then why="it is not the same key as $KEY_FILE"
        fi
      fi ;;
  esac
  [ -n "$why" ] || [ "$(core_health)" = healthy ] || why="the core is not healthy"
  [ -n "$why" ] || core_uses_key_file || why="the core cannot be seen using $KEY_FILE (its environment, or a key problem in its log since it started)"
  if [ -z "$why" ] && docker run --rm --network none --user 0 --cap-drop ALL --cap-add DAC_OVERRIDE --security-opt no-new-privileges:true \
       -v "$vol:/d" --entrypoint rm "$1" -f /d/cluster-secrets.key >/dev/null 2>&1 \
     && [ "$(volume_key_state "$1" "$vol" || true)" = none ]; then
    say "   cluster-secrets key: the old copy in the data volume is removed — the core reads it from $KEY_FILE (back that up with deploy/secrets/, apart from the volume)"
    snapshot_key_note
    return 0
  fi
  say "! the cluster-secrets key is still also in the data volume $vol (${why:-it could not be removed}) — a copy of the volume carries both halves until it goes; once that is fixed: deploy/deploy.sh --remove-old-key"
  return 0
}
# --rollback to a core from before 0.3.113 (or to a compose file that does not mount the key): that
# core knows only the key beside its data and would make a NEW one there, leaving every sealed
# password unreadable. So the key goes back into the volume first; any doubt and nothing changes.
# KTV_DONE: what to say instead of "nothing changed" when called after a change (restore_data).
key_to_volume() {   # IMAGE COMPOSE-FILE-TO-RUN
  local vol v state
  v=$(version_of "$1")
  if compose_mounts_key "$2" && [ -n "$v" ] && ! older "$v" 0.3.113; then return 0; fi
  [ -s "$KEY_FILE" ] || return 0
  vol=$(data_volume || true); [ -n "$vol" ] || return 0
  key_file_ok || fail "$KEY_FILE is not a plain file in a folder only $(id -un) can write — not read; the older core needs the key put back into $vol first${KTV_DONE:- — nothing changed}"
  state=$(volume_key_state "$1" "$vol" || true)
  case $state in
    none) ;;
    '') fail "could not look in the data volume $vol with $1 to put the cluster-secrets key back for the older core${KTV_DONE:- — nothing changed}" ;;
    *) return 0 ;;    # a key is still there
  esac
  [ "$(tr -d '[:space:]' < "$KEY_FILE" | wc -c | tr -d ' ')" = 64 ] \
    || fail "$KEY_FILE holds more than one key (a rotation in progress?) — an older core can use only one; finish the rotation first${KTV_DONE:- — nothing changed}"
  if [ "$DRY" = 1 ]; then say "  would: put the cluster-secrets key back into $vol (the older core reads it only there)"; return 0; fi
  tr -d '[:space:]' < "$KEY_FILE" | docker run --rm -i --network none --user 999 --cap-drop ALL --security-opt no-new-privileges:true \
    -v "$vol:/d" --entrypoint sh "$1" -c 'umask 077; set -C; cat > /d/cluster-secrets.key' >/dev/null 2>&1 \
    && [ "$(volume_key_state "$1" "$vol" || true)" = "$(key_sha "$KEY_FILE")" ] \
    || fail "could not put the cluster-secrets key back into $vol for the older core${KTV_DONE:- — nothing changed} (it would make a new key and lose the sealed passwords)"
  say "   cluster-secrets key: put back into the data volume for the older core (the next upgrade moves it out again)"
}

# --- a snapshot of the data before an upgrade, and putting it back (0.3.113) ----------------------
# backups/pre-upgrade-<time>.tgz (0600, in a 0700 folder) of the core's data volume, made before
# anything is switched and named in .data-previous, so --rollback can say which one to restore.
# The last 5 are kept. ELASTICPRO_NO_SNAPSHOT=1 skips it (a volume too big to copy each time —
# then back it up your own way first).
# The cluster-secrets key is left OUT of the snapshot when the stack that will run reads it from
# $KEY_FILE and that file holds the very same key (ensure_cluster_key runs first): a snapshot is a
# copy of the volume, and it must not carry both halves. --restore-data then relies on $KEY_FILE
# (and puts the key back into the volume for a core from before 0.3.113). Otherwise the key stays
# in, and the run says so.
SNAP_DIR=backups
DATA_MARK=.data-previous
SNAP_KEY=cluster-secrets.key
# The data snapshots here that still hold a copy of the key (made before it left the volume).
snapshots_with_key() {
  local f out=
  for f in "$SNAP_DIR"/pre-upgrade-*.tgz; do
    [ -f "$f" ] || continue
    if tar -tzf "$f" 2>/dev/null | grep -E "(^|/)$SNAP_KEY\$" >/dev/null; then out="$out $f"; fi
  done
  printf '%s' "$out"
}
# Said once the key has left the volume: the copies that remain, so nobody believes there are none.
snapshot_key_note() {
  local held; held=$(snapshots_with_key)
  [ -z "$held" ] || say "! these data snapshots still hold a copy of the cluster-secrets key (made before it left the volume):$held — keep them as safe as the key, or delete them once this release is good (--restore-data needs them only to go back to the data they hold)"
}
data_snapshot() {   # IMAGE KEYFILE — KEYFILE=1: the stack that will run reads the key from $KEY_FILE
  local vol name st mine skip=0 ex=
  [ "${ELASTICPRO_NO_SNAPSHOT:-0}" != 1 ] || { say "! no data snapshot before this upgrade (ELASTICPRO_NO_SNAPSHOT=1)"; return 0; }
  vol=$(data_volume || true); [ -n "$vol" ] || return 0
  name=$SNAP_DIR/pre-upgrade-$(date +%Y%m%d-%H%M%S).tgz
  if [ "$DRY" = 1 ]; then say "  would: snapshot the data volume $vol to $name (0600), without the cluster-secrets key when $KEY_FILE holds the same one"; return 0; fi
  if [ "${2:-0}" = 1 ] && key_file_ok; then
    st=$(volume_key_state "$1" "$vol" || true); mine=$(key_sha "$KEY_FILE" 2>/dev/null || true)
    if [ "${#mine}" = 64 ] && [ "$st" = "$mine" ]; then skip=1; ex=--exclude=$SNAP_KEY; fi
  fi
  ( umask 077; mkdir -p "$SNAP_DIR" ) && chmod 0700 "$SNAP_DIR"
  # One more try with the key in, should the image's tar refuse --exclude: a snapshot that holds the
  # key (and says so, below) is better than an upgrade that cannot go on.
  # shellcheck disable=SC2086
  if ! ( umask 077; docker run --rm --network none --user 0 --cap-drop ALL --cap-add DAC_READ_SEARCH --security-opt no-new-privileges:true \
           -v "$vol:/d:ro" --entrypoint tar "$1" -czf - $ex -C /d . > "$name" ) || [ ! -s "$name" ]; then
    if [ -z "$ex" ] || ! ( umask 077; docker run --rm --network none --user 0 --cap-drop ALL --cap-add DAC_READ_SEARCH --security-opt no-new-privileges:true \
           -v "$vol:/d:ro" --entrypoint tar "$1" -czf - -C /d . > "$name" ) || [ ! -s "$name" ]; then
      rm -f "$name"
      fail "could not snapshot the data volume $vol to $name — nothing changed (ELASTICPRO_NO_SNAPSHOT=1 upgrades without one)"
    fi
  fi
  chmod 0600 "$name"
  printf '%s\n' "$name" > "$DATA_MARK"
  say "   data snapshot: $name ($(du -h "$name" | cut -f1)) — deploy/deploy.sh --restore-data $name puts it back"
  if tar -tzf "$name" 2>/dev/null | grep -E "(^|/)$SNAP_KEY\$" >/dev/null; then
    if [ "$skip" = 1 ]; then say "! … it still holds the cluster-secrets key (the image's tar did not leave it out) — keep it as safe as $KEY_FILE"
    else say "   … it holds the cluster-secrets key too ($KEY_FILE is not yet the key the core reads) — keep it as safe as the key"; fi
  elif [ "$skip" = 1 ]; then
    say "   … without the cluster-secrets key: restoring it relies on $KEY_FILE (back that up with deploy/secrets/)"
  fi
}
restore_data() {   # FILE
  local f=$1 vol img
  [ -f "$f" ] || fail "$f is not here (the snapshots are in deploy/$SNAP_DIR/)"
  case $f in *.tgz) ;; *) fail "$f is not a data snapshot (pre-upgrade-<time>.tgz)" ;; esac
  tar -tzf "$f" >/dev/null 2>&1 || fail "$f is not a readable .tgz — nothing changed"
  vol=$(data_volume || true); [ -n "$vol" ] || fail "this install has no core data volume to restore into"
  img=$CURRENT; docker image inspect "$img" >/dev/null 2>&1 || fail "the core image $img is not on this machine"
  # A snapshot made without the key needs the key in $KEY_FILE: else the core would start on a new
  # one and every sealed password in the snapshot would stay shut.
  if ! tar -tzf "$f" 2>/dev/null | grep -E "(^|/)$SNAP_KEY\$" >/dev/null && tar -tzf "$f" 2>/dev/null | grep -E '(^|/)cluster-secrets\.json$' >/dev/null; then
    { [ -s "$KEY_FILE" ] && key_file_ok; } \
      || fail "$f holds sealed cluster passwords but not their key, and $KEY_FILE is not here (or not a plain file) — put the key back in $KEY_FILE from your backup of deploy/secrets/ first. Nothing changed"
  fi
  say "== restoring the data volume $vol from $f (the core and the worker stop meanwhile)"
  # shellcheck disable=SC2046
  if [ "$DRY" = 1 ]; then say "  would: stop $(app_services), empty $vol, unpack $f into it, start them"; exit 0; fi
  # shellcheck disable=SC2046
  docker compose stop $(app_services)
  docker run --rm -i --network none --user 0 --cap-drop ALL --cap-add CHOWN --cap-add DAC_OVERRIDE --cap-add FOWNER \
    --security-opt no-new-privileges:true -v "$vol:/d" --entrypoint sh "$img" \
    -c 'find /d -mindepth 1 -delete && tar -xzf - -C /d && chown -R 999:999 /d' < "$f" \
    || fail "unpacking $f failed — the volume may be half restored: run this again, or --restore-data another snapshot"
  # A snapshot without the key (0.3.113 and later) and a core that reads it only from the volume
  # (a --rollback to before 0.3.113): the key goes back in before that core starts and makes a new one.
  KTV_DONE=" — the data IS restored, the core and the worker are stopped; fix that and run --restore-data again" key_to_volume "$img" "$COMPOSE"
  # shellcheck disable=SC2046
  docker compose up -d $(app_services)
  if wait_healthy; then say "✓ data restored from $f, core healthy"; exit 0; fi
  fail "core not healthy after restoring $f — docker compose logs core"
}

# --- the edge, checked before the switch and after it (0.3.113) -----------------------------------
# The new nginx runs as uid 101 on a read-only root: a key it cannot read, or a config the image
# refuses, would leave the stack without an edge. So the release's nginx image is asked first —
# `nginx -t` with this install's files, as it will run — and nothing switches when it says no.
edge_check() {   # IMAGE CONF — the nginx image and the nginx.conf the stack will run
  local out gid
  [ -f "$2" ] || return 0
  gid=$(eff_gid)
  if [ "$DRY" = 1 ]; then say "  would: check the $TARGET nginx.conf and the TLS files with nginx -t in $1, as uid 101"; return 0; fi
  # A copy beside the real one: inside the install folder, which Docker can always mount.
  local probe=nginx/.nginx.conf.check
  cp "$2" "$probe" && group_own "$probe" && chmod 0640 "$probe" || return 1
  if ! out=$(docker run --rm --network none --user 101 --group-add "$gid" --read-only \
        --tmpfs /tmp --tmpfs /var/cache/nginx --tmpfs /run --cap-drop ALL --security-opt no-new-privileges:true \
        --add-host core:127.0.0.1 --add-host oauth2-proxy:127.0.0.1 \
        -v "$PWD/$probe:/etc/nginx/nginx.conf:ro" -v "$PWD/tls:/etc/nginx/tls:ro" \
        -v "$PWD/nginx/allow-ui:/etc/nginx/allow-ui:ro" -v "$PWD/nginx/allow-host:/etc/nginx/allow-host:ro" \
        -v "$PWD/nginx/rate-exempt:/etc/nginx/rate-exempt:ro" -v "$PWD/nginx/auth:/etc/nginx/auth:ro" \
        $([ ! -f nginx/htpasswd ] || printf -- '-v %s' "$PWD/nginx/htpasswd:/etc/nginx/htpasswd:ro") \
        --entrypoint nginx "$1" -t 2>&1); then
    rm -f "$probe"
    printf '  %s\n' "$out" | tail -4 >&2
    return 1
  fi
  rm -f "$probe"
}
edge_healthy() {
  local t=0 id h
  while [ "$t" -lt 90 ]; do
    id=$(docker compose ps -q nginx 2>/dev/null)
    [ -n "$id" ] || return 0     # no edge in this stack
    h=$(docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' "$id" 2>/dev/null || echo missing)
    case $h in healthy|none) return 0 ;; unhealthy) return 1 ;; esac
    sleep 3; t=$((t + 3))
  done
  return 1
}

# --- --preflight: this host against the CIS baseline (0.3.113) -------------------------------------
# Warnings only; changes nothing; exit 0. deploy/PRODUCTION.md (Host baseline) says how to fix each.
preflight() {
  local n=0 info f end
  warn() { say "  ! $*"; n=$((n + 1)); }
  say "== preflight: this host against deploy/PRODUCTION.md (Host baseline, CIS Docker / Linux L2)"
  if info=$(docker info --format '{{json .SecurityOptions}} live-restore={{.LiveRestoreEnabled}} log={{.LoggingDriver}}' 2>/dev/null); then
    case $info in *userns*) ;; *) warn "the Docker daemon runs without user namespaces (userns-remap) — CIS Docker 2.10" ;; esac
    case $info in *live-restore=true*) ;; *) warn "live-restore is off in /etc/docker/daemon.json — CIS Docker 2.15" ;; esac
    case $info in *log=json-file*|*log=local*|*log=journald*|*log=syslog*|*log=fluentd*) ;; *) warn "Docker's log driver is not one that keeps or forwards logs" ;; esac
  else
    warn "docker info failed — is this user allowed to use Docker?"
  fi
  f=/etc/docker/daemon.json
  if [ -r "$f" ]; then
    grep -q '"userland-proxy"[[:space:]]*:[[:space:]]*false' "$f" || warn "$f does not set \"userland-proxy\": false — CIS Docker 2.16"
    grep -q '"no-new-privileges"[[:space:]]*:[[:space:]]*true' "$f" || warn "$f does not set \"no-new-privileges\": true — CIS Docker 2.17"
    grep -q '"icc"[[:space:]]*:[[:space:]]*false' "$f" || warn "$f does not set \"icc\": false (default bridge) — CIS Docker 2.2"
  else
    warn "$f is missing or not readable — the daemon runs on defaults (CIS Docker 2.x)"
  fi
  if command -v auditctl >/dev/null 2>&1; then
    { auditctl -l 2>/dev/null || true; } | grep -q docker || warn "auditd has no rule for Docker's files (/usr/bin/dockerd, /var/lib/docker, /etc/docker) — CIS Docker 1.1.3–1.1.18 (or not readable without root)"
  else
    warn "auditd is not installed — CIS Linux 6.3"
  fi
  if ! { command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep -q 'Status: active'; } \
     && ! { command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state 2>/dev/null | grep -q running; } \
     && ! { command -v nft >/dev/null 2>&1 && [ -n "$(nft list ruleset 2>/dev/null | head -1)" ]; }; then
    warn "no host firewall found active (ufw, firewalld, nftables) — or not readable without root"
  fi
  if [ -f "$CONFIG" ]; then
    grep -q '^ALLOWED_UI_IPS=.' "$CONFIG" || [ -n "$(env_get LISTEN_ADDR)" ] || warn "ALLOWED_UI_IPS is empty and the edge listens on every address (LISTEN_ADDR empty): anyone who reaches the port gets the sign-in page"
    grep -q '^ALLOWED_DOMAINS=.' "$CONFIG" || warn "ALLOWED_DOMAINS is empty: a TLS hello for any name gets the certificate (SNI not enforced)"
  fi
  f=tls/fullchain.pem
  if [ -f "$f" ] && command -v openssl >/dev/null 2>&1; then
    ! openssl x509 -in "$f" -noout -subject 2>/dev/null | grep -q 'elasticpro.trial' || warn "$f is the trial certificate (self-signed) — put your own in tls/ (PRODUCTION.md, Certificates)"
    if ! openssl x509 -in "$f" -noout -checkend 2592000 >/dev/null 2>&1; then
      end=$(openssl x509 -in "$f" -noout -enddate 2>/dev/null | cut -d= -f2)
      warn "$f expires within 30 days (${end:-unknown})"
    fi
  fi
  for f in tls/privkey.pem "$KEY_FILE" .env "$CONFIG"; do
    [ -f "$f" ] || continue
    case $(stat -c %a "$f" 2>/dev/null || stat -f %Lp "$f" 2>/dev/null) in
      *[1-7]) warn "$f is readable or writable by others (chmod o-rwx $f)" ;;
    esac
  done
  [ -s "$KEY_FILE" ] || warn "$KEY_FILE is not there yet: the cluster-secrets key still sits in the data volume (the next --upgrade moves it)"
  grep -q '^LOGSHIP_TARGET=.' "$CONFIG" 2>/dev/null || warn "LOGSHIP_TARGET is empty: the activity log is not shipped off this host (12 months off-host retention is yours to provide — PRODUCTION.md, Log shipping)"
  if [ "$n" = 0 ]; then say "✓ preflight: nothing to report"; else say "== preflight: $n thing(s) to look at — deploy/PRODUCTION.md, Host baseline (CIS L2)"; fi
  return 0
}

# --- the first administrator (0.3.82) --------------------------------------------------------
# A fresh install (no core container, no core-data volume, no password file) gets a random
# password for the first account, in secrets/admin/initial_admin_password, instead of the public
# Admin/elastic. An install that has run before is never given one, and an existing file is never
# replaced (initial-admin.sh says how it decides). Shown once at the end, on the terminal only,
# and only when the core says it made the account with it.
ADMIN_MADE=0
admin_ensure() {
  [ -x initial-admin.sh ] || return 0
  if [ "$DRY" = 1 ]; then ./initial-admin.sh ensure --dry-run; return 0; fi
  local out
  out=$(./initial-admin.sh ensure) || fail "could not make the first administrator's password — nothing changed"
  [ "$out" = made ] || return 0
  ADMIN_MADE=1
  say "== fresh install: made a random password for the first administrator (deploy/secrets/admin/initial_admin_password)"
}
admin_report() {
  [ "$ADMIN_MADE" = 1 ] || return 0
  if docker compose logs core 2>/dev/null | grep -q 'created the first one, with the password from'; then
    ./initial-admin.sh report
  else
    # Not this core's first start after all: the file was never read. It was made by this run.
    rm -f secrets/admin/initial_admin_password
    say "! the core already had accounts, so the password made for a fresh install was not used and was removed"
  fi
}

# --- 1. checks --------------------------------------------------------------------------
# A dry --apply-config only validates and renders, which needs no Docker.
docker compose version >/dev/null 2>&1 || { [ "$APPLY$DRY" = 11 ] || fail "Docker Compose v2 is needed (docker compose …)"; }
[ -f .env ] || fail "deploy/.env is missing — a first install starts with README.md (Install)"
if [ "$PREFLIGHT" = 1 ]; then preflight; exit 0; fi
# A script that an older one put in place checks its own bytes first (0.3.113).
self_check
# Only a compose file that still has the db service (PostgreSQL, gone from the stack) needs it.
! has_db "$COMPOSE" || [ -f secrets/db_password ] || [ "$APPLY$DRY" = 11 ] || fail "deploy/secrets/db_password is missing and deploy/$COMPOSE still has the db service that reads it — put the password file back, or take the unused db service out of $COMPOSE"
# Before any compose command: the core mounts it, and Docker makes a directory of a missing file.
ensure_config
host_hygiene
ensure_tls_chain
# A group just written to .env reaches every container only when each is recreated: a deploy that
# would restart the core alone restarts the stack this time.
[ "$GID_NEW" = 0 ] || ALL=1

if [ "$APPLY" = 1 ]; then
  apply_config restart
  [ "$DRY" = 1 ] && say "(dry run: nothing was changed)" || docker compose ps
  exit 0
fi

# .env names the core image, or the compose file's default does (a versioned tag since 0.3.113).
CURRENT=$(image_of ELASTICPRO_IMAGE)
CURRENT=${CURRENT:-elasticpro-core:latest}
PREVIOUS_BEFORE=$(env_get ELASTICPRO_IMAGE_PREVIOUS)

[ -z "$RESTORE_DATA" ] || restore_data "$RESTORE_DATA"
if [ "$REMOVE_OLD_KEY" = 1 ]; then
  docker image inspect "$CURRENT" >/dev/null 2>&1 || fail "the core image $CURRENT is not on this machine"
  retire_volume_key "$CURRENT" asked
  exit 0
fi

# --- rollback only ----------------------------------------------------------------------
# Every image the last deploy changed goes back: the core always, and nginx and Redis too when
# it was an --upgrade that moved them; and the compose file, when that upgrade brought in a new
# one (.compose-previous names the old one) — with the db service and its image, when that
# upgrade took them out (the db-data volume was kept, so the data is as it was).
if [ "$ROLLBACK" = 1 ]; then
  PREV=$(env_get ELASTICPRO_IMAGE_PREVIOUS)
  [ -n "$PREV" ] || fail "no previous image recorded (ELASTICPRO_IMAGE_PREVIOUS in .env)"
  docker image inspect "$PREV" >/dev/null 2>&1 || fail "the previous image $PREV is no longer on this machine"
  # The compose file that will run: the one .compose-previous names, else this one.
  KEY_COMPOSE=$COMPOSE
  if [ -f "$COMPOSE_MARK" ]; then
    case $(head -1 "$COMPOSE_MARK") in */*) ;; "$COMPOSE".bak-*) [ ! -f "$(head -1 "$COMPOSE_MARK")" ] || KEY_COMPOSE=$(head -1 "$COMPOSE_MARK") ;; esac
  fi
  key_to_volume "$PREV" "$KEY_COMPOSE"
  say "== rollback: $CURRENT → $PREV"
  env_set ELASTICPRO_IMAGE "$PREV"
  env_set ELASTICPRO_IMAGE_PREVIOUS "$CURRENT"
  STACK=0
  for key in $SUPPORT_KEYS $RETIRED_KEYS; do
    old=$(env_get "${key}_PREVIOUS"); [ -n "$old" ] || continue
    now=$(image_of "$key")    # empty for a retired image the compose file in place has no line for
    docker image inspect "$old" >/dev/null 2>&1 || run docker pull -q "$old" >/dev/null || fail "the previous image $old cannot be found or pulled"
    say "   ${key#ELASTICPRO_}: ${now:-not in the stack} → $old"
    env_set "$key" "$old"
    if [ -n "$now" ]; then env_set "${key}_PREVIOUS" "$now"; else env_del "${key}_PREVIOUS"; fi
    STACK=1
  done
  # The Zabbix scraper's code goes back with the core it came with.
  for pair in $SCRAPER_KEYS; do
    key=${pair%%:*}; old=$(env_get "${key}_PREVIOUS"); [ -n "$old" ] || continue
    say "   Zabbix scraper ${pair#*:}: $(env_get "$key") → $old"
    now=$(env_get "$key"); env_set "$key" "$old"; env_set "${key}_PREVIOUS" "${now:-../${pair#*:}}"; STACK=1
  done
  # The compose file goes back too; the one in place now is kept, and named, so a second
  # --rollback goes forward again — as the images do.
  if [ -f "$COMPOSE_MARK" ]; then
    prev=$(head -1 "$COMPOSE_MARK")
    case $prev in    # a backup beside it, by name — never a path from elsewhere
      */*) prev= ;;
      "$COMPOSE".bak-*) ;;
      *) prev= ;;
    esac
    if [ -n "$prev" ] && [ -f "$prev" ]; then
      say "   $COMPOSE: back to $prev"
      compose_put "$prev"; STACK=1
    else
      say "! $COMPOSE_MARK does not name a backup that is here — $COMPOSE stays as it is"
    fi
  fi
  # nginx.conf goes back with it (0.3.113): the old compose file's nginx cannot run the new one.
  if [ -f "$NGINX_MARK" ]; then
    prev=$(head -1 "$NGINX_MARK")
    case $prev in
      */*) prev= ;;
      nginx.conf.bak-*) ;;
      *) prev= ;;
    esac
    if [ -n "$prev" ] && [ -f "nginx/$prev" ]; then
      say "   $NGINX_CONF: back to nginx/$prev"
      nginx_put "nginx/$prev"; STACK=1; NGX_BACK=1
    else
      say "! $NGINX_MARK does not name a backup that is here — $NGINX_CONF stays as it is"
    fi
  fi
  # The data is not rolled back: the core reads what newer releases wrote. When it cannot, the
  # snapshot taken before the upgrade is named here, and how to put it back.
  if [ -f "$DATA_MARK" ] && [ -f "$(head -1 "$DATA_MARK")" ]; then
    say "   the data from before the upgrade is in $(head -1 "$DATA_MARK") — only if the core needs it: deploy/deploy.sh --restore-data $(head -1 "$DATA_MARK")"
  fi
  # --remove-orphans: going back to a compose file without the worker (or forward again to one
  # without the db) takes that container away. Never a volume.
  # shellcheck disable=SC2046
  if [ "$STACK" = 1 ]; then run docker compose up -d --remove-orphans; else run docker compose up -d $(app_services); fi
  # A bind-mounted file put back under the same image is not picked up without a recreate.
  [ "${NGX_BACK:-0}" = 0 ] || run docker compose up -d --force-recreate nginx >/dev/null 2>&1 || true
  [ "$DRY" = 1 ] || { wait_healthy && say "✓ core healthy on $PREV"; } || fail "core not healthy on $PREV either — docker compose logs core"
  exit 0
fi

# --- 2. which image ---------------------------------------------------------------------
if [ "$PULL" = 1 ]; then
  say "== git pull"
  run git -C .. pull --ff-only
fi
if [ -z "$IMAGE" ]; then
  # An install from the release's deploy bundle (install.sh, 0.3.113) has no source to build.
  [ -f ../Cargo.toml ] || fail "no source here to build from (../Cargo.toml) — this install came from a release bundle: use --upgrade[=VERSION], or --image IMAGE"
  VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' ../Cargo.toml | head -1)
  COMMIT=$(git -C .. rev-parse --short HEAD 2>/dev/null || date +%Y%m%d%H%M)
  [ -z "$(git -C .. status --porcelain -- crates ui Cargo.toml Cargo.lock deploy/Dockerfile 2>/dev/null)" ] || COMMIT=$COMMIT-dirty
  IMAGE=elasticpro-core:$VERSION-$COMMIT
fi
# nginx is given its config as a bind-mounted FILE, which goes wrong in two different ways
# whenever a release changes that file, and releases do change it (frame-ancestors is set
# by the core, /zabbix/pair is forwarded by nginx):
#   • git pull, rsync and sed -i replace the file with a new inode. The mount still points
#     at the old one, so the container goes on serving the previous config for ever —
#     a reload rereads the file it already has. Only recreating the container picks it up.
#   • an edit in place is visible inside the container, but nginx has already parsed the
#     old text and keeps serving it until it is told to reload.
# Either way the core is new and nginx is not, which is how pairing answered 404 on a
# deployment that looked healthy.
sync_nginx() {
  local disk running started changed
  [ -f nginx/nginx.conf ] || return 0
  docker compose ps --status running --format '{{.Service}}' 2>/dev/null | grep -qx nginx || return 0

  disk=$(sha256sum nginx/nginx.conf 2>/dev/null | cut -d' ' -f1)
  running=$(docker compose exec -T nginx sha256sum /etc/nginx/nginx.conf 2>/dev/null | cut -d' ' -f1)
  [ -n "$disk" ] && [ -n "$running" ] || return 0

  if [ "$disk" != "$running" ]; then
    # Stale inode: the container cannot see this file at all. Recreate, after checking the
    # config is valid — nginx that will not start is worse than nginx serving the old one.
    say "== nginx.conf was replaced — the running nginx still has the previous one"
    # Checked inside the running container, which has the certificates and the password
    # file this config refers to: a bare `nginx -t` in a throwaway container fails on a
    # missing TLS certificate and reads as a broken config.
    local check
    # Piped in, not docker cp: the edge's root is read-only (0.3.113); /tmp is its tmpfs.
    if docker compose exec -T nginx sh -c 'cat > /tmp/nginx.new.conf' < nginx/nginx.conf >/dev/null 2>&1; then
      if ! check=$(docker compose exec -T nginx nginx -t -c /tmp/nginx.new.conf 2>&1); then
        say "✗ the new nginx.conf is not valid — leaving nginx on the old one:"
        printf '  %s\n' "$check" | tail -3 >&2
        docker compose exec -T nginx rm -f /tmp/nginx.new.conf >/dev/null 2>&1 || true
        return 0
      fi
      docker compose exec -T nginx rm -f /tmp/nginx.new.conf >/dev/null 2>&1 || true
    else
      say "  (could not check it first — recreating anyway)"
    fi
    if run docker compose up -d --force-recreate nginx; then say "✓ nginx recreated with the new config"
    else say "✗ nginx could not be recreated — the core is new, nginx still has the old config"; fi
    return 0
  fi

  # Same file, but has it changed since nginx parsed it?
  started=$(docker inspect -f '{{.State.StartedAt}}' "$(docker compose ps -q nginx)" 2>/dev/null)
  [ -n "$started" ] || return 0
  changed=$(date -u -r nginx/nginx.conf +%Y-%m-%dT%H:%M:%S 2>/dev/null) || return 0
  [ "$changed" \> "${started%.*}" ] || return 0
  say "== nginx.conf changed since nginx started — reloading it"
  if docker compose exec -T nginx nginx -t >/dev/null 2>&1 && run docker compose exec -T nginx nginx -s reload; then
    say "✓ nginx reloaded"
  else
    say "✗ nginx did not reload — check: docker compose exec nginx nginx -t"
  fi
}

# --- upgrade: a published release, all three images -----------------------------------
if [ -n "$UPGRADE" ]; then
  API="https://api.github.com/repos/karthick-dkk/elasticpro"
  REG=${ELASTICPRO_REGISTRY:-karthickdk02}
  if [ "$UPGRADE" = latest ]; then
    TAG=$(curl -fsSL --max-time 20 "$API/releases/latest" 2>/dev/null | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -1)
    [ -n "$TAG" ] || fail "could not ask GitHub which release is the latest ($API) — name it: --upgrade=X.Y.Z"
    say "== latest release: $TAG"
  else
    TAG=$UPGRADE
  fi
  TARGET=${TAG#v}
  printf '%s' "$TARGET" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || fail "not a release version: $TAG (expected X.Y.Z, e.g. --upgrade=0.3.16)"
  NOW=$(version_of "$CURRENT")
  # The target's own deploy.sh does the rest (it knows what that release changed).
  self_update "$TARGET" "$NOW"
  admin_ensure

  # What changes: every released image not already at the target.
  PLAN=
  for pair in $RELEASED; do
    key=${pair%%:*}; name=${pair#*:}
    [ "$key" != ELASTICPRO_REDIS_IMAGE ] || redis_used || continue
    now=$(image_of "$key"); new="$REG/elasticpro-$name:$TARGET"
    [ "$now" = "$new" ] || PLAN="$PLAN $key=$new"
  done
  if [ -n "$NOW" ] && older "$TARGET" "$NOW" && [ "$FORCE" != 1 ]; then
    fail "$TARGET is older than the $NOW running now — use --rollback to go back, or add --force"
  fi
  # A compose file without the worker, or still with the db: the release's comes in too (or,
  # without the worker, the script stops here, nothing changed, and says why).
  compose_plan "$TARGET" "$NOW"
  nginx_plan "$TARGET" "$NOW"
  scraper_plan "$TARGET"
  # A db container the compose file no longer has (the file came by git or rsync): this restart
  # takes it away too.
  LEFTOVER_DB=0
  [ "$DROP_DB" = 1 ] || ! db_leftover || { LEFTOVER_DB=1; say "   a db container (PostgreSQL) is still there, but deploy/$COMPOSE no longer has the service — the restart removes it"; }
  if [ -z "$PLAN" ] && [ -z "$COMPOSE_NEW$NGINX_NEW" ] && [ "$LEFTOVER_DB" = 0 ] && [ -z "$SCRAPER" ]; then
    apply_config keep
    say "✓ already on $TARGET — nothing else to do (the core was not restarted: deploy.sh --apply-config does that)"
    exit 0
  fi

  # A bad config.txt stops the upgrade before anything is pulled.
  [ ! -f "$CONFIG" ] || config_validate "$CONFIG"
  say "== upgrading ${NOW:-$CURRENT} → $TARGET"
  for item in $PLAN; do
    img=${item#*=}
    if docker image inspect "$img" >/dev/null 2>&1; then say "   $img is here already"; continue; fi
    say "   pulling $img"
    run docker pull -q "$img" >/dev/null || fail "$img is not published (or cannot be pulled) — nothing changed"
  done
  scraper_fetch "$TARGET" "$REG/elasticpro-core:$TARGET"
  # The images are current and only the scraper's code is not: the record of the last upgrade, which
  # --rollback reads, stays as it is, and nothing but the scraper restarts.
  if [ -z "$PLAN" ] && [ -z "$COMPOSE_NEW$NGINX_NEW" ] && [ "$LEFTOVER_DB" = 0 ]; then
    apply_config keep
    [ -n "$SCRAPER" ] || exit 0
    BACKUP=.env.bak-$(date +%Y%m%d-%H%M%S)
    run cp .env "$BACKUP"
    scraper_env "$TARGET"
    # shellcheck disable=SC2046
    run docker compose up -d $(scraper_services)
    [ "$DRY" = 1 ] && { say "(dry run: nothing was changed)"; exit 0; }
    scraper_check
    scraper_tidy
    say "✓ the Zabbix scraper runs $TARGET's code (the images were on $TARGET already)   ·   .env before: $BACKUP"
    exit 0
  fi
  # After the pulls, so a release that is not published leaves everything as it was; before
  # the .env backup, so the way back keeps the port and memory limit config.txt asks for.
  apply_config keep
  # The new edge, asked first (0.3.113): the release's nginx image with the nginx.conf it will run
  # and this install's certificate and include files, as uid 101. A no changes nothing.
  if target_hardened "$TARGET" && grep -Eq '^  nginx:' "${COMPOSE_NEW:-$COMPOSE}"; then
    NGINX_TARGET=$(printf '%s\n' $PLAN | sed -n 's/^ELASTICPRO_NGINX_IMAGE=//p'); NGINX_TARGET=${NGINX_TARGET:-$(image_of ELASTICPRO_NGINX_IMAGE)}
    edge_check "$NGINX_TARGET" "${NGINX_NEW:-$NGINX_CONF}" \
      || fail "the $TARGET edge ($NGINX_TARGET, uid 101) does not start with this install's nginx.conf and tls/ files (above) — nothing changed. A key nginx cannot read: chgrp $(eff_gid) tls/privkey.pem && chmod 0440 tls/privkey.pem (as its owner, or root)"
  fi
  # The cluster-secrets key copied out of the volume, when the compose file that will run reads it
  # from secrets/; then the data as it was, before anything switches.
  SNAP_IMAGE=$CURRENT; docker image inspect "$SNAP_IMAGE" >/dev/null 2>&1 || SNAP_IMAGE=$REG/elasticpro-core:$TARGET
  # The key first, so the snapshot can leave it out when $KEY_FILE holds the same one (data_snapshot).
  KEYFILE_RUNS=0
  if compose_mounts_key "${COMPOSE_NEW:-$COMPOSE}"; then ensure_cluster_key "$SNAP_IMAGE"; KEYFILE_RUNS=1; fi
  data_snapshot "$SNAP_IMAGE" "$KEYFILE_RUNS"
  BACKUP=.env.bak-$(date +%Y%m%d-%H%M%S)
  run cp .env "$BACKUP"
  if [ -n "$NGINX_NEW" ]; then nginx_put "$NGINX_NEW"; else nginx_forget; fi
  if [ -n "$COMPOSE_NEW" ]; then
    compose_put "$COMPOSE_NEW"
    # Loaded with this install's .env and override files before anything restarts.
    if [ "$DRY" != 1 ] && ! err=$(docker compose config -q 2>&1); then
      compose_undo
      nginx_undo
      printf '  %s\n' "$err" | tail -5 >&2
      fail "the $TARGET $COMPOSE does not load with this install's .env and override files — nothing else was changed"
    fi
  else
    compose_forget
  fi
  # The core's previous image is always recorded; a support image's only when it moves, and
  # a stale record from an older upgrade is dropped so --rollback undoes exactly this one.
  for key in $SUPPORT_KEYS $RETIRED_KEYS; do env_del "${key}_PREVIOUS"; done
  for item in $PLAN; do
    key=${item%%=*}; img=${item#*=}
    env_set "${key}_PREVIOUS" "$(image_of "$key")"
    env_set "$key" "$img"
  done
  for item in $SCRAPER_KEYS; do env_del "${item%%:*}_PREVIOUS"; done
  scraper_env "$TARGET"
  # The db's image key leaves .env with the db; --rollback puts it back with the old file.
  if [ "$DROP_DB" = 1 ]; then
    for key in $RETIRED_KEYS; do
      img=$(env_get "$key"); [ -n "$img" ] || continue
      env_set "${key}_PREVIOUS" "$img"; env_del "$key"
    done
  fi
  printf '%s' "$PLAN" | grep -q 'ELASTICPRO_IMAGE=' || env_set ELASTICPRO_IMAGE_PREVIOUS "$CURRENT"
  say "== restarting the stack on $TARGET"
  if [ "$DROP_DB$LEFTOVER_DB" != 00 ]; then
    # The db container stops and is removed; its volume is not (no -v, no `volume rm`).
    run docker compose up -d --remove-orphans
    db_volume_note
  else
    run docker compose up -d
  fi
  [ "$DRY" = 1 ] && { say "(dry run: nothing was changed)"; exit 0; }
  say "== waiting for the core's health check (up to ${TIMEOUT}s)"
  if wait_healthy; then
    sync_nginx
    if edge_healthy; then
      say "✓ ElasticPro $TARGET is running and healthy"
      ! compose_mounts_key "$COMPOSE" || retire_volume_key "$REG/elasticpro-core:$TARGET" auto
      scraper_check
      scraper_tidy
      say "  .env before this upgrade: $BACKUP${COMPOSE_BACKUP:+   ·   $COMPOSE before: $COMPOSE_BACKUP}${NGINX_BACKUP:+   ·   $NGINX_CONF before: $NGINX_BACKUP}   ·   undo: deploy/deploy.sh --rollback"
      docker compose ps
      admin_report
      exit 0
    fi
    say "✗ the edge (nginx) is not healthy on $TARGET — last log lines:"
    docker compose logs --tail 30 nginx || true
  else
    say "✗ core not healthy on $TARGET — last log lines:"
    docker compose logs --tail 30 core || true
  fi
  say "== putting back the .env from before the upgrade"
  cp "$BACKUP" .env
  compose_undo
  nginx_undo
  docker compose up -d --remove-orphans
  [ -z "$NGINX_BACKUP" ] || docker compose up -d --force-recreate nginx >/dev/null 2>&1 || true
  # The way back gets the full wait, whatever --timeout the attempt had.
  [ "$TIMEOUT" -ge 180 ] || TIMEOUT=180
  if wait_healthy; then say "✓ back on ${NOW:-$CURRENT}, healthy"; else say "✗ not healthy on ${NOW:-$CURRENT} either — docker compose logs core"; fi
  exit 1
fi

admin_ensure
# config.txt in force before the core is switched: this deploy restarts it anyway.
apply_config keep

say "== deploying $IMAGE (running now: $CURRENT)"
BACKUP=.env.bak-$(date +%Y%m%d-%H%M%S)
run cp .env "$BACKUP"

# --- 3. build (or check the given image is here) -----------------------------------------
if [ -n "${VERSION:-}" ]; then
  say "== building (docker compose build core)"
  if [ "$DRY" = 1 ]; then say "  would: ELASTICPRO_IMAGE=$IMAGE docker compose build core"
  else ELASTICPRO_IMAGE=$IMAGE docker compose build core || fail "build failed — nothing changed; the core still runs $CURRENT"; fi
else
  docker image inspect "$IMAGE" >/dev/null 2>&1 || run docker pull "$IMAGE" || fail "image $IMAGE is not here and cannot be pulled — nothing changed"
fi

# --- 4. switch --------------------------------------------------------------------------
# The cluster-secrets key out of the data volume, when this compose file reads it from secrets/.
! compose_mounts_key "$COMPOSE" || ensure_cluster_key "$IMAGE"
[ "$IMAGE" = "$CURRENT" ] || env_set ELASTICPRO_IMAGE_PREVIOUS "$CURRENT"
env_set ELASTICPRO_IMAGE "$IMAGE"
# This deploy moves the core alone; --rollback must not also undo an older upgrade's nginx,
# nor its compose file.
for key in $SUPPORT_KEYS $RETIRED_KEYS ELASTICPRO_UI_DIR ELASTICPRO_TOOLS_DIR; do env_del "${key}_PREVIOUS"; done
compose_forget
nginx_forget
case $(env_get ELASTICPRO_UI_DIR) in
  "./$SCRAPER_DIRS/"*) [ -z "$(scraper_services)" ] || say "! the Zabbix scraper keeps the code it runs ($(env_get ELASTICPRO_UI_DIR)): this deploy moves the core only — remove ELASTICPRO_UI_DIR and ELASTICPRO_TOOLS_DIR from .env to run this checkout's ui and tools" ;;
esac
say "== restarting $([ "$ALL" = 1 ] && echo "the stack" || app_services)"
# shellcheck disable=SC2046
if [ "$ALL" = 1 ]; then run docker compose up -d; else run docker compose up -d $(app_services); fi
[ "$DRY" = 1 ] && { say "(dry run: nothing was changed)"; exit 0; }

# --- 5. healthy, or back ------------------------------------------------------------------
say "== waiting for the core's health check (up to ${TIMEOUT}s)"
if wait_healthy; then
  say "✓ core healthy on $IMAGE"
  sync_nginx
  ! compose_mounts_key "$COMPOSE" || retire_volume_key "$IMAGE" auto
  say "  .env before this deploy: $BACKUP   ·   undo: deploy/deploy.sh --rollback"
  # This deploy restarts the core alone, so a db container the compose file no longer has stays.
  ! db_leftover || say "! a db container (PostgreSQL) is still there, but deploy/$COMPOSE no longer has the service — ElasticPro never used it. docker compose up -d --remove-orphans removes it (its db-data volume is kept)."
  docker compose ps
  admin_report
  exit 0
fi
say "✗ core not healthy on $IMAGE — last log lines:"
docker compose logs --tail 30 core || true
if [ "$IMAGE" != "$CURRENT" ]; then
  say "== rolling back to $CURRENT"
  env_set ELASTICPRO_IMAGE "$CURRENT"
  # This deploy never happened: --rollback keeps meaning what it meant before it.
  if [ -n "$PREVIOUS_BEFORE" ]; then env_set ELASTICPRO_IMAGE_PREVIOUS "$PREVIOUS_BEFORE"; else sed -i.tmp '/^ELASTICPRO_IMAGE_PREVIOUS=/d' .env && rm -f .env.tmp; fi
  # shellcheck disable=SC2046
  docker compose up -d $(app_services)
  [ "$TIMEOUT" -ge 180 ] || TIMEOUT=180
  if wait_healthy; then say "✓ back on $CURRENT, healthy"; else say "✗ not healthy on $CURRENT either — docker compose logs core"; fi
fi
exit 1
