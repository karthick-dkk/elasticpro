#!/usr/bin/env bash
# Release checksums and their signatures (build.yml, job "release checksums").
#
#   tools/ci/release-sums.sh <tag> <version> <trusted-dir>
#
# <trusted-dir> holds the TRUSTED copies of every asset: the files this workflow run built
# (the zabbix-modules job's artifact) and the SBOMs this job generated from signature-verified
# image digests. Nothing is ever hashed or signed from what the release merely contains.
#
# 1. Fails, naming each one, if an expected asset is missing from <trusted-dir>.
# 2. Writes SHA256SUMS.txt over <trusted-dir>, in the format `sha256sum -c` reads.
# 3. Downloads the (draft) release and fails on any difference: a missing asset, an unexpected
#    extra file, or different bytes. What the release serves is what was built and hashed.
# 4. Signs SHA256SUMS.txt keylessly with Sigstore cosign (GitHub OIDC: the certificate names
#    this workflow at this tag; the signature is in the Rekor transparency log) and verifies it
#    with the identity a consumer pins, before uploading anything.
# 5. If the repository secret MINISIGN_SECRET_KEY holds an (unencrypted) minisign secret key,
#    also writes SHA256SUMS.txt.minisig for the deploy/release-signing.pub path.
# 6. Uploads, reads the release back (every signature file must be attached), then publishes
#    the draft. Until this step the release is invisible to `deploy.sh --upgrade`.
#
# Needs: gh (GH_TOKEN), cosign, sha256sum, cmp; GITHUB_REPOSITORY, GITHUB_SERVER_URL. The asset
# list and file names are the contract docs/RELEASE-SIGNING.md, deploy.sh and install.sh rely on.
set -euo pipefail
tag=${1:?usage: release-sums.sh <tag> <version> <trusted-dir>}
version=${2:?usage: release-sums.sh <tag> <version> <trusted-dir>}
trusted=$(cd "${3:?usage: release-sums.sh <tag> <version> <trusted-dir>}" && pwd)
repo=${GITHUB_REPOSITORY:?}
server=${GITHUB_SERVER_URL:-https://github.com}

sigfiles=(SHA256SUMS.txt SHA256SUMS.txt.sig SHA256SUMS.txt.pem SHA256SUMS.txt.bundle SHA256SUMS.txt.minisig)
is_sigfile() { local f; for f in "${sigfiles[@]}"; do [ "$1" = "$f" ] && return 0; done; return 1; }

cd "$trusted"
expected=(
  'elasticpro-zabbix-modules-*.tar.gz'
  'elasticpro-zabbix-modules-*.tar.gz.sha256'
  'zabbix-modules-install.sh'
  'install.sh'
  'deploy.sh'
  'docker-compose.yml'
  "elasticpro-deploy-${version}.tar.gz"
  "sbom-elasticpro-core-${version}.spdx.json"
  "sbom-elasticpro-nginx-${version}.spdx.json"
  "sbom-elasticpro-redis-${version}.spdx.json"
)
missing=()
for pat in "${expected[@]}"; do
  # shellcheck disable=SC2086
  set -- $pat
  [ -e "$1" ] || missing+=("$pat")
done
if [ ${#missing[@]} -gt 0 ]; then
  for m in "${missing[@]}"; do echo "::error::this run produced no $m"; done
  echo "::error::a producer job failed or changed a file name — do not announce this release"
  exit 1
fi
for f in *; do
  is_sigfile "$f" && { echo "::error::$f is among the build outputs; it must only ever be made here"; exit 1; }
done

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
sha256sum -- * > "$work/SHA256SUMS.txt"
cat "$work/SHA256SUMS.txt"

# The release must hold exactly these files, byte for byte (signature files of an earlier run
# of this job are the only other names allowed; they are replaced below).
mkdir -p "$work/release"
gh release download "$tag" --repo "$repo" --dir "$work/release" --clobber
diff=0
for f in "$work/release"/*; do
  n=$(basename "$f")
  is_sigfile "$n" && continue
  if [ ! -e "$trusted/$n" ]; then
    echo "::error::release $tag carries $n, which this run did not build"; diff=1
  elif ! cmp -s "$f" "$trusted/$n"; then
    echo "::error::release $tag serves a different $n from the one this run built"; diff=1
  fi
done
for f in *; do
  [ -e "$work/release/$f" ] || { echo "::error::release $tag is missing $f"; diff=1; }
done
[ "$diff" = 0 ] || { echo "::error::the release does not match this run's build outputs — not signing"; exit 1; }

cd "$work"
# The identity a consumer pins: this workflow file, at this tag, issued by GitHub Actions.
identity="${server}/${repo}/.github/workflows/build.yml@refs/tags/${tag}"
issuer="https://token.actions.githubusercontent.com"
cosign sign-blob --yes \
  --output-signature SHA256SUMS.txt.sig \
  --output-certificate SHA256SUMS.txt.pem \
  --bundle SHA256SUMS.txt.bundle \
  SHA256SUMS.txt
# Verified here exactly as docs/RELEASE-SIGNING.md tells a consumer to: a signature that does
# not verify is never uploaded.
cosign verify-blob \
  --bundle SHA256SUMS.txt.bundle \
  --certificate-identity "$identity" \
  --certificate-oidc-issuer "$issuer" \
  SHA256SUMS.txt
cosign verify-blob \
  --signature SHA256SUMS.txt.sig --certificate SHA256SUMS.txt.pem \
  --certificate-identity "$identity" \
  --certificate-oidc-issuer "$issuer" \
  SHA256SUMS.txt

uploads=(SHA256SUMS.txt SHA256SUMS.txt.sig SHA256SUMS.txt.pem SHA256SUMS.txt.bundle)
if [ -n "${MINISIGN_SECRET_KEY:-}" ]; then
  command -v minisign >/dev/null || { sudo apt-get update -qq && sudo apt-get install -y -qq minisign >/dev/null; }
  (
    umask 077
    printf '%s\n' "$MINISIGN_SECRET_KEY" > minisign.key
    minisign -S -s minisign.key -m SHA256SUMS.txt -x SHA256SUMS.txt.minisig \
      -t "ElasticPro ${tag} SHA256SUMS.txt"
    rm -f minisign.key
  )
  uploads+=(SHA256SUMS.txt.minisig)
else
  echo "::notice::MINISIGN_SECRET_KEY is not set: no SHA256SUMS.txt.minisig (cosign signature only; see docs/RELEASE-SIGNING.md)"
fi

gh release upload "$tag" "${uploads[@]}" --repo "$repo" --clobber

# Read back: the release must now carry every signature file before it is published.
attached=$(gh release view "$tag" --repo "$repo" --json assets --jq '.assets[].name')
for f in "${uploads[@]}"; do
  grep -qx "$f" <<<"$attached" || { echo "::error::$f did not reach release $tag — left as a draft"; exit 1; }
done

gh release edit "$tag" --repo "$repo" --draft=false
echo "published $tag"

{
  echo "### Release $tag"
  echo ""
  echo '```'
  cat SHA256SUMS.txt
  echo '```'
  echo ""
  echo "Signed (cosign keyless) as \`$identity\`; published after the signature was attached."
} >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
