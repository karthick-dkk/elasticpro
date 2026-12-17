#!/usr/bin/env bash
# Test-only Node dependencies (jsdom) for the UI checks, installed exactly as locked.
#
# tools/ci/package-lock.json pins every package and its integrity hash, so CI installs the
# same bytes on every run (CIS / SOC 2 supply-chain finding: CI used to run
# `npm install jsdom`, i.e. whatever the registry served that minute). --ignore-scripts:
# nothing in this tree needs an install script, so none is allowed to run.
#
# The unit tests import 'jsdom' by bare name from tools/unit/*.mjs, which Node resolves by
# walking up to <repo>/node_modules; the symlink points that at the locked install.
# Dependabot (npm, /tools/ci) proposes version bumps as reviewed pull requests.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
npm ci --prefix tools/ci --no-fund --no-audit --ignore-scripts
if [ -e node_modules ] && [ ! -L node_modules ]; then
  echo "install-node-deps: $root/node_modules exists and is not the link this script makes; leaving it" >&2
else
  ln -sfn tools/ci/node_modules node_modules
fi
node -e "require.resolve('jsdom', { paths: [process.cwd()] })" && echo "jsdom $(node -p "require('./tools/ci/node_modules/jsdom/package.json').version") installed from tools/ci/package-lock.json"
