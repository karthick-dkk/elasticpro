#!/usr/bin/env bash
# Release checksums and their signatures (build.yml, job "release checksums").
#
#   tools/ci/release-sums.sh <tag> <version>
#
# 1. Downloads every asset of the release and fails, naming each one, if any expected asset is
#    missing (an incomplete release must not be announced).
# 2. Writes SHA256SUMS.txt over all of them, in the format `sha256sum -c` reads.
# 3. Signs it keylessly with Sigstore cosign (GitHub OIDC: the certificate names this workflow at
#    this tag; the signature is recorded in the Rekor transparency log) and verifies the result
#    with the same identity a consumer uses, before uploading anything.
# 4. If the repository secret MINISIGN_SECRET_KEY holds an (unencrypted) minisign secret key,
#    also writes SHA256SUMS.txt.minisig for consumers who verify with deploy/release-signing.pub.
# 5. Uploads, then reads the release back and fails unless the checksums and signature files
#    are attached.
#
# Needs: gh (GH_TOKEN), cosign, sha256sum; GITHUB_REPOSITORY, GITHUB_SERVER_URL. The asset
# list and file names are the contract docs/RELEASE-SIGNING.md, deploy.sh and install.sh rely on.
set -euo pipefail
tag=${1:?usage: release-sums.sh <tag> <version>}
version=${2:?usage: release-sums.sh <tag> <version>}
repo=${GITHUB_REPOSITORY:?}
server=${GITHUB_SERVER_URL:-https://github.com}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/assets"
# Not fatal on its own: an empty release makes this exit non-zero, and the check below names
# what is missing.
gh release download "$tag" --repo "$repo" --dir "$work/assets" --clobber || true
cd "$work/assets"
# A re-run would otherwise hash last run's list and signatures into the new one.
rm -f SHA256SUMS.txt SHA256SUMS.txt.sig SHA256SUMS.txt.pem SHA256SUMS.txt.cosign.bundle SHA256SUMS.txt.minisig

expected=(
  'elasticpro-zabbix-modules-*.tar.gz'
  'elasticpro-zabbix-modules-*.tar.gz.sha256'
  'zabbix-modules-install.sh'
  'install.sh'
  'deploy.sh'
  'docker-compose.yml'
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
  for m in "${missing[@]}"; do echo "::error::release $tag has no $m"; done
  echo "::error::a producer job failed or changed a file name — do not announce this release"
  exit 1
fi

sha256sum -- * > "$work/SHA256SUMS.txt"
cd "$work"
cat SHA256SUMS.txt

# The identity a consumer pins: this workflow file, at this tag, issued by GitHub Actions.
identity="${server}/${repo}/.github/workflows/build.yml@refs/tags/${tag}"
issuer="https://token.actions.githubusercontent.com"
cosign sign-blob --yes \
  --output-signature SHA256SUMS.txt.sig \
  --output-certificate SHA256SUMS.txt.pem \
  --bundle SHA256SUMS.txt.cosign.bundle \
  SHA256SUMS.txt
# Verified here exactly as docs/RELEASE-SIGNING.md tells a consumer to: a signature that does
# not verify is never uploaded.
cosign verify-blob \
  --bundle SHA256SUMS.txt.cosign.bundle \
  --certificate-identity "$identity" \
  --certificate-oidc-issuer "$issuer" \
  SHA256SUMS.txt
cosign verify-blob \
  --signature SHA256SUMS.txt.sig --certificate SHA256SUMS.txt.pem \
  --certificate-identity "$identity" \
  --certificate-oidc-issuer "$issuer" \
  SHA256SUMS.txt

uploads=(SHA256SUMS.txt SHA256SUMS.txt.sig SHA256SUMS.txt.pem SHA256SUMS.txt.cosign.bundle)
if [ -n "${MINISIGN_SECRET_KEY:-}" ]; then
  command -v minisign >/dev/null || { sudo apt-get update -qq && sudo apt-get install -y -qq minisign >/dev/null; }
  umask 077
  printf '%s\n' "$MINISIGN_SECRET_KEY" > minisign.key
  minisign -S -s minisign.key -m SHA256SUMS.txt -x SHA256SUMS.txt.minisig \
    -t "ElasticPro ${tag} SHA256SUMS.txt"
  rm -f minisign.key
  uploads+=(SHA256SUMS.txt.minisig)
else
  echo "::notice::MINISIGN_SECRET_KEY is not set: no SHA256SUMS.txt.minisig (cosign signature only; see docs/RELEASE-SIGNING.md)"
fi

gh release upload "$tag" "${uploads[@]}" --repo "$repo" --clobber

# Read back: the release must now carry every signature file.
attached=$(gh release view "$tag" --repo "$repo" --json assets --jq '.assets[].name')
for f in "${uploads[@]}"; do
  grep -qx "$f" <<<"$attached" || { echo "::error::$f did not reach release $tag"; exit 1; }
done

{
  echo "### Release $tag"
  echo ""
  echo '```'
  cat SHA256SUMS.txt
  echo '```'
  echo ""
  echo "Signed (cosign keyless) as \`$identity\`."
} >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
