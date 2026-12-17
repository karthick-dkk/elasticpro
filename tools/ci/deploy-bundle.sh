#!/usr/bin/env bash
# The deploy bundle: elasticpro-deploy-<version>.tar.gz, the whole deploy/ tree install.sh and
# deploy.sh --upgrade install from (deploy.sh, docker-compose.yml, nginx config, trial and
# initial-admin scripts, images, config.txt.example, logship/, zabbix overlays,
# release-signing.pub, ...).
#
#   tools/ci/deploy-bundle.sh <version> <out-dir> [<commit>]     (commit defaults to HEAD)
#
# Built from COMMITTED source only (git archive), never from a working tree, so nothing local
# can ride along. Left out: deploy/secrets, deploy/tls, deploy/ssh, deploy/config. Those are an
# installation's own state; the repository holds only empty placeholders there, and a bundle
# must never be able to overwrite them.
#
# Reproducible: git archive writes the files in sorted path order, every mtime is the commit
# time, owner/group are root/0, modes come from git (0644/0755: tar.umask=0022, no group or
# world write), and gzip -n stores no name
# or time. The same commit gives the same bytes, so anyone can rebuild it and compare with the
# release's SHA256SUMS.txt:
#   git checkout v<version> && tools/ci/deploy-bundle.sh <version> /tmp/b && sha256sum /tmp/b/*
set -euo pipefail
version=${1:?usage: deploy-bundle.sh <version> <out-dir> [<commit>]}
out=${2:?usage: deploy-bundle.sh <version> <out-dir> [<commit>]}
commit=${3:-HEAD}
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

name="elasticpro-deploy-${version}"
mkdir -p "$out"
git -c tar.umask=0022 archive --format=tar --prefix="${name}/" "$commit" -- deploy \
    ':(exclude)deploy/secrets' ':(exclude)deploy/tls' ':(exclude)deploy/ssh' ':(exclude)deploy/config' \
  | gzip -9n > "$out/${name}.tar.gz"

# What a bundle must carry for install.sh / deploy.sh to work; a rename fails here, not on a host.
list=$(tar -tzf "$out/${name}.tar.gz")
for f in deploy/deploy.sh deploy/docker-compose.yml deploy/config.txt.example deploy/nginx/nginx.conf \
         deploy/initial-admin.sh deploy/trial-setup.sh deploy/trial-cert.sh; do
  grep -qx "${name}/${f}" <<<"$list" || { echo "::error::deploy bundle lacks $f" >&2; exit 1; }
done
if grep -E "^${name}/deploy/(secrets|tls|ssh|config)/." <<<"$list"; then
  echo "::error::deploy bundle carries installation state (above)" >&2; exit 1
fi
echo "$out/${name}.tar.gz ($(wc -l <<<"$list") entries, from $(git rev-parse "$commit"))"
