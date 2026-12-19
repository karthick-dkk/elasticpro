#!/usr/bin/env bash
# Trivy, the same way in CI and on a workstation (Docker only, scanner pinned by digest).
#
#   tools/ci/trivy.sh fs    <dir>   [sarif-out]   scan lockfiles (Cargo.lock, package-lock.json)
#   tools/ci/trivy.sh image <ref>   [sarif-out]   scan a local or registry image
#   tools/ci/trivy.sh report-image <ref> [sarif-out]   same, never fails (third-party images
#                                                      the product does not build, see below)
#
# Two passes over one cache: first a SARIF report at every severity (uploaded to GitHub code
# scanning, the evidence an auditor reads), then the gate: HIGH or CRITICAL fails, except
# findings listed in .github/trivy/ignore.yaml, each of which must name its row in
# docs/RISK-REGISTER.md and carry an expiry date (Trivy stops honouring it after that date).
#
# Environment: TRIVY_PLATFORM (e.g. linux/amd64) picks one platform of a multi-arch image.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)

# aquasec/trivy 0.76.2. Moved only by a reviewed change (Dependabot cannot see this line;
# docs/RELEASE-SIGNING.md says how to move it).
TRIVY_IMAGE=aquasec/trivy:0.76.2@sha256:8f6bb947dbc528902e11f2f5be52f7b519f6a39d5d148f41166f2040499768fb

mode=${1:?usage: trivy.sh fs|image|report-image <target> [sarif-out]}
target=${2:?missing target}
sarif=${3:-}

cache=${TRIVY_CACHE_DIR:-$HOME/.cache/trivy}
mkdir -p "$cache"
run() {
  docker run --rm \
    -v /var/run/docker.sock:/var/run/docker.sock -e DOCKER_HOST=unix:///var/run/docker.sock \
    -v "$cache":/root/.cache/trivy \
    -v "$root":/repo:ro \
    -v "${HOME}/.docker":/root/.docker:ro \
    -w /repo \
    ${TRIVY_PLATFORM:+-e TRIVY_PLATFORM="$TRIVY_PLATFORM"} \
    "$TRIVY_IMAGE" "$@"
}

case "$mode" in
  fs)           kind=fs;    scan_target=/repo/${target#./}; gate=1 ;;
  image)        kind=image; scan_target=$target;              gate=1 ;;
  report-image) kind=image; scan_target=$target;              gate=0 ;;
  *) echo "trivy.sh: unknown mode $mode" >&2; exit 2 ;;
esac
[ "$kind" = fs ] && [ "$target" = . ] && scan_target=/repo

common=(--scanners vuln --quiet)
[ "$kind" = fs ] && common+=(--skip-dirs /repo/tools/ci/node_modules --skip-dirs /repo/node_modules)

if [ -n "$sarif" ]; then
  name=$(basename "$sarif")
  # Written inside the cache mount (the only writable one, and shared with the host on Docker
  # Desktop/Colima as well as on a runner), then copied out.
  mkdir -p "$cache/out"
  run "$kind" "${common[@]}" --format sarif --output "/root/.cache/trivy/out/$name" "$scan_target"
  cp "$cache/out/$name" "$sarif"
fi

if [ "$gate" = 1 ]; then
  run "$kind" "${common[@]}" --severity HIGH,CRITICAL \
    --ignorefile /repo/.github/trivy/ignore.yaml --exit-code 1 --format table "$scan_target"
else
  run "$kind" "${common[@]}" --severity HIGH,CRITICAL --exit-code 0 --format table "$scan_target"
fi
