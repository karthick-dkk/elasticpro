#!/usr/bin/env bash
# Prints the digest to sign for a just-tagged image index, after proving the index holds exactly
# the platform images this run built and scanned.
#
#   tools/ci/verify-index.sh <tagged-ref> <source-ref@sha256:...> [<source-ref@sha256:...>]
#
# Why: signing "whatever the tag points to" signs whatever was pushed there last (time of check
# vs time of use). This reads the tagged index ONCE, takes its SHA-256 from those exact bytes,
# checks that the FULL set of manifests it lists (images and attestation manifests) is exactly
# the set inside the sources (digest references built and scanned earlier in this run, immutable
# by construction) and holds one linux/amd64 and one linux/arm64 image, and prints that digest. The caller signs and attests `<repo>@<digest>`, which cannot change afterwards.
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

# The FULL set of descriptors must match, attestation manifests (unknown/unknown) included,
# and not by digest alone: an index could list the same digests under swapped platforms or with
# different attestation links. Each descriptor is projected onto what decides what a client
# pulls and what an attestation is attached to: digest, os, architecture, variant, and the
# vnd.docker.reference.* annotations (which image an attestation manifest describes). Other
# descriptor fields (size, media type, other annotations) are left out on purpose: buildx may
# add annotations when it joins indexes, and size/media type are fixed by the digest anyway.
# Every source must be an index (the builds here always push one, because of the provenance
# and SBOM attestations); a plain manifest carries no platform in a descriptor and is refused.
project='.manifests[] | {digest, platform: {os: .platform.os, architecture: .platform.architecture, variant: .platform.variant}, annotations: ((.annotations // {}) | with_entries(select(.key | startswith("vnd.docker.reference."))))}'
want=$(mktemp); got=$(mktemp)
trap 'rm -f "$raw" "$want" "$got"' EXIT
for src in "$@"; do
  case "$src" in *@sha256:*) ;; *) echo "::error::source $src is not a digest reference" >&2; exit 1 ;; esac
  r=$(docker buildx imagetools inspect "$src" --raw)
  jq -e '.manifests | type == "array"' >/dev/null 2>&1 <<<"$r" \
    || { echo "::error::source $src is not an image index — refusing (no platform to compare)" >&2; exit 1; }
  jq -cS "$project" <<<"$r"
done | sort > "$want"
jq -e '.manifests | type == "array"' "$raw" >/dev/null || { echo "::error::$tagged is not an image index — not signing" >&2; exit 1; }
jq -cS "$project" "$raw" | sort > "$got"

if ! cmp -s "$want" "$got"; then
  echo "::error::$tagged does not list exactly the manifests this run built and scanned — not signing" >&2
  diff "$want" "$got" | sed 's/^/  /' >&2 || true
  exit 1
fi
# And it is the two-architecture image the stack needs.
for arch in amd64 arm64; do
  n=$(jq --arg a "$arch" '[.manifests[]? | select(.platform.os == "linux" and .platform.architecture == $a)] | length' "$raw")
  [ "$n" = 1 ] || { echo "::error::$tagged has $n linux/$arch image(s), expected 1 — not signing" >&2; exit 1; }
done

echo "$digest"
