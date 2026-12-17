#!/usr/bin/env bash
# Issue the trial's self-signed certificate: privkey.pem and fullchain.pem in DIR (default ./tls).
#
#   ./trial-cert.sh [DIR]
#
# It carries a subjectAltName, because a client that verifies TLS (curl, PHP, a browser, the
# Zabbix module's "Verify TLS" rule for Cluster Management edit rights) matches the address it
# dialled against the SAN and ignores the CN:
#   DNS:elasticpro.trial, DNS:<this host's name>, IP:<each non-loopback IPv4 of this host>, IP:127.0.0.1
#
# An end-entity certificate (CA:FALSE, serverAuth only), not a CA: a trial certificate that could
# sign others would be a CA anyone holding the key controls. A client that verifies can still
# trust this one file directly (curl --cacert, PHP's CURLOPT_CAINFO: a self-signed certificate
# given as the trust anchor verifies itself; see deploy/README.md).
#
# Valid for 365 days. Throwaway: not for a real deployment — put your own in DIR
# (deploy/PRODUCTION.md, "Certificates and keys").
#
# Private from the first byte: made under umask 077; then the key is 0440 and the certificate
# 0444 — owner and group may read, nobody may write. nginx runs as uid 101 with this install's
# group (ELASTICPRO_GID), so the group read is what lets it load the key; no one else can.
set -euo pipefail
umask 077

DIR=${1:-tls}
DAYS=365

host_ips() {
  if command -v ip >/dev/null 2>&1; then
    ip -4 -o addr show 2>/dev/null | awk '{sub(/\/.*/, "", $4); print $4}'
  elif command -v ifconfig >/dev/null 2>&1; then
    ifconfig 2>/dev/null | awk '$1 == "inet" {print $2}'
  fi
}

san="DNS:elasticpro.trial"
name=$(hostname -f 2>/dev/null || hostname 2>/dev/null || true)
case "$name" in ""|localhost|localhost.*|elasticpro.trial) ;; *) san="$san,DNS:$name" ;; esac
seen=" 127.0.0.1 "
for ip in $(host_ips); do
  [[ $ip =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]] || continue
  case "$seen" in *" $ip "*) continue ;; esac
  case "$ip" in 127.*|169.254.*|0.*) continue ;; esac
  seen="$seen$ip "; san="$san,IP:$ip"
done
san="$san,IP:127.0.0.1"

mkdir -p "$DIR"
chmod 0750 "$DIR"
openssl req -x509 -newkey rsa:2048 -nodes -days "$DAYS" \
  -keyout "$DIR/privkey.pem" -out "$DIR/fullchain.pem" -subj "/CN=elasticpro.trial" \
  -addext "subjectAltName=$san" -addext "basicConstraints=critical,CA:FALSE" \
  -addext "keyUsage=critical,digitalSignature,keyEncipherment" -addext "extendedKeyUsage=serverAuth" 2>/dev/null
chmod 0440 "$DIR/privkey.pem"
chmod 0444 "$DIR/fullchain.pem"
# The group nginx is given (docker-compose.yml: group_add ELASTICPRO_GID), when it is not this
# user's own: read from .env beside this script, as deploy.sh and install.sh write it.
gid=${ELASTICPRO_GID:-$( { sed -n 's/^ELASTICPRO_GID=//p' "$(dirname "$0")/.env" 2>/dev/null || true; } | tail -1)}
[ -z "$gid" ] || chgrp "$gid" "$DIR" "$DIR/privkey.pem" "$DIR/fullchain.pem" 2>/dev/null || true
echo "  certificate names: ${san//,/ } (valid $DAYS days)"
