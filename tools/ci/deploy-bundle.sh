#!/usr/bin/env bash
# The deploy bundle: elasticpro-deploy-<version>.tar.gz, the tracked deploy/ tree install.sh and
# deploy.sh --upgrade install from (deploy.sh, docker-compose.yml, nginx config, trial and
# initial-admin scripts, images, config.txt.example, logship/, zabbix overlays,
# release-signing.pub, ...).
#
#   tools/ci/deploy-bundle.sh <version> <out-dir> [<commit>]     (commit defaults to HEAD)
#
# The contract install.sh (0.3.113) holds the bundle to, asserted here so a break fails the
# release, not an install:
#   - every entry is under deploy/ (top directory deploy/, no wrapper directory), no absolute
#     path, no "..";
#   - no links and no special files: regular files and directories only;
#   - it carries the files install.sh and deploy.sh run.
#
# Built from COMMITTED source only (git archive <commit> deploy), never from a working tree, so
# nothing local can ride along. deploy/secrets, deploy/tls, deploy/ssh and deploy/config are an
# installation's own state: the repository holds only empty .gitkeep placeholders there (they
# make the directories exist after unpacking), and this script fails if anything else is ever
# committed in them.
#
# Reproducible: git archive writes the files in sorted path order, every mtime is the commit
# time, owner/group are root/0, modes come from git (0644/0755: tar.umask=0022, no group or
# world write), and gzip -n stores no name or time. The same commit gives the same bytes, so
# anyone can rebuild it and compare with the release's SHA256SUMS.txt:
#   git checkout v<version> && tools/ci/deploy-bundle.sh <version> /tmp/b && sha256sum /tmp/b/*
set -euo pipefail
version=${1:?usage: deploy-bundle.sh <version> <out-dir> [<commit>]}
out=${2:?usage: deploy-bundle.sh <version> <out-dir> [<commit>]}
commit=${3:-HEAD}
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

file="elasticpro-deploy-${version}.tar.gz"
mkdir -p "$out"
git -c tar.umask=0022 archive --format=tar "$commit" -- deploy | gzip -9n > "$out/$file"

fail() { echo "::error::deploy bundle: $*" >&2; exit 1; }
list=$(tar -tzf "$out/$file")
long=$(tar -tvzf "$out/$file")

# install.sh: "Only deploy/…, no absolute path, no .., no links".
if grep -vE '^deploy(/|$)' <<<"$list"; then fail "entries outside deploy/ (above)"; fi
if grep -E '(^|/)\.\.(/|$)' <<<"$list"; then fail "entries with .. (above)"; fi
if grep -E '^[^-d]' <<<"$long"; then fail "links or special files (above); install.sh refuses them"; fi

# What install.sh / deploy.sh need; a rename fails here, not on a host.
for f in deploy/deploy.sh deploy/docker-compose.yml deploy/config.txt.example deploy/nginx/nginx.conf \
         deploy/initial-admin.sh deploy/trial-setup.sh deploy/trial-cert.sh; do
  grep -qx "$f" <<<"$list" || fail "lacks $f"
done

# Installation state: placeholders only.
if grep -E '^deploy/(secrets|tls|ssh|config)/.' <<<"$list" | grep -vE '^deploy/(secrets|tls|ssh|config)/\.gitkeep$'; then
  fail "carries installation state (above)"
fi
if grep -E ' deploy/(secrets|tls|ssh|config)/\.gitkeep$' <<<"$long" | grep -vE '^-[rwx-]{9} [^ ]+ +0 '; then
  fail "a placeholder above is not empty"
fi
echo "$out/$file ($(wc -l <<<"$list") entries, from $(git rev-parse "$commit"))"
