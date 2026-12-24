<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Contributing

Thank you for helping. Bug reports, reports about drives and how they behave,
documentation and code are all welcome.
Please read [docs/CLEANROOM.md](docs/CLEANROOM.md) and
[docs/SAFETY.md](docs/SAFETY.md) first, and follow our
[Code of Conduct](CODE_OF_CONDUCT.md). Security problems go to
[SECURITY.md](SECURITY.md), not to a public issue.

## Building and testing

drivesalvage is a Rust workspace (current stable Rust; 1.93 or later, 1.96
for the desktop app `drivesalvage-gui`). The desktop app (Slint) needs the
fontconfig development files; on Debian or Ubuntu:

```sh
sudo apt install build-essential pkg-config libfontconfig-dev
cargo build --release        # drivesalvage, drivesalvage-gui, drivesalvage-helper
```

Before you send a change, run the same gate as CI:

```sh
scripts/check.sh   # fmt, clippy -D warnings, tests, blob guard, licences, REUSE
```

The licence and REUSE steps run when `cargo-deny`
(`cargo install --locked cargo-deny`) and `reuse` (`pipx install reuse`) are
installed. Some interoperability tests compare against other tools (xorriso,
GNU ddrescue, qemu-img, ffmpeg and others); they are skipped when the tool is
missing, and the gate ends its test step with a count of them. Which tests
need which tool or variable: [docs/TESTING.md](docs/TESTING.md).

Tests use generated data only. Never test against a real drive you care about:
the test suite and [docs/VTEST.md](docs/VTEST.md) use in-process and virtual
drives (vhba, scsi_debug).

## Releases

Releases are built by GitHub Actions
([.github/workflows/release.yml](.github/workflows/release.yml)), not on a
maintainer's machine. To cut one:

1. Set the version in `Cargo.toml` (`workspace.package.version`, e.g.
   `1.0.0-rc4`) and rename the CHANGELOG's `[Unreleased]` section to
   `## [1.0.0-rc4] - DATE` (a new empty `[Unreleased]` above it). Merge that
   to `main`. `scripts/release-notes.sh --tag v1.0.0-rc4 --check` checks both.
2. Optional dry run: in the repository's Actions tab, run **release** on
   `main` (*Run workflow*). It builds and tests everything below and leaves
   the package and `SHA256SUMS` as workflow artifacts; it makes no release
   (tick *attest* to try the attestation step too).
3. Tag the commit and push the tag: `git tag -s v1.0.0-rc4 && git push origin
   v1.0.0-rc4` (a plain `git tag` works too).
4. The workflow runs the CI gate (`ci.yml`: `scripts/check.sh` and the MSRV
   checks), checks that the tag is `v` plus the Cargo version and that the
   CHANGELOG has its section, builds the package with
   `scripts/release-in-container.sh` (below) in Docker, installs it in clean
   Debian 13 and Ubuntu 26.04 containers
   (`scripts/release-container-test.sh`), records a signed build provenance
   attestation for the `.deb` and `SHA256SUMS` (`actions/attest`, Sigstore),
   and creates a **draft** release (a pre-release when the version has a
   `-`, like `-rc4`) with both files and the CHANGELOG section plus the
   verification commands as notes.
5. Check the draft on the Releases page: download the `.deb`, run
   `sha256sum -c SHA256SUMS` and `gh attestation verify` (see the README,
   Installing), read the notes, then **Publish release**. Nothing is public
   before that.

A failed run publishes nothing: fix the cause on `main`, delete the tag
(`git push origin :refs/tags/v1.0.0-rc4`, `git tag -d v1.0.0-rc4`) and any
draft it made, and tag again. The release job's token can write releases
(`contents: write`); only the build job may sign attestations (`id-token`,
`attestations: write`); the CI gate only reads. Third-party actions are
pinned to full commit SHAs with their version in a comment: update them
deliberately.

### Building a release locally (fallback)

If GitHub Actions is unavailable, a maintainer can build the same package
locally; it then has no attestation, so say so in the release notes.
`scripts/release-in-container.sh` builds the release: it runs
`scripts/release.sh` (binaries, man pages, the .deb, its checks and
SHA256SUMS) inside a Debian 13 container with podman (or docker: `CONTAINER_ENGINE`;
the workflow uses docker), so the binaries link
only Debian 13's glibc (2.41) and the package installs on Debian 13 and on
Ubuntu 26.04. A build on a newer host links newer glibc symbol versions and
the package would need that glibc. The image
(`scripts/release-container/Containerfile`) pins the Debian base image by
digest and Rust, cargo-deb, cargo-deny and cargo-about by version; it is
built once and tagged with the Containerfile's hash. The source is mounted
read-only; the cargo registry and target dir are kept in `RELEASE_CACHE`
(default `~/.cache/drivesalvage-release`) and the package goes to
`DIST_DIR` (default `dist/`). Outside a git checkout set
`DRIVESALVAGE_GIT_COMMIT` and `SOURCE_DATE_EPOCH`. Then test the package on
both systems:

```sh
scripts/release-in-container.sh
scripts/release-container-test.sh dist/drivesalvage_*.deb docker.io/library/debian:trixie
scripts/release-container-test.sh dist/drivesalvage_*.deb docker.io/library/ubuntu:26.04
```

## Pull requests

- Keep one topic per pull request, with tests for new behaviour.
- New commands follow the existing conventions: human output and `--json`,
  progress for long operations, cancellation, no overwriting without `--force`,
  actionable error messages, and a library function the desktop app can call.
- Anything that changes what drivesalvage may send to a device needs a new
  allow-list entry with an effect and a citation, and a section in
  [docs/SAFETY.md](docs/SAFETY.md).
- New source files start with the same SPDX licence header as the existing
  ones (GPL-3.0-or-later) and a provenance note in the module documentation
  (see below and [docs/PROVENANCE.md](docs/PROVENANCE.md)).
- After a dependency change, run `scripts/third-party.sh` (needs
  `cargo install --locked cargo-about --features cli`) and commit the updated
  [THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md). New dependencies must use
  a licence listed in [deny.toml](deny.toml).

## Sign-off (DCO)

From the project's publication on, every contributed commit needs a
`Signed-off-by:` line (`git commit -s`), certifying the
[Developer Certificate of Origin](https://developercertificate.org/). Commits
made before publication, by the original authors, do not carry one.

## Clean-room declaration

By contributing code, you also confirm the following:
- You did not write it from vendor firmware, vendor tools, decompiled code, or
  projects without a licence.
- You wrote it from the sources allowed in CLEANROOM.md, and you cited specs and
  standards in the provenance header where one applies.
- You did not read the source code of tools you used as a reference for
  behaviour (for example cdrdao, libMirage or dvdisaster); such tools may be
  run as black boxes to compare results. [docs/PROVENANCE.md](docs/PROVENANCE.md)
  records where each part of the code comes from, including the few interface
  definitions taken from source text.

## Never commit

- Firmware, loaders, ROM or NAND dumps, disk images, or vendor tools, in whole or in
  part.
- Keys, or anything that defeats drive encryption or security.
- Personal data from recovered drives, including in test fixtures.

`scripts/check.sh` rejects common binary and firmware file types and large files.

## Reporting drive data

New drive, controller or failure-state entries for the database
([docs/DB.md](docs/DB.md)) are welcome. Please include identity strings and
public links, and firmware **hashes**, never firmware.
