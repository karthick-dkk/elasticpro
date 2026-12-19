#!/usr/bin/env bash
#
# ElasticPro installer.
#
# Recommended (0.3.113): download, verify, then run — nothing runs before it is checked.
#
#   V=0.3.113; U=https://github.com/karthick-dkk/elasticpro/releases/download/v$V
#   curl -fsSLO "$U/install.sh" && curl -fsSLO "$U/SHA256SUMS.txt" && curl -fsSLO "$U/SHA256SUMS.txt.bundle"
#   cosign verify-blob --bundle SHA256SUMS.txt.bundle \
#     --certificate-identity-regexp "^https://github\.com/karthick-dkk/elasticpro/\.github/workflows/build\.yml@refs/tags/v${V//./\\.}\$" \
#     --certificate-oidc-issuer https://token.actions.githubusercontent.com SHA256SUMS.txt
#   sha256sum -c --ignore-missing SHA256SUMS.txt          # install.sh: OK
#   bash install.sh --version v$V --domains elasticpro.example.com
#
# The same checks then apply to what this script installs, which is the release's deploy bundle
# (elasticpro-deploy-<version>.tar.gz) and nothing else: listed in SHA256SUMS.txt, that list
# signed by the release workflow for that very tag, all checked before anything is unpacked.
# From 0.3.113 on this needs cosign on the host. --allow-unverified installs the source archive
# without the check instead (a branch with --version main, an older release, no cosign).
#
# Quick, for a trial (the script itself is not verified this way):
#
#   curl -fsSL https://raw.githubusercontent.com/karthick-dkk/elasticpro/main/tools/install.sh | bash
#   curl -fsSL https://raw.githubusercontent.com/karthick-dkk/elasticpro/main/tools/install.sh | bash -s -- --listen 8443 --cache
#
# Note the `-s --` before the flags. `curl … | bash --cache` would pass the flag to
# bash, not to this script, and bash would reject it.
#
# This installs the hosted Docker stack (nginx + the core, served over HTTPS), which is
# the one maintained build of ElasticPro; --hosted is the default and is still accepted.
# The Zabbix modules have their own installer, zabbix-modules-install.sh.
#
# DEPRECATED: the desktop builds (Windows, macOS, Linux installers and the portable zip)
# ended with 0.3.51. --portable and the old desktop install path now print that and exit
# non-zero without changing anything. 0.3.51 stays on the releases page.
set -euo pipefail
# Nothing this script makes is readable by others (CIS: the install folder).
umask 027

REPO="karthick-dkk/elasticpro"
API="https://api.github.com/repos/${REPO}"

# Where a Linux install goes, one directory per version — /opt/elasticpro_0.1.0.
# Versioned rather than a single /opt/elasticpro so two can sit side by side and a
# rollback is a path change rather than a reinstall. --dir overrides it.
LINUX_BASE=/opt
linux_dir() { printf '%s/elasticpro_%s' "$LINUX_BASE" "$1"; }

MODE=hosted           # hosted (the only maintained mode); portable|install are deprecated
CACHE=0               # --cache: run Redis too (hosted)
LISTEN_PORT=""        # --listen: the host port nginx takes (hosted; default 443)
VERSION=""            # empty = the latest release
DEST=""
DRY=0
ASSUME_YES=0
DOMAINS=""            # --domains: ALLOWED_DOMAINS in a new config.txt (asked for on a terminal)
ALLOW_UNVERIFIED=0    # --allow-unverified: install files no SHA256SUMS.txt vouches for

# Everything goes to stderr. All of it is progress reporting rather than output anyone
# would pipe onward, and mixing the two streams inside `curl … | bash` reorders them —
# a warning surfacing three lines above its own explanation reads as a different bug.
say()  { printf '%s\n' "$*" >&2; }
info() { printf '  %s\n' "$*" >&2; }
warn() { printf '\033[33m!\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[31m✗\033[0m %s\n' "$*" >&2; exit 1; }
step() { printf '\033[36m→\033[0m %s\n' "$*" >&2; }
ok()   { printf '\033[32m✓\033[0m %s\n' "$*" >&2; }

usage() {
  cat <<'EOF'
ElasticPro installer

  (default)         The Docker stack: nginx + the core, served over HTTPS. Pulls the
                    published images; builds from source if none exist for this machine.
  --hosted          Same as the default, kept so existing commands still work.
  --portable        DEPRECATED — desktop builds ended with 0.3.51. Exits with an error.
  --listen PORT     Hosted: the port on this host (default 443). Use it when something
                    already has 443 — otherwise nginx cannot start and says the address
                    is already in use.
  --cache           Hosted: run Redis as well. The core keeps its fleet cache in memory
                    and on disk without it; Redis is worth adding from a few dozen
                    clusters, and is what a second core would share.
  --version vX.Y.Z  A specific release (default: the latest release; `main` for the branch).
  --dir PATH        Where the hosted checkout goes.
  --domains LIST    The names (and addresses) people open ElasticPro by, comma-separated:
                    ALLOWED_DOMAINS in a new config.txt. Asked for on a terminal; without
                    one, this host's name and routable addresses.
  --allow-unverified  Install the source archive when the release's signed deploy bundle
                    cannot be checked (needed for --version main, an older release, or a
                    host without cosign). Says so loudly.
  --dry-run         Say what would happen; change nothing.
  -y, --yes         Do not ask before using sudo.
  -h, --help        This.
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --portable) MODE=portable ;;
    --hosted)   MODE=hosted ;;
    --install)  MODE=install ;;
    --version)  VERSION="${2:-}"; shift ;;
    --version=*) VERSION="${1#*=}" ;;
    --dir)      DEST="${2:-}"; shift ;;
    --dir=*)    DEST="${1#*=}" ;;
    --cache)    CACHE=1 ;;
    --listen)   LISTEN_PORT="${2:-}"; shift ;;
    --listen=*) LISTEN_PORT="${1#*=}" ;;
    --domains)  DOMAINS="${2:-}"; shift ;;
    --domains=*) DOMAINS="${1#*=}" ;;
    --allow-unverified) ALLOW_UNVERIFIED=1 ;;
    --dry-run)  DRY=1 ;;
    -y|--yes)   ASSUME_YES=1 ;;
    -h|--help)  usage; exit 0 ;;
    *) die "unknown option: $1  (try --help)" ;;
  esac
  shift
done

# The desktop builds ended with 0.3.51. Stop before anything is fetched or changed.
if [ "$MODE" != hosted ]; then
  warn "Desktop builds ended with 0.3.51 and are deprecated."
  info "Use --hosted (the default: the Docker stack), or download 0.3.51 from the releases page:"
  info "  https://github.com/${REPO}/releases/tag/v0.3.51"
  die "nothing installed"
fi

# Checked here rather than where it is used: a dry run never reaches the hosted section,
# and a typo should stop before anything is fetched.
if [ -n "$LISTEN_PORT" ]; then
  case "$LISTEN_PORT" in
    ''|*[!0-9]*) die "--listen wants a port number, not \"$LISTEN_PORT\"" ;;
  esac
  [ "$LISTEN_PORT" -ge 1 ] && [ "$LISTEN_PORT" -le 65535 ] || die "--listen $LISTEN_PORT is not a port"
  [ "$MODE" = hosted ] || die "--listen is for --hosted"
fi

case "$DOMAINS" in *[!A-Za-z0-9.,:-]*) die "--domains wants names or addresses, comma-separated, not \"$DOMAINS\"" ;; esac

need() { command -v "$1" >/dev/null 2>&1 || die "this needs $1, which is not installed"; }
need curl

# sudo, but only when it is actually needed, and never silently.
as_root() {
  if [ "$(id -u)" = 0 ]; then "$@"; return; fi
  command -v sudo >/dev/null 2>&1 || die "this needs root and sudo is not installed"

  # `curl … | bash` can leave sudo with no terminal to prompt on, and it then fails with
  # "a terminal is required" — true, and useless.
  #
  # Whether it can prompt is asked, not predicted: `sudo -v` prompts if it has anywhere
  # to prompt and fails if it does not. The first version of this inspected /dev/tty
  # instead, decided a non-interactive ssh session could prompt, skipped the guard, and
  # let the raw sudo error through — which is the whole thing it exists to prevent.
  if ! sudo -n true 2>/dev/null && ! sudo -v 2>/dev/null; then
    say ""
    warn "sudo needs a password and there is no terminal to ask on."
    info "That is what piping a script into bash costs. Any one of these works:"
    info "  • create the directory first, owned by you, and run this again:"
    info "      sudo mkdir -p ${DEST:-/opt/elasticpro_<version>} && sudo chown \$USER: \$_"
    info "  • put it somewhere you can already write:  --dir ~/elasticpro"
    info "  • download and run it in two steps, so sudo has a terminal:"
    info "      curl -fsSL <url> -o install.sh && bash install.sh --hosted"
    say ""
    die "nothing installed"
  fi

  if [ "$ASSUME_YES" -eq 0 ] && [ -t 0 ]; then
    printf '  About to run: sudo %s\n  Continue? [Y/n] ' "$*"
    read -r reply </dev/tty || reply=y
    case "$reply" in n|N|no) die "stopped at your request" ;; esac
  fi
  sudo "$@"
}

# Root if it is available without a fuss, false if not. For steps that improve the
# result but must not decide whether the install happens.
try_root() {
  if [ "$(id -u)" = 0 ]; then "$@" 2>/dev/null; return; fi
  command -v sudo >/dev/null 2>&1 || return 1
  sudo -n "$@" 2>/dev/null
}

# ------------------------------------------------------------------ what am I on

case "$(uname -s)" in
  Linux)                     OS=linux ;;
  Darwin)                    OS=macos ;;
  MINGW*|MSYS*|CYGWIN*)      OS=windows ;;
  *) die "unsupported operating system: $(uname -s)" ;;
esac

case "$(uname -m)" in
  x86_64|amd64)              ARCH=x64 ;;
  aarch64|arm64)             ARCH=arm64 ;;
  *) die "unsupported architecture: $(uname -m)" ;;
esac

step "Detected ${OS}/${ARCH}"

# ------------------------------------------------------------------ which release

resolve_release() {
  if [ -n "$VERSION" ]; then
    echo "${API}/releases/tags/${VERSION}"
  else
    echo "${API}/releases/latest"
  fi
}

# The hosted stack takes the latest release, like everything else here. It used to follow
# the default branch, from a time when deploy/ postdated the last tag and "latest release"
# fetched a tree with no deploy/ in it; every release has carried deploy/ for a long time,
# and "whatever was pushed an hour ago" is the wrong default for something people run in
# production. `--version main` still asks for the branch.
if [ -z "$VERSION" ]; then
  REF=$(curl -fsSL "${API}/releases/latest" 2>/dev/null | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -1)
  if [ -n "$REF" ]; then
    info "latest release: ${REF}"
  else
    REF=$(curl -fsSL "$API" | sed -n 's/.*"default_branch": *"\([^"]*\)".*/\1/p' | head -1)
    REF=${REF:-main}
    warn "no release found — tracking the ${REF} branch instead"
  fi
else
  step "Asking GitHub for the release"
  REL_JSON=$(curl -fsSL "$(resolve_release)") \
    || die "could not read the release list. Is ${VERSION:-the latest release} published?"
  TAG=$(printf '%s' "$REL_JSON" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -1)
  [ -n "$TAG" ] || die "the release has no tag — the API response was not what was expected"
  info "release ${TAG}"
  REF="$TAG"
fi

# The asset whose name matches a pattern, as a download URL.
asset_url() {
  printf '%s' "$REL_JSON" \
    | tr ',' '\n' \
    | grep '"browser_download_url"' \
    | sed -n 's/.*"browser_download_url": *"\([^"]*\)".*/\1/p' \
    | grep -E "$1" \
    | head -1
}

# ------------------------------------------------------------------ hosted

if [ "$MODE" = hosted ]; then
  need docker
  docker compose version >/dev/null 2>&1 || die "this needs the docker compose plugin"
  if [ -z "$DEST" ]; then
    if [ "$OS" = linux ]; then DEST=$(linux_dir "${REF#v}"); else DEST=./elasticpro; fi
  fi
  step "Hosted stack into ${DEST}"
  # Created as root because /opt is, then handed to the invoking user: trial-setup.sh
  # writes credentials into it and docker compose reads them, and neither should need
  # sudo once the directory exists.
  if [ ! -d "$DEST" ]; then
    parent=$(dirname "$DEST")
    if [ ! -w "$parent" ]; then
      as_root mkdir -p "$DEST"
      as_root chown "$(id -u):$(id -g)" "$DEST"
    else
      mkdir -p "$DEST"
    fi
  fi
  if [ "$DRY" -eq 1 ]; then ok "dry run — would fetch ${REF} and run docker compose up"; exit 0; fi

  # What gets installed (0.3.113): the release's deploy bundle, elasticpro-deploy-<version>.tar.gz,
  # and nothing else from the network. It must be listed in the release's SHA256SUMS.txt and match
  # it, and that list must carry the release workflow's signature for THIS tag (cosign, keyless:
  # the certificate names .github/workflows/…@refs/tags/v<version>), so a list from another release
  # cannot be replayed. All of it is checked BEFORE anything is unpacked. From 0.3.113 on — and for
  # any release when cosign is installed — a missing or unfetchable signature stops the install;
  # so does a missing cosign. --allow-unverified takes the source archive instead (a branch with
  # --version main, an older release, a host without cosign), and says so.
  FIRST_SIGNED_VERSION=0.3.113
  BUNDLE="elasticpro-deploy-${REF#v}.tar.gz"
  FROM_BUNDLE=0
  shaof() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }
  # 0 when V is at or after the first signed release (a branch name is not a version: 1).
  signed_era() {
    case ${1#v} in [0-9]*.[0-9]*.[0-9]*) ;; *) return 1 ;; esac
    [ "$(printf '%s\n%s\n' "$FIRST_SIGNED_VERSION" "${1#v}" | sort -V | head -1)" = "$FIRST_SIGNED_VERSION" ]
  }
  # The release workflow's certificate for exactly this tag, nothing looser.
  # build.yml is the workflow that signs SHA256SUMS.txt, and only on a tag push of v<version>.
  cosign_identity() { printf '^https://github\\.com/%s/\\.github/workflows/build\\.yml@refs/tags/v%s$' "$(printf '%s' "$REPO" | sed 's/\./\\./g')" "$(printf '%s' "${1#v}" | sed 's/\./\\./g')"; }
  VERIFY_FAIL=""
  # Fetches and checks the bundle into $VDIR. 0 verified; 1 not verifiable (VERIFY_FAIL says why).
  # A bundle or a list that is THERE and does not verify stops the install outright.
  verify_bundle() {
    local assets="https://github.com/${REPO}/releases/download/${REF}" want must=0 e
    if command -v cosign >/dev/null 2>&1 || signed_era "$REF"; then must=1; fi
    curl -fsSL --max-time 60 "$assets/SHA256SUMS.txt" -o "$VDIR/SHA256SUMS.txt" 2>/dev/null && [ -s "$VDIR/SHA256SUMS.txt" ] \
      || { VERIFY_FAIL="${REF} publishes no SHA256SUMS.txt"; return 1; }
    if curl -fsSL --max-time 60 "$assets/SHA256SUMS.txt.bundle" -o "$VDIR/sums.bundle" 2>/dev/null && [ -s "$VDIR/sums.bundle" ]; then
      if command -v cosign >/dev/null 2>&1; then
        cosign verify-blob --bundle "$VDIR/sums.bundle" \
          --certificate-identity-regexp "$(cosign_identity "$REF")" \
          --certificate-oidc-issuer https://token.actions.githubusercontent.com "$VDIR/SHA256SUMS.txt" >/dev/null 2>&1 \
          || die "the ${REF} SHA256SUMS.txt does not verify against the release workflow's signature for ${REF} — nothing installed"
        ok "SHA256SUMS.txt: signed by the release workflow for ${REF} (cosign)"
      else
        VERIFY_FAIL="${REF} is signed, but cosign is not installed here to check it (https://docs.sigstore.dev/cosign/system_config/installation/)"; return 1
      fi
    elif [ "$must" = 1 ]; then
      VERIFY_FAIL="the ${REF} SHA256SUMS.txt.bundle (its signature) could not be fetched"; return 1
    else
      info "SHA256SUMS.txt: checksum only (${REF} predates signed releases)"
    fi
    want=$(awk -v n="$BUNDLE" '$2 == n || $2 == "*" n { print $1; exit }' "$VDIR/SHA256SUMS.txt")
    [ -n "$want" ] || { VERIFY_FAIL="the ${REF} SHA256SUMS.txt does not list $BUNDLE"; return 1; }
    curl -fsSL --max-time 300 "$assets/$BUNDLE" -o "$VDIR/$BUNDLE" 2>/dev/null && [ -s "$VDIR/$BUNDLE" ] \
      || { VERIFY_FAIL="$BUNDLE could not be fetched"; return 1; }
    [ "$(shaof "$VDIR/$BUNDLE")" = "$want" ] || die "$BUNDLE does not match the ${REF} SHA256SUMS.txt — nothing installed"
    # Only deploy/…, no absolute path, no .., no links: what is unpacked stays where it is put.
    # Listed into variables first: `… | grep -q` under pipefail is false when grep stops early.
    e=$(tar -tzf "$VDIR/$BUNDLE" 2>/dev/null) || die "$BUNDLE is not a readable archive — nothing installed"
    if grep -qvE '^deploy(/|$)' <<< "$e" || grep -qE '(^|/)\.\.(/|$)' <<< "$e"; then
      die "$BUNDLE holds paths outside deploy/ — nothing installed"
    fi
    e=$(tar -tvzf "$VDIR/$BUNDLE" 2>/dev/null) || die "$BUNDLE is not a readable archive — nothing installed"
    if grep -qE '^[lhbcp]' <<< "$e"; then
      die "$BUNDLE holds links or special files — nothing installed"
    fi
    ok "$BUNDLE matches the ${REF} SHA256SUMS.txt"
    return 0
  }
  unverified() {
    if [ "$ALLOW_UNVERIFIED" = 1 ]; then warn "NOT VERIFIED: $1 — installing the source archive instead (--allow-unverified)"; return 0; fi
    die "$1 — nothing installed. Use a signed release (--version vX.Y.Z) with cosign installed, or --allow-unverified"
  }

  if [ -f "$DEST/deploy/docker-compose.yml" ]; then
    # A checkout that was already here is the operator's, and is not checked.
    info "using the checkout already at ${DEST}"
  else
    mkdir -p "$DEST"
    VDIR=$(mktemp -d); trap 'rm -rf "$VDIR"' EXIT
    step "Downloading and verifying ${REF}"
    if verify_bundle; then
      tar -xzf "$VDIR/$BUNDLE" -C "$DEST" --no-same-owner || die "could not unpack $BUNDLE into $DEST"
      FROM_BUNDLE=1
    else
      unverified "$VERIFY_FAIL"
      # The source archive: a tag and a branch live at different paths, and only one of them exists.
      for kind in tags heads; do
        if curl -fsSL "https://github.com/${REPO}/archive/refs/${kind}/${REF}.tar.gz" \
             | tar -xz -C "$DEST" --strip-components=1 --no-same-owner 2>/dev/null; then
          GOT=1; break
        fi
      done
      [ "${GOT:-0}" = 1 ] || die "could not download ${REF} as either a tag or a branch"
    fi
  fi

  # Checked rather than assumed: deploy/ was added after the last stable tag, so an older
  # ref unpacks perfectly and simply has no stack in it. Without this the failure is a
  # bare "cd: no such file or directory" forty lines further down.
  [ -f "$DEST/deploy/docker-compose.yml" ] || die \
    "${REF} has no deploy/ directory — the hosted stack is newer than that ref. Try --version main."
  cd "$DEST/deploy"
  step "Generating a self-signed certificate and a starter config"
  # Remembered before trial-setup.sh makes it: an install that already has a config.txt
  # keeps every word of it, however it is run again.
  NEW_CONFIG=0; [ -e config.txt ] || NEW_CONFIG=1
  ./trial-setup.sh
  # trial-setup.sh makes config.txt too; this covers a checkout whose copy of it predates
  # that. It has to exist before `docker compose up`: the core mounts it, and Docker makes a
  # directory of a missing file.
  if [ -f config.txt.example ] && [ ! -f config.txt ]; then cp config.txt.example config.txt; fi

  # Who may open it, by name (0.3.113): ALLOWED_DOMAINS in a new config.txt. Empty, the sign-in
  # page answers under any name, and a TLS hello for any name gets the certificate. Asked for on
  # a terminal; otherwise this host's name and the addresses others can reach it by.
  ROUTABLE=$(hostname -I 2>/dev/null | tr ' ' '\n' | grep -E '^[0-9]+\.' \
    | grep -vE '^(127\.|169\.254\.|172\.1[6-9]\.|172\.2[0-9]\.|172\.3[01]\.)' | paste -sd, - || true)
  if [ "$NEW_CONFIG" = 1 ] && grep -q '^ALLOWED_DOMAINS=$' config.txt 2>/dev/null; then
    if [ -z "$DOMAINS" ]; then
      fqdn=$(hostname -f 2>/dev/null || hostname 2>/dev/null || true)
      case $fqdn in *.*) ;; *) fqdn= ;; esac
      DOMAINS=$(printf '%s,%s' "$fqdn" "$ROUTABLE" | sed -e 's/^,*//' -e 's/,*$//' -e 's/,,*/,/g')
      if [ "$ASSUME_YES" -eq 0 ] && { : > /dev/tty; } 2>/dev/null; then
        printf '  Names (and addresses) people will open ElasticPro by, comma-separated\n  [%s]: ' "${DOMAINS:-any}" > /dev/tty
        read -r reply < /dev/tty || reply=
        [ -z "$reply" ] || DOMAINS=$reply
        case "$DOMAINS" in *[!A-Za-z0-9.,:-]*) die "names or addresses, comma-separated, not \"$DOMAINS\"" ;; esac
      fi
    fi
    if [ -n "$DOMAINS" ]; then
      sed -i.bak "s|^ALLOWED_DOMAINS=.*|ALLOWED_DOMAINS=$DOMAINS|" config.txt && rm -f config.txt.bak
      ok "ALLOWED_DOMAINS=$DOMAINS (deploy/config.txt) — names only also refuses TLS for any other name"
    else
      warn "ALLOWED_DOMAINS is empty: ElasticPro answers under any name. Set it in deploy/config.txt."
    fi
  fi

  # The group every container is given (group_add: ELASTICPRO_GID), and so the group of every file
  # here they read. This user's own group; as root (whose group 0 must never be handed to the
  # containers) the folder's group, else a group id of this install's own, 4990 or the next free
  # one — the same rule as deploy.sh's install_gid, which reads what is written here.
  if [ "$(id -u)" = 0 ]; then
    IGID=$(stat -c %g . 2>/dev/null || stat -f %g . 2>/dev/null || echo 0)
    if [ "$IGID" = 0 ]; then
      IGID=4990
      if command -v getent >/dev/null 2>&1; then
        for c in 4990 4991 4992 4993 4994 4995 4996; do getent group "$c" >/dev/null 2>&1 || { IGID=$c; break; }; done
      fi
    fi
  else
    IGID=$(id -g)
  fi

  # The key that seals the cluster passwords Zabbix hands over, outside the data volume
  # (0.3.113): made here on a fresh install. The core reads it and rewrites it in place on a key
  # rotation: 0660 with this install's group, or as root 0640 owned by the core (uid 999) —
  # deploy.sh's key_perms rule, which every deploy applies again. The folder stays this user's
  # (root's, as root), 0750: the core can write the key and create nothing beside it. Made in a
  # folder of this run's own and renamed into place, never written through a name already there.
  # Only when the project is known and Docker says, without failing, that it has no data volume:
  # a new key beside a volume whose passwords were sealed with another would make them unreadable.
  CORE_PROJ=$(docker compose config 2>/dev/null | sed -n 's/^name: *//p' | head -1)
  if [ -d secrets ] || mkdir -p secrets; then chmod 0750 secrets tls 2>/dev/null || true; fi
  if [ ! -s secrets/cluster-secret/key ] && [ -n "$CORE_PROJ" ] \
     && CORE_VOLS=$(docker volume ls -q 2>/dev/null) && ! grep -qxF "${CORE_PROJ}_core-data" <<< "$CORE_VOLS"; then
    { [ ! -L secrets ] && [ ! -L secrets/cluster-secret ] && [ ! -L secrets/cluster-secret/key ] \
        && { [ ! -e secrets/cluster-secret/key ] || [ -f secrets/cluster-secret/key ]; }; } \
      || die "secrets/cluster-secret (or its key) is a link or not a plain file — look at it and remove it, then run this again"
    [ -d secrets/cluster-secret ] || mkdir -p secrets/cluster-secret
    [ "$(id -u)" != 0 ] || chown -h 0 secrets/cluster-secret
    chgrp -h "$IGID" secrets/cluster-secret 2>/dev/null || true
    chmod 0750 secrets/cluster-secret
    KTMP=$(mktemp -d secrets/.cluster-key.XXXXXX) || die "could not write in secrets/"
    chmod 0700 "$KTMP"
    (umask 077; openssl rand -hex 32 | tr -d '\n' > "$KTMP/key") && [ "$(wc -c < "$KTMP/key" | tr -d ' ')" = 64 ] \
      || { rm -rf "$KTMP"; die "could not make secrets/cluster-secret/key (openssl)"; }
    chgrp "$IGID" "$KTMP/key" 2>/dev/null || true
    if [ "$(id -u)" = 0 ]; then chown 999:"$IGID" "$KTMP/key" && chmod 0640 "$KTMP/key"
    else chmod 0660 "$KTMP/key"; fi
    mv -f "$KTMP/key" secrets/cluster-secret/key || { rm -rf "$KTMP"; die "could not put the key in secrets/cluster-secret/key"; }
    rm -rf "$KTMP"
    ok "Made the cluster-secrets key (deploy/secrets/cluster-secret/key) — back it up with deploy/secrets/"
  fi

  # Anything compose needs on a later `docker compose up` has to be in .env, not just
  # exported here — the installer's environment dies with the installer.
  env_set() {
    if grep -q "^$1=" .env 2>/dev/null; then
      sed -i.bak "s|^$1=.*|$1=$2|" .env && rm -f .env.bak
    else
      printf '%s=%s\n' "$1" "$2" >> .env
    fi
  }

  step "Letting the core write its own config"
  # The core runs as uid 999 and this directory belongs to whoever ran the installer, so
  # the first version of this chowned the directory to 999 — which needs root, and root
  # is what a piped install cannot ask for. On a host where sudo wants a password the
  # chown was skipped and "Add cluster" failed with a permission error on a deployment
  # that otherwise looked perfectly healthy.
  #
  # So nothing is chowned. The container is handed this user's group instead (group_add
  # in the compose file), and the directory is made setgid so that a file the core
  # replaces keeps that group rather than taking the writer's — which is what leaves it
  # readable and editable by a human after the app has saved over it. Both are things
  # the directory's own owner can do unaided.
  env_set ELASTICPRO_GID "$IGID"
  # As root the folder may still be root's group: give config/ the containers' group first.
  # -h, and -R's own no-follow: config/ is writable by the core, so a link put there is changed
  # itself, never what it points at.
  [ "$(id -u)" != 0 ] || chgrp -hR "$IGID" config 2>/dev/null || true
  if chmod g+rwxs config 2>/dev/null; then
    # chmod follows links: as root never by path inside a folder the core can write (it saves by
    # replacing a file, so its own files need nothing from here).
    [ "$(id -u)" = 0 ] || chmod g+rw config/* 2>/dev/null || true
    ok "config/ is writable by the app and by you"
  else
    warn "could not make config/ group-writable."
    info "The stack will run, but \"Add cluster\" in the UI will fail on a permission"
    info "error until you run:"
    info "  chmod g+rwxs $DEST/deploy/config && chmod g+rw \$_/*"
  fi

  # Pull if there is something to pull. Compiling the core takes about twenty minutes on
  # a small arm64 server, and the published image is the same build — so the only reason
  # to compile is that no image exists for this architecture, which is worth saying out
  # loud rather than silently spending the twenty minutes.
  PUBLISHED=${ELASTICPRO_IMAGE:-}
  if [ -z "$PUBLISHED" ]; then
    candidate="karthickdk02/elasticpro-core:${REF#v}"
    step "Looking for a published image (${candidate})"
    if docker manifest inspect "$candidate" >/dev/null 2>&1; then
      PUBLISHED="$candidate"
      ok "Found it — pulling instead of compiling"
    elif [ "$FROM_BUNDLE" = 1 ]; then
      # The verified bundle is the deploy folder, not the source: nothing to compile from.
      die "no published image ${candidate} for this machine, and the release bundle carries no source to build from. Nothing was started: build the image elsewhere and set ELASTICPRO_IMAGE in $DEST/deploy/.env, or install the source archive with --allow-unverified"
    else
      info "none published for ${REF#v} — building from source instead"
    fi
  fi

  if [ -n "$LISTEN_PORT" ]; then
    # In .env, where compose reads it: passing LISTEN= on one command works once, and the
    # next plain `docker compose up -d` goes back to 443 and fails to bind all over again.
    env_set LISTEN "$LISTEN_PORT"
    ok "nginx will take port $LISTEN_PORT on this host"
    # And in config.txt, which deploy.sh applies on every deploy: left at its 443 it would
    # move the port back. Only a config.txt made just now is written to.
    if [ -f config.txt ]; then
      if [ "$NEW_CONFIG" = 1 ]; then
        sed -i.bak "s|^LISTEN_PORT=.*|LISTEN_PORT=$LISTEN_PORT|" config.txt && rm -f config.txt.bak
      elif [ "$(sed -n 's/^LISTEN_PORT=//p' config.txt | tail -1)" != "$LISTEN_PORT" ]; then
        warn "deploy/config.txt already exists and was not changed; set LISTEN_PORT=$LISTEN_PORT in it,"
        info "or the next deploy.sh applies the port it says."
      fi
    fi
  fi

  if [ "$CACHE" = 1 ]; then
    # Redis refuses to start without this file, and compose would otherwise create
    # ./secrets/redis as root the moment it mounts it — leaving a directory this install
    # cannot write to and a Redis in a restart loop.
    mkdir -p secrets/redis
    if [ ! -s secrets/redis/redis_password ]; then
      # Hex, not base64: this goes into a redis:// URL and "/" would end the authority.
      (umask 027; openssl rand -hex 32 > secrets/redis/redis_password) \
        || die "could not write secrets/redis/redis_password"
      ok "Made secrets/redis/redis_password"
    else
      info "secrets/redis/redis_password is already there — keeping it"
    fi
    chmod 0640 secrets/redis/redis_password 2>/dev/null || true
    # In .env, not just on this command: a later `docker compose up -d` in this directory
    # would otherwise leave Redis behind and the core would fall back to memory and disk.
    env_set COMPOSE_PROFILES cache
    export COMPOSE_PROFILES=cache
    ok "Redis will run with the stack"
  fi

  # A fresh install gets a random password for the first account instead of the public
  # Admin/elastic (deploy/initial-admin.sh decides what "fresh" is, and never touches an install
  # that has run before). A release from before 0.3.82 has no such script: Admin/elastic, as then.
  ADMIN_MADE=0
  if [ -x initial-admin.sh ]; then
    out=$(./initial-admin.sh ensure) || die "could not make the first administrator's password"
    if [ "$out" = made ]; then ADMIN_MADE=1; ok "Made a random password for the first administrator"; fi
  fi

  if [ -n "$PUBLISHED" ]; then
    # .env as well as the environment: without this a later `docker compose up -d` on
    # this directory resolves the image to the default and spends twenty minutes
    # compiling a core that is already installed.
    export ELASTICPRO_IMAGE="$PUBLISHED"
    env_set ELASTICPRO_IMAGE "$PUBLISHED"
    step "Starting from ${PUBLISHED}"
    docker compose up -d --pull always
  else
    step "Building and starting — compiling the Rust core takes a while"
    docker compose up -d --build
  fi
  say ""
  ok "Hosted stack is up."
  # `hostname -I` lists every address the host has — on a machine running containers that
  # is a dozen docker bridges and link-local addresses, and the first one is as likely to
  # be 172.17.0.1 as the one anybody can reach. Show the routable ones and let the
  # operator pick, rather than confidently printing a URL that does not work.
  ADDRS=$(hostname -I 2>/dev/null | tr ' ' '\n' \
    | grep -E '^[0-9]+\.' \
    | grep -vE '^(127\.|169\.254\.|172\.1[6-9]\.|172\.2[0-9]\.|172\.3[01]\.)' \
    | tr '\n' ' ' || true)   # none routable (or no -I) is not a failure
  if [ -n "${ADDRS// /}" ]; then
    # The port belongs in the URL whenever it is not 443: an install on 8443 that prints
    # a bare https:// URL sends the operator to whatever else answers on 443.
    PORT=$(grep -E '^LISTEN=' .env 2>/dev/null | tail -1 | cut -d= -f2)
    PORT=${LISTEN:-${PORT:-443}}
    SUFFIX=""; [ "$PORT" = 443 ] || SUFFIX=":$PORT"
    for a in $ADDRS; do info "Open  https://${a}${SUFFIX}/"; done
  else
    info "Open  https://<this host>/"
  fi
  info "The certificate is self-signed and lasts 365 days, so your browser will warn once"
  info "and it will expire — replace deploy/tls/ before anyone relies on this."
  # The first account is made on first start rather than left for the first visitor to
  # name — whoever reached the page first would otherwise have become the administrator.
  if [ "$ADMIN_MADE" = 1 ]; then
    # Shown only once the core says it made the first account with it (deploy.sh's rule), and
    # then once, on the terminal only (initial-admin.sh): never into a captured log. The file
    # is not removed here when the core has not said so: it may simply not have started yet.
    used=0
    for _ in $(seq 1 45); do
      if docker compose logs core 2>/dev/null | grep -q 'created the first one, with the password from'; then used=1; break; fi
      sleep 2
    done
    if [ "$used" = 1 ]; then
      ./initial-admin.sh report >&2
    else
      warn "The core has not said yet that it made the first account from deploy/secrets/admin/initial_admin_password."
      info "If it does, sign in as  Admin  with the password in that file. If this install already"
      info "had accounts, the file is not used: sign in with those, and delete the file."
    fi
  elif [ -x initial-admin.sh ] && [ -s secrets/admin/initial_admin_password ]; then
    info "Sign in as  Admin  with the password in deploy/secrets/admin/initial_admin_password"
    info "(made by an earlier install, used only while there are no accounts), then delete it."
  elif [ -x initial-admin.sh ]; then
    info "No first-administrator password was made: this install has run before, so sign in with"
    info "the accounts it has. If it has none (Docker could not say whether it was fresh), the core"
    info "made  Admin / elastic : sign in with that and change it on the Accounts page at once."
  else
    info "Sign in as  Admin  with the password  elastic  and change it on the Accounts page:"
    info "until you do, anyone who reaches the sign-in page has the account."
  fi
  # The edge reads ALLOWED_DOMAINS from files deploy.sh renders from config.txt (and sets this
  # install's file modes): after the first-administrator report, whose wait reads the core's log.
  if [ -x deploy.sh ] && grep -q '^ALLOWED_DOMAINS=.' config.txt 2>/dev/null; then
    step "Putting config.txt in force (deploy.sh --apply-config)"
    ./deploy.sh --apply-config >&2 || warn "deploy.sh --apply-config failed — run it again: cd $DEST/deploy && ./deploy.sh --apply-config"
  fi
  say ""
  info "For production, see deploy/PRODUCTION.md (Host baseline) and run deploy/deploy.sh --preflight. In short:"
  info "  • a real certificate in deploy/tls/ (this one lasts 365 days)"
  if [ "$CACHE" = 1 ]; then
    info "  • Redis is running (COMPOSE_PROFILES=cache is in .env, so it stays)"
  else
    info "  • Redis, worth it from a few dozen clusters:  --cache, or"
    info "    docker compose --profile cache up -d  in the directory above"
  fi
  info "  • a second stack on this host needs its own COMPOSE_PROJECT_NAME, or compose"
  info "    adopts this one's containers"
  exit 0
fi
