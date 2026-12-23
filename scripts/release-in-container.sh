#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the release (scripts/release.sh) inside a Debian 13 container
# (podman), so the binaries need only Debian 13's glibc (2.41) and the .deb
# installs on Debian 13 and on newer Ubuntu releases. A build on a newer
# host links newer glibc symbol versions (for example the 2.43 acosf and
# atan2f the desktop app's renderer uses) and the package then needs that
# glibc.
#
# usage: scripts/release-in-container.sh [release.sh options, e.g. --no-checks]
#
# The image (scripts/release-container/Containerfile: base image pinned by
# digest, Rust and the release tools pinned by version) is built once and
# tagged by the Containerfile's hash. The source is mounted read-only and
# copied inside the container (without target/, dist/ and .git); the
# package and SHA256SUMS land in DIST_DIR.
#
# Environment:
#   DRIVESALVAGE_GIT_COMMIT  commit to embed (default: git rev-parse HEAD,
#                            "-dirty" for uncommitted changes); required
#                            outside a git checkout
#   SOURCE_DATE_EPOCH        date for the man pages (default: the commit's
#                            date in a git checkout); required outside one
#   DIST_DIR                 output folder on the host (default: dist/)
#   RELEASE_CACHE            host folder for the container's cargo registry
#                            and target dir (default:
#                            ~/.cache/drivesalvage-release)
#   RELEASE_JOBS             cargo build jobs (default: cargo's)
set -euo pipefail
cd "$(dirname "$0")/.."
repo=$(pwd)

if [[ ${1:-} == -h || ${1:-} == --help ]]; then
  sed -n '2,27p' "$0" | sed 's/^# \{0,1\}//'; exit 0
fi
command -v podman >/dev/null || { echo "release-in-container.sh: needs podman" >&2; exit 1; }

if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  if [[ -z ${DRIVESALVAGE_GIT_COMMIT:-} ]]; then
    DRIVESALVAGE_GIT_COMMIT=$(git rev-parse HEAD)
    git diff --quiet HEAD -- || DRIVESALVAGE_GIT_COMMIT="$DRIVESALVAGE_GIT_COMMIT-dirty"
  fi
  SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}
fi
: "${DRIVESALVAGE_GIT_COMMIT:?not a git checkout: set DRIVESALVAGE_GIT_COMMIT}"
: "${SOURCE_DATE_EPOCH:?not a git checkout: set SOURCE_DATE_EPOCH}"

dist=${DIST_DIR:-dist}
mkdir -p "$dist"
dist=$(cd "$dist" && pwd)
cache=${RELEASE_CACHE:-$HOME/.cache/drivesalvage-release}
mkdir -p "$cache/registry" "$cache/target"

ctx=scripts/release-container
tag=localhost/drivesalvage-release:$(sha256sum "$ctx/Containerfile" | cut -c1-16)
if ! podman image exists "$tag"; then
  echo "release-in-container.sh: building $tag"
  podman build -t "$tag" -f "$ctx/Containerfile" "$ctx"
fi

echo "release-in-container.sh: $tag, commit $DRIVESALVAGE_GIT_COMMIT"
podman run --rm -i \
  -v "$repo:/src:ro" \
  -v "$cache/registry:/usr/local/cargo/registry" \
  -v "$cache/target:/target" \
  -v "$dist:/dist" \
  -e DRIVESALVAGE_GIT_COMMIT -e SOURCE_DATE_EPOCH \
  -e CARGO_TARGET_DIR=/target -e DIST_DIR=/dist \
  ${RELEASE_JOBS:+-e CARGO_BUILD_JOBS="$RELEASE_JOBS"} \
  "$tag" bash -s -- "$@" <<'IN'
set -euo pipefail
mkdir -p /work/src
tar -C /src --exclude=./target --exclude=./dist --exclude=./.git -cf - . | tar -C /work/src -xf -
cd /work/src
ldd --version | head -1
scripts/release.sh "$@"
IN
echo "release-in-container.sh: done: $(ls "$dist"/drivesalvage_*.deb)"
