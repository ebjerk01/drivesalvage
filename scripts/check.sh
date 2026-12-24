#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Local and CI gate: formatting, lints, tests, and a guard against committed blobs.
set -euo pipefail
cd "$(dirname "$0")/.."

# Blob guard: tracked files must not be firmware/images, Python byte code or
# larger than 512 KiB. Outside a git checkout (e.g. a synced copy on a build
# host) fall back to find, which skips the byte code Python leaves behind
# (git-ignored, so it is never committed).
list_files() {
  if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    git ls-files -z
  else
    find . \( -path ./target -o -path ./.git -o -name __pycache__ \) -prune -o -type f -printf '%P\0'
  fi
}
bad=0
while IFS= read -r -d '' f; do
  case "$f" in
    LICENSE) continue ;;
  esac
  if [[ "$f" =~ \.(bin|rom|img|iso|dd|e01|fw|hex|mapfile)$ ]]; then
    echo "blob guard: forbidden file type: $f"; bad=1
  fi
  if [[ "$f" =~ \.py[co]$ || "$f" =~ (^|/)__pycache__/ ]]; then
    echo "blob guard: Python byte code: $f"; bad=1
  fi
  size=$(wc -c <"$f")
  limit=524288
  # The generated licence list is plain text from scripts/third-party.sh and
  # grows with the dependency tree (the Slint app alone adds ~300 KiB).
  [[ "$f" == THIRD-PARTY-LICENSES.md ]] && limit=2097152
  if (( size > limit )); then
    echo "blob guard: file over $((limit / 1024)) KiB: $f ($size bytes)"; bad=1
  fi
done < <(list_files)
(( bad == 0 )) || exit 1

# Provenance guard: every non-test source file names what it was written from.
scripts/check-provenance.sh

# The Slint app's layout tests run with Inter and with the fallback fonts
# (crates/gui/tests/layout.rs); without Inter only the fallbacks run.
if command -v fc-list >/dev/null 2>&1 && ! fc-list : family | grep -qx 'Inter'; then
  echo "check.sh: font Inter not installed (apt install fonts-inter fonts-jetbrains-mono): the layout tests check the fallback fonts only"
fi

cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
# --show-output keeps each passing test's output in the log, so the tests that
# skipped some or all of their checks for want of a tool or fixture can be
# counted (scripts/test-skips.sh, docs/TESTING.md). The console shows the
# usual output without the passing tests' output sections.
test_log=$(mktemp)
trap 'rm -f "$test_log"' EXIT
cargo test --workspace -- --show-output 2>&1 | tee "$test_log" | awk '
  /^successes:$/ { hide = 1; next }
  /^failures:$/ || /^test result:/ { hide = 0 }
  !hide'
scripts/test-skips.sh "$test_log"

# The app core stays free of GUI toolkits (crates/appcore/README.md).
scripts/check-appcore.sh

# The Slint app renders headless with demo data (docs/GUI.md).
shots=$(mktemp -d)
cargo run -q -p drivesalvage-gui -- --screenshot "$shots" --only backup-idle >/dev/null
rm -rf "$shots"

# Licences of all dependencies (deny.toml; offline, well under a second) and
# REUSE compliance (REUSE.toml). Skipped with a note when the tool is missing;
# CI installs both.
if cargo deny --version >/dev/null 2>&1; then
  # cargo-deny reads the metadata of every platform's dependencies (also the
  # Windows-only ones a Linux build never downloads): fetch them first.
  cargo fetch --locked --quiet
  cargo deny --offline check licenses
else
  echo "check.sh: cargo-deny not installed (cargo install --locked cargo-deny); licence check skipped"
fi
if command -v reuse >/dev/null 2>&1; then
  reuse lint --quiet || { reuse lint | tail -30; exit 1; }
else
  echo "check.sh: reuse not installed (pipx install reuse); REUSE check skipped"
fi
# The GitHub workflows (ci.yml, release.yml), with shellcheck on their run
# steps when installed.
if command -v actionlint >/dev/null 2>&1; then
  actionlint .github/workflows/*.yml
else
  echo "check.sh: actionlint not installed (https://github.com/rhysd/actionlint); workflow lint skipped"
fi
echo "check.sh: all green"
