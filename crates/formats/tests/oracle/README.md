<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# CDEmu oracle harness

`cdemu-dump.sh` loads a disc image (.cue/.ccd/.mds/.nrg/.cdi/.toc/.iso; CDEmu 3.2.x has no CHD parser)
into a CDEmu virtual drive and dumps what the drive returns: raw TOC (`toc.hex`, format 2 MSF),
format-0 TOC (`toc-fmt0.hex`), READ CD 2352-byte sectors (`main.bin`), optional raw P-W
subchannel (`sub.bin`, `--sub`), unreadable LBAs (`errors.txt`, zero-filled) and `info.txt`.
CDEmu is a black-box oracle only: never read libMirage/CDEmu source.

Usage (on the test host): `cdemu-dump.sh [--sub] [--dvd] [--first-lba N] [--count N] [--chunk N] IMAGE... OUTDIR`

Safety: the daemon runs on a private D-Bus bus and is stopped on exit; runs are serialised with
`flock /tmp/ds-cdemu.lock`; the drive is accepted only if it is new, has sysfs vendor `CDEmu`
and matches `cdemu device-mapping`; no other SCSI device is opened. Requires
`/etc/udev/rules.d/99-drivesalvage-cdemu.rules` (UDISKS_AUTO=0/UDISKS_IGNORE=1 for CDEmu) and
user access to `/dev/vhba_ctl`. Tools: cdemu-daemon/cdemu-client, sg3-utils, dbus-daemon, python3.

# formats-a oracle (CHD, MDS, NRG, CDI)

`formats-a-oracle.sh DRIVESALVAGE_BINARY WORKDIR [CDI_FIXTURE_CMD]` builds a mixed-mode disc
(our `master` ISO 9660 track and two audio tracks), then checks in both directions with chdman
(`createcd`/`createdvd` read by us; our CHDs through `verify`, `extractcd`, `extractdvd`,
`extractraw`, `info` SHA-1s and CHT2 text) and loads our MDS, NRG and a CDI fixture into CDEmu
through `cdemu-dump.sh`, comparing the TOC and every READ CD sector (and subchannel) with ours.
The CDI fixture comes from the ignored test `cdi::tests::write_cdi_for_oracle`
(`DS_CDI_ORACLE=WORKDIR`). It prints PASS/FAIL lines and exits 1 on any failure.
