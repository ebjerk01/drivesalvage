#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Build a drivesalvage release: the CLI, the desktop app (drivesalvage-gui) and
# the drive-state helper with the git commit embedded, the man pages, the Debian package (cargo-deb), the package checks
# (lintian, desktop-file-validate, appstreamcli, udevadm verify, man) and
# SHA256SUMS.
#
# usage: scripts/release.sh [--no-checks]
#
# Environment:
#   DRIVESALVAGE_GIT_COMMIT  commit to embed (default: git rev-parse HEAD, plus
#                            "-dirty" for uncommitted changes). Required when
#                            the tree is not a git checkout (a synced copy on a
#                            build host): pass it from the checkout, e.g.
#                            ssh host "cd src && DRIVESALVAGE_GIT_COMMIT=$(git rev-parse HEAD) scripts/release.sh"
#   SOURCE_DATE_EPOCH        date for the man pages (default: the commit's date
#                            in a git checkout, else now).
#   DIST_DIR                 where the .deb and SHA256SUMS go (default: dist/).
#   CARGO_TARGET_DIR         honoured as usual.
#
# Needs: cargo (Rust 1.95 or later for the Slint app), cargo-deb (cargo install cargo-deb), cargo-deny and cargo-about
# (cargo install --locked cargo-deny; cargo install --locked cargo-about
# --features cli), python3, dpkg-dev; for the checks also lintian,
# desktop-file-utils, appstream, udev and man-db.
set -euo pipefail
cd "$(dirname "$0")/.."

checks=1
for a in "$@"; do
  case "$a" in
    --no-checks) checks=0 ;;
    -h|--help) sed -n '2,24p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "release.sh: unknown argument '$a'" >&2; exit 2 ;;
  esac
done

in_git=0
if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then in_git=1; fi

if [[ -z "${DRIVESALVAGE_GIT_COMMIT:-}" ]]; then
  if (( in_git )); then
    DRIVESALVAGE_GIT_COMMIT=$(git rev-parse HEAD)
    if ! git diff --quiet HEAD -- 2>/dev/null; then
      DRIVESALVAGE_GIT_COMMIT="$DRIVESALVAGE_GIT_COMMIT-dirty"
    fi
  else
    echo "release.sh: not a git checkout; set DRIVESALVAGE_GIT_COMMIT" >&2
    exit 1
  fi
fi
if [[ -z "${SOURCE_DATE_EPOCH:-}" ]]; then
  if (( in_git )); then
    SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
  else
    SOURCE_DATE_EPOCH=$(date +%s)
  fi
fi
export DRIVESALVAGE_GIT_COMMIT SOURCE_DATE_EPOCH

dist=${DIST_DIR:-dist}
# dist/gen holds generated package inputs (man pages, the upstream changelog).
mkdir -p "$dist" dist/gen
target=$(cargo metadata --format-version 1 --no-deps \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
version=$(cargo metadata --format-version 1 --no-deps \
  | python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"]=="drivesalvage"))')
echo "release.sh: drivesalvage $version, commit $DRIVESALVAGE_GIT_COMMIT"

# 0. Dependency licences, bans and sources (deny.toml), and the shipped
#    third-party licence file must match Cargo.lock.
cargo deny --locked check licenses bans sources
scripts/third-party.sh --check

# 1. Binaries. The commit is read at compile time (option_env!), and cargo
#    rebuilds when it changes.
cargo build --release --locked -p drivesalvage -p drivesalvage-gui -p drivesalvage-helper
"$target/release/drivesalvage" --version
"$target/release/drivesalvage-gui" --version
"$target/release/drivesalvage-helper" --version

# 2. Man pages from the binary's own help text; the upstream changelog under
#    the name Debian policy expects.
python3 packaging/man/gen-man.py "$target/release/drivesalvage" dist/gen
gzip -9nc CHANGELOG.md > dist/gen/changelog.gz
gzip -9nc THIRD-PARTY-LICENSES.md > dist/gen/THIRD-PARTY-LICENSES.md.gz

# 3. The package. cargo-deb maps 1.0.0-rc1 to the Debian version 1.0.0~rc1.
rm -f "$dist"/drivesalvage_*.deb
cargo deb -p drivesalvage --no-build --output "$dist"
deb=$(ls "$dist"/drivesalvage_*.deb)
echo "release.sh: built $deb"

# 4. Checks.
if (( checks )); then
  stage=$(mktemp -d)
  trap 'rm -rf "$stage"' EXIT
  dpkg-deb -x "$deb" "$stage"
  desktop-file-validate "$stage/usr/share/applications/org.drivesalvage.Backup.desktop"
  appstreamcli validate --no-net --explain \
    "$stage/usr/share/metainfo/org.drivesalvage.Backup.metainfo.xml"
  appstreamcli validate-tree --no-net "$stage"
  udevadm verify --resolve-names=never "$stage/usr/lib/udev/rules.d/70-drivesalvage.rules"
  # The polkit action: well-formed, and naming the installed helper.
  policy="$stage/usr/share/polkit-1/actions/org.drivesalvage.drive-state.policy"
  python3 -c 'import sys, xml.etree.ElementTree as E; E.parse(sys.argv[1])' "$policy"
  grep -q '>/usr/libexec/drivesalvage/drivesalvage-helper<' "$policy"
  test -x "$stage/usr/libexec/drivesalvage/drivesalvage-helper"
  for page in drivesalvage drivesalvage-gui; do
    warn=$(LC_ALL=C.UTF-8 MANROFFSEQ='' MANWIDTH=80 \
      man --warnings -E UTF-8 -l -Tutf8 -Z "$stage/usr/share/man/man1/$page.1.gz" 2>&1 >/dev/null || true)
    if [[ -n "$warn" ]]; then echo "man $page: $warn" >&2; exit 1; fi
  done
  # Errors fail the release; warnings are printed for review.
  lintian --fail-on error --display-level '>=warning' "$deb"
  echo "release.sh: checks passed"
fi

# 5. Checksums. GitHub turns the "~" of a release asset's name into ".", so
# the file gets that name here and SHA256SUMS lists the name people download:
# `sha256sum -c SHA256SUMS` then works on the downloaded files.
if [[ "$deb" == *"~"* ]]; then
  mv -- "$deb" "${deb//\~/.}"
  deb=${deb//\~/.}
fi
(cd "$dist" && sha256sum -- drivesalvage_*.deb > SHA256SUMS && cat SHA256SUMS)
echo "release.sh: done: $deb"
