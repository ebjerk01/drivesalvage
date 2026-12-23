<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Security policy

drivesalvage runs with access to disks and optical drives, often as root, and
parses untrusted data: damaged discs, disc images, filesystems and archives.
We treat bugs that could harm a user's data or system as security issues.

## Reporting a vulnerability

Please report security problems **privately**, not in a public issue:

- use GitHub's private vulnerability reporting: the repository's *Security*
  tab, *Report a vulnerability*; or
- if that is not available to you, open a public issue that says only that you
  have a security report and asks a maintainer to contact you. Do not include
  any details in it.

Please include the `drivesalvage --version` output, what you ran, what
happened and, if you can, a minimal way to reproduce it. If a disc image or
disk image is needed to reproduce the problem, make a small synthetic one; do
not send images that contain personal data.

We will acknowledge your report, keep you informed and credit you in the
release notes unless you prefer otherwise. Please give us a reasonable time to
release a fix before you disclose the problem.

## Supported versions

Security fixes go into the latest release. drivesalvage is at its third
release candidate (1.0.0-rc3); there are no older supported branches yet.

## What counts as a security issue

For example:

- any way to make drivesalvage send a command to a device that is not in its
  allow-list, or a write command under the default read-only policy;
- anything that writes to, blanks, formats or burns a device or medium without
  the explicit options and the confirmation described below;
- a disc, image, filesystem or archive that makes drivesalvage write outside
  the output folder the user chose, overwrite an existing file without
  `--force`, execute code, or exhaust memory or disk without bounds;
- the udev rules or the systemd unit granting access to more devices than
  documented (optical drives, FireWire AV/C units and `/dev/vhba_ctl` only).

A crash or hang on a hostile input is a bug we want to hear about too; report
it privately if you think it can be exploited, otherwise as a normal issue.

## The safety model in brief

The full policy is in [docs/SAFETY.md](docs/SAFETY.md). In short:

- **Read-only by default.** Every command drivesalvage can send to a device is
  in a compile-time allow-list, each entry with an *effect* (read, drive state,
  write medium, write device, ...) and a citation of the standard it comes
  from. The default `ReadOnly` policy refuses everything that is not a read,
  before any I/O. Unknown effects count as writes.
- **Writes are opt-in and confirmed.** Burning (`burn --write`) and writing an
  image to a USB stick (`write-image --write`) each need their own policy, an
  explicit option and a confirmation that names the target (its serial number
  or model and size). Volatile drive settings (read speed, retry count) need
  `--allow-drive-state`.
- **Sources are protected.** Disk rescue opens its source read-only, refuses a
  block-device source without `--allow-device-source`, and refuses to place
  outputs on the source disk.
- **No protection defeat.** drivesalvage contains no decryption of CSS, AACS,
  BD+ or CPRM, no keys, and no way around drive passwords or encryption.
- **Outputs are new files.** Commands create their outputs and do not
  overwrite existing files unless you pass `--force`.
