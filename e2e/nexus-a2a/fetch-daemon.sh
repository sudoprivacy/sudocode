#!/usr/bin/env bash
# Fetch the `nexusd-cluster` binary this checkout is pinned against.
#
# The A2A harness needs a real daemon. Building one is a nexus-repo job and
# needs a GitHub token, which is why the Docker path here has always been a
# developer prereq rather than something CI could do. The release artifacts are
# public, so a binary is something CI can just download.
#
# ## The version comes from the pin, and only the pin
#
# `rust/Cargo.lock` already records the exact nexus-vfs rev the client library
# is built from, including the release tag. Read that tag directly; a legacy
# rev-only lock falls back to resolving its tag from the remote.
#
# That matters more than the convenience. A daemon at `latest` against a client
# pinned to some older rev tests a pairing nobody ships, and the failures land
# on whatever changed between them. This resolves the daemon that MATCHES.
#
# ## Usage
#
#   e2e/nexus-a2a/fetch-daemon.sh                 # prints the binary path
#   NEXUSD_BIN=$(e2e/nexus-a2a/fetch-daemon.sh)   # what run.sh does
#
# Re-running is cheap: an already-downloaded binary for the same tag is reused.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
LOCKFILE="$REPO_ROOT/rust/Cargo.lock"
NEXUS_REPO="${NEXUS_VFS_REPO:-https://github.com/nexi-lab/nexus-vfs}"
COS_BASE="${NEXUS_RELEASE_BASE:-https://sudowork-runtime-1309794936.cos.accelerate.myqcloud.com/nexus-vfs/release}"

log() { echo "[fetch-daemon] $*" >&2; }
die() { echo "[fetch-daemon] $*" >&2; exit 1; }

# ── 1. the pinned rev ────────────────────────────────────────────────────
# Read the COMMIT, not the pin's spelling. Cargo records a git source as
# `?<how>#<commit>` — `?rev=X#X`, `?tag=v0.7.14#X`, `?branch=b#X` — so the part
# after `#` is the resolved commit however the manifest asked for it. Matching
# `?rev=` alone made a manifest that pins by TAG look like a missing dependency.
#
# `|| true` so an empty match reaches the check below: a failing `grep` inside
# `$( )` under `set -e` kills the script where it stands, and the `die` written
# for exactly this case never printed — 0.7s, exit 1, not one line of output.
[ -f "$LOCKFILE" ] || die "no lockfile at $LOCKFILE"
REV="$(grep -oE 'nexus-vfs\?[^#"]*#[0-9a-f]{40}' "$LOCKFILE" | head -1 | sed 's/.*#//' || true)"
[ -n "$REV" ] || die "no nexus-vfs commit in $LOCKFILE — has the dependency moved?"

# ── 2. the tag that points at it ─────────────────────────────────────────
# `^{}` marks the commit an annotated tag dereferences to, which is the one the
# lockfile records. Matching the tag object itself would miss every annotated
# release.
TAG="$(sed -n 's/.*nexus-vfs?tag=\([^#"]*\)#[0-9a-f]*.*/\1/p' "$LOCKFILE" | sort -u)"
if [ -z "$TAG" ]; then
    # Consume ls-remote completely before selecting a match. An early awk exit
    # in the pipeline can SIGPIPE git under pipefail and abort without a log.
    refs="$(git ls-remote --tags "$NEXUS_REPO")" \
        || die "could not resolve the release tag for ${REV:0:9}"
    TAG="$(printf '%s\n' "$refs" | awk -v rev="$REV" \
        '$1 == rev && $2 ~ /\^\{\}$/ && !found { sub(/^refs\/tags\//, "", $2); sub(/\^\{\}$/, "", $2); print $2; found=1 }')"
fi
if [ -z "$TAG" ]; then
    die "rev ${REV:0:9} is not at any nexus-vfs tag.

A pin between releases has no published daemon to match it. Either bump the pin
to a tagged rev, or build the daemon from the nexus repo and point the harness
at it with NEXUS_DAEMON_IMAGE / NEXUSD_BIN."
fi
log "pinned rev ${REV:0:9} → $TAG"

# ── 3. the artifact for this platform ────────────────────────────────────
case "$(uname -s)" in
    Linux)   os=linux ;;
    Darwin)  os=macos ;;
    MINGW*|MSYS*|CYGWIN*) os=windows ;;
    *) die "unsupported platform $(uname -s)" ;;
esac
case "$(uname -m)" in
    x86_64|amd64) arch=x86_64 ;;
    arm64|aarch64) arch=aarch64 ;;
    *) die "unsupported architecture $(uname -m)" ;;
esac

if [ "$os" = windows ]; then
    archive="nexusd-cluster-${os}-${arch}.zip"
    binary="nexusd-cluster.exe"
else
    archive="nexusd-cluster-${os}-${arch}.tar.gz"
    binary="nexusd-cluster"
fi

DEST="${NEXUSD_CACHE:-$REPO_ROOT/rust/target/nexusd}/$TAG"
BIN="$DEST/$binary"
if [ -x "$BIN" ]; then
    log "cached $BIN"
    echo "$BIN"
    exit 0
fi

mkdir -p "$DEST"
URL="$COS_BASE/$TAG/$archive"
log "downloading $URL"
tmp="$DEST/.$archive.part"
curl -fsSL --retry 3 --retry-delay 2 --max-time 300 -o "$tmp" "$URL" \
    || die "download failed: $URL

The release publishes six targets; if this one is missing for $TAG the harness
can still run against a locally built daemon via NEXUS_DAEMON_IMAGE / NEXUSD_BIN."

# Only the Windows target is a zip. Windows ships bsdtar in its system folder,
# and bsdtar reads zip. `unzip` is an optional Git Bash tool that hosted runner
# images no longer carry, and the `tar` on Git Bash's PATH is GNU tar, which
# does not read zip.
case "$archive" in
    *.zip)    "$(cygpath -S)/tar.exe" -xf "$(cygpath -w "$tmp")" -C "$(cygpath -w "$DEST")" ;;
    *.tar.gz) tar -xzf "$tmp" -C "$DEST" ;;
esac
rm -f "$tmp"

# The archives carry a top-level directory; the binary may land a level down.
if [ ! -f "$BIN" ]; then
    found="$(find "$DEST" -name "$binary" -type f | head -1)"
    [ -n "$found" ] || die "no $binary inside $archive"
    mv "$found" "$BIN"
fi
chmod +x "$BIN"
log "ready $BIN"
echo "$BIN"
