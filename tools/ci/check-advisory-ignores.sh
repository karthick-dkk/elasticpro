#!/usr/bin/env bash
# One list of accepted vulnerabilities, read by two tools.
#
# cargo audit (.cargo/audit.toml, the "dependency advisories" check) and cargo-deny
# (deny.toml, security.yml) both read RustSec. Each has its own ignore list, and two lists
# drift: a vulnerability accepted in one and still failing in the other, or worse, accepted in
# one after it was fixed and removed from the other. This fails when they disagree.
#
# The rule: every advisory ignored in .cargo/audit.toml is ignored in deny.toml, and every
# deny.toml entry whose reason starts with "vulnerability:" is in .cargo/audit.toml. deny.toml
# may additionally accept "unmaintained:" advisories, which cargo audit only warns about.
# Every accepted advisory must also have a row in docs/RISK-REGISTER.md.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

ids() { grep -oE 'RUSTSEC-[0-9]{4}-[0-9]{4}' | sort -u; }

# audit.toml: the quoted IDs inside the ignore array (comments mention IDs too, so only
# lines that are a quoted ID).
audit=$(grep -E '^[[:space:]]*"RUSTSEC-[0-9]{4}-[0-9]{4}"' .cargo/audit.toml | ids || true)
# deny.toml: inline tables { id = "...", reason = "..." }.
deny_all=$(grep -E '^[[:space:]]*\{[[:space:]]*id[[:space:]]*=' deny.toml | ids || true)
deny_vuln=$(grep -E '^[[:space:]]*\{[[:space:]]*id[[:space:]]*=.*reason[[:space:]]*=[[:space:]]*"vulnerability:' deny.toml | ids || true)

fail=0
for id in $audit; do
  grep -qx "$id" <<<"$deny_all" || { echo "::error::$id is accepted in .cargo/audit.toml but not in deny.toml"; fail=1; }
done
for id in $deny_vuln; do
  grep -qx "$id" <<<"$audit" || { echo "::error::$id is accepted as a vulnerability in deny.toml but not in .cargo/audit.toml"; fail=1; }
done
for id in $deny_all; do
  grep -q "$id" docs/RISK-REGISTER.md || { echo "::error::$id is accepted in deny.toml but has no row in docs/RISK-REGISTER.md"; fail=1; }
done
[ "$fail" = 0 ] && echo "advisory ignores agree: audit.toml {$(tr "\n" " " <<<"$audit")} deny.toml {$(tr "\n" " " <<<"$deny_all")}, all in the risk register"
exit "$fail"
