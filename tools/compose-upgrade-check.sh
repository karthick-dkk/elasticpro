#!/usr/bin/env bash
# deploy.sh --upgrade and the compose file (deploy/README.md "Upgrading to 0.3.54 or later"),
# checked with --dry-run against a throwaway install and a release mirror on disk
# (ELASTICPRO_RELEASE_URL=file://…), so nothing is fetched, pulled or started:
#
#   1. a file exactly as the running release shipped it is replaced (adds the worker);
#   2. so is one as an OLDER release shipped it, found by the file's own image pins — a
#      deploy.sh from before 0.3.54 upgraded the images and left the file behind;
#   3. a file edited by hand is refused, and so is one whose pins disagree;
#   4. --replace-compose replaces an edited file;
#   5. a dry run never changes the file;
#   6. a file that still has the db service (PostgreSQL, gone from the stack) is replaced: the
#      db goes with --remove-orphans, its volume is kept, elasticpro-postgres is never pulled,
#      and ELASTICPRO_DB_IMAGE leaves .env (kept as _PREVIOUS); an edited one is left alone
#      with a note, and the upgrade goes on;
#   7. the same upgrade for real, then --rollback (the db file and image back) and --rollback
#      again — against a stand-in `docker` that records what it was asked, so nothing starts;
#   8. --upgrade puts the target release's own deploy.sh in place and runs it (0.3.79): not on a
#      dry run, not with ELASTICPRO_NO_SELF_UPDATE=1, not when the fetched one does not parse,
#      once (no loop), and the old script is kept as deploy.sh.previous.
#   9. the first administrator (0.3.82): a fresh install (no core container, no core-data volume)
#      gets a random password file, private, shown never on stdout; a dry run makes nothing; an
#      install that has run before never gets one; an existing file is never replaced; a password
#      the core did not use is removed; the compose file mounts it and points the core at it; an
#      existing install where secrets/admin cannot be made still upgrades; a fresh install whose
#      .env has no ELASTICPRO_GID gets this user's group (written to .env), and a group the user is
#      not in is a clear error.
#  10. a Zabbix scraper's code (0.3.93): with the plan scraper in the stack, an upgrade copies ui and
#      tools out of the new core image and points .env there, also on an install whose images are
#      already current; --rollback goes back and forward; code no longer needed is removed; a folder
#      the operator named is left alone; an image without the code changes nothing; a stack without a
#      scraper is untouched; a dry run makes nothing.
#  11. the hardened stack as shipped (0.3.113): every service in the compose files drops all
#      capabilities, has a read-only root and no-new-privileges, runs as a non-root user (only the
#      one-shot *-init services as root) and the long-running ones have health checks; no password
#      on a command line; the log forwarder mounts the activity-log volume read-only and never
#      core-data; nginx.conf: server_tokens off, HSTS (also on 429), ECDHE+AEAD ciphers only,
#      TLS 1.2/1.3, no tickets, Permissions-Policy, no CSP, dotfiles refused, 8443, no query in logs;
#      base images pinned by digest.
#  12. deploy.sh (0.3.113): release files must match SHA256SUMS.txt (deploy.sh, the compose file;
#      tampered → refused with nothing pulled; no list → refused unless --allow-unverified); a
#      script an older one put in place checks itself; config.txt renders the SNI default server
#      (names only, not with an IP, not with SNI_STRICT=false), LISTEN_ADDR, single sign-on (half a
#      setup refused) and log shipping (syslog TLS, https; a target with ; refused); .env and
#      config.txt 0640, backups pruned to 5; --preflight only reports; an install from before the
#      hardened stack is upgraded for real: compose file and nginx.conf replaced (an edited old
#      nginx.conf refused), the new edge asked first (refused → nothing switched), a 0600 data
#      snapshot, the cluster-secrets key moved out of the volume (0660; 0640 as root), --rollback puts both
#      files back and names the snapshot, --restore-data says what it would do. The list's
#      signature (a stand-in cosign that passes only a bundle made for that list AND that tag):
#      missing, from another release, cosign absent, or a list not naming the release's deploy
#      bundle → refused unless --allow-unverified. Single sign-on: no Bearer exemption at the sign-in
#      check, an API token (exact format) reaches /bridge only, without cookies; rd fixed. The
#      cluster-secrets key is not made when the project cannot be told. Paths outside the
#      containers' group are left as they are, and named.
#  13. tools/install.sh (0.3.113): installs the release's deploy bundle and nothing else, verified
#      before unpacking (signed list for that tag, checksum, paths inside deploy/, no links);
#      tampered, unsigned, no cosign → nothing installed; --allow-unverified takes the source
#      archive, said so.
#
# The mirror's releases are made from today's deploy/docker-compose.yml: the target is it as
# it is, an older release is it without the worker (and with the db it had then) and with its
# pins set to that version.
#
#   tools/compose-upgrade-check.sh
set -euo pipefail
cd "$(dirname "$0")/.."
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
fail=0
ok()  { echo "  ✓ $1"; }
bad() { echo "  ✗ $1"; fail=1; }

# The db service as releases up to 0.3.76 shipped it, the secret and the volume with it.
cat > "$T/db-service.yml" <<'EOF'
  db:
    image: ${ELASTICPRO_DB_IMAGE:-karthickdk02/elasticpro-postgres:0.0.0}
    restart: unless-stopped
    environment:
      POSTGRES_DB: elasticpro
      POSTGRES_USER: elasticpro
      POSTGRES_PASSWORD_FILE: /run/secrets/db_password
    secrets: [db_password]
    volumes:
      - db-data:/var/lib/postgresql/data
      - ./db/init.sql:/docker-entrypoint-initdb.d/init.sql:ro
    networks: [internal]
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U elasticpro"]
      interval: 10s

secrets:
  db_password:
    file: ./secrets/db_password

EOF

# A release's compose file: today's, pins at $1; with the worker when $2 has `worker`, with the
# db when it has `db`.
release() {
  local f=$T/mirror/v$1/deploy/docker-compose.yml
  mkdir -p "$(dirname "$f")"
  if case " ${2:-} " in *" db "*) true ;; *) false ;; esac; then
    awk -v svc="$T/db-service.yml" '
      /^volumes:/ { while ((getline l < svc) > 0) print l }
      { print }
      /^  core-data:/ { print "  db-data:" }' deploy/docker-compose.yml > "$f"
  else
    cp deploy/docker-compose.yml "$f"
  fi
  sed -i.bak -E "s/(elasticpro-(nginx|postgres|redis)):[0-9]+\.[0-9]+\.[0-9]+/\1:$1/" "$f"
  case " ${2:-} " in *" worker "*) ;; *) sed -i.bak 's/^  worker:/  worker_was_not_here_yet:/' "$f" ;; esac
  rm -f "$f.bak"
  mkdir -p "$(dirname "$f")/nginx"
  # From before the unprivileged edge (0.3.113) when $2 has `old`: no hardening, nginx on 443, and
  # nothing 0.3.113 added to the core's mounts (the cluster-secrets key folder, the TLS chain) — so
  # a --rollback to it is a rollback to a core that reads its key only from the data volume.
  if case " ${2:-} " in *" old "*) true ;; *) false ;; esac; then
    sed -i.bak -e '/no-new-privileges/d' -e '/^[[:space:]]*- [^#]*secrets\/cluster-secret:\/run\/elasticpro-cluster-key/d' \
      -e '/^[[:space:]]*- [^#]*tls\/fullchain.pem:\/run\/elasticpro-tls/d' "$f"; rm -f "$f.bak"
    ! grep -q 'cluster-secret:/run/elasticpro-cluster-key' "$f" || { echo "fixture: the old release still mounts the key folder" >&2; exit 1; }
    sed -E 's/listen([[:space:]]+)8443/listen\1443/' deploy/nginx/nginx.conf > "$(dirname "$f")/nginx/nginx.conf"
  else
    cp deploy/nginx/nginx.conf "$(dirname "$f")/nginx/nginx.conf"
  fi
}
release 9.9.0 worker      # the target: no db
release 9.8.0 db          # running now
release 9.7.0 db          # the one before (ELASTICPRO_IMAGE_PREVIOUS)
release 9.6.0 "worker db" # a release with the worker and still the db
release 9.1.0 db          # installed with, long ago
release 9.5.0 "worker old" # before the hardened stack (section 11)

# The target's release assets (0.3.113): what --upgrade puts in place comes from here, and must
# match SHA256SUMS.txt. The raw mirror above only serves to compare with what releases shipped.
# Every signed release lists its deploy bundle (elasticpro-deploy-<v>.tar.gz) and signs the list:
# here a stand-in bundle "signed:v<version>:<sha256 of the list>", which only the stand-in cosign
# below accepts, and only for that tag.
mkdir -p "$T/bundle-src/deploy"
printf 'services: {}\n' > "$T/bundle-src/deploy/docker-compose.yml"
printf '#!/usr/bin/env bash\necho BUNDLE-TRIAL-SETUP\nexit 3\n' > "$T/bundle-src/deploy/trial-setup.sh"
chmod +x "$T/bundle-src/deploy/trial-setup.sh"
# The stand-in cosign, on PATH for every run below (moved away where a test wants none): passes
# verify-blob only for the release workflow's identity for exactly the tag the bundle was made for,
# the Actions issuer, and the very list it was made from.
mkdir -p "$T/cbin"
cat > "$T/cbin/cosign" <<'EOF'
#!/usr/bin/env bash
[ "${1:-}" = verify-blob ] || exit 2; shift
b= id= iss= blob=
while [ $# -gt 0 ]; do
  case $1 in
    --bundle|--signature) b=$2; shift 2 ;;
    --certificate) shift 2 ;;
    --certificate-identity-regexp) id=$2; shift 2 ;;
    --certificate-oidc-issuer) iss=$2; shift 2 ;;
    *) blob=$1; shift ;;
  esac
done
[ "$iss" = https://token.actions.githubusercontent.com ] || exit 1
tag=$(cut -d: -f2 "$b"); sha=$(cut -d: -f3 "$b")
ve=$(printf '%s' "${tag#v}" | sed 's/\./\\./g')
[ "$id" = "^https://github\\.com/karthick-dkk/elasticpro/\\.github/workflows/build\\.yml@refs/tags/v${ve}\$" ] || exit 1
[ "$(sha256sum "$blob" | cut -c1-64)" = "$sha" ] || exit 1
EOF
chmod +x "$T/cbin/cosign"
export PATH="$T/cbin:$PATH"
sign() { printf 'signed:v%s:%s' "$1" "$(sha256sum "$T/assets/v$1/SHA256SUMS.txt" | cut -c1-64)" > "$T/assets/v$1/SHA256SUMS.txt.bundle"; }
sums() {
  [ -e "$T/assets/v$1/elasticpro-deploy-$1.tar.gz" ] || tar -czf "$T/assets/v$1/elasticpro-deploy-$1.tar.gz" -C "$T/bundle-src" deploy
  ( cd "$T/assets/v$1" && sha256sum $(ls | grep -v '^SHA256SUMS') > SHA256SUMS.txt.new && mv SHA256SUMS.txt.new SHA256SUMS.txt )
  sign "$1"
}
mkdir -p "$T/assets/v9.9.0"
cp "$T/mirror/v9.9.0/deploy/docker-compose.yml" "$T/assets/v9.9.0/docker-compose.yml"
cp "$T/mirror/v9.9.0/deploy/nginx/nginx.conf" "$T/assets/v9.9.0/nginx.conf"
sums 9.9.0

mkdir -p "$T/inst"
cp -R deploy "$T/inst/deploy"
cp Cargo.toml "$T/inst/"
rm -rf "$T/inst/deploy/.env" "$T/inst/deploy/secrets" "$T/inst/deploy/.compose-previous" "$T/inst/deploy"/docker-compose.yml.bak-*
mkdir -p "$T/inst/deploy/secrets"
echo not-a-real-password > "$T/inst/deploy/secrets/db_password"
cat > "$T/inst/deploy/.env" <<EOF
ELASTICPRO_IMAGE=karthickdk02/elasticpro-core:9.8.0
ELASTICPRO_NGINX_IMAGE=karthickdk02/elasticpro-nginx:9.8.0
ELASTICPRO_DB_IMAGE=karthickdk02/elasticpro-postgres:9.8.0
ELASTICPRO_IMAGE_PREVIOUS=karthickdk02/elasticpro-core:9.7.0
EOF

# Puts $1 in place as the install's compose file, dry-runs the upgrade to 9.9.0 with the rest
# of the arguments; OUT is what it said, RC how it ended, and the file must be as it was.
OUT=; RC=0
try() {
  local file=$1; shift
  cp "$file" "$T/inst/deploy/docker-compose.yml"
  cp "$file" "$T/before.yml"
  RC=0
  OUT=$(cd "$T/inst/deploy" && ELASTICPRO_RELEASE_URL="file://$T/mirror" ELASTICPRO_RELEASE_ASSETS_URL="file://$T/assets" COMPOSE_PROJECT_NAME=ep-compose-check-none \
        ./deploy.sh --upgrade=9.9.0 --dry-run "$@" 2>&1) || RC=$?
  cmp -s "$T/before.yml" "$T/inst/deploy/docker-compose.yml" || bad "a dry run changed the compose file ($*)"
}
says() { case $OUT in *"$1"*) return 0 ;; esac; return 1; }

echo "== deploy.sh --upgrade: the compose file"
try "$T/mirror/v9.8.0/deploy/docker-compose.yml"
says "as 9.8.0 shipped it" && [ $RC = 0 ] && ok "the running release's file is replaced" \
  || bad "the running release's file (rc $RC): $OUT"

try "$T/mirror/v9.7.0/deploy/docker-compose.yml"
says "as 9.7.0 shipped it" && [ $RC = 0 ] && ok "the previous release's file is replaced" \
  || bad "the previous release's file (rc $RC): $OUT"

try "$T/mirror/v9.1.0/deploy/docker-compose.yml"
says "as 9.1.0 shipped it" && [ $RC = 0 ] && ok "an older release's file is found by its pins and replaced" \
  || bad "an older release's file (rc $RC): $OUT"

sed 's/restart: unless-stopped/restart: always/' "$T/mirror/v9.1.0/deploy/docker-compose.yml" > "$T/edited.yml"
try "$T/edited.yml"
says "it was edited here" && [ $RC != 0 ] && ok "an edited file is refused" \
  || bad "an edited file was not refused (rc $RC): $OUT"

sed -E 's/elasticpro-nginx:9\.1\.0/elasticpro-nginx:9.4.0/' "$T/mirror/v9.1.0/deploy/docker-compose.yml" > "$T/mixed.yml"
try "$T/mixed.yml"
says "it was edited here" && [ $RC != 0 ] && ok "a file whose pins disagree is refused" \
  || bad "a file whose pins disagree was not refused (rc $RC): $OUT"

try "$T/edited.yml" --replace-compose
says "(--replace-compose" && [ $RC = 0 ] && ok "--replace-compose replaces an edited file" \
  || bad "--replace-compose (rc $RC): $OUT"

echo "== deploy.sh --upgrade: the db service leaves (dry run)"
try "$T/mirror/v9.6.0/deploy/docker-compose.yml"
says "as 9.6.0 shipped it" && says "takes out the unused PostgreSQL service db" && [ $RC = 0 ] \
  && ok "a file with the worker and the db, as a release shipped it, is replaced" \
  || bad "a file with the db (rc $RC): $OUT"
says "would: docker compose up -d --remove-orphans" && ok "the stack comes up with --remove-orphans (the db container goes)" \
  || bad "no --remove-orphans: $OUT"
says "ep-compose-check-none_db-data is kept" && says "docker volume rm ep-compose-check-none_db-data" \
  && ok "the db-data volume is kept, and the way to delete it by hand is named" || bad "no volume note: $OUT"
says "would: remove ELASTICPRO_DB_IMAGE from .env" && says "would: set ELASTICPRO_DB_IMAGE_PREVIOUS=karthickdk02/elasticpro-postgres:9.8.0" \
  && ok "ELASTICPRO_DB_IMAGE leaves .env, kept as ELASTICPRO_DB_IMAGE_PREVIOUS" || bad "ELASTICPRO_DB_IMAGE in .env: $OUT"
says "elasticpro-postgres:9.9.0" && bad "elasticpro-postgres:9.9.0 was planned: $OUT" || ok "elasticpro-postgres is not pulled or set"
case $OUT in *"would: docker volume"*|*"would: docker compose down"*) bad "a volume would be removed: $OUT" ;; *) ok "nothing removes a volume" ;; esac

sed 's/restart: unless-stopped/restart: always/' "$T/mirror/v9.6.0/deploy/docker-compose.yml" > "$T/edited-db.yml"
try "$T/edited-db.yml"
says "still has the db service" && says "left as it is" && [ $RC = 0 ] \
  && ok "an edited file with the db is left alone, with a note, and the upgrade goes on" \
  || bad "an edited file with the db (rc $RC): $OUT"
says "would: docker compose up -d --remove-orphans" && bad "the edited file's db would be removed: $OUT" || ok "the edited file's db keeps running (no --remove-orphans)"
says "would: remove ELASTICPRO_DB_IMAGE" && bad "ELASTICPRO_DB_IMAGE removed although the db stays: $OUT" || ok "ELASTICPRO_DB_IMAGE stays while the file has the db"

# --- 7. for real, against a stand-in docker --------------------------------------------------
# Answers what deploy.sh asks: every container healthy, the services read from the compose file,
# an image "here" once pulled (or seeded), and every call written to $SHIM_LOG.
mkdir -p "$T/bin"
cat > "$T/bin/docker" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$SHIM_LOG"
case "$1 ${2:-}" in
  "compose version") echo "Docker Compose version v2-shim" ;;
  "compose config")
    case " $* " in
      *" --services "*) awk '/^services:/{f=1;next} /^[^ #]/{f=0} f && /^  [a-z_-]+:/{sub(/:.*/,"");sub(/^  /,"");print}' docker-compose.yml; [ "${SHIM_SCRAPER:-0}" = 0 ] || echo "$SHIM_SCRAPER" ;;
      *" -q "*) ;;
      *) [ "${SHIM_NOPROJ:-0}" = 1 ] || echo "name: shimproj" ;;   # SHIM_NOPROJ=1: the project cannot be told
    esac ;;
  "compose ps")
    # SHIM_FRESH=1: no container of this project has ever existed (ps -a finds none).
    case " $* " in *" -a "*) [ "${SHIM_FRESH:-0}" = 1 ] && exit 0 ;; esac
    case " $* " in *" -q "*) echo "shim-${*: -1}" ;; esac ;;
  "compose logs") [ "${SHIM_SEEDED:-0}" = 1 ] && echo '{"fields":{"message":"no accounts existed: created the first one, with the password from ELASTICPRO_INITIAL_ADMIN_PASSWORD_FILE"}}' ;;
  "volume ls") [ "${SHIM_FRESH:-0}" = 1 ] || echo shimproj_core-data ;;
  "volume inspect") [ "${SHIM_FRESH:-0}" = 1 ] && exit 1 ;;
  # 0.3.113: the data snapshot (tar to stdout), the look into the volume for the cluster-secrets
  # key, the key itself, and the new edge's nginx -t (SHIM_EDGE_BAD=1: it refuses).
  "run "*)
    case " $* " in
      *" tar "*) tar -czf - --files-from /dev/null ;;
      *"cluster-secrets.key ]"*) echo "${SHIM_KEY_STATE:-none}" ;;
      # The copy left in the volume (retire_volume_key, key_to_volume): its hash, removed, put back.
      # SHIM_KEY_STATE=key: the volume starts with the key; the files beside $SHIM_LOG remember.
      *"cluster-secrets.key; if"*)
        if [ -e "$SHIM_LOG.volkey" ] || { [ "${SHIM_KEY_STATE:-none}" = key ] && [ ! -e "$SHIM_LOG.volkey-gone" ]; }; then
          printf '%064d' 7 | sha256sum | cut -c1-64
        else echo none; fi ;;
      *"--entrypoint rm "*"cluster-secrets.key"*) rm -f "$SHIM_LOG.volkey"; : > "$SHIM_LOG.volkey-gone" ;;
      *"set -C; cat > /d/cluster-secrets.key"*) cat > "$SHIM_LOG.volkey"; rm -f "$SHIM_LOG.volkey-gone" ;;
      *" cat "*) printf '%064d\n' 7 ;;
      *"--entrypoint nginx"*) [ "${SHIM_EDGE_BAD:-0}" = 1 ] && { echo "nginx: [emerg] cannot load certificate key"; exit 1; } ;;
    esac ;;
  "inspect "*) echo healthy ;;
  "image inspect") grep -qxF "$3" "$SHIM_IMAGES"; exit $? ;;
  "create "*) echo shim-created ;;
  "cp shim-created:/app/ui") mkdir -p "$3/js/core"; echo "// ui" > "$3/js/core/state.js" ;;
  "cp shim-created:/app/tools") [ "${SHIM_NO_TOOLS:-0}" = 1 ] && exit 1; mkdir -p "$3"; echo "// tools" > "$3/elasticpro-scrape.mjs" ;;
  "pull "*) printf '%s\n' "${*: -1}" >> "$SHIM_IMAGES" ;;
esac
exit 0
EOF
chmod +x "$T/bin/docker"

R=$T/real/deploy
mkdir -p "$T/real"
cp -R "$T/inst/deploy" "$R"; cp Cargo.toml "$T/real/"
cp "$T/mirror/v9.6.0/deploy/docker-compose.yml" "$R/docker-compose.yml"
cat > "$R/.env" <<EOF
ELASTICPRO_IMAGE=karthickdk02/elasticpro-core:9.6.0
ELASTICPRO_NGINX_IMAGE=karthickdk02/elasticpro-nginx:9.6.0
ELASTICPRO_DB_IMAGE=karthickdk02/elasticpro-postgres:9.6.0
EOF
printf '%s\n' karthickdk02/elasticpro-core:9.6.0 karthickdk02/elasticpro-nginx:9.6.0 karthickdk02/elasticpro-postgres:9.6.0 > "$T/images"
real() {
  RC=0
  : > "$T/shim.log"
  OUT=$(cd "$R" && PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" SHIM_IMAGES="$T/images" ELASTICPRO_RELEASE_URL="file://$T/mirror" ELASTICPRO_RELEASE_ASSETS_URL="file://$T/assets" \
        ./deploy.sh --timeout 5 "$@" 2>&1) || RC=$?
  LOG=$(cat "$T/shim.log")
}
env_is() { [ "$(sed -n "s/^$1=//p" "$R/.env" | tail -1)" = "$2" ]; }
no_volume_touched() {
  # (`run … -v VOL:/d:ro` is a mount — the data snapshot, read-only — not a removal.)
  if printf '%s\n' "$LOG" | grep -Eq 'volume rm|compose down|--volumes|^compose .*rm .*-v( |$)'; then bad "$1: a volume was removed: $LOG"; else ok "$1: no volume was removed"; fi
}

echo "== deploy.sh --upgrade from a compose file with the db, for real, then --rollback"
real --upgrade=9.9.0
[ $RC = 0 ] && ok "the upgrade ran" || bad "the upgrade (rc $RC): $OUT"
# No deploy.sh in the mirror (section 8 adds one): the fetch fails and the installed script goes on.
case $OUT in *"could not be fetched"*) ok "no deploy.sh in the mirror: the installed one went on, and said so" ;; *) bad "no note that the script could not be fetched: $OUT" ;; esac
cmp -s "$R/docker-compose.yml" "$T/mirror/v9.9.0/deploy/docker-compose.yml" && ok "the 9.9.0 file (no db) is in place" || bad "the compose file is not the 9.9.0 one"
prev=$(head -1 "$R/.compose-previous" 2>/dev/null || true)
[ -n "$prev" ] && cmp -s "$R/$prev" "$T/mirror/v9.6.0/deploy/docker-compose.yml" && ok "the old file (with the db) is kept as $prev, named in .compose-previous" \
  || bad "no backup of the old file named in .compose-previous ($prev)"
case $LOG in *"compose up -d --remove-orphans"*) ok "docker compose up -d --remove-orphans: the db container goes" ;; *) bad "no up --remove-orphans: $LOG" ;; esac
case $LOG in *"pull"*"postgres"*) bad "elasticpro-postgres was pulled: $LOG" ;; *) ok "elasticpro-postgres was not pulled" ;; esac
case $LOG in *"pull -q karthickdk02/elasticpro-core:9.9.0"*) ok "the core image was pulled" ;; *) bad "the core was not pulled: $LOG" ;; esac
no_volume_touched "upgrade"
case $OUT in *"shimproj_db-data is kept"*) ok "it says the volume shimproj_db-data is kept" ;; *) bad "no volume note: $OUT" ;; esac
! grep -q '^ELASTICPRO_DB_IMAGE=' "$R/.env" && env_is ELASTICPRO_DB_IMAGE_PREVIOUS karthickdk02/elasticpro-postgres:9.6.0 \
  && ok ".env: ELASTICPRO_DB_IMAGE removed, kept as ELASTICPRO_DB_IMAGE_PREVIOUS" || bad ".env after the upgrade: $(cat "$R/.env")"
env_is ELASTICPRO_NGINX_IMAGE karthickdk02/elasticpro-nginx:9.9.0 && env_is ELASTICPRO_IMAGE karthickdk02/elasticpro-core:9.9.0 \
  && ok ".env: core and nginx on 9.9.0" || bad ".env images: $(cat "$R/.env")"

[ ! -e "$R/secrets/admin/initial_admin_password" ] && ok "an install that has run before is given no first-administrator password" \
  || bad "an existing install was given a first-administrator password file"
case $OUT in *"first administrator"*) bad "an upgrade of an existing install talked about a first administrator: $OUT" ;; *) ok "and says nothing about one" ;; esac

sleep 1    # the backups are named by the second
real --rollback
[ $RC = 0 ] && ok "--rollback ran" || bad "--rollback (rc $RC): $OUT"
cmp -s "$R/docker-compose.yml" "$T/mirror/v9.6.0/deploy/docker-compose.yml" && ok "the old file, with the db, is back" || bad "the old compose file is not back"
env_is ELASTICPRO_DB_IMAGE karthickdk02/elasticpro-postgres:9.6.0 && ! grep -q '^ELASTICPRO_DB_IMAGE_PREVIOUS=' "$R/.env" \
  && ok ".env: ELASTICPRO_DB_IMAGE is back on the image the db ran" || bad ".env after --rollback: $(cat "$R/.env")"
env_is ELASTICPRO_IMAGE karthickdk02/elasticpro-core:9.6.0 && env_is ELASTICPRO_NGINX_IMAGE karthickdk02/elasticpro-nginx:9.6.0 \
  && ok ".env: core and nginx back on 9.6.0" || bad ".env images after --rollback: $(cat "$R/.env")"
case $LOG in *"compose up -d --remove-orphans"*) ok "the stack comes up again (the db with its kept volume)" ;; *) bad "no compose up: $LOG" ;; esac
no_volume_touched "rollback"

sleep 1
real --rollback
[ $RC = 0 ] && cmp -s "$R/docker-compose.yml" "$T/mirror/v9.9.0/deploy/docker-compose.yml" \
  && ok "a second --rollback goes forward again (the file without the db)" || bad "second --rollback (rc $RC): $OUT"
no_volume_touched "second rollback"

# --- 8. the script brings itself up to date (0.3.79) ------------------------------------------
# The mirror's 9.9.0 deploy.sh is today's with one line that says it ran. Sections 1-7 had no
# deploy.sh in the mirror: there the fetch failed and the installed script went on (checked too).
echo "== deploy.sh --upgrade: the target release's deploy.sh does the upgrade"
awk '{ print } /^set -euo pipefail$/ && !d { print "echo \"MIRROR-9.9.0-SCRIPT-RAN self=${ELASTICPRO_SELF_UPDATED:-}\""; d=1 }' deploy/deploy.sh > "$T/mirror/v9.9.0/deploy/deploy.sh"
# Since 0.3.113 the script comes from the release's assets, listed in its SHA256SUMS.txt.
cp "$T/mirror/v9.9.0/deploy/deploy.sh" "$T/assets/v9.9.0/deploy.sh"; sums 9.9.0
S=$T/self/deploy
mkdir -p "$T/self"
cp -R "$T/inst/deploy" "$S"; cp Cargo.toml "$T/self/"
cp "$T/mirror/v9.8.0/deploy/docker-compose.yml" "$S/docker-compose.yml"
cp deploy/deploy.sh "$T/installed.sh"
selfrun() {
  RC=0
  : > "$T/shim.log"; printf '%s\n' karthickdk02/elasticpro-core:9.8.0 karthickdk02/elasticpro-nginx:9.8.0 > "$T/images"
  OUT=$(cd "$S" && PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" SHIM_IMAGES="$T/images" ELASTICPRO_RELEASE_URL="file://$T/mirror" ELASTICPRO_RELEASE_ASSETS_URL="file://$T/assets" \
        "$@" 2>&1) || RC=$?
  LOG=$(cat "$T/shim.log")
}
selfrun ./deploy.sh --timeout 5 --upgrade=9.9.0 --dry-run
cmp -s "$S/deploy.sh" "$T/installed.sh" && [ ! -e "$S/deploy.sh.previous" ] && ok "a dry run keeps the installed script" || bad "a dry run replaced the script"
case $OUT in *"would: put the 9.9.0 deploy.sh in place"*) ok "the dry run says it would put the 9.9.0 script in place" ;; *) bad "the dry run did not say so: $OUT" ;; esac
case $OUT in *MIRROR-9.9.0-SCRIPT-RAN*) bad "the dry run ran the fetched script: $OUT" ;; *) ok "the dry run did not run the fetched script" ;; esac

selfrun env ELASTICPRO_NO_SELF_UPDATE=1 ./deploy.sh --timeout 5 --upgrade=9.9.0 --dry-run
case $OUT in *"9.9.0 deploy.sh"*|*MIRROR-9.9.0*) bad "ELASTICPRO_NO_SELF_UPDATE=1 still fetched the script: $OUT" ;; *) ok "ELASTICPRO_NO_SELF_UPDATE=1 keeps the installed script" ;; esac

printf '#!/usr/bin/env bash\nif then fi --upgrade\n' > "$T/broken.sh"; cp "$T/assets/v9.9.0/deploy.sh" "$T/good.sh"; cp "$T/broken.sh" "$T/assets/v9.9.0/deploy.sh"; sums 9.9.0
selfrun ./deploy.sh --timeout 5 --upgrade=9.9.0 --dry-run
case $OUT in *"is not a deploy script"*) ok "a fetched script that does not parse is refused; the installed one goes on" ;; *) bad "a broken fetched script was not refused: $OUT" ;; esac
cp "$T/good.sh" "$T/assets/v9.9.0/deploy.sh"; sums 9.9.0

# 0.3.113: a script that does not match its checksum stops the upgrade — nothing changed.
printf '\n# tampered\n' >> "$T/assets/v9.9.0/deploy.sh"
selfrun ./deploy.sh --timeout 5 --upgrade=9.9.0
moved=$(printf '%s\n' "$LOG" | grep -cE 'pull|up -d' || true)
if [ $RC != 0 ] && case $OUT in *"deploy.sh of 9.9.0 does not match its checksum"*) true ;; *) false ;; esac \
   && cmp -s "$S/deploy.sh" "$T/installed.sh" && [ ! -e "$S/deploy.sh.previous" ] && [ "$moved" = 0 ]; then
  ok "a deploy.sh that does not match SHA256SUMS.txt is refused: nothing pulled or started, the script kept"
else bad "a tampered deploy.sh (rc $RC, $moved pulls/ups): $OUT"; fi
cp "$T/good.sh" "$T/assets/v9.9.0/deploy.sh"
# No SHA256SUMS.txt at all: the script is not taken from the raw files unless --allow-unverified.
mv "$T/assets/v9.9.0/SHA256SUMS.txt" "$T/sums.away"
selfrun ./deploy.sh --timeout 5 --upgrade=9.9.0 --dry-run
case $OUT in *"could not be fetched and verified (the release has no SHA256SUMS.txt"*) ok "no SHA256SUMS.txt: the raw script is not used" ;; *) bad "no sums (rc $RC): $OUT" ;; esac
selfrun ./deploy.sh --timeout 5 --upgrade=9.9.0 --dry-run --allow-unverified
case $OUT in *"deploy.sh of 9.9.0: NOT VERIFIED (--allow-unverified)"*) ok "--allow-unverified takes the raw script, and says NOT VERIFIED" ;; *) bad "--allow-unverified (rc $RC): $OUT" ;; esac
mv "$T/sums.away" "$T/assets/v9.9.0/SHA256SUMS.txt"; sums 9.9.0

selfrun ./deploy.sh --timeout 5 --upgrade=9.9.0
[ $RC = 0 ] && ok "the upgrade ran" || bad "the self-updating upgrade (rc $RC): $OUT"
cmp -s "$S/deploy.sh" "$T/mirror/v9.9.0/deploy/deploy.sh" && ok "the 9.9.0 deploy.sh is in place" || bad "the script was not replaced"
cmp -s "$S/deploy.sh.previous" "$T/installed.sh" && ok "the old script is kept as deploy.sh.previous" || bad "no deploy.sh.previous"
[ -x "$S/deploy.sh" ] && ok "the new script is executable" || bad "the new script is not executable"
case $OUT in *"MIRROR-9.9.0-SCRIPT-RAN self=9.9.0"*) ok "the 9.9.0 script ran the upgrade, with the same options" ;; *) bad "the fetched script did not run: $OUT" ;; esac
[ "$(printf '%s' "$OUT" | grep -c 'MIRROR-9.9.0-SCRIPT-RAN')" = 1 ] && ok "it switched once (no loop)" || bad "the script ran more than once: $OUT"
case $LOG in *"pull -q karthickdk02/elasticpro-core:9.9.0"*) ok "and the upgrade itself went on (the core was pulled)" ;; *) bad "the upgrade did not go on after the switch: $LOG" ;; esac

selfrun ./deploy.sh --timeout 5 --upgrade=9.9.0
case $OUT in *"is in place (the old one"*) bad "the same script was put in place again: $OUT" ;; *) ok "a script already the target's is kept as it is" ;; esac

# A script an OLDER deploy.sh put in place (0.3.112 fetched the raw file, unchecked) checks its
# own bytes first; one that does not match puts the previous script back and stops.
printf '\n# not what the release shipped\n' >> "$S/deploy.sh"; cp "$T/installed.sh" "$S/deploy.sh.previous"
selfrun env ELASTICPRO_SELF_UPDATED=9.9.0 ./deploy.sh --timeout 5 --upgrade=9.9.0
[ $RC != 0 ] && case $OUT in *"does not match the 9.9.0 SHA256SUMS.txt"*) true ;; *) false ;; esac && cmp -s "$S/deploy.sh" "$T/installed.sh" \
  && ok "a script put in place unverified that does not match the release is refused, the previous one put back" || bad "self check (rc $RC): $OUT"
cp "$T/assets/v9.9.0/deploy.sh" "$S/deploy.sh"
selfrun env ELASTICPRO_SELF_UPDATED=9.9.0 ./deploy.sh --timeout 5 --upgrade=9.9.0 --dry-run
case $OUT in *"this script matches the 9.9.0 SHA256SUMS.txt"*) ok "one that matches says so and goes on" ;; *) bad "self check of a good script (rc $RC): $OUT" ;; esac
case $OUT in *"9.9.0 release files: signed by the release workflow for v9.9.0 (cosign)"*) ok "the list's signature is checked, for that tag" ;; *) bad "no signature check said: $OUT" ;; esac
# No list at all: the self check says that, not "does not match".
mv "$T/assets/v9.9.0/SHA256SUMS.txt" "$T/sums.away"
selfrun env ELASTICPRO_SELF_UPDATED=9.9.0 ./deploy.sh --timeout 5 --upgrade=9.9.0 --dry-run
[ $RC != 0 ] && case $OUT in *"publishes no SHA256SUMS.txt"*) true ;; *) false ;; esac && ok "self check without a list says the list is missing" || bad "self check, no list (rc $RC): $OUT"
cp "$T/assets/v9.9.0/deploy.sh" "$S/deploy.sh"; mv "$T/sums.away" "$T/assets/v9.9.0/SHA256SUMS.txt"; sums 9.9.0

# The signature (0.3.113): from 0.3.113 on — and whenever cosign is installed — a list without a
# signature that verifies for THIS tag is refused, nothing changed, unless --allow-unverified.
sigrun() {   # what is wrong; then the checks
  selfrun ./deploy.sh --timeout 5 --upgrade=9.9.0
  moved=$(printf '%s\n' "$LOG" | grep -cE 'pull|up -d' || true)
}
rm -f "$T/assets/v9.9.0/SHA256SUMS.txt.bundle"
sigrun
[ $RC != 0 ] && [ "$moved" = 0 ] && case $OUT in *"its signature (SHA256SUMS.txt.bundle) could not be fetched"*"nothing changed"*) true ;; *) false ;; esac \
  && ok "no signature: refused, nothing pulled or started" || bad "unsigned list (rc $RC, $moved): $OUT"
selfrun ./deploy.sh --timeout 5 --upgrade=9.9.0 --dry-run --allow-unverified
[ $RC = 0 ] && case $OUT in *"NOT VERIFIED — its signature"*"(--allow-unverified)"*) true ;; *) false ;; esac \
  && ok "no signature with --allow-unverified: goes on, NOT VERIFIED said" || bad "unsigned + --allow-unverified (rc $RC): $OUT"
sign 9.9.0; sed -i 's/^signed:v9\.9\.0:/signed:v9.8.0:/' "$T/assets/v9.9.0/SHA256SUMS.txt.bundle"
sigrun
[ $RC != 0 ] && [ "$moved" = 0 ] && case $OUT in *"does not verify against the release workflow's signature for v9.9.0"*) true ;; *) false ;; esac \
  && ok "a signature made for another release (replayed) does not verify for this tag: refused" || bad "replayed signature (rc $RC, $moved): $OUT"
sign 9.9.0
mv "$T/cbin/cosign" "$T/cosign.away"
sigrun
[ $RC != 0 ] && [ "$moved" = 0 ] && case $OUT in *"cosign is not installed here"*) true ;; *) false ;; esac \
  && ok "a signed release and no cosign here: refused, the way on named" || bad "no cosign (rc $RC, $moved): $OUT"
mv "$T/cosign.away" "$T/cbin/cosign"
mv "$T/assets/v9.9.0/elasticpro-deploy-9.9.0.tar.gz" "$T/bundle.away"
( cd "$T/assets/v9.9.0" && sha256sum $(ls | grep -v '^SHA256SUMS') > SHA256SUMS.txt ); sign 9.9.0
sigrun
[ $RC != 0 ] && [ "$moved" = 0 ] && case $OUT in *"does not list elasticpro-deploy-9.9.0.tar.gz"*) true ;; *) false ;; esac \
  && ok "a signed list that does not name this release's bundle: refused" || bad "list without the bundle (rc $RC, $moved): $OUT"
mv "$T/bundle.away" "$T/assets/v9.9.0/elasticpro-deploy-9.9.0.tar.gz"; sums 9.9.0
cmp -s "$S/deploy.sh" "$T/assets/v9.9.0/deploy.sh" && ok "and the script stayed as it was through all of them" || bad "a refused run changed deploy.sh"

# --- 9. the first administrator on a fresh install (0.3.82) ------------------------------------
echo "== deploy.sh on a fresh install: a random first-administrator password"
grep -q -- '- ./secrets/admin:/run/elasticpro-admin:ro' deploy/docker-compose.yml && ok "the compose file mounts secrets/admin into the core, read-only" \
  || bad "the compose file does not mount secrets/admin"
grep -q -- '-e /run/elasticpro-admin/initial_admin_password ]; then export ELASTICPRO_INITIAL_ADMIN_PASSWORD_FILE=' deploy/docker-compose.yml \
  && ok "the core is pointed at the file when it exists (an empty one stops it rather than meaning none)" || bad "the entrypoint does not point the core at the file"
F=$T/fresh/deploy
mkdir -p "$T/fresh"
cp -R "$T/inst/deploy" "$F"; cp Cargo.toml "$T/fresh/"
rm -rf "$F/secrets/admin"
cp deploy/docker-compose.yml "$F/docker-compose.yml"
printf 'ELASTICPRO_IMAGE=karthickdk02/elasticpro-core:9.9.0\nELASTICPRO_GID=%s\n' "$(id -g)" > "$F/.env"
# Without a terminal: the first administrator's password is shown on /dev/tty and then deleted
# (0.3.113); these checks read the file, so they run detached from any terminal (setsid).
NOTTY=; command -v setsid >/dev/null 2>&1 && NOTTY=setsid

fresh() {
  RC=0
  : > "$T/shim.log"; printf '%s\n' karthickdk02/elasticpro-core:9.9.0 > "$T/images"
  OUT=$(cd "$F" && $NOTTY env PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" SHIM_IMAGES="$T/images" "$@" 2>&1) || RC=$?
  LOG=$(cat "$T/shim.log")
}
PWF=$F/secrets/admin/initial_admin_password
fresh env SHIM_FRESH=1 ./deploy.sh --timeout 5 --image karthickdk02/elasticpro-core:9.9.0 --dry-run
case $OUT in *"would: make a random first-administrator password"*) ok "a dry run says it would make one" ;; *) bad "the dry run did not say so (rc $RC): $OUT" ;; esac
[ ! -e "$PWF" ] && ok "and makes nothing" || bad "a dry run made the password file"

fresh env SHIM_FRESH=1 SHIM_SEEDED=1 ./deploy.sh --timeout 5 --image karthickdk02/elasticpro-core:9.9.0
[ $RC = 0 ] && ok "the fresh deploy ran" || bad "the fresh deploy (rc $RC): $OUT"
PW=$(head -1 "$PWF" 2>/dev/null || true)
printf '%s' "$PW" | grep -Eq '^[0-9a-f]{24}$' && ok "a random 24-character password is in secrets/admin/initial_admin_password" || bad "no password in the file: '$PW'"
mode=$(stat -c %a "$PWF" 2>/dev/null || stat -f %Lp "$PWF")
if [ "$(id -u)" = 0 ]; then want=600; else want=640; fi
[ "$mode" = "$want" ] && ok "the file is $mode (private; the core's group may read it)" || bad "the file is $mode, want $want"
case $OUT in *"$PW"*) bad "the password was printed on stdout (captured logs would keep it)" ;; *) ok "the password is never printed on stdout" ;; esac
case $OUT in *"made a random password for the first administrator"*) ok "it says it made one" ;; *) bad "no word that it made one: $OUT" ;; esac
[ -n "$PW" ] && ! grep -rqF --exclude=initial_admin_password "$PW" "$F" && ok "and the password is in no other file here" || bad "the password is in another file"
# The cluster-secrets key (0.3.113): new only when the project is known and has no data volume.
[ "$(wc -c < "$F/secrets/cluster-secret/key" 2>/dev/null | tr -d ' ')" = 64 ] \
  && ok "a fresh install (project known, no data volume) gets a new cluster-secrets key" || bad "no key on a fresh install: $OUT"
kd=$F/secrets/cluster-secret
[ "$(stat -c '%u %a' "$kd" 2>/dev/null || stat -f '%u %Lp' "$kd")" = "$(id -u) 750" ] && [ -z "$(ls -A "$F/secrets" | grep '^\.cluster-key\.' || true)" ] \
  && ok "  … its folder is this user's, 0750 (the core writes the key, nothing beside it); no temp folder left" || bad "key folder: $(ls -ld "$kd" "$F"/secrets/.cluster-key.* 2>&1)"
# A link where the key should be (a container that could once write the folder): refused, and
# what it points at is left exactly as it was — never chowned, chmodded or written through.
L=$T/keylink/deploy; mkdir -p "$T/keylink"; cp -R "$F" "$L"; cp Cargo.toml "$T/keylink/"
printf 'bait\n' > "$T/keybait"; chmod 0604 "$T/keybait"
rm -f "$L/secrets/cluster-secret/key"; ln -s "$T/keybait" "$L/secrets/cluster-secret/key"
RC=0; OUT=$(cd "$L" && $NOTTY env PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" SHIM_IMAGES="$T/images" SHIM_FRESH=1 SHIM_SEEDED=1 \
  ./deploy.sh --timeout 5 --image karthickdk02/elasticpro-core:9.9.0 2>&1) || RC=$?
[ $RC != 0 ] && [ "$(cat "$T/keybait")" = bait ] && [ "$(stat -c '%u %a' "$T/keybait" 2>/dev/null || stat -f '%u %Lp' "$T/keybait")" = "$(id -u) 604" ] \
  && case $OUT in *"is not a plain file"*) true ;; *) false ;; esac \
  && ok "a link where the key should be: refused, and the file it points at untouched" || bad "key link (rc $RC): $(ls -l "$T/keybait") $OUT"
F2=$T/noproj/deploy; mkdir -p "$T/noproj"; cp -R "$T/inst/deploy" "$F2"; cp Cargo.toml "$T/noproj/"
rm -rf "$F2/secrets/cluster-secret"; cp deploy/docker-compose.yml "$F2/docker-compose.yml"; cp "$F/.env" "$F2/.env"
RC=0; OUT=$(cd "$F2" && $NOTTY env PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" SHIM_IMAGES="$T/images" SHIM_FRESH=1 SHIM_NOPROJ=1 SHIM_SEEDED=1 \
  ./deploy.sh --timeout 5 --image karthickdk02/elasticpro-core:9.9.0 2>&1) || RC=$?
[ ! -e "$F2/secrets/cluster-secret/key" ] && case $OUT in *"could not tell whether this install has a data volume"*) true ;; *) false ;; esac \
  && ok "a project that cannot be told gets no new key (sealed passwords would be lost)" || bad "key made without a known project (rc $RC): $OUT"

fresh env SHIM_FRESH=1 SHIM_SEEDED=1 ./deploy.sh --timeout 5 --image karthickdk02/elasticpro-core:9.9.0
[ "$(head -1 "$PWF")" = "$PW" ] && ok "a second deploy keeps the file as it is (never regenerated)" || bad "the password file was replaced"
case $OUT in *"made a random password"*) bad "a second deploy made another: $OUT" ;; *) ok "and makes no other" ;; esac

rm -f "$PWF"
fresh env SHIM_FRESH=1 ./deploy.sh --timeout 5 --image karthickdk02/elasticpro-core:9.9.0
[ ! -e "$PWF" ] && case $OUT in *"was not used and was removed"*) true ;; *) false ;; esac \
  && ok "a password the core did not take (it had accounts) is removed, and it says so" || bad "an unused password was kept or not reported: $OUT"

# An install that has run before, where secrets/admin cannot be made (a root-owned secrets/ when
# run as a normal user; here a plain file in the way, which stops root too): the upgrade goes on.
B=$T/blocked/deploy
mkdir -p "$T/blocked"
cp -R "$T/inst/deploy" "$B"; rm -rf "$B/secrets/admin"; echo in-the-way > "$B/secrets/admin"
RC=0; OUT=$(cd "$B" && PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" ./initial-admin.sh ensure 2>&1) || RC=$?
[ $RC = 0 ] && [ -z "$OUT" ] && ok "an existing install where secrets/admin cannot be made: the step passes quietly (the upgrade goes on)" \
  || bad "an existing install with secrets/admin blocked failed the step (rc $RC): $OUT"

# A fresh install whose .env has no ELASTICPRO_GID (only install.sh wrote it; deploy.sh alone did not).
N=$T/nogid/deploy
mkdir -p "$T/nogid"
cp -R "$F" "$N"; rm -rf "$N/secrets/admin"
printf 'ELASTICPRO_IMAGE=karthickdk02/elasticpro-core:9.9.0\n' > "$N/.env"
gidrun() {
  RC=0; OUT=$(cd "$N" && env -u ELASTICPRO_GID PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" SHIM_FRESH=1 ./initial-admin.sh ensure 2>&1) || RC=$?
}
gidrun
NF=$N/secrets/admin/initial_admin_password
if [ "$(id -u)" = 0 ]; then
  [ $RC = 0 ] && [ "$(stat -c %u "$NF" 2>/dev/null || stat -f %u "$NF")" = 999 ] \
    && ok "no ELASTICPRO_GID, as root: the file is the core's (uid 999)" || bad "no ELASTICPRO_GID, as root (rc $RC): $OUT"
else
  g=$(stat -c %g "$NF" 2>/dev/null || stat -f %g "$NF" 2>/dev/null || true)
  [ $RC = 0 ] && [ "$g" = "$(id -g)" ] && grep -qx "ELASTICPRO_GID=$(id -g)" "$N/.env" \
    && ok "no ELASTICPRO_GID: the file gets this user's group and ELASTICPRO_GID=$(id -g) goes into .env (the core's group)" \
    || bad "no ELASTICPRO_GID (rc $RC, group $g): $OUT / $(cat "$N/.env")"
  # A group this user is not in: a clear error, and no file the core could not read is left behind.
  for other in 54321 54322 54323; do id -G | tr ' ' '\n' | grep -qx "$other" || break; done
  rm -rf "$N/secrets/admin"
  printf 'ELASTICPRO_IMAGE=karthickdk02/elasticpro-core:9.9.0\nELASTICPRO_GID=%s\n' "$other" > "$N/.env"
  gidrun
  [ $RC != 0 ] && [ ! -e "$NF" ] && case $OUT in *"not in it"*) true ;; *) false ;; esac \
    && ok "ELASTICPRO_GID names a group this user is not in: a clear error, no file left" || bad "a group the user is not in (rc $RC): $OUT"
fi


# --- 10. the Zabbix scraper's code (0.3.93) ----------------------------------------------------
echo "== the Zabbix scraper's code comes with the release"
Z=$T/scr/deploy
mkdir -p "$T/scr"
cp -R "$T/inst/deploy" "$Z"; cp Cargo.toml "$T/scr/"
rm -rf "$Z/scraper"
scr_env() {   # VERSION [lines…]
  printf 'ELASTICPRO_IMAGE=karthickdk02/elasticpro-core:%s\nELASTICPRO_NGINX_IMAGE=karthickdk02/elasticpro-nginx:%s\n' "$1" "$1" > "$Z/.env"; shift
  [ $# = 0 ] || printf '%s\n' "$@" >> "$Z/.env"
}
scr() {
  RC=0; : > "$T/shim.log"
  OUT=$(cd "$Z" && PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" SHIM_IMAGES="$T/images" SHIM_SCRAPER=${SCRAPER_ON:-plan-scraper} SHIM_NO_TOOLS=${NO_TOOLS:-0} \
        ELASTICPRO_NO_SELF_UPDATE=1 ELASTICPRO_RELEASE_URL="file://$T/mirror" ELASTICPRO_RELEASE_ASSETS_URL="file://$T/assets" ./deploy.sh --timeout 5 "$@" 2>&1) || RC=$?
  LOG=$(cat "$T/shim.log")
}
zenv() { [ "$(sed -n "s/^$1=//p" "$Z/.env" | tail -1)" = "$2" ]; }
cp "$T/mirror/v9.9.0/deploy/docker-compose.yml" "$Z/docker-compose.yml"
scr_env 9.8.0
printf '%s\n' karthickdk02/elasticpro-core:9.8.0 karthickdk02/elasticpro-nginx:9.8.0 > "$T/images"

scr --upgrade=9.9.0 --dry-run
[ $RC = 0 ] && case $OUT in *"would: copy ui and tools out of karthickdk02/elasticpro-core:9.9.0"*) true ;; *) false ;; esac \
  && [ ! -e "$Z/scraper" ] && zenv ELASTICPRO_UI_DIR "" && ok "a dry run says it and makes nothing" || bad "dry run (rc $RC): $OUT"

scr --upgrade=9.9.0
[ $RC = 0 ] && [ -f "$Z/scraper/9.9.0/ui/js/core/state.js" ] && [ -f "$Z/scraper/9.9.0/tools/elasticpro-scrape.mjs" ] \
  && ok "ui and tools are copied out of the 9.9.0 core image" || bad "no code of 9.9.0 (rc $RC): $OUT"
zenv ELASTICPRO_UI_DIR ./scraper/9.9.0/ui && zenv ELASTICPRO_TOOLS_DIR ./scraper/9.9.0/tools && zenv ELASTICPRO_UI_DIR_PREVIOUS ../ui \
  && ok ".env names them, and keeps the old folders for --rollback" || bad ".env: $(cat "$Z/.env")"
case $LOG in *"rm shim-created"*) ok "the container made for the copy is removed" ;; *) bad "the copy's container stays: $LOG" ;; esac

scr --upgrade=9.9.0
[ $RC = 0 ] && case $OUT in *"already on 9.9.0"*) true ;; *) false ;; esac && ok "a second run has nothing to do" || bad "second run (rc $RC): $OUT"

scr --rollback
[ $RC = 0 ] && zenv ELASTICPRO_UI_DIR ../ui && zenv ELASTICPRO_TOOLS_DIR ../tools && ok "--rollback goes back to the old folders" || bad "--rollback (rc $RC): $(cat "$Z/.env") $OUT"
scr --rollback
[ $RC = 0 ] && zenv ELASTICPRO_UI_DIR ./scraper/9.9.0/ui && ok "a second --rollback goes forward again" || bad "second --rollback (rc $RC): $(cat "$Z/.env")"

scr_env 9.9.0
rm -rf "$Z/scraper"
scr --upgrade=9.9.0
[ $RC = 0 ] && zenv ELASTICPRO_UI_DIR ./scraper/9.9.0/ui && [ -d "$Z/scraper/9.9.0/ui" ] \
  && ok "images already on 9.9.0, the scraper's code not: it is brought in" || bad "current images (rc $RC): $OUT"
zenv ELASTICPRO_IMAGE_PREVIOUS "" && case $LOG in *"compose up -d plan-scraper"*) true ;; *) false ;; esac \
  && ok "only the scraper restarts, and the last upgrade's rollback record is left as it was" || bad "scraper-only run: $LOG $(cat "$Z/.env")"

mkdir -p "$Z/scraper/9.1.0/ui" "$Z/scraper/9.8.0/ui"
scr_env 9.8.0 ELASTICPRO_UI_DIR=./scraper/9.8.0/ui ELASTICPRO_TOOLS_DIR=./scraper/9.8.0/tools
scr --upgrade=9.9.0
[ $RC = 0 ] && [ ! -e "$Z/scraper/9.1.0" ] && [ -d "$Z/scraper/9.8.0" ] && [ -d "$Z/scraper/9.9.0" ] \
  && ok "code of versions neither running nor to roll back to is removed" || bad "tidy (rc $RC): $(ls "$Z/scraper")"

scr_env 9.8.0 ELASTICPRO_UI_DIR=/srv/my-ui
rm -rf "$Z/scraper"
scr --upgrade=9.9.0
[ $RC = 0 ] && zenv ELASTICPRO_UI_DIR /srv/my-ui && [ ! -e "$Z/scraper" ] && case $OUT in *"ELASTICPRO_UI_DIR=/srv/my-ui"*) true ;; *) false ;; esac \
  && ok "a folder the operator named is left alone, with a note" || bad "own folder (rc $RC): $OUT"

scr_env 9.8.0
NO_TOOLS=1 scr --upgrade=9.9.0
[ $RC = 0 ] && zenv ELASTICPRO_UI_DIR "" && [ ! -e "$Z/scraper/9.9.0" ] && zenv ELASTICPRO_IMAGE karthickdk02/elasticpro-core:9.9.0 \
  && case $OUT in *"could not be taken from"*) true ;; *) false ;; esac && ok "an image without the code: the upgrade goes on, the scraper keeps its code, and it says so" || bad "no code (rc $RC): $OUT"

scr_env 9.8.0
rm -rf "$Z/scraper"
SCRAPER_ON=0 scr --upgrade=9.9.0
[ $RC = 0 ] && zenv ELASTICPRO_UI_DIR "" && [ ! -e "$Z/scraper" ] && ok "a stack without a scraper is untouched" || bad "no scraper (rc $RC): $OUT"

sed -i.tmp -e 's|\${ELASTICPRO_UI_DIR:-../ui}|../ui|' -e 's|\${ELASTICPRO_TOOLS_DIR:-../tools}|../tools|' "$Z/zabbix/compose.scraper.yml"
scr_env 9.8.0
cp "$Z/zabbix/compose.scraper.yml" "$T/old-scraper.yml"
scr --upgrade=9.9.0
cmp -s "$Z/zabbix/compose.scraper.yml" "$T/old-scraper.yml" && ok "that file is left as it is while only the plan scraper is in the stack" || bad "compose.scraper.yml rewritten without its service"
scr_env 9.8.0
SCRAPER_ON=scraper scr --upgrade=9.9.0
[ $RC = 0 ] && cmp -s "$Z/zabbix/compose.scraper.yml" deploy/zabbix/compose.scraper.yml && ok "an automation scraper file from before 0.3.93 reads the same two keys now" \
  || bad "compose.scraper.yml (rc $RC): $(diff "$Z/zabbix/compose.scraper.yml" deploy/zabbix/compose.scraper.yml)"
for f in tools/elasticpro-scrape.mjs tools/zabbix-sender.mjs tools/lib/refetch-interval.mjs tools/lib/scrape-sender.mjs; do
  grep -q "$f" deploy/Dockerfile || bad "deploy/Dockerfile does not carry $f"
done
for f in $(grep -ohE "from '\./lib/[a-z-]+\.mjs'" tools/elasticpro-scrape.mjs | sed "s/.*'\.\/\(.*\)'/\1/"); do
  grep -q "tools/$f" deploy/Dockerfile && ok "the image carries tools/$f, which the scraper imports" || bad "deploy/Dockerfile does not carry tools/$f, which tools/elasticpro-scrape.mjs imports"
done

# --- 11. the hardened stack (0.3.113): static checks of what ships --------------------------------
echo "== the hardened stack: compose files and nginx.conf as shipped"
# One line per service: name, then what it has (cap_drop ALL, read_only, no-new-privileges, user,
# healthcheck), from each compose file the product ships.
svc_facts() {
  awk '/^services:/{f=1;next} /^[^ #]/{f=0}
       f && /^  [a-z0-9_-]+:[[:space:]]*(#.*)?$/ { if (s) print s, h; s=$1; sub(/:.*/,"",s); h="" }
       f && s && /^    cap_drop:[[:space:]]*\[ALL\]/ { h=h " capdrop" }
       f && s && /^    read_only:[[:space:]]*true/ { h=h " ro" }
       f && s && /no-new-privileges:true/ { h=h " nnp" }
       f && s && /^    user:/ { u=$2; gsub(/"/,"",u); h=h " user=" u }
       f && s && /^    healthcheck:/ { h=h " health" }
       END { if (s) print s, h }' "$1"
}
for cf in deploy/docker-compose.yml deploy/zabbix/compose.plan.yml deploy/zabbix/compose.scraper.yml; do
  while read -r name facts; do
    # compose.plan.yml and compose.scraper.yml only add to `core` and `nginx` from the main file.
    case $name in core|nginx) [ "$cf" = deploy/docker-compose.yml ] || continue ;; esac
    for want in capdrop ro nnp; do
      case " $facts " in *" $want "*) ;; *) bad "$cf: $name lacks ${want/capdrop/cap_drop: [ALL]}" ;; esac
    done
    u=$(printf '%s\n' $facts | sed -n 's/^user=//p')
    case $name in
      *-init) [ -n "$u" ] || bad "$cf: $name has no user" ;;    # one-shot chown as root, CHOWN only
      *) case $u in ''|0|0:*|root|root:*) bad "$cf: $name runs as root (user: ${u:-not set})" ;; esac ;;
    esac
    case $name in nginx|redis|worker|plan-scraper|scraper)
      case " $facts " in *" health "*) ;; *) bad "$cf: $name has no healthcheck" ;; esac ;;
    esac
  done < <(svc_facts "$cf")
done
ok "every service drops all capabilities, has a read-only root and no-new-privileges; none but the one-shot *-init runs as root; the long-running ones have health checks"
grep -nE -- '--requirepass|requirepass [^#]|redis-cli[^"]* -a ' deploy/docker-compose.yml >/dev/null \
  && bad "a password is on a command line in docker-compose.yml" || ok "no password on any command line (Redis reads an ACL file with its hash)"
grep -q 'REDISCLI_AUTH' deploy/docker-compose.yml && ok "the Redis health check passes the password in REDISCLI_AUTH" || bad "the Redis health check does not use REDISCLI_AUTH"
ls_vols=$(awk '/^  logship:/{f=1;next} f && /^  [a-z]/{f=0} f' deploy/docker-compose.yml)
case $ls_vols in *core-data*) bad "logship mounts core-data (the core's credential files)" ;; *) ok "logship does not mount core-data" ;; esac
printf '%s\n' "$ls_vols" | grep -q -- '- activity-log:/app/activity:ro' && ok "logship mounts the activity-log volume, read-only" || bad "logship does not mount activity-log read-only"
[ "$(printf '%s\n' "$ls_vols" | grep -cE '^      - [a-z-]+:/' || true)" = 2 ] && ok "and no named volume but activity-log and its own state" || bad "logship mounts other volumes: $ls_vols"
# Into a variable first: `awk | grep -q` under pipefail fails when grep stops reading early.
blk=$(awk '$0=="  core:"{f=1;next} f && /^  [a-z]/{f=0} f' deploy/docker-compose.yml)
printf '%s\n' "$blk" | grep -q -- '- activity-log:/app/activity' \
  && ok "core writes the activity log in its own volume (/app/activity)" || bad "core does not mount activity-log at /app/activity"
# One writer for the hash-chained log: the worker keeps none and has no way to the volume.
blk=$(awk '$0=="  worker:"{f=1;next} f && /^  [a-z]/{f=0} f' deploy/docker-compose.yml)
! printf '%s\n' "$blk" | grep -q -- 'activity-log:' && printf '%s\n' "$blk" | grep -q 'ELASTICPRO_ACTIVITY_LOG: "off"' \
  && ok "the worker writes no activity log (one writer for the chain) and does not mount its volume" || bad "the worker can still write the activity log"
# The key folder: read-write for the core (a rotation writes the key), read-only for the worker;
# the core gets the public certificate chain and never the private key.
blk=$(awk '$0=="  core:"{f=1;next} f && /^  [a-z]/{f=0} f' deploy/docker-compose.yml)
printf '%s\n' "$blk" | grep -qx -- '      - ./secrets/cluster-secret:/run/elasticpro-cluster-key' \
  && ok "the core mounts the key folder read-write (rotation)" || bad "the core's key folder mount is not read-write"
printf '%s\n' "$blk" | grep -qx -- '      - ./tls/fullchain.pem:/run/elasticpro-tls/fullchain.pem:ro' && ! printf '%s\n' "$blk" | grep -q 'privkey' \
  && ok "the core reads the certificate chain (TLS expiry), never the private key" || bad "the core's TLS mount"
blk=$(awk '$0=="  worker:"{f=1;next} f && /^  [a-z]/{f=0} f' deploy/docker-compose.yml)
printf '%s\n' "$blk" | grep -qx -- '      - ./secrets/cluster-secret:/run/elasticpro-cluster-key:ro' \
  && ok "the worker mounts the key folder read-only" || bad "the worker's key folder mount is not read-only"
grep -q 'ELASTICPRO_ACTIVITY_LOG: ${ELASTICPRO_ACTIVITY_LOG:-/app/activity/activity.jsonl}' deploy/docker-compose.yml \
  && ok "ACTIVITY_LOG defaults to /app/activity/activity.jsonl" || bad "the activity log default is not /app/activity/activity.jsonl"
[ "$(grep -c "is empty or not readable by uid 999" deploy/docker-compose.yml)" = 2 ] \
  && ok "core and worker refuse to start on an empty or unreadable cluster-secrets key file" || bad "the key file does not fail closed in both entrypoints"
grep -q '"${LISTEN_ADDR:-0.0.0.0}:${LISTEN:-443}:8443"' deploy/docker-compose.yml && ok "the edge binds LISTEN_ADDR, 8443 inside" || bad "the edge's port line"
grep -q 'condition: service_healthy' deploy/docker-compose.yml && ok "nginx waits for a healthy core" || bad "nginx does not wait for a healthy core"
grep -Eq 'image: \$\{ELASTICPRO_IMAGE:-karthickdk02/elasticpro-core:[0-9]+\.[0-9]+\.[0-9]+\}' deploy/docker-compose.yml \
  && ok "the core's default image is a versioned tag" || bad "the core's default image is not a versioned tag"
for f in deploy/images/nginx.Dockerfile deploy/images/redis.Dockerfile deploy/Dockerfile; do
  grep -E '^FROM ' "$f" | grep -vq '@sha256:' && bad "$f: a base image is not pinned by digest" || ok "$f: every base image is pinned by digest"
done
N=deploy/nginx/nginx.conf
grep -Eq '^[[:space:]]*server_tokens[[:space:]]+off;' "$N" && ok "nginx: server_tokens off" || bad "nginx: server_tokens is not off"
[ "$(grep -c 'Strict-Transport-Security "max-age=15768000" always' "$N")" -ge 2 ] \
  && ok "nginx: HSTS max-age=15768000 always, also on the 429 answer" || bad "nginx: HSTS missing or not on every answer"
ciphers=$(sed -n 's/^[[:space:]]*ssl_ciphers[[:space:]]*\(.*\);/\1/p' "$N")
[ -n "$ciphers" ] && ! printf '%s' "$ciphers" | tr ':' '\n' | grep -vqE '^ECDHE-(ECDSA|RSA)-(AES(128|256)-GCM-SHA(256|384)|CHACHA20-POLY1305)$' \
  && ok "nginx: TLS 1.2 ciphers are ECDHE with AEAD only ($ciphers)" || bad "nginx: cipher list has other suites: $ciphers"
grep -Eq '^[[:space:]]*ssl_protocols[[:space:]]+TLSv1\.2 TLSv1\.3;' "$N" && ok "nginx: TLS 1.2 and 1.3 only" || bad "nginx: ssl_protocols"
grep -Eq '^[[:space:]]*ssl_session_tickets[[:space:]]+off;' "$N" && ok "nginx: session tickets off" || bad "nginx: session tickets"
grep -Eq '^[[:space:]]*ssl_prefer_server_ciphers[[:space:]]+on;' "$N" && ok "nginx: server cipher order" || bad "nginx: ssl_prefer_server_ciphers"
grep -q 'Permissions-Policy' "$N" && ok "nginx: Permissions-Policy" || bad "nginx: no Permissions-Policy"
grep -q 'add_header Content-Security-Policy' "$N" && bad "nginx sets a CSP (the core owns it)" || ok "nginx sets no CSP (the core does, per page)"
grep -q 'location ~ /\\.(?!well-known/)' "$N" && ok "nginx: dotfiles refused (but .well-known)" || bad "nginx: dotfile rule"
grep -q 'include /etc/nginx/allow-host/\*.server;' "$N" && ok "nginx: reads the SNI default server deploy.sh renders" || bad "nginx: no allow-host/*.server include"
grep -Eq '^[[:space:]]*listen[[:space:]]+8443 ssl;' "$N" && ok "nginx: listens on 8443 (unprivileged)" || bad "nginx: not on 8443"
grep -q '"uri":"\$uri"' "$N" && ! grep -q '"\$request"' "$N" && ok "nginx: the access log has the path without the query (no ticket in logs)" || bad "nginx: the access log records the query"
# An API token is exactly the core's format, case-sensitive; any other Bearer is refused at the edge.
[ "$(grep -cF '"~^Bearer elasticpro_[0-9a-f]{64}$"' "$N")" = 2 ] && grep -qF '"~*^[[:space:]]*bearer([[:space:]]|$)" 1;' "$N" \
  && ok "nginx: an API token is \"Bearer elasticpro_\" + 64 hex, case-sensitive; any other bearer, any case, is marked bad" || bad "nginx: the token maps"
[ "$(grep -c 'if (\$ep_bearer_bad)     { return 401; }' "$N")" = 3 ] && ok "nginx: a bad bearer is refused on /, /events and /bridge" || bad "nginx: bad bearer not refused everywhere"
grep -q 'error_page 401 = @bridge_unauth;' "$N" && grep -q 'location @bridge_unauth' "$N" && ok "nginx: /bridge answers 401 as JSON" || bad "nginx: /bridge 401"
grep -Eq '^    server core:8765 resolve;' "$N" && grep -Eq '^    zone core ' "$N" \
  && ok "nginx: the core's address is looked up again while running (a recreated core is no 502)" || bad "nginx: upstream core is resolved once at start"
# Proxy identity headers: X-Auth-User / X-Auth-Groups only from the verified variables, every
# other known one sent empty — at server level, and no location sets its own list (which would
# drop all of them there).
grep -Eq '^    proxy_set_header +X-Auth-User \$ep_auth_user;' "$N" && grep -Eq '^    proxy_set_header +X-Auth-Groups \$ep_auth_groups;' "$N" \
  && ok "nginx: X-Auth-User / X-Auth-Groups carry only what nginx verified" || bad "nginx: X-Auth-User / X-Auth-Groups not from \$ep_auth_*"
miss=""
for h in X-Forwarded-Groups X-Forwarded-User X-Forwarded-Email X-Forwarded-Preferred-Username X-Auth-Request-User X-Auth-Request-Email X-Auth-Request-Groups X-Auth-Request-Preferred-Username X-Remote-User Remote-User; do
  grep -Eq "^    proxy_set_header +$h \"\";" "$N" || miss="$miss $h"
done
[ -z "$miss" ] && ok "nginx: every other proxy identity header is sent empty, always" || bad "nginx: not blanked:$miss"
[ -z "$(grep -nE '^      +proxy_set_header' "$N" || true)" ] && ok "nginx: no location sets its own proxy headers (all inherit the blanking)" \
  || bad "nginx: a location sets its own proxy_set_header and loses the identity blanking: $(grep -nE '^      +proxy_set_header' "$N")"
o2=$(awk '/^  oauth2-proxy:/{f=1;next} f && /^  [a-z]/{f=0} f' deploy/docker-compose.yml)
case $o2 in *'OAUTH2_PROXY_SKIP_JWT_BEARER_TOKENS: "false"'*) ok "oauth2-proxy: a bearer token is never a sign-in" ;; *) bad "oauth2-proxy: SKIP_JWT_BEARER_TOKENS not false" ;; esac
case $o2 in *'WHITELIST_DOMAINS:'*) bad "oauth2-proxy: a whitelist domain lets it redirect off this site" ;; *) ok "oauth2-proxy: redirects after sign-in stay on this site (no whitelist domains)" ;; esac

# --- 12. the hardened stack (0.3.113): deploy.sh ------------------------------------------------
echo "== deploy.sh 0.3.113: config.txt renders the edge, single sign-on and log shipping"
C=$T/cfg/deploy
mkdir -p "$T/cfg"; cp -R "$T/inst/deploy" "$C"; cp Cargo.toml "$T/cfg/"
cp deploy/docker-compose.yml "$C/docker-compose.yml"
# The containers' group: one this user can give files to (deploy.sh only chgrps to a group the
# operator is in, and otherwise leaves the mode and says so). Not the file's group already, so the
# chgrp is really made: another group this user is in, else its own; any group as root.
if [ "$(id -u)" = 0 ]; then CGID=1000
else CGID=$(id -G | tr ' ' '\n' | grep -vx "$(id -g)" | grep -vx 0 | head -1 || true); CGID=${CGID:-$(id -g)}; fi
printf 'ELASTICPRO_IMAGE=karthickdk02/elasticpro-core:9.9.0\nELASTICPRO_GID=%s\n' "$CGID" > "$C/.env"
cp deploy/config.txt.example "$C/config.txt"
cfg() {   # KEY=VALUE… then --apply-config, against the stand-in docker (nginx not running)
  local kv
  cp deploy/config.txt.example "$C/config.txt"
  for kv in "$@"; do sed -i.tmp "s|^${kv%%=*}=.*|$kv|" "$C/config.txt"; rm -f "$C/config.txt.tmp"; done
  RC=0; : > "$T/shim.log"
  OUT=$(cd "$C" && PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" ./deploy.sh --apply-config 2>&1) || RC=$?
  LOG=$(cat "$T/shim.log")
}
cfg ALLOWED_DOMAINS=Elasticpro.Example.com,ep.example.com
[ $RC = 0 ] && grep -q 'ssl_reject_handshake on;' "$C/nginx/allow-host/config-txt.server" && grep -q 'listen 8443 ssl default_server;' "$C/nginx/allow-host/config-txt.server" \
  && grep -qx 'server_name elasticpro.example.com ep.example.com;' "$C/nginx/allow-host/config-txt.names" \
  && ok "names only: a default server that refuses any other TLS name, and the names, lower case" || bad "SNI files (rc $RC): $OUT"
cfg ALLOWED_DOMAINS=ep.example.com,10.0.0.5
[ $RC = 0 ] && [ ! -e "$C/nginx/allow-host/config-txt.server" ] && [ ! -e "$C/nginx/allow-host/config-txt.names" ] \
  && ok "an IP address in ALLOWED_DOMAINS (no SNI from a browser): no rejecting server" || bad "SNI with an IP (rc $RC): $OUT"
cfg ALLOWED_DOMAINS=ep.example.com PUBLIC_URL=https://zbx-side.example.com
case $OUT in *"PUBLIC_URL's host (zbx-side.example.com) is not in ALLOWED_DOMAINS"*) ok "strict SNI: a PUBLIC_URL host outside ALLOWED_DOMAINS is warned about (Zabbix could not reach it)" ;; *) bad "no PUBLIC_URL/SNI warning: $OUT" ;; esac
cfg ALLOWED_DOMAINS=ep.example.com PUBLIC_URL=https://ep.example.com:443
case $OUT in *"PUBLIC_URL"*"ALLOWED_DOMAINS"*) bad "a listed PUBLIC_URL host was warned about: $OUT" ;; *) ok "  … and not when it is listed" ;; esac
cfg ALLOWED_DOMAINS=ep.example.com SNI_STRICT=false
[ $RC = 0 ] && [ ! -e "$C/nginx/allow-host/config-txt.server" ] && ok "SNI_STRICT=false: no rejecting server" || bad "SNI_STRICT=false (rc $RC): $OUT"
cfg
case $OUT in *"ALLOWED_UI_IPS and ALLOWED_DOMAINS are both empty"*) ok "both empty: it warns" ;; *) bad "no warning with both empty: $OUT" ;; esac
cfg LISTEN_ADDR=10.0.0.5
[ $RC = 0 ] && grep -qx 'LISTEN_ADDR=10.0.0.5' "$C/.env" && ok "LISTEN_ADDR goes into .env" || bad "LISTEN_ADDR (rc $RC): $OUT"
cfg LISTEN_ADDR=0.0.0.0.1
[ $RC != 0 ] && case $OUT in *"LISTEN_ADDR"*"IPv4"*) true ;; *) false ;; esac && ok "a bad LISTEN_ADDR is refused" || bad "bad LISTEN_ADDR (rc $RC): $OUT"
cfg OIDC_ISSUER_URL=https://idp.example.com/realms/ep
[ $RC != 0 ] && case $OUT in *"needs OIDC_CLIENT_ID"*"needs PROXY_AUTH_HEADER=true"*) true ;; *) false ;; esac \
  && [ ! -e "$C/nginx/auth/oidc-ui.inc" ] && ok "half a single sign-on setup is refused, every missing part named, nothing written" || bad "OIDC incomplete (rc $RC): $OUT"
cfg OIDC_ISSUER_URL=https://idp.example.com/realms/ep OIDC_CLIENT_ID=elasticpro OIDC_REDIRECT_URL=https://ep.example.com/oauth2/callback PROXY_AUTH_HEADER=true
[ $RC != 0 ] && case $OUT in *"needs PROXY_AUTH_GROUPS_HEADER=X-Auth-Groups"*"client secret"*) true ;; *) false ;; esac \
  && case $OUT in *"TRUSTED_PROXIES"*) false ;; *) true ;; esac && [ ! -e "$C/nginx/auth/oidc-ui.inc" ] \
  && ok "single sign-on needs the groups header and the client secret, never TRUSTED_PROXIES" || bad "OIDC without groups header (rc $RC): $OUT"
cfg PROXY_AUTH_HEADER=true
[ $RC != 0 ] && case $OUT in *"PROXY_AUTH_HEADER=true needs OIDC_ISSUER_URL"*) true ;; *) false ;; esac \
  && ok "PROXY_AUTH_HEADER=true without single sign-on (nobody could sign in) is refused" || bad "PROXY_AUTH_HEADER alone (rc $RC): $OUT"
mkdir -p "$C/secrets/oidc"; printf '%s' not-a-real-secret > "$C/secrets/oidc/client_secret"
cfg OIDC_ISSUER_URL=https://idp.example.com/realms/ep OIDC_CLIENT_ID=elasticpro OIDC_REDIRECT_URL=https://ep.example.com/oauth2/callback PROXY_AUTH_HEADER=true PROXY_AUTH_GROUPS_HEADER=X-Auth-Groups
[ $RC = 0 ] && grep -q 'auth_request /oauth2/auth;' "$C/nginx/auth/oidc-ui.inc" && grep -q 'auth_request /oauth2/auth;' "$C/nginx/auth/oidc-api.inc" \
  && grep -q '^COMPOSE_PROFILES=.*oidc' "$C/.env" && grep -qx 'OIDC_CLIENT_ID=elasticpro' "$C/.env" \
  && ok "single sign-on: nginx asks oauth2-proxy, the oidc profile is on, its settings in .env" || bad "OIDC on (rc $RC): $OUT"
# 0.3.113 review: no Bearer exemption at the sign-in check; an API token (exact format) only on
# /bridge, and there without cookies either way; the sign-in redirect is a fixed path.
si=$C/nginx/auth/oidc-server.inc
! grep -qE 'return 202|http_authorization' "$si" && ok "single sign-on: the sign-in check has no Authorization exemption" || bad "oidc-server.inc still exempts by header: $(cat "$si")"
grep -qx 'error_page 418 = @bridge_token;' "$C/nginx/auth/oidc-api.inc" && grep -qx 'if ($ep_api_token) { return 418; }' "$C/nginx/auth/oidc-api.inc" \
  && ! grep -q 'ep_api_token\|@bridge_token' "$C/nginx/auth/oidc-ui.inc" \
  && ok "single sign-on: an API token skips it on /bridge only — never on pages or the event stream" || bad "token bypass placement: api=$(cat "$C/nginx/auth/oidc-api.inc") ui=$(cat "$C/nginx/auth/oidc-ui.inc")"
tb=$(awk '/^location @bridge_token \{/{f=1} f{print} f&&/^\}/{exit}' "$si")
case $tb in *'proxy_set_header Cookie "";'*'proxy_hide_header Set-Cookie;'*) ok "single sign-on: a token request carries no browser session in and gets none back" ;; *) bad "@bridge_token keeps cookies: $tb" ;; esac
case $tb in *'X-Auth-User "";'*'X-Auth-Groups "";'*'X-Forwarded-Groups "";'*'Remote-User "";'*'include /etc/nginx/auth/headers-*.inc;'*) ok "single sign-on: a token request sends the core no user name or groups (any header)" ;; *) bad "@bridge_token identity headers: $tb" ;; esac
grep -qF 'return 302 /oauth2/start?rd=%2F;' "$si" && ! grep -q 'rd=\$uri' "$si" && ok "single sign-on: after sign-in, back to a fixed path (no request value in the redirect)" || bad "sign-in redirect: $(grep 302 "$si")"
grep -q 'error_page 401 = @oidc_sign_in;' "$C/nginx/auth/oidc-ui.inc" && ! grep -q 'error_page 401' "$C/nginx/auth/oidc-api.inc" \
  && ok "single sign-on: pages go to sign-in; /bridge answers its own JSON 401" || bad "401 handling"
k=$C/secrets/oidc/cookie_secret
[ "$(wc -c < "$k" | tr -d ' ')" = 32 ] && [ "$(stat -c %a "$k" 2>/dev/null || stat -f %Lp "$k")" = 440 ] && ok "a random cookie key, 0440" || bad "cookie key: $(ls -l "$k" 2>&1)"
case $LOG in *"compose up -d oauth2-proxy"*) ok "oauth2-proxy is started" ;; *) bad "oauth2-proxy not started: $LOG" ;; esac
cfg OIDC_ISSUER_URL=https://idp.example.com/realms/ep OIDC_CLIENT_ID=elasticpro OIDC_REDIRECT_URL=https://ep.example.com/oauth2/callback PROXY_AUTH_HEADER=false LOCAL_LOGIN=break-glass-only
[ $RC = 0 ] && [ ! -e "$C/nginx/auth/oidc-ui.inc" ] && ! grep -q '^COMPOSE_PROFILES=.*oidc' "$C/.env" \
  && case $OUT in *"break-glass: OIDC_ISSUER_URL is set but PROXY_AUTH_HEADER=false"*"LOCAL_LOGIN=break-glass-only"*) true ;; *) false ;; esac \
  && ok "break-glass (PROXY_AUTH_HEADER=false, OIDC_* kept): single sign-on off, said, and LOCAL_LOGIN=break-glass-only warned about" || bad "break-glass (rc $RC): $OUT"
case $LOG in *"--profile oidc rm -sf oauth2-proxy"*) ok "  … and oauth2-proxy is removed" ;; *) bad "break-glass left oauth2-proxy running: $LOG" ;; esac
# Single sign-on on again, so the next run turns it off from on (break-glass already removed oauth2-proxy).
cfg OIDC_ISSUER_URL=https://idp.example.com/realms/ep OIDC_CLIENT_ID=elasticpro OIDC_REDIRECT_URL=https://ep.example.com/oauth2/callback PROXY_AUTH_HEADER=true PROXY_AUTH_GROUPS_HEADER=X-Auth-Groups
[ $RC = 0 ] && [ -e "$C/nginx/auth/oidc-ui.inc" ] && ok "single sign-on on again (PROXY_AUTH_HEADER=true)" || bad "OIDC back on (rc $RC): $OUT"
cfg
[ $RC = 0 ] && [ ! -e "$C/nginx/auth/oidc-ui.inc" ] && ! grep -q '^COMPOSE_PROFILES=.*oidc' "$C/.env" && ! grep -q '^OIDC_' "$C/.env" \
  && case $LOG in *"--profile oidc rm -sf oauth2-proxy"*) true ;; *) false ;; esac \
  && ok "OIDC_ISSUER_URL emptied: the files, the profile and the settings go, oauth2-proxy is removed" || bad "OIDC off (rc $RC): $OUT / $LOG"
cfg LOGSHIP_TARGET=syslog+tls://siem.example.com:6514
[ $RC = 0 ] && grep -q 'Path              /app/activity/activity.jsonl' "$C/logship/fluent-bit.conf" && grep -q 'Mode                   tls' "$C/logship/fluent-bit.conf" \
  && grep -q 'tls.verify             On' "$C/logship/fluent-bit.conf" && grep -q '^COMPOSE_PROFILES=.*logship' "$C/.env" \
  && ok "LOGSHIP_TARGET: fluent-bit tails the activity log to syslog over TLS, verified; the logship profile is on" || bad "logship (rc $RC): $OUT"
cfg LOGSHIP_TARGET=https://logs.example.com:8443/ingest/ep LOGSHIP_TLS_VERIFY=false
[ $RC = 0 ] && grep -q 'URI          /ingest/ep' "$C/logship/fluent-bit.conf" && grep -q 'Port         8443' "$C/logship/fluent-bit.conf" \
  && grep -q 'tls.verify   Off' "$C/logship/fluent-bit.conf" && ok "an https target: JSON lines to its path" || bad "logship https (rc $RC): $(cat "$C/logship/fluent-bit.conf" 2>&1)"
cfg 'LOGSHIP_TARGET=syslog+tcp://siem.example.com:514;rm'
[ $RC != 0 ] && ok "a target with ; is refused" || bad "LOGSHIP_TARGET with ; accepted"
m=$(stat -c %a "$C/.env" 2>/dev/null || stat -f %Lp "$C/.env"); [ "$m" = 640 ] && ok ".env is 0640 after a run" || bad ".env is $m"
m=$(stat -c %a "$C/config.txt" 2>/dev/null || stat -f %Lp "$C/config.txt"); [ "$m" = 640 ] && ok "config.txt is 0640" || bad "config.txt is $m"
[ "$(stat -c %g "$C/config.txt" 2>/dev/null || stat -f %g "$C/config.txt")" = "$CGID" ] && ok "in the containers' group (ELASTICPRO_GID=$CGID)" || bad "config.txt group: $(ls -ln "$C/config.txt")"
# As root, in a folder of root's group, with no ELASTICPRO_GID: this install gets a group of its own
# (4990, or the next free one), written to .env; the files the containers read are given it, and
# "others" lose access — never an empty or root's group in a hint.
if [ "$(id -u)" = 0 ]; then
  G=$T/grp/deploy; mkdir -p "$T/grp"; cp -R "$T/inst/deploy" "$G"; cp Cargo.toml "$T/grp/"; chgrp -R 0 "$G"
  cp deploy/docker-compose.yml "$G/docker-compose.yml"; printf 'ELASTICPRO_IMAGE=karthickdk02/elasticpro-core:9.9.0\n' > "$G/.env"
  cp deploy/config.txt.example "$G/config.txt"; chmod 0644 "$G/config.txt"
  mkdir -p "$G/tls" "$G/secrets/redis"; printf 'k\n' > "$G/tls/privkey.pem"; printf 'p\n' > "$G/secrets/redis/redis_password"; printf 't\n' > "$G/secrets/scraper_token"
  chmod 0600 "$G/tls/privkey.pem" "$G/secrets/redis/redis_password" "$G/secrets/scraper_token"
  RC=0; OUT=$(cd "$G" && PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" ./deploy.sh --apply-config 2>&1) || RC=$?
  gg=$(sed -n 's/^ELASTICPRO_GID=//p' "$G/.env" | tail -1)
  case $gg in 499[0-6]) ok "as root in root's group: ELASTICPRO_GID=$gg written to .env" ;; *) bad "as root: ELASTICPRO_GID is '$gg' (rc $RC): $OUT" ;; esac
  allg=1; for f in config.txt tls/privkey.pem secrets/redis/redis_password secrets/scraper_token; do
    [ "$(stat -c %g "$G/$f")" = "$gg" ] && [ "$(( $(stat -c %a "$G/$f") % 10 ))" = 0 ] || { allg=0; bad "  … $f: $(ls -ln "$G/$f")"; }
  done
  [ "$allg" = 1 ] && ok "  … config.txt, the TLS key and the secrets are in that group, nothing for others" || true
  case $OUT in *"chgrp  "*|*"group is not )"*) bad "a hint with an empty group: $OUT" ;; *) ok "  … and no hint names an empty group" ;; esac
fi
for i in 1 2 3 4 5 6 7; do : > "$C/.env.bak-2026010${i}-000000"; done
cfg
[ "$(ls "$C"/.env.bak-* | wc -l | tr -d ' ')" -le 5 ] && ok "old .env backups are pruned to the last 5" || bad "backups not pruned: $(ls "$C"/.env.bak-*)"
RC=0; OUT=$(cd "$C" && PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" ./deploy.sh --preflight 2>&1) || RC=$?
[ $RC = 0 ] && case $OUT in *"preflight"*) true ;; *) false ;; esac && ok "--preflight only reports, exit 0" || bad "--preflight (rc $RC): $OUT"
# PROXY_AUTH_GROUPS_HEADER (the core's key, 0.3.113) naming another header: nginx sets THAT one from
# the verified groups too, so a client cannot fill it. (Its config.txt.example line comes with the
# core's key; added to this copy's example so the run knows it.)
grep -q '^PROXY_AUTH_GROUPS_HEADER=' "$C/config.txt.example" || printf 'PROXY_AUTH_GROUPS_HEADER=\n' >> "$C/config.txt.example"
cphdr() {
  # The example has the key (since 0.3.113): set it there, never a second line (refused as set twice).
  if grep -q '^PROXY_AUTH_GROUPS_HEADER=' deploy/config.txt.example; then
    awk -v v="$1" '/^PROXY_AUTH_GROUPS_HEADER=/{print "PROXY_AUTH_GROUPS_HEADER=" v; next} {print}' deploy/config.txt.example > "$C/config.txt"
  else
    cp deploy/config.txt.example "$C/config.txt"; printf 'PROXY_AUTH_GROUPS_HEADER=%s\n' "$1" >> "$C/config.txt"
  fi
  RC=0; OUT=$(cd "$C" && PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" ./deploy.sh --apply-config 2>&1) || RC=$?
}
cphdr X-IdP-Groups
[ $RC = 0 ] && grep -qx 'proxy_set_header X-IdP-Groups $ep_auth_groups;' "$C/nginx/auth/headers-server.inc" \
  && ok "a groups header of another name is set by nginx from the verified groups (empty without sign-on)" || bad "custom groups header (rc $RC): $OUT"
cphdr X-Forwarded-Groups
[ $RC = 0 ] && [ ! -e "$C/nginx/auth/headers-server.inc" ] && case $OUT in *"set PROXY_AUTH_GROUPS_HEADER=X-Auth-Groups"*) true ;; *) false ;; esac \
  && ok "X-Forwarded-Groups (always sent empty) is named, and X-Auth-Groups suggested" || bad "X-Forwarded-Groups as groups header (rc $RC): $OUT"
cphdr 'X-Bad;Header'
[ ! -e "$C/nginx/auth/headers-server.inc" ] && ok "a groups header that is not a header name is never written into nginx" || bad "bad header name written: $(cat "$C/nginx/auth/headers-server.inc")"
cphdr ''

echo "== deploy.sh 0.3.113: an install from before the hardened stack, upgraded for real"
H=$T/hard/deploy
mkdir -p "$T/hard"; cp -R "$T/inst/deploy" "$H"; cp Cargo.toml "$T/hard/"
rm -rf "$H/secrets/db_password"
cp "$T/mirror/v9.5.0/deploy/docker-compose.yml" "$H/docker-compose.yml"
cp "$T/mirror/v9.5.0/deploy/nginx/nginx.conf" "$H/nginx/nginx.conf"
hard_env() { printf 'ELASTICPRO_IMAGE=karthickdk02/elasticpro-core:9.5.0\nELASTICPRO_NGINX_IMAGE=karthickdk02/elasticpro-nginx:9.5.0\n' > "$H/.env"; rm -f "$T/shim.log.volkey" "$T/shim.log.volkey-gone"; }
hard() {
  RC=0; : > "$T/shim.log"
  OUT=$(cd "$H" && PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" SHIM_IMAGES="$T/images" ELASTICPRO_NO_SELF_UPDATE=1 \
        ELASTICPRO_RELEASE_URL="file://$T/mirror" ELASTICPRO_RELEASE_ASSETS_URL="file://$T/assets" ./deploy.sh --timeout 5 "$@" 2>&1) || RC=$?
  LOG=$(cat "$T/shim.log")
}
hard_env; printf '%s\n' karthickdk02/elasticpro-core:9.5.0 karthickdk02/elasticpro-nginx:9.5.0 > "$T/images"
# A release asset that does not match SHA256SUMS.txt: refused, nothing changed.
cp "$T/assets/v9.9.0/docker-compose.yml" "$T/compose.good"; printf '# tampered\n' >> "$T/assets/v9.9.0/docker-compose.yml"
SHIM_KEY_STATE=key hard --upgrade=9.9.0
[ $RC != 0 ] && case $OUT in *"docker-compose.yml of 9.9.0 does not match its checksum"*) true ;; *) false ;; esac \
  && cmp -s "$H/docker-compose.yml" "$T/mirror/v9.5.0/deploy/docker-compose.yml" && [ -z "$(printf '%s\n' "$LOG" | grep -E 'pull|up -d' || true)" ] \
  && ok "a compose file that does not match SHA256SUMS.txt is refused: nothing pulled, nothing changed" || bad "tampered compose (rc $RC): $OUT"
cp "$T/compose.good" "$T/assets/v9.9.0/docker-compose.yml"
# No checksum list: the old file cannot run the new images, and the raw one is not taken unasked.
mv "$T/assets/v9.9.0/SHA256SUMS.txt" "$T/sums.away"
hard --upgrade=9.9.0 --dry-run
[ $RC != 0 ] && case $OUT in *"predates the hardened stack"*"could not be fetched and verified"*) true ;; *) false ;; esac \
  && ok "no SHA256SUMS.txt and a compose file from before the hardened stack: refused, nothing changed" || bad "no sums, old compose (rc $RC): $OUT"
mv "$T/sums.away" "$T/assets/v9.9.0/SHA256SUMS.txt"
# An edited nginx.conf from before 8443: refused (the new image cannot run it).
cp "$H/nginx/nginx.conf" "$T/ngx.old"; printf '# mine\n' >> "$H/nginx/nginx.conf"
hard --upgrade=9.9.0 --dry-run
[ $RC != 0 ] && case $OUT in *"nginx.conf predates the unprivileged edge"*"edited here"*) true ;; *) false ;; esac \
  && ok "an edited nginx.conf from before the unprivileged edge is refused, and the way on is named" || bad "edited old nginx.conf (rc $RC): $OUT"
cp "$T/ngx.old" "$H/nginx/nginx.conf"
# The edge refuses the new config with this install's files: nothing switches.
SHIM_EDGE_BAD=1 hard --upgrade=9.9.0
[ $RC != 0 ] && case $OUT in *"does not start with this install's nginx.conf and tls/"*) true ;; *) false ;; esac \
  && cmp -s "$H/docker-compose.yml" "$T/mirror/v9.5.0/deploy/docker-compose.yml" && cmp -s "$H/nginx/nginx.conf" "$T/ngx.old" \
  && [ -z "$(printf '%s\n' "$LOG" | grep -E 'up -d' || true)" ] \
  && ok "an edge that would not start (nginx -t as uid 101): refused before anything switched" || bad "edge check (rc $RC): $OUT"
hard_env
SHIM_KEY_STATE=key hard --upgrade=9.9.0
[ $RC = 0 ] && ok "the upgrade ran" || bad "the hardened upgrade (rc $RC): $OUT"
cmp -s "$H/docker-compose.yml" "$T/assets/v9.9.0/docker-compose.yml" && case $OUT in *"brings the hardened stack"*) true ;; *) false ;; esac \
  && ok "the compose file as 9.5.0 shipped it is replaced by the hardened one" || bad "compose not replaced: $OUT"
cmp -s "$H/nginx/nginx.conf" "$T/assets/v9.9.0/nginx.conf" && [ -f "$H/nginx/$(cat "$H/.nginx-previous" 2>/dev/null)" ] \
  && ok "nginx.conf as 9.5.0 shipped it is replaced, the old one kept and named in .nginx-previous" || bad "nginx.conf not replaced: $OUT"
case $LOG in *"--entrypoint nginx karthickdk02/elasticpro-nginx:9.9.0 -t"*) ok "the 9.9.0 edge was asked first (nginx -t, uid 101, read-only)" ;; *) bad "no edge check: $LOG" ;; esac
case $LOG in *"--user 101"*"--read-only"*"--cap-drop ALL"*) ok "  … as it will run: uid 101, read-only, no capabilities" ;; *) bad "the edge check does not run as the edge will: $LOG" ;; esac
snap=$(head -1 "$H/.data-previous" 2>/dev/null || true)
[ -n "$snap" ] && [ -s "$H/$snap" ] && [ "$(stat -c %a "$H/$snap" 2>/dev/null || stat -f %Lp "$H/$snap")" = 600 ] \
  && [ "$(stat -c %a "$H/backups" 2>/dev/null || stat -f %Lp "$H/backups")" = 700 ] \
  && ok "a data snapshot was taken first: $snap, 0600 in a 0700 folder" || bad "no snapshot ($snap): $OUT"
case $LOG in *"--exclude=cluster-secrets.key"*) case $OUT in *"without the cluster-secrets key"*) true ;; *) false ;; esac ;; *) false ;; esac \
  && ok "  … without the cluster-secrets key (the key file holds the same one)" || bad "the snapshot carries the key: $OUT"
key=$H/secrets/cluster-secret/key
km=660; [ "$(id -u)" != 0 ] || km=640
[ "$(cat "$key" 2>/dev/null)" = "$(printf '%064d' 7)" ] && [ "$(stat -c %a "$key" 2>/dev/null || stat -f %Lp "$key")" = "$km" ] \
  && ok "the cluster-secrets key is moved out of the data volume, the same key, 0$km (the core rewrites it on a rotation)" || bad "cluster key: $(ls -l "$key" 2>&1) $OUT"
case $LOG in *"--entrypoint rm "*"/d/cluster-secrets.key"*) ;; *) false ;; esac && case $OUT in *"the old copy in the data volume is removed"*) true ;; *) false ;; esac \
  && ok "  … and, the stack healthy and the core on the file, the old copy leaves the data volume" || bad "the old key copy was not removed: $OUT"
sleep 1
hard --rollback
[ $RC = 0 ] && cmp -s "$H/nginx/nginx.conf" "$T/ngx.old" && cmp -s "$H/docker-compose.yml" "$T/mirror/v9.5.0/deploy/docker-compose.yml" \
  && ok "--rollback puts the old compose file and nginx.conf back" || bad "--rollback (rc $RC): $OUT"
case $OUT in *"put back into the data volume for the older core"*) [ -s "$T/shim.log.volkey" ] ;; *) false ;; esac \
  && ok "--rollback to a core from before the key file puts the key back into the volume first" || bad "the key was not put back for the older core: $OUT"
case $OUT in *"--restore-data $snap"*) ok "--rollback names the data snapshot and how to restore it" ;; *) bad "--rollback does not name the snapshot: $OUT" ;; esac
hard --restore-data "$snap" --dry-run
[ $RC = 0 ] && case $OUT in *"would: stop core worker, empty shimproj_core-data, unpack $snap"*) true ;; *) false ;; esac \
  && ok "--restore-data says what it would do" || bad "--restore-data dry run (rc $RC): $OUT"

# --- 13. tools/install.sh (0.3.113): the release's deploy bundle, verified, and nothing else --------
# A stand-in curl serves GitHub from $T: the API's release, the release assets (the same ones as
# above) and the source archive. The bundle's trial-setup.sh says it ran and stops the install.
echo "== tools/install.sh 0.3.113: the signed deploy bundle, verified before it is unpacked"
mkdir -p "$T/ibin" "$T/archive/tags/src/elasticpro-9.9.0/deploy"
cat > "$T/ibin/curl" <<'EOF'
#!/usr/bin/env bash
out= url=
while [ $# -gt 0 ]; do case $1 in -o) out=$2; shift 2 ;; --max-time) shift 2 ;; -*) shift ;; *) url=$1; shift ;; esac; done
gh=https://github.com/karthick-dkk/elasticpro
case $url in
  https://api.github.com/repos/karthick-dkk/elasticpro/releases/tags/*) f=$SHIM_NET/api-${url##*/}.json ;;
  "$gh"/releases/download/*) f=$SHIM_NET/assets/${url#"$gh"/releases/download/} ;;
  "$gh"/archive/refs/*) f=$SHIM_NET/archive/${url#"$gh"/archive/refs/} ;;
  *) exit 22 ;;
esac
[ -f "$f" ] || exit 22
if [ -n "$out" ]; then cp "$f" "$out"; else cat "$f"; fi
EOF
chmod +x "$T/ibin/curl"
printf '{"tag_name": "v9.9.0"}\n' > "$T/api-v9.9.0.json"
printf 'services: {}\n' > "$T/archive/tags/src/elasticpro-9.9.0/deploy/docker-compose.yml"
printf '#!/usr/bin/env bash\necho ARCHIVE-TRIAL-SETUP\nexit 3\n' > "$T/archive/tags/src/elasticpro-9.9.0/deploy/trial-setup.sh"
chmod +x "$T/archive/tags/src/elasticpro-9.9.0/deploy/trial-setup.sh"
tar -czf "$T/archive/tags/v9.9.0.tar.gz" -C "$T/archive/tags/src" elasticpro-9.9.0
n=0
inst() {   # install.sh options…; a new --dir each time
  n=$((n + 1)); ID=$T/idest$n; RC=0
  OUT=$(PATH="$T/ibin:$T/bin:$PATH" SHIM_NET="$T" SHIM_LOG="$T/shim.log" bash tools/install.sh --version v9.9.0 --dir "$ID" -y "$@" 2>&1) || RC=$?
}
inst
[ $RC != 0 ] && case $OUT in *"signed by the release workflow for v9.9.0 (cosign)"*"elasticpro-deploy-9.9.0.tar.gz matches"*BUNDLE-TRIAL-SETUP*) true ;; *) false ;; esac \
  && [ -f "$ID/deploy/docker-compose.yml" ] && ok "install.sh: the signed bundle for that tag is checked, then unpacked, then run" || bad "install from the bundle (rc $RC): $OUT"
case $OUT in *ARCHIVE-TRIAL-SETUP*) bad "install.sh also took the source archive: $OUT" ;; *) ok "install.sh: nothing but the bundle (no source archive)" ;; esac
cp "$T/assets/v9.9.0/elasticpro-deploy-9.9.0.tar.gz" "$T/bundle.good"; printf 'x' >> "$T/assets/v9.9.0/elasticpro-deploy-9.9.0.tar.gz"
inst
[ $RC != 0 ] && [ ! -e "$ID/deploy" ] && case $OUT in *"does not match the v9.9.0 SHA256SUMS.txt — nothing installed"*) true ;; *) false ;; esac \
  && ok "install.sh: a tampered bundle — nothing installed" || bad "tampered bundle (rc $RC): $OUT"
cp "$T/bundle.good" "$T/assets/v9.9.0/elasticpro-deploy-9.9.0.tar.gz"
sign 9.9.0; sed -i 's/^signed:v9\.9\.0:/signed:v9.8.0:/' "$T/assets/v9.9.0/SHA256SUMS.txt.bundle"
inst
[ $RC != 0 ] && [ ! -e "$ID/deploy" ] && case $OUT in *"does not verify against the release workflow's signature for v9.9.0"*) true ;; *) false ;; esac \
  && ok "install.sh: a signature made for another release — nothing installed" || bad "replayed signature (rc $RC): $OUT"
sign 9.9.0
mv "$T/cbin/cosign" "$T/cosign.away"
inst
[ $RC != 0 ] && [ ! -e "$ID/deploy" ] && case $OUT in *"cosign is not installed here"*"nothing installed"*) true ;; *) false ;; esac \
  && ok "install.sh: a signed release and no cosign — nothing installed, the way on named" || bad "no cosign (rc $RC): $OUT"
mv "$T/cosign.away" "$T/cbin/cosign"
rm -f "$T/assets/v9.9.0/SHA256SUMS.txt.bundle"
inst
[ $RC != 0 ] && [ ! -e "$ID/deploy" ] && case $OUT in *"SHA256SUMS.txt.bundle (its signature) could not be fetched"*) true ;; *) false ;; esac \
  && ok "install.sh: no signature — nothing installed" || bad "unsigned (rc $RC): $OUT"
inst --allow-unverified
[ $RC != 0 ] && case $OUT in *"NOT VERIFIED"*"source archive"*ARCHIVE-TRIAL-SETUP*) true ;; *) false ;; esac \
  && ok "install.sh --allow-unverified: the source archive, NOT VERIFIED said" || bad "--allow-unverified (rc $RC): $OUT"
# A bundle with anything outside deploy/: refused before unpacking, signed list or not.
mkdir -p "$T/evil/deploy"; cp -R "$T/bundle-src/deploy/." "$T/evil/deploy/"; printf 'x\n' > "$T/evil/outside.txt"
tar -czf "$T/assets/v9.9.0/elasticpro-deploy-9.9.0.tar.gz" -C "$T/evil" deploy outside.txt; sums 9.9.0
inst
[ $RC != 0 ] && [ ! -e "$ID/deploy" ] && [ ! -e "$ID/outside.txt" ] && case $OUT in *"holds paths outside deploy/"*) true ;; *) false ;; esac \
  && ok "install.sh: a bundle with paths outside deploy/ — nothing unpacked" || bad "bundle outside deploy/ (rc $RC): $OUT"
rm -f "$T/assets/v9.9.0/elasticpro-deploy-9.9.0.tar.gz"; ln -s outside "$T/evil/deploy/link"
tar -czf "$T/assets/v9.9.0/elasticpro-deploy-9.9.0.tar.gz" -C "$T/evil" deploy; sums 9.9.0
inst
[ $RC != 0 ] && [ ! -e "$ID/deploy" ] && case $OUT in *"holds links or special files"*) true ;; *) false ;; esac \
  && ok "install.sh: a bundle with a link in it — nothing unpacked" || bad "bundle with a link (rc $RC): $OUT"
cp "$T/bundle.good" "$T/assets/v9.9.0/elasticpro-deploy-9.9.0.tar.gz"; sums 9.9.0

# --- 14. a whole install from the real deploy bundle (0.3.113) -----------------------------------
# The bundle as the release publishes it — this checkout's deploy/ and nothing else beside it (no
# Cargo.toml, no crates/) — through trial-setup, the key, the first administrator and
# deploy.sh --apply-config, against the stand-in docker.
echo "== tools/install.sh 0.3.113: a whole install from deploy/ alone"
mkdir -p "$T/realb" "$T/assets/v9.9.1"
cp -R deploy "$T/realb/deploy"
rm -rf "$T/realb/deploy/.env" "$T/realb/deploy/secrets" "$T/realb/deploy/config.txt" "$T/realb/deploy/nginx/htpasswd" "$T/realb/deploy/backups" \
       "$T/realb/deploy"/tls/*.pem "$T/realb/deploy"/.[a-z]*-previous
tar -czf "$T/assets/v9.9.1/elasticpro-deploy-9.9.1.tar.gz" -C "$T/realb" deploy
cp "$T/realb/deploy/docker-compose.yml" "$T/realb/deploy/deploy.sh" "$T/assets/v9.9.1/"; cp "$T/realb/deploy/nginx/nginx.conf" "$T/assets/v9.9.1/"
sums 9.9.1
printf '{"tag_name": "v9.9.1"}\n' > "$T/api-v9.9.1.json"
n=$((n + 1)); ID=$T/idest$n; RC=0; : > "$T/shim.log"
OUT=$(PATH="$T/ibin:$T/bin:$PATH" SHIM_NET="$T" SHIM_LOG="$T/shim.log" SHIM_IMAGES="$T/images" SHIM_FRESH=1 SHIM_SEEDED=1 \
      bash tools/install.sh --version v9.9.1 --dir "$ID" -y --domains ep.example.com,10.0.0.9 < /dev/null 2>&1) || RC=$?
[ $RC = 0 ] && case $OUT in *"Hosted stack is up"*"Putting config.txt in force"*) true ;; *) false ;; esac \
  && ok "install.sh: from the bundle alone to a running stack and config.txt in force" || bad "whole install from the bundle (rc $RC): $OUT"
[ ! -e "$ID/Cargo.toml" ] && [ ! -e "$ID/crates" ] && ok "  … with nothing but deploy/ installed" || bad "more than deploy/ installed: $(ls "$ID")"
grep -qx 'ALLOWED_DOMAINS=ep.example.com,10.0.0.9' "$ID/deploy/config.txt" && ok "  … ALLOWED_DOMAINS from --domains" || bad "ALLOWED_DOMAINS: $(grep ALLOWED_DOMAINS "$ID/deploy/config.txt")"
[ "$(wc -c < "$ID/deploy/secrets/cluster-secret/key" 2>/dev/null | tr -d ' ')" = 64 ] && ok "  … a new cluster-secrets key (fresh, project known)" || bad "no key from the bundle install: $OUT"
grep -q '^ELASTICPRO_GID=' "$ID/deploy/.env" && ok "  … ELASTICPRO_GID in .env" || bad "no ELASTICPRO_GID in .env"
case $OUT in *"failed — run it again"*|*"✗"*) bad "  … something failed on the way: $OUT" ;; *) ok "  … and nothing on the way failed" ;; esac
RC=0; OUT=$(cd "$ID/deploy" && PATH="$T/bin:$PATH" SHIM_LOG="$T/shim.log" ./deploy.sh 2>&1) || RC=$?
[ $RC != 0 ] && case $OUT in *"no source here to build from"*"--upgrade"*) true ;; *) false ;; esac \
  && ok "  … a plain deploy.sh there says it has no source and names --upgrade / --image" || bad "build without source (rc $RC): $OUT"

[ $fail = 0 ] && echo "ok" || { echo "FAILED"; exit 1; }
