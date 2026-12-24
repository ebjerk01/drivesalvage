#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Print the release notes for a version: its CHANGELOG.md section, then how
# to check the download (sha256sum and gh attestation verify). Used by the
# release workflow (.github/workflows/release.yml); works the same locally.
#
# usage: scripts/release-notes.sh [options]
#   --version V   the version (default: workspace.package.version in Cargo.toml)
#   --tag T       fail unless T is "v" followed by the version (a pushed tag)
#   --deb NAME    the package's file name as published, for the commands
#   --fallback-unreleased
#                 use the [Unreleased] section when the version has none
#                 (workflow dry runs); a warning goes to stderr
#   --check       only check (tag, section present and not empty), print nothing
#
# Exits 1 when the tag does not match, or the CHANGELOG has no section (or an
# empty one) for the version.
set -euo pipefail
cd "$(dirname "$0")/.."

repo=ebjerk01/drivesalvage
version='' tag='' deb='' fallback=0 check=0
while (( $# )); do
  case "$1" in
    --version) version=${2:?--version needs a value}; shift 2 ;;
    --tag) tag=${2:?--tag needs a value}; shift 2 ;;
    --deb) deb=${2:?--deb needs a value}; shift 2 ;;
    --fallback-unreleased) fallback=1; shift ;;
    --check) check=1; shift ;;
    -h|--help) sed -n '3,17p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "release-notes.sh: unknown argument '$1'" >&2; exit 2 ;;
  esac
done

if [[ -z $version ]]; then
  version=$(sed -n '/^\[workspace\.package\]/,/^\[/{s/^version = "\(.*\)"$/\1/p}' Cargo.toml)
  [[ -n $version ]] || { echo "release-notes.sh: no workspace.package.version in Cargo.toml" >&2; exit 1; }
fi
if [[ -n $tag && $tag != "v$version" ]]; then
  echo "release-notes.sh: tag '$tag' does not match the version in Cargo.toml ($version): expected 'v$version'" >&2
  exit 1
fi

# The lines after "## [NAME]" (with or without " - date") up to the next
# "## [" heading or link definitions at the end; surrounding blank lines
# trimmed.
section() {
  awk -v want="$1" '
    /^## \[/ {
      if (on) exit
      h = $0; sub(/^## \[/, "", h); sub(/\].*/, "", h)
      if (h == want) { on = 1; next }
    }
    on && /^\[[^]]+\]: / { exit }
    on { print }
  ' CHANGELOG.md | sed -e '/./,$!d' | sed -e ':a' -e '/^\n*$/{$d;N;ba' -e '}'
}

name=$version
body=$(section "$version")
if [[ -z ${body//[[:space:]]/} ]]; then
  if (( fallback )); then
    echo "release-notes.sh: warning: CHANGELOG.md has no section for $version; using [Unreleased]" >&2
    name=Unreleased
    body=$(section Unreleased)
  fi
  if [[ -z ${body//[[:space:]]/} ]]; then
    echo "release-notes.sh: CHANGELOG.md has no section '## [$name]' with content: add it before tagging v$version" >&2
    exit 1
  fi
fi
(( check )) && exit 0

# The published name: cargo-deb turns 1.0.0-rc4 into 1.0.0~rc4-1 and GitHub
# turns the "~" of an asset name into "." (scripts/release.sh names it so).
if [[ -z $deb ]]; then
  deb="drivesalvage_${version//-/.}-1_amd64.deb"
fi

printf '%s\n' "$body"
cat <<EOF

## Checking the download

This release was built by the GitHub Actions workflow
[release.yml](https://github.com/$repo/blob/v$version/.github/workflows/release.yml)
from the tag \`v$version\`, in the pinned Debian 13 image of
\`scripts/release-container/Containerfile\`. Put \`SHA256SUMS\` next to the
package, then:

\`\`\`sh
sha256sum -c SHA256SUMS
gh attestation verify $deb --repo $repo \\
  --signer-workflow $repo/.github/workflows/release.yml \\
  --source-ref refs/tags/v$version --deny-self-hosted-runners
\`\`\`

The second command (GitHub CLI) checks GitHub's signed build provenance:
that this exact file was built on a GitHub-hosted runner by this
repository's release workflow, from the tag \`v$version\`. A GitHub CLI too
old for a flag: leave that flag out (\`--repo\` alone still proves the file
was built by a workflow of this repository).
EOF
