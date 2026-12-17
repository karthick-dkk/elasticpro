#!/usr/bin/env bash
# End-to-end trial of the hosted stack on this machine, against the mock cluster.
# Proves the four things the deployment is for:
#   1. no credentials -> 401 at nginx, the core is never reached
#   2. a signed-in session -> the UI and the bridge work through TLS (and a bare Basic header gets nothing)
#   3. a write shows up in the core's audit log under the signed-in user's name
#   4. port 8765 is NOT reachable from outside the compose network
# and, since 0.3.54, the report worker (docs/WORKER.md):
#   5. the worker is up and healthy, and the core sees its heartbeat
#   6. the core in role core never starts the report timer; the worker does
#   7. the worker cannot be reached through nginx, nor from the host
#   8. (on a stack with a real cluster: TRIAL_CLUSTER_ID=<cluster id>) killing the worker during
#      a hosts collection leaves PING and an ES read answering in their normal time; the core
#      says worker_unavailable; the checkpoint survives and the collection finishes when the
#      worker is back; the job names any cluster that failed
# and, since 0.3.113 (deploy/PRODUCTION.md, Host baseline):
#   9. HSTS, Permissions-Policy, nosniff, no version in Server, TLS 1.1, dotfiles and non-token Bearers refused;
#      forged X-Auth-User / X-Auth-Groups (and other proxy identity headers) reach the core empty;
#      core, worker, nginx (and Redis) non-root, all capabilities dropped, read-only, no new
#      privileges, a pids limit; nginx healthy; no Redis password on a command line; the log
#      forwarder mounts only the activity log; with ALLOWED_DOMAINS=localhost an unknown TLS
#      name, or none, is refused in the handshake (config.txt is put back after)
#
# Step 8's settings:
#   TRIAL_ES_URL     a mock cluster to prime as trial-mock (tools/mock-es.mjs, MOCK_LATENCY_MS)
#   TRIAL_CLUSTER_ID a cluster this stack can already read (instead of TRIAL_ES_URL)
#   TRIAL_PERIOD     the hosts collection's period (default last7). A real cluster with no
#                    documents in the last seven days collects nothing — name a period that
#                    has data: previousMonth, month:YYYY-MM, monthSoFar, or a JSON object
#                    '{"from":"YYYY-MM-DD","to":"YYYY-MM-DD"}' (REPORT_RUN's period)
set -uo pipefail
cd "$(dirname "$0")"
LISTEN=${LISTEN:-443}
TRIAL_PERIOD=${TRIAL_PERIOD:-last7}
# A word is a named period ("last7"); anything starting with { is a period object, as is.
case $TRIAL_PERIOD in \{*) PERIOD_JSON=$TRIAL_PERIOD ;; *) PERIOD_JSON="\"$TRIAL_PERIOD\"" ;; esac
U=alice; PW='test-password-1'
fail=0; ok(){ echo "  ✓ $1"; }; bad(){ echo "  ✗ $1"; fail=1; }

# The certificate and the auth gate are both gitignored, so on a fresh clone — and in CI —
# neither exists. Make throwaway ones; never overwrite.
./trial-setup.sh

# The two support images are pinned in docker-compose.yml to the version being
# released, but they are only pushed to the registry by docker.yml, which runs on the
# release tag. Between the commit that bumps the pin and the tag that publishes the
# images, the pinned tag does not exist — so this trial, which runs on every push, failed
# with "manifest for karthickdk02/elasticpro-nginx:0.4.0 not found" and then reported
# that the core was not running. The trial is here to prove the stack comes up and the
# four properties below hold, not to pin a support image to a digest, so it runs them at
# :latest — which docker.yml moves on every non-pre-release tag and is therefore always
# resolvable. The core itself is still built from this checkout, which is the thing under
# test.
# Since 0.3.113 the edge and Redis images changed with this checkout (unprivileged nginx on 8443,
# Redis as 999), so :latest from before cannot run its nginx.conf: they are built here from
# deploy/images/ unless the caller names images.
if [ -z "${ELASTICPRO_NGINX_IMAGE:-}" ]; then
  docker build -q -t elasticpro-nginx:trial -f images/nginx.Dockerfile images >/dev/null && export ELASTICPRO_NGINX_IMAGE=elasticpro-nginx:trial \
    || export ELASTICPRO_NGINX_IMAGE=karthickdk02/elasticpro-nginx:latest
fi
if [ -z "${ELASTICPRO_REDIS_IMAGE:-}" ]; then
  docker build -q -t elasticpro-redis:trial -f images/redis.Dockerfile images >/dev/null && export ELASTICPRO_REDIS_IMAGE=elasticpro-redis:trial \
    || export ELASTICPRO_REDIS_IMAGE=karthickdk02/elasticpro-redis:latest
fi

# TRIAL_SKIP_BUILD=1: the image ELASTICPRO_IMAGE names was built already (with other build args).
[ "${TRIAL_SKIP_BUILD:-}" = 1 ] || docker compose build core 2>&1 | tail -2

# The first administrator's password, as every install makes it (0.3.113): a hosted core with no
# accounts and no initial-admin file refuses to start (there is no public default any more). On a
# fresh stack (no core container, no data volume — CI) this makes secrets/admin/initial_admin_password;
# on one that has run before it makes nothing, and step 2 says so if the file is gone. The trial
# reads the file to sign in and never deletes it (initial-admin.sh report does, on a terminal).
if ! ia=$(./initial-admin.sh ensure); then
  echo "  ✗ deploy/initial-admin.sh ensure failed — the core would not start without the first administrator's password"
  exit 1
fi
[ "$ia" != made ] || echo "  made secrets/admin/initial_admin_password (fresh stack)"
docker compose up -d 2>&1 | tail -3

# If a container did not start — a port already taken is the usual reason — then whatever
# else happens to answer on $LISTEN would be tested instead, and an unrelated web server
# returning 200 would be reported as "UI served over TLS". Check the stack is actually up
# before believing anything it says.
running=$(docker compose ps --services --filter status=running | sort | tr '\n' ' ')
for svc in core worker nginx; do
  case " $running " in
    *" $svc "*) ;;
    *) echo "  ✗ service '$svc' is not running — the trial would be testing something else"
       echo "    running: ${running:-none}"
       docker compose ps -a --format '    {{.Service}}  {{.Status}}'
       docker compose logs --tail 25 "$svc" 2>&1 | sed 's/^/    /'
       exit 1;;
  esac
done

echo "waiting for nginx…"
for i in $(seq 1 40); do
  # 200, not 401: nginx stopped carrying auth_basic when the app grew its own accounts,
  # so the login page is served to anyone who asks and the gate is behind it.
  [ "$(curl -sk -o /dev/null -w '%{http_code}' "https://127.0.0.1:$LISTEN/" 2>/dev/null)" = 200 ] && break
  sleep 1
done
echo
# The edge used to answer 401 to everything, because nginx carried auth_basic. The app
# authenticates itself now, so the login page has to be served to a stranger — the gate is
# the bridge, and what matters is that it refuses the messages and gives nothing away in
# the handshake it must answer.
echo "== 1. no credentials =="
code=$(curl -sk -o /dev/null -w '%{http_code}' "https://127.0.0.1:$LISTEN/")
[ "$code" = 200 ] && ok "GET / serves the login page -> 200" || bad "GET / -> $code (want 200)"

anon=$(curl -sk -X POST "https://127.0.0.1:$LISTEN/bridge" -H 'content-type: application/json' -d '{"type":"PING"}')
echo "$anon" | grep -q '"ok":true' \
  && ok "PING answers unauthenticated (the shell must know whether to sign in)" \
  || bad "PING -> $anon"
leaked=$(printf '%s' "$anon" | python3 -c '
import json,sys
d = json.load(sys.stdin)
named = [k for k in ("clusters","dataDir","configHint","defaultConfigPath",
                     "requests","tunnels","uptimeSec","defaultUser","defaultPasswordUnchanged") if k in d]
print(",".join(named))')
[ -z "$leaked" ] && ok "the unauthenticated handshake names nothing" \
                 || bad "unauthenticated PING leaked: $leaked"

for t in CONFIG_READ USER_LIST PINS; do
  kind=$(curl -sk -X POST "https://127.0.0.1:$LISTEN/bridge" -H 'content-type: application/json' \
           -d "{\"type\":\"$t\"}" | python3 -c 'import json,sys;print(json.load(sys.stdin).get("kind"))')
  [ "$kind" = unauthenticated ] && ok "$t without credentials -> refused" \
                                || bad "$t without credentials -> '$kind' (want unauthenticated)"
done

echo "== 2. with credentials, through TLS =="
# Signing in is the app's own: LOGIN sets the session cookie. (This used to send Basic
# credentials, which only worked because nginx turned any Basic header into a trusted
# X-Auth-User with no password check — the hole this step now proves is closed.)
JA=$(mktemp); JU=$(mktemp); trap 'rm -f "$JA" "$JU"' EXIT
bridge(){ curl -sk -b "$1" -c "$1" -X POST "https://127.0.0.1:$LISTEN/bridge" -H 'content-type: application/json' -d "$2"; }
# The shipped first account, then its forced password change, then the trial's own account.
# A fresh hosted core has no public default: its first password is the random one in
# secrets/admin/initial_admin_password (deploy/initial-admin.sh), and changing your own password
# needs the current one (0.3.113).
IP=$(head -1 secrets/admin/initial_admin_password 2>/dev/null || true)
[ -n "$IP" ] || bad "no secrets/admin/initial_admin_password - the first administrator's password is unknown"
bridge "$JA" "{\"type\":\"LOGIN\",\"name\":\"Admin\",\"password\":\"$IP\"}" >/dev/null
bridge "$JA" "{\"type\":\"USER_SET_PASSWORD\",\"name\":\"Admin\",\"current\":\"$IP\",\"password\":\"trial-admin-password-1\"}" >/dev/null
bridge "$JA" "{\"type\":\"USER_ADD\",\"name\":\"$U\",\"password\":\"$PW\",\"role\":\"admin\"}" >/dev/null
login=$(bridge "$JU" "{\"type\":\"LOGIN\",\"name\":\"$U\",\"password\":\"$PW\"}")
echo "$login" | grep -q '"ok":true' && ok "signed in as $U (session cookie)" || bad "LOGIN as $U -> $login"
code=$(curl -sk -o /dev/null -w '%{http_code}' -b "$JU" "https://127.0.0.1:$LISTEN/")
[ "$code" = 200 ] && ok "UI served over TLS" || bad "UI -> $code"
ping=$(bridge "$JU" '{"type":"PING"}')
echo "$ping" | grep -q '"ok":true' && ok "bridge answers PING: $(echo "$ping" | python3 -c 'import json,sys;print("v"+json.load(sys.stdin)["version"])')" || bad "PING -> $ping"
basic=$(curl -sk -u "$U:wrong-password" -X POST "https://127.0.0.1:$LISTEN/bridge" -H 'content-type: application/json' -d '{"type":"USER_LIST"}' | python3 -c 'import json,sys;print(json.load(sys.stdin).get("kind"))')
[ "$basic" = unauthenticated ] && ok "a Basic header with any password signs nobody in" || bad "Basic header -> '$basic' (want unauthenticated)"

echo "== 3. audit trail names the user =="
bridge "$JU" '{"type":"WRITE_UNLOCK","on":true}' >/dev/null
bridge "$JU" '{"type":"WRITE_UNLOCK","on":false}' >/dev/null
sleep 1
# --no-log-prefix: each line is then exactly the JSON the core wrote, nothing else.
auditlines=$(docker compose logs --no-log-prefix core 2>/dev/null | grep '"target":"audit"' || true)
audit=$(printf '%s\n' "$auditlines" | grep '"msg_type":"WRITE_UNLOCK"' | grep -c "\"user\":\"$U\"" || true)
[ "$audit" -ge 2 ] && ok "$audit audit line(s) under user '$U'" || bad "expected >=2 audit lines for '$U', got $audit"
printf '%s\n' "$auditlines" | tail -1 | python3 -c 'import json,sys
for line in sys.stdin:
    if line.strip(): print("     latest:", json.dumps(json.loads(line)["fields"]))' 2>/dev/null || true

echo "== 4. the core is not reachable except through nginx =="
# Ask Docker, not the network: a probe of host:8765 would also hit an unrelated process
# that happens to listen there (a dev bridge, say) and blame the container for it.
# `docker inspect` is the authority: a null host binding means the port is exposed
# inside the network only. (`docker compose port` prints ":0" for the same state, and
# `compose ps` shows the image's EXPOSE as "8765/tcp" — neither is a host mapping.)
# Ask compose which container is the core rather than assuming it is called
# deploy-core-1: the project name comes from the directory, so a checkout elsewhere
# names it something else and the check would silently pass against nothing.
CORE_ID=$(docker compose ps -q core)
binding=$(docker inspect "$CORE_ID" --format '{{index .NetworkSettings.Ports "8765/tcp"}}' 2>/dev/null || echo '?')
[ "$binding" = "[]" ] || [ "$binding" = "<no value>" ] || [ -z "$binding" ] \
  && ok "core has no host port binding (docker inspect: 8765/tcp -> none)" \
  || bad "core has a host binding for 8765: $binding — it must not"
# And from a fresh container outside the compose network, the core's address is unreachable.
if docker run --rm --network none alpine:3 sh -c 'true' >/dev/null 2>&1; then
  CORE_NAME=$(docker inspect "$CORE_ID" --format '{{.Name}}' | sed 's|^/||')
  if docker run --rm alpine:3 sh -c "wget -q -T 2 -O /dev/null http://$CORE_NAME:8765/ 2>/dev/null"; then
    bad "core reachable from a container outside the compose network"
  else ok "core unreachable from outside the compose network"; fi
fi
echo "== 5. the report worker is up =="
WORKER_ID=$(docker compose ps -q worker)
wh=missing
for i in $(seq 1 30); do
  wh=$(docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{else}}{{.State.Status}}{{end}}' "$WORKER_ID" 2>/dev/null || echo missing)
  [ "$wh" = healthy ] && break
  sleep 3
done
[ "$wh" = healthy ] && ok "worker container healthy (GET /health on 8766)" || bad "worker is '$wh' (want healthy)"
wstate=$(bridge "$JU" '{"type":"SYSTEM_HEALTH"}' | python3 -c 'import json,sys
d = json.load(sys.stdin); print(d.get("role"), (d.get("worker") or {}).get("state"))')
[ "$wstate" = "core up" ] && ok "the core (role core) reads the worker’s heartbeat: up" || bad "SYSTEM_HEALTH role/worker: '$wstate' (want 'core up')"

echo "== 6. the report timer runs in the worker, never in the core =="
corelog=$(docker compose logs --no-log-prefix core 2>/dev/null || true)
workerlog=$(docker compose logs --no-log-prefix worker 2>/dev/null || true)
printf '%s\n' "$corelog" | grep -q '"role":"core"' && ok "the core started in role core" || bad "no 'starting' line with role core in the core's log"
printf '%s\n' "$corelog" | grep -q 'volume report: timer started' && bad "the core started the report timer in role core" \
  || ok "the core did not start the report timer"
printf '%s\n' "$workerlog" | grep -q 'volume report: timer started' && ok "the worker started the report timer" \
  || bad "the worker's log has no 'volume report: timer started'"
runs=$(bridge "$JU" '{"type":"REPORT_JOBS"}' | python3 -c 'import json,sys;d=json.load(sys.stdin);print(d.get("ok"), (d.get("worker") or {}).get("state"))')
[ "$runs" = "True up" ] && ok "REPORT_JOBS answers from jobs.json and names the worker up" || bad "REPORT_JOBS -> '$runs' (want 'True up')"

echo "== 7. the worker is not reachable through nginx or from the host =="
for path in /run /send-now /stop /queue /health; do
  body=$(curl -sk -X POST "https://127.0.0.1:$LISTEN$path" -H 'content-type: application/json' -d '{}' 2>/dev/null | head -c 400)
  if printf '%s' "$body" | grep -q '"role":"worker"\|worker token'; then bad "nginx routes $path to the worker: $body"; else ok "$path through nginx does not reach the worker"; fi
done
wbinding=$(docker inspect "$WORKER_ID" --format '{{index .NetworkSettings.Ports "8766/tcp"}}' 2>/dev/null || echo '?')
[ "$wbinding" = "[]" ] || [ "$wbinding" = "<no value>" ] || [ -z "$wbinding" ] \
  && ok "worker has no host port binding (8766/tcp -> none)" || bad "worker has a host binding for 8766: $wbinding — it must not"
# Inside the network the token is what keeps an action out: no token, refused.
wrun=$(docker compose exec -T core wget -q -O - -T 4 --header='content-type: application/json' \
        --post-data='{"type":"REPORT_STOP","msg":{"all":true}}' http://worker:8766/stop 2>&1 || true)
printf '%s' "$wrun" | grep -q '"ok":true' && bad "the worker took an action without its token: $wrun" || ok "the worker refuses an action without the shared token"

echo "== 8. killing the worker mid hosts collection =="
# TRIAL_ES_URL (e.g. tools/mock-es.mjs on the host, http://host.docker.internal:9299, started
# with MOCK_LATENCY_MS so a collection takes a while): primed as cluster trial-mock, no
# credential, and used for this step — beside trial-down, an address nothing answers on, so
# the resumed job has a cluster it must name as failed.
if [ -n "${TRIAL_ES_URL:-}" ]; then
  TRIAL_CLUSTER_ID=${TRIAL_CLUSTER_ID:-trial-mock}
  pr=$(bridge "$JU" "{\"type\":\"PRIME\",\"readOnly\":true,\"clusters\":[{\"id\":\"$TRIAL_CLUSTER_ID\",\"name\":\"$TRIAL_CLUSTER_ID\",\"url\":\"$TRIAL_ES_URL\",\"authHeader\":\"\"},{\"id\":\"trial-down\",\"name\":\"trial-down\",\"url\":\"http://127.0.0.1:1\",\"authHeader\":\"\"}]}")
  DOWN=trial-down
  printf '%s' "$pr" | grep -q '"ok":true' && ok "cluster $TRIAL_CLUSTER_ID primed at $TRIAL_ES_URL" || bad "PRIME -> $(printf '%s' "$pr" | head -c 200)"
fi
if [ -z "${TRIAL_CLUSTER_ID:-}" ]; then
  echo "  - skipped: set TRIAL_CLUSTER_ID to a cluster this stack can read (the test VM), or TRIAL_ES_URL to a mock, to run it"
else
  C=$TRIAL_CLUSTER_ID
  esread(){ curl -sk -o "$1" -w '%{time_total}' -b "$JU" -X POST "https://127.0.0.1:$LISTEN/bridge" -H 'content-type: application/json' \
              -d "{\"type\":\"ES\",\"clusterId\":\"$C\",\"method\":\"GET\",\"path\":\"/_cluster/health?timeout=$2s\"}"; }
  # The ES read's normal time, before any report runs.
  t_es0=$(esread /dev/null 30)
  # The worker learns the cluster from primed.json within its 30-s reload.
  JOB=; job=
  for i in $(seq 1 30); do
    job=$(bridge "$JU" "{\"type\":\"REPORT_RUN\",\"kind\":\"hosts\",\"clusterIds\":[\"$C\"],\"period\":$PERIOD_JSON,\"collectAgain\":true}" \
          | python3 -c 'import json,sys;d=json.load(sys.stdin);j=(d.get("jobs") or [{}])[0];print(j.get("id") or "", d.get("kind") or "", json.dumps(d.get("refused") or []))')
    JOB=${job%% *}
    [ -n "$JOB" ] && break
    sleep 3
  done
  [ -n "$JOB" ] && ok "hosts job $JOB queued in the worker" || bad "REPORT_RUN hosts -> '$job'"
  # Until a page is in and checkpointed.
  pages=0
  for i in $(seq 1 120); do
    pages=$(bridge "$JU" '{"type":"REPORT_JOBS"}' | python3 -c "import json,sys
d = json.load(sys.stdin)
j = next((j for j in d.get('jobs', []) if j.get('id') == '$JOB'), {})
print(((j.get('progress') or {}).get('pages')) or 0)")
    [ "${pages:-0}" -gt 0 ] && break
    sleep 1
  done
  [ "${pages:-0}" -gt 0 ] && ok "collection under way ($pages page(s) in)" \
    || bad "no page collected within 120 s — the period ($TRIAL_PERIOD) may hold no data on $C: set TRIAL_PERIOD to one that does (see the header)"
  docker compose kill worker >/dev/null 2>&1
  ok "worker killed"
  # Monitoring answers in its normal time without the worker: PING within 2 s, the ES read
  # within 2 s of what it took before the report ran.
  t_ping=$(curl -sk -o /dev/null -w '%{time_total}' -b "$JU" -X POST "https://127.0.0.1:$LISTEN/bridge" -H 'content-type: application/json' -d '{"type":"PING"}')
  t_es=$(esread /tmp/trial-es.$$ 31)
  python3 -c "import sys; sys.exit(0 if float('$t_ping') < 2 else 1)" && ok "PING answered in ${t_ping}s with the worker down" || bad "PING took ${t_ping}s with the worker down"
  if python3 -c "import sys; sys.exit(0 if float('$t_es') < float('$t_es0') + 2 else 1)" && grep -q '"ok":true' /tmp/trial-es.$$; then ok "an ES read answered in ${t_es}s with the worker down (${t_es0}s before the report)"
  else bad "ES read with the worker down: ${t_es}s (before: ${t_es0}s), $(head -c 200 /tmp/trial-es.$$)"; fi
  rm -f /tmp/trial-es.$$
  # Refused, and quickly: the worker's name is not waited on for more than the connect timeout
  # (1 s), and once its heartbeat is late it is not asked at all. REPORT_CLEAR is forwarded to the
  # worker (REPORT_CONCURRENCY_SET no longer is: it writes the core's overall.mostAtOnce).
  t_down=$(curl -sk -o /tmp/trial-down.$$ -w '%{time_total}' -b "$JU" -X POST "https://127.0.0.1:$LISTEN/bridge" -H 'content-type: application/json' \
             -d '{"type":"REPORT_CLEAR"}')
  down=$(python3 -c 'import json,sys;print(json.load(sys.stdin).get("kind"))' < /tmp/trial-down.$$ 2>/dev/null)
  rm -f /tmp/trial-down.$$
  [ "$down" = worker_unavailable ] && ok "an action is refused as worker_unavailable (${t_down}s)" || bad "with the worker down an action answered '$down'"
  python3 -c "import sys; sys.exit(0 if float('$t_down') < 2 else 1)" || bad "worker_unavailable took ${t_down}s (want under 2 s)"
  # The refused actions wait on the worker, not on the core: the core's message p95 stays out of it.
  mp=$(bridge "$JU" '{"type":"SYSTEM_HEALTH"}' | python3 -c 'import json,sys
d = json.load(sys.stdin); print(next((c.get("level") for c in d.get("checks", []) if c.get("id") == "messages.p95"), "none"))')
  [ "$mp" = ok ] && ok "the core's message p95 check stays ok with the worker down" || bad "the core's message p95 check is '$mp' with the worker down"
  cps=$(docker compose exec -T core sh -c "ls /app/data/volume/*/hosts/*.partial.json 2>/dev/null | wc -l" | tr -d ' \r')
  [ "${cps:-0}" -gt 0 ] && ok "$cps checkpoint(s) kept on the data volume" || bad "no hosts checkpoint on the data volume after the kill"
  docker compose start worker >/dev/null 2>&1
  for i in $(seq 1 30); do
    [ "$(docker inspect -f '{{.State.Health.Status}}' "$WORKER_ID" 2>/dev/null)" = healthy ] && break; sleep 3
  done
  st=$(bridge "$JU" '{"type":"REPORT_JOBS"}' | python3 -c "import json,sys
d = json.load(sys.stdin); j = next((j for j in d.get('jobs', []) if j.get('id') == '$JOB'), {}); print(j.get('status'), j.get('error'))")
  case "$st" in failed*restarted*) ok "the cut-short job is marked by the restarted worker ($st)";; *) bad "the cut-short job reads '$st' (want failed, the server restarted)";; esac
  # Run again without collectAgain: it resumes from the checkpoints rather than starting over.
  job2=$(bridge "$JU" "{\"type\":\"REPORT_RUN\",\"kind\":\"hosts\",\"clusterIds\":[\"$C\"${DOWN:+,\"$DOWN\"}],\"period\":$PERIOD_JSON}" \
         | python3 -c 'import json,sys;d=json.load(sys.stdin);print(((d.get("jobs") or [{}])[0]).get("id") or "")')
  end=""
  for i in $(seq 1 300); do
    end=$(bridge "$JU" '{"type":"REPORT_JOBS"}' | python3 -c "import json,sys
d = json.load(sys.stdin); j = next((j for j in d.get('jobs', []) if j.get('id') == '$job2'), {})
print(j.get('status'), json.dumps(j.get('failedClusters') or []))")
    case "$end" in done*|failed*|stopped*) break;; esac
    sleep 2
  done
  if [ -n "${DOWN:-}" ]; then
    case "$end" in "done "*"\"$DOWN\""*) ok "the job names the cluster that failed: ${end#done }";;
                   *) bad "the job does not name $DOWN as failed: '$end'";; esac
  fi
  case "$end" in "done "*) ok "the collection finished after the restart; clusters named as failed: ${end#done }";;
                 *) bad "the resumed job ended '$end' (want done)";; esac
  left=$(docker compose exec -T core sh -c "ls /app/data/volume/*/hosts/*.partial.json 2>/dev/null | wc -l" | tr -d ' \r')
  [ "${left:-0}" -lt "${cps:-0}" ] && ok "the checkpoints were taken up ($cps → $left)" || bad "checkpoints before $cps, after $left"
fi

echo "== 9. the hardened edge and containers (0.3.113) =="
hdrs=$(curl -sk -D - -o /dev/null "https://127.0.0.1:$LISTEN/")
printf '%s' "$hdrs" | grep -qi '^strict-transport-security: max-age=15768000' && ok "HSTS max-age=15768000" || bad "no HSTS header: $hdrs"
printf '%s' "$hdrs" | grep -qi '^permissions-policy:' && ok "Permissions-Policy" || bad "no Permissions-Policy"
printf '%s' "$hdrs" | grep -qi '^x-content-type-options: nosniff' && ok "nosniff" || bad "no X-Content-Type-Options"
srv=$(printf '%s' "$hdrs" | sed -n 's/^[Ss]erver: *//p' | tr -d '\r')
case $srv in *[0-9]*) bad "the Server header names a version: $srv" ;; *) ok "the Server header names no version (${srv:-none})" ;; esac
if curl -sk --tls-max 1.1 -o /dev/null "https://127.0.0.1:$LISTEN/" 2>/dev/null; then bad "TLS 1.1 accepted"; else ok "TLS 1.1 refused"; fi
code=$(curl -sk -o /dev/null -w '%{http_code}' "https://127.0.0.1:$LISTEN/.git/config")
[ "$code" = 404 ] && ok "dotfiles refused (/.git/config -> 404)" || bad "/.git/config -> $code"
# A Bearer that is not an ElasticPro API token (lower case, or not the core's format) stops at the
# edge: it never falls through to a session or a password (0.3.113).
for h in 'bearer elasticpro_0000' 'Bearer junk' 'BEARER x'; do
  code=$(curl -sk -o /dev/null -w '%{http_code}' -X POST "https://127.0.0.1:$LISTEN/bridge" -H "Authorization: $h" -H 'content-type: application/json' -d '{"type":"PING"}')
  [ "$code" = 401 ] && ok "Authorization: ${h%% *} … that is not an API token -> 401 at the edge" || bad "Authorization: $h -> $code"
done
for svc in core worker nginx redis; do
  id=$(docker compose ps -q "$svc" 2>/dev/null); [ -n "$id" ] || continue
  facts=$(docker inspect "$id" --format '{{.Config.User}}|{{.HostConfig.CapDrop}}|{{.HostConfig.ReadonlyRootfs}}|{{.HostConfig.SecurityOpt}}|{{.HostConfig.PidsLimit}}')
  IFS='|' read -r user capdrop ro secopt pids <<< "$facts"
  case $user in ''|0|0:*|root|root:*) bad "$svc runs as root (User '$user')" ;; *) ok "$svc runs as $user" ;; esac
  case $capdrop in *ALL*) ok "  … all capabilities dropped" ;; *) bad "$svc CapDrop: $capdrop" ;; esac
  [ "$ro" = true ] && ok "  … read-only root" || bad "$svc root is writable"
  case $secopt in *no-new-privileges*) ok "  … no-new-privileges" ;; *) bad "$svc SecurityOpt: $secopt" ;; esac
  [ -n "$pids" ] && [ "$pids" != 0 ] && [ "$pids" != "<nil>" ] && ok "  … pids limit $pids" || bad "$svc has no pids limit"
done
NG_ID=$(docker compose ps -q nginx)
nh=missing
for i in $(seq 1 20); do nh=$(docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' "$NG_ID" 2>/dev/null); [ "$nh" = healthy ] && break; sleep 3; done
[ "$nh" = healthy ] && ok "nginx healthy (its own health check)" || bad "nginx health: $nh"
RD_ID=$(docker compose ps -q redis 2>/dev/null)
if [ -n "$RD_ID" ] && [ -s secrets/redis/redis_password ]; then
  pw=$(head -1 secrets/redis/redis_password)
  docker inspect "$RD_ID" --format '{{.Config.Cmd}} {{.Config.Entrypoint}} {{.Args}}' | grep -qF "$pw" && bad "the Redis password is on its command line" \
    || ok "the Redis password is on no command line"
  docker compose exec -T redis sh -c 'ps -o args 2>/dev/null || cat /proc/1/cmdline' | grep -qF "$pw" && bad "the Redis password shows in ps" || ok "  … nor in ps"
fi
ls_cfg=$(docker compose --profile logship config logship 2>/dev/null || true)
printf '%s' "$ls_cfg" | grep -q 'core-data' && bad "the log forwarder mounts core-data" || ok "the log forwarder does not mount core-data"
printf '%s' "$ls_cfg" | grep -A2 'source: activity-log' | grep -q 'read_only: true' && ok "  … and reads activity-log read-only" || bad "the log forwarder's activity-log mount: $ls_cfg"
# Forged identity headers never reach the core (0.3.113): this nginx.conf and image, in throwaway
# containers on a throwaway network, in front of a stand-in core that echoes what it was sent. A
# client that names a person or a group (X-Auth-User, X-Auth-Groups, X-Forwarded-Groups and the
# other proxy headers) gets them dropped on every route; nginx -t first.
HN=ep-trial-hdr-$$; HD=$(mktemp -d "$PWD/.trial-hdr.XXXXXX"); chmod 0755 "$HD"
GID_T=$(sed -n 's/^ELASTICPRO_GID=//p' .env | tail -1); GID_T=${GID_T:-1000}
cat > "$HD/core.conf" <<'NGX'
worker_processes 1; pid /tmp/nginx.pid; error_log /dev/stderr warn;
events {}
http {
  client_body_temp_path /tmp/cb; proxy_temp_path /tmp/p; fastcgi_temp_path /tmp/f; uwsgi_temp_path /tmp/u; scgi_temp_path /tmp/s;
  access_log off;
  server { listen 8765; location / { default_type text/plain;
    return 200 "u=[$http_x_auth_user] g=[$http_x_auth_groups] fg=[$http_x_forwarded_groups] fu=[$http_x_forwarded_user] fe=[$http_x_forwarded_email] aru=[$http_x_auth_request_user] arg=[$http_x_auth_request_groups] ru=[$http_remote_user] xru=[$http_x_remote_user]\n"; } }
}
NGX
chmod 0644 "$HD/core.conf"
EDGE_RUN="--user 101 --group-add $GID_T --read-only --tmpfs /tmp:mode=1777 --tmpfs /var/cache/nginx:mode=1777 --tmpfs /run:mode=1777 --cap-drop ALL --security-opt no-new-privileges:true --ulimit nofile=16384:16384 \
  -v $PWD/nginx/nginx.conf:/etc/nginx/nginx.conf:ro -v $PWD/nginx/rate-exempt:/etc/nginx/rate-exempt:ro -v $PWD/nginx/allow-ui:/etc/nginx/allow-ui:ro \
  -v $PWD/nginx/allow-host:/etc/nginx/allow-host:ro -v $PWD/nginx/auth:/etc/nginx/auth:ro -v $PWD/tls:/etc/nginx/tls:ro"
if docker network create "$HN" >/dev/null 2>&1; then
  docker run -d --rm --name "$HN-core" --network "$HN" --network-alias core --user 101 --read-only --tmpfs /tmp:mode=1777 \
    -v "$HD/core.conf:/etc/nginx/nginx.conf:ro" "$ELASTICPRO_NGINX_IMAGE" >/dev/null
  # shellcheck disable=SC2086
  if docker run --rm --network "$HN" $EDGE_RUN --add-host oauth2-proxy:127.0.0.1 --entrypoint nginx "$ELASTICPRO_NGINX_IMAGE" -t >/dev/null 2>&1; then
    ok "nginx -t passes for this nginx.conf, as the edge runs (uid 101, read-only, no capabilities)"
  else bad "nginx -t fails for this nginx.conf"; fi
  # shellcheck disable=SC2086
  docker run -d --rm --name "$HN-edge" --network "$HN" $EDGE_RUN "$ELASTICPRO_NGINX_IMAGE" >/dev/null
  forged=(-H 'X-Auth-User: Admin' -H 'X-Auth-Groups: admins' -H 'X-Forwarded-Groups: admins' -H 'X-Forwarded-User: Admin'
          -H 'X-Forwarded-Email: admin@example.com' -H 'X-Auth-Request-User: Admin' -H 'X-Auth-Request-Groups: admins'
          -H 'Remote-User: Admin' -H 'X-Remote-User: Admin')
  want='u=[] g=[] fg=[] fu=[] fe=[] aru=[] arg=[] ru=[] xru=[]'
  for i in $(seq 1 20); do docker exec "$HN-edge" curl -sk -o /dev/null https://127.0.0.1:8443/ 2>/dev/null && break; sleep 1; done
  for route in / /events /bridge; do
    m=GET; [ "$route" != /bridge ] || m=POST
    got=$(docker exec "$HN-edge" curl -sk -X "$m" "${forged[@]}" -H 'content-type: application/json' -d '{"type":"PING"}' "https://127.0.0.1:8443$route" 2>&1 | head -1)
    [ "$got" = "$want" ] && ok "forged X-Auth-User / X-Auth-Groups (and the other proxy headers) on $route reach the core empty" \
      || bad "forged identity headers on $route reached the core: $got"
  done
  docker stop "$HN-edge" "$HN-core" >/dev/null 2>&1 || true
  docker network rm "$HN" >/dev/null 2>&1 || true
else
  bad "could not make a throwaway network for the header check"
fi
rm -rf "$HD"
# Unknown SNI: ALLOWED_DOMAINS=localhost for a moment, through deploy.sh, then back.
if [ -f config.txt ] && [ -x deploy.sh ]; then
  cp -p config.txt config.txt.trial-saved
  sed -i.tmp 's|^ALLOWED_DOMAINS=.*|ALLOWED_DOMAINS=localhost|' config.txt && rm -f config.txt.tmp
  if ./deploy.sh --apply-config >/tmp/trial-apply.$$ 2>&1; then
    # --apply-config may recreate nginx (and the core with it): wait for the edge to answer again.
    for i in $(seq 1 30); do
      code=$(curl -sk -o /dev/null -w '%{http_code}' --resolve "localhost:$LISTEN:127.0.0.1" "https://localhost:$LISTEN/" 2>/dev/null || true)
      [ "$code" = 200 ] && break; sleep 2
    done
    [ "$code" = 200 ] && ok "a listed name (localhost) is served" || bad "https://localhost -> $code"
    if curl -sk -o /dev/null --resolve "evil.example:$LISTEN:127.0.0.1" "https://evil.example:$LISTEN/" 2>/dev/null; then bad "an unknown TLS name was answered"
    else ok "an unknown TLS name is refused in the handshake"; fi
    if curl -sk -o /dev/null "https://127.0.0.1:$LISTEN/" 2>/dev/null; then bad "a hello with no name (an IP address) was answered"
    else ok "a hello without a name is refused too"; fi
  else
    bad "deploy.sh --apply-config with ALLOWED_DOMAINS=localhost failed: $(tail -5 /tmp/trial-apply.$$)"
  fi
  mv -f config.txt.trial-saved config.txt
  ./deploy.sh --apply-config >/tmp/trial-apply.$$ 2>&1 || bad "putting config.txt back failed: $(tail -5 /tmp/trial-apply.$$)"
  rm -f /tmp/trial-apply.$$
fi

docker compose ps --format '  {{.Service}}  {{.Status}}  {{.Ports}}'

[ $fail -eq 0 ] && echo "ok: hosted stack trial passed" || { echo "FAILED"; exit 1; }
