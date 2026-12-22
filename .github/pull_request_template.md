<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
## What and why

<!-- What does this change, and why? Link the issue if there is one. -->

## Checklist

- [ ] `scripts/check.sh` passes (fmt, clippy, tests, blob guard, licences, REUSE).
- [ ] Commits are signed off (`git commit -s`, [DCO](https://developercertificate.org/)).
- [ ] Clean room: written from public standards, documentation or my own
      observations; no vendor code, firmware, decompiled code or other
      projects' source (see docs/CLEANROOM.md); sources
      are cited in the module's provenance note.
- [ ] No disc or disk images, firmware, keys or personal data in the change
      or its test fixtures (tests use generated data).
- [ ] If this changes what may be sent to a device: allow-list entry with an
      effect and a citation, and docs/SAFETY.md updated.
- [ ] New dependencies have a licence listed in deny.toml, and
      THIRD-PARTY-LICENSES.md is regenerated (`scripts/third-party.sh`).
- [ ] User-facing changes are documented (docs/, CHANGELOG.md).
