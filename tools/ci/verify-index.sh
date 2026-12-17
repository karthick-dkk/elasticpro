#!/usr/bin/env bash
# Prints the digest to sign for a just-tagged image index, after proving the index holds exactly
# the platform images this run built and scanned.
#
#   tools/ci/verify-index.sh <tagged-ref> <source-ref@sha256:...> [<source-ref@sha256:...>]
#
# Why: signing "whatever the tag points to" signs whatever was pushed there last (time of check
# vs time of use). This reads the tagged index ONCE, takes its SHA-256 from those exact bytes,
# checks that its linux/amd64 and linux/arm64 manifests are the ones inside the sources (digest
# references built and scanned earlier in this run, immutable by construction), and prints that
# digest. The caller signs and attests `<repo>@<digest>`, which cannot change afterwards.
#
# Needs: docker buildx, jq, sha256sum.
set -euo pipefail
tagged=${1:?usage: verify-index.sh <tagged-ref> <source@digest>...}
shift
[ $# -ge 1 ] || { echo "verify-index.sh: no source digests given" >&2; exit 2; }

raw=$(mktemp)
trap 'rm -f "$raw"' EXIT
docker buildx imagetools inspect "$tagged" --raw > "$raw"
digest="sha256:$(sha256sum "$raw" | cut -d' ' -f1)"
# --raw must be the registry's bytes for the digest above to mean anything; if buildx ever
# re-formats them, stop here rather than sign a digest that names nothing.
reported=$(docker buildx imagetools inspect "$tagged" --format '{{json .Manifest}}' | jq -r .digest)
[ "$reported" = "$digest" ] || {
  echo "::error::digest of the bytes read ($digest) differs from the registry's ($reported) for $tagged — not signing" >&2
  exit 1
}

# Platform manifest digest inside a source: an index (with attestation manifests beside the
# image) or a plain image manifest.
platform_digest() { # <ref> <arch>
  local r
  r=$(docker buildx imagetools inspect "$1" --raw)
  if jq -e '.manifests' >/dev/null 2>&1 <<<"$r"; then
    jq -r --arg a "$2" '[.manifests[] | select(.platform.os == "linux" and .platform.architecture == $a) | .digest] | if length == 1 then .[0] else "" end' <<<"$r"
  else
    echo "${1##*@}"
  fi
}

declare -A want=()
for src in "$@"; do
  case "$src" in *@sha256:*) ;; *) echo "::error::source $src is not a digest reference" >&2; exit 1 ;; esac
  for arch in amd64 arm64; do
    d=$(platform_digest "$src" "$arch")
    [ -n "$d" ] && want[$arch]=$d
  done
done

for arch in amd64 arm64; do
  [ -n "${want[$arch]:-}" ] || { echo "::error::no linux/$arch image among the sources" >&2; exit 1; }
  got=$(jq -r --arg a "$arch" '[.manifests[]? | select(.platform.os == "linux" and .platform.architecture == $a) | .digest] | if length == 1 then .[0] else "" end' "$raw")
  [ "$got" = "${want[$arch]}" ] || {
    echo "::error::$tagged linux/$arch is ${got:-missing}, but this run built and scanned ${want[$arch]} — not signing" >&2
    exit 1
  }
done
# Nothing else may ride in the index: only the two images and their attestation manifests.
extra=$(jq -r '[.manifests[]? | select(.platform.os != "unknown" and ((.platform.os == "linux" and (.platform.architecture == "amd64" or .platform.architecture == "arm64")) | not))] | length' "$raw")
[ "$extra" = 0 ] || { echo "::error::$tagged carries $extra unexpected platform manifest(s) — not signing" >&2; exit 1; }

echo "$digest"
