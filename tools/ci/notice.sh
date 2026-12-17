#!/usr/bin/env bash
# Regenerate NOTICE from Cargo.lock with cargo-about (version pinned below and in security.yml).
#   tools/ci/notice.sh            write NOTICE
#   tools/ci/notice.sh --check    fail when the committed NOTICE differs (CI)
# Needs cargo and cargo-about on PATH; on a workstation run it in a rust container.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
want=0.9.3
have=$(cargo about --version 2>/dev/null | awk '{print $2}')
[ "$have" = "$want" ] || { echo "notice.sh: cargo-about $want required, found '${have:-none}'" >&2; exit 2; }
out=$(mktemp)
trap 'rm -f "$out"' EXIT
# --offline: licence texts come from the crate sources only (no ClearlyDefined lookups), so the
# output depends on Cargo.lock and nothing else; cargo fetch first fills the registry. No --fail:
# the workspace crate itself has no licence field (it is MIT via [workspace.package]) and would
# trip it; the licence POLICY is enforced by cargo-deny (deny.toml), this only renders texts.
cargo fetch --locked > /dev/null
cargo about generate --locked --offline --features bridge -c tools/ci/about.toml tools/ci/about.hbs -o "$out"
if [ "${1:-}" = --check ]; then
  if ! diff -u NOTICE "$out" > /dev/null; then
    diff -u NOTICE "$out" | head -40
    echo "::error::NOTICE is out of date with Cargo.lock: run tools/ci/notice.sh and commit the result"
    exit 1
  fi
  echo "NOTICE is current"
else
  cp "$out" NOTICE
  echo "NOTICE written ($(wc -l < NOTICE) lines)"
fi
