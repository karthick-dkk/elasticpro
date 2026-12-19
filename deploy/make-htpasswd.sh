#!/usr/bin/env bash
# Add or update one user in the phase-1 auth gate. Prompts for the password.
#   ./make-htpasswd.sh alice
set -euo pipefail
umask 027    # 0.3.113: the hash file is not for others to read
cd "$(dirname "$0")"
[ $# -eq 1 ] || { echo "usage: $0 <username>"; exit 1; }
touch nginx/htpasswd
docker run --rm -i -v "$PWD/nginx:/w" httpd:2.4-alpine htpasswd -B /w/htpasswd "$1"
# nginx (uid 101) reads it through this install's group.
gid=$(sed -n 's/^ELASTICPRO_GID=//p' .env 2>/dev/null | tail -1 || true)
[ -z "$gid" ] || chgrp "$gid" nginx/htpasswd 2>/dev/null || true
chmod 0640 nginx/htpasswd 2>/dev/null || true
echo "users now in nginx/htpasswd:"; cut -d: -f1 nginx/htpasswd | sed 's/^/  /'
