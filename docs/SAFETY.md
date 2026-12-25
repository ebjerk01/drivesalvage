<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Safety policy

The first rule of recovery: **do not make it worse.**

## Read-only by construction

Everything below holds unless the user chooses one of the two write
policies. Those are `Policy::WriteMedium` for burning, through `burn
--write`, and `Policy::WriteDevice` for `write-image --write`; see
[Burning](#burning-opt-in) and
[Device writing](#device-writing-write-image-opt-in). Each is off by default
and needs an explicit flag and a confirmation naming the target.

- Every command the tool can send is listed in a compile-time allow-list. Each entry
  has an `Effect` and cites the standard or spec it comes from.
- `drivesalvage-core::Policy::ReadOnly` is the default: transports refuse any
  command whose effect is not `Effect::Read`. `Effect::Unknown` is treated as a
  write under every policy, and no policy permits `Effect::Write`.
- One opt-in exception: `Effect::DriveState`, a
  volatile drive setting that is not on the medium and not kept across a power
  cycle (the read speed and the drive's Read Retry Count). Only
  `Policy::ReadOnlyWithDriveState` permits it, and the CLI uses that policy only
  with `--allow-drive-state`. See [Drive state](#drive-state-opt-in) below.
- A vendor command enters the allow-list only after it has been shown to be read-only
  on a sacrificial drive, and that validation is recorded in its spec.
- Commands that look like reads but can change drive state are classified as `Write`
  until proven otherwise. Examples are commands that trigger a background scan, a
  self-test or a firmware-slot activation.

## Working on a failing drive

- Image first, then work on the image or a copy of it.
- Images, mapfiles and case logs go on a different physical disk from the source.
- `image` opens its source read-only (`O_RDONLY`, optionally `O_DIRECT`) and only
  reads it. A block-device source is refused unless the operator passes
  `--allow-device-source`, and a source in an imported ZFS pool unless
  `--allow-zfs-member`. Both overrides are recorded in the case log.
- `optical` sends only the MMC commands in its own allow-list
  (`crates/transport/src/allow_mmc.rs`): reads, sense, inquiry, configuration, TOC,
  disc and track information, MODE SENSE of pages 01h/2Ah, and READ CD. Each entry
  is `Effect::Read` and cites MMC-6, except the three drive-state entries below.
  Eject, medium lock, MODE SELECT (6), write, blank, format and vendor commands
  are refused before any I/O; without `--allow-drive-state` so are speed and
  MODE SELECT (10). READ (10/12) are
  sent with FUA=0 (MMC-6 6.14.2.3). There is no decryption of any kind; protection
  features are only reported.
- Powering the drive on and off costs it life. `diagnose` and `identify` keep the
  number of commands small.
- `image --wait-reconnect` and `image --read-timeout` are opt-in; see
  [Lost sources and read timeouts](#lost-sources-and-read-timeouts-opt-in).
- SSDs that support TRIM may lose data on every power-up of the host OS (auto-mount,
  fstrim timers). The docs will cover blocking those.

## Lost sources and read timeouts (opt-in)

Why: on 2026-12-19 a failing SATA SSD behind a USB 2.0 bridge (usb-storage) hung
on one read; after Linux's 30 s SCSI command timeout the kernel reset the bridge,
the disk dropped off the bus and the run stopped (mapfile saved). Plugged in again,
it came back under another node name. Both options are off by default, native
engine only, and for block-device sources only (an image file is refused).

`--wait-reconnect[=S]` (default 600 s per disappearance), `--max-reconnects N`
(default 20), `--reconnect-by-link`:

- When the source goes away (ENODEV/ENXIO, an EIO after which the node or its
  sysfs entry is gone, or a read that ends before the device's size), the read
  that was under way is marked non-trimmed, the mapfile is saved, and the run
  waits. Without the option the run stops exactly as before.
- **Identity rule.** At the start the source's identity is read with the
  allow-listed, read-only identify commands (ATA IDENTIFY DEVICE through SAT:
  model, serial, reported capacity; NVMe Identify Controller and Namespace:
  model, serial, namespace ID and size); no new command was added. A block device
  is taken back only when its size equals the source's (checked first, so no
  command goes to a disk of another size) **and** its identity is exactly the
  same, with a non-empty serial. Node names play no part. Anything else is ignored
  and logged once per disappearance. If the identity cannot be read at the start
  (no SAT, not root), the run is refused unless `--reconnect-by-link`, which
  matches the `/dev/disk/by-id` link names and size instead (weaker: some USB
  bridges put their own serial number there); the override is in the case log.
  Partitions are refused (only whole disks can come back).
- While waiting, same-size disks on the source's transport are sent IDENTIFY
  (once each while the list of disks does not change). A disk on the other
  transport is ignored by its kernel name without any command: an NVMe
  namespace when the source was a SATA, SCSI or USB disk (`sdX`), and the
  reverse. (Common capacities repeat: a 256 GB NVMe system disk has exactly
  the size of a 256 GB USB SSD; on real hardware it was sent the ATA
  identify ioctl, which the NVMe driver refused.) Nothing else is sent to
  any disk.
- Every pre-flight check runs again with the new node as the source (not mounted,
  not in a ZFS pool unless allowed, outputs not on it, mapfile matches). A
  refusal stops the run, as at the start. A desktop automounter that mounts the
  reappeared disk therefore stops the run: disable automounting first.
- The node is reopened `O_RDONLY` and refused unless it has the same size.
- Bounds: S seconds per disappearance, N reconnects per run (the next
  disappearance stops the run at once), Ctrl-C while waiting stops cleanly with
  the mapfile saved.
- Wear: after a reconnect the read that was under way counts as failed, so pass 1
  skips ahead by the current skip size instead of going straight back to the
  sector that hung; that area is read again only in the trimming, sweeping or
  scraping phase.
- The case log gets the captured identity (`source-identity`) and every step
  (`reconnect`: lost at byte X, waiting, ignored disks, reappeared as /dev/sdX
  with the identity matched, checks passed, resumed).

`--read-timeout S` (1-3600 s):

- Writes the source disk's `/sys/block/DISK/device/timeout` (the kernel's SCSI
  command timeout, default 30 s) for the run. It is a **host setting**: nothing is
  sent to the drive. Needs root and an sd disk (SATA, USB, UAS); NVMe has no
  per-disk timeout and is refused.
- **It does not prevent resets.** When a command times out the kernel still runs
  its error handling (abort, then resets; on usb-storage that is a bridge reset),
  and so would an SG_IO read with a short timeout. What it changes is how long a
  hang lasts, so the engine learns of it sooner, skips past it and spends less
  of the drive's time stuck. Pair it with `--wait-reconnect`.
- A read that times out (ETIMEDOUT, or a failure that took at least S) is a
  *timeout*: counted, logged (`read-timeout`), and treated like a failed read in
  ddrescue's mapfile terms: non-trimmed while copying (pass 1 skips ahead),
  non-scraped while trimming (so scraping tries it once more), bad while
  scraping (retry passes read it again).
- Restore guarantees: the old value is read first; it is written back after the
  run on every path (finished, failed, interrupted by the first Ctrl-C, an early
  error, a panic). After a reconnect the setting is applied to the new node and
  that node is restored; a node that went away took its setting with it, which
  is logged as such. Each change is a `host-setting` case-log entry. A failed
  restore is a WARNING with the command to fix it by hand, and exit status 1.
  Not covered: a second Ctrl-C, `kill -9`, power loss; the value then stays until
  the disk is re-plugged or the host reboots.

## Drive state (opt-in)

`optical read --allow-drive-state` with `--read-speed`, `--retry-speed` and/or
`--drive-retries` changes two volatile drive settings for the run. Implemented
and tested against the virtual drive (`crates/vdrive`) only; **not yet run on a
real drive** (checklist below).

The allow-list (`crates/transport/src/allow_mmc.rs`) permits, under
`Policy::ReadOnlyWithDriveState` only, with the CDB control byte zero:

- **SET CD SPEED** (BBh, MMC-6 6.39): any Drive Read Speed; Drive Write Speed
  must be FFFFh (no write setting); Rotational Control 00b; reserved bytes zero;
  no data.
- **SET STREAMING** (B6h, MMC-6 6.41): Type 0 only, Parameter List Length exactly
  28 and equal to the data (one Performance Descriptor, Table 625). Either RDD = 1
  (back to the drive's defaults) with every other byte zero, or RDD = 0 with HIE,
  WRC, Exact, MRW and reserved bits zero, Start LBA <= End LBA, nonzero Read Size
  and Read Time, and Write Size / Write Time equal to them.
- **MODE SELECT (10)** (55h, MMC-6 6.11): PF = 1, SP = 0 (never saved), reserved
  bytes zero, Parameter List Length equal to the data. The list is an all-zero
  8-byte header (no block descriptor) and page 01h with PS = 0, byte-identical
  to the drive's current page 01h except byte 3, the Read Retry Count, whose
  change must lie within the drive's changeable mask. The transport reads the
  reference itself (MODE SENSE (10) current and changeable values) in the same
  call; a caller cannot supply a page.
- Read-back uses read-only entries: MODE SENSE (10) pages 01h/2Ah and GET
  PERFORMANCE (ACh, MMC-6 6.7) Type 00h nominal read performance only.

Restore guarantees (`crates/cli/src/optical/drivestate.rs`):

- The originals are read before any change: the nominal read speed (GET
  PERFORMANCE) and the whole page 01h.
- After every change the value is read back and reported (drives round
  speeds); the report and a `.dsr` project's pass settings record requested and
  accepted values.
- At the end the speed goes back to the drive's default (SET CD SPEED FFFFh, or
  SET STREAMING with RDD = 1: MMC cannot read back a speed another program
  selected earlier) and the Read Retry Count to its original byte, after which
  the whole page 01h must equal the original.
- The restore runs on every path: a finished read, a read error, Ctrl-C (the
  stop flag), an early return (e.g. a bad store) and a panic. After the read, a
  UNIT ATTENTION is retried once; with no medium the speed restore is moot (the
  drive drops the speed with the medium). During the read a unit attention is
  never retried by this code, so a medium change still stops the reader.
- A failed restore prints a WARNING and makes the exit status non-zero.
- A drive that stopped answering ([STALLS.md](STALLS.md)): the read stops
  waiting on Ctrl-C while the command is still held by the kernel, and the
  restore is then refused without I/O (nothing is queued behind the stuck
  command); the report says RESTORE FAILED and the exit status is 3. The
  commands sent are unchanged: the watchdog only moves them to an I/O thread,
  after the same allow-list and policy check on the calling thread.
- A second Ctrl-C quits without a restore. Both settings are volatile: the drive
  returns to its defaults at power-off, the speed also when the disc is removed.
- On Linux the kernel's SG_IO filter refuses these commands on the read-only
  descriptor for a user without CAP_SYS_RAWIO (EPERM; observed on Linux 7.0
  with a vhba drive's sg node by a user with read-write access to it). The
  device is never reopened for writing. Without the capability the commands go
  through `drivesalvage-helper` (next section); as root they are sent
  directly, as before.

### Real-drive checklist (not yet run)

On a drive whose loss is acceptable first, with a good, undamaged pressed CD,
then a DVD; root (or CAP_SYS_RAWIO):

1. `drivesalvage optical identify /dev/srN --json`: note page 01h (Read Retry
   Count, its changeable mask), page 2Ah, the Real Time Streaming feature
   (SET CD SPEED bit).
2. As a normal user (cdrom group), `optical read ... --allow-drive-state
   --drive-retries 5`: expect a clear refusal naming root/CAP_SYS_RAWIO, exit
   non-zero, nothing changed (re-run identify).
3. As root, `--read-speed 4x --range 0..2000`: the report shows requested and
   accepted speeds and the speed before (GET PERFORMANCE; a note if the drive
   did not answer); the read is audibly slower; the restore line says restored;
   identify afterwards shows the same page 01h and the default speed.
4. `--drive-retries 0` then `--drive-retries 255` on a short range: accepted
   value read back; page 01h after the run identical to before (identify
   `--json` diff).
5. `--read-speed max --retry-speed min` on the damaged photo CDs (or the JLR
   disc range LBA 337652-337673): pass reports show the forward speed on pass 1
   and the retry speed on later passes only.
6. Ctrl-C once during pass 1: "interrupted", restore reported; identify shows
   the defaults. Ctrl-C twice: no restore (documented); power-cycle the drive
   and check identify shows the defaults again.
7. Remove the disc during a retry pass (if the tray is not locked): the run
   stops; the speed note says the drive dropped it with the medium; page 01h
   restored.
8. On a DVD: `--read-speed 2x`: SET STREAMING used, accepted speed reported,
   restored with RDD.
9. Keep the JSON reports and the identify diffs in the case log; record the
   drive model and firmware in the hardware notes.

## Privileged helper (`drivesalvage-helper`)

drivesalvage never runs as root for drive settings. Without CAP_SYS_RAWIO,
`optical read --allow-drive-state` and the app start `drivesalvage-helper`
through polkit (`pkexec`, action `org.drivesalvage.drive-state`:
`auth_admin_keep` for the active local session, `no` for inactive and remote
sessions). The helper is the only code of drivesalvage that runs with
privilege. User documentation: [HELPER.md](HELPER.md).

Design choice: **pkexec**, not a D-Bus-activated system service. The helper
lives exactly as long as one client session, its channel is the stdin/stdout
pair pkexec passes through (pkexec closes every other descriptor), the
client's death closes that channel and so triggers the restore, and there is
no system bus name, bus policy or resident daemon to attack. The polkit
dialog shows `$(command_line)`, which names the drive.

What the helper does (`crates/helper`, `#![forbid(unsafe_code)]`):

- **Binds drives at start**, from its command line only: a path that is
  lexically inside `/dev/` (absolute, no `.` or `..`), whose symlinks are
  followed one name at a time, only while each target stays inside `/dev`
  and only through directories owned by root and writable by no one else
  (so `/dev/cdrom` works, `/dev/shm` and `/dev/mqueue` are never entered,
  and nobody but root can swap a link while the helper, still root at this
  point, follows it; it never looks outside `/dev`, and every failure gives
  the same message, so it reveals nothing about other files); it must end at
  `/dev/srN` or `/dev/sgN` (an `srN` is mapped to its `sgN` through sysfs),
  opened read-only and non-blocking; a character device of the SCSI generic major
  (21); SCSI peripheral type 04h or 05h in sysfs **and** in INQUIRY; INQUIRY
  vendor and product equal to the `--model` the client gave. Block disks
  (`sd*`, `nvme*` and other disk names, or type 00h/07h/0Eh), tape drives
  (type 01h, not yet) and everything else are refused before any command;
  the type is checked from stat and sysfs before the open and again from the
  opened descriptor. One drive is bound once: a second `--device` with the
  same sg node, sysfs device or vendor, product and serial number (an `srN`
  and its `sgN`, say) is refused, so there is never more than one record of
  what to restore. The identity kept: sg node, sysfs device path, type,
  vendor, product and unit serial number (VPD 80h).
- **Accepts four requests** (framed, strictly decoded, at most 128 bytes):
  Hello (protocol version), SET CD SPEED / SET STREAMING (a CDB and at most
  64 bytes of data), a Read Retry Count, Restore. A malformed frame ends the
  session (after the restore).
- **Checks each request itself**, in this order, before any I/O: Hello came
  first; the device number is bound and not disabled; the session's policy
  (from the command line) **and** the request's policy are drive-state; the
  opcode is SET CD SPEED or SET STREAMING and the allow-list validates the
  whole CDB and parameter list under that policy
  (`drivesalvage_transport::helper::validate_drive_state`, the validator the
  client's transport uses); for a Read Retry Count, the MODE SELECT policy
  check. Then the identity is observed again (fstat of the open descriptor,
  `/sys/dev/char/21:N`, INQUIRY, VPD 80h); any difference disables the drive
  for the rest of the session. Only then the command goes through the sealed
  `Transport`, which checks the allow-list again.
- **Never forwards MODE SELECT.** For a Read Retry Count the transport in the
  helper reads page 01h and its changeable mask itself and builds the only
  MODE SELECT the allow-list permits (the current page with byte 3 changed,
  SP = 0).
- **Restores** what it changed: it keeps page 01h from before its first
  change and notes a non-default speed; when the channel closes (client
  finished, crashed or was killed), on SIGTERM, on a protocol violation, or
  when asked, it returns the speed to the drive's default and the Read Retry
  Count to the original, verifies page 01h (the primitives of `optical
  read`'s restore, `crates/transport/src/drivestate.rs`), but only after the
  identity check passes: a swapped drive gets nothing. With nothing changed it
  exits after an idle timeout (default 5 minutes). A panic while serving is
  caught and the restore still runs (exit status 1).
- **Cannot be starved** by its client: stdin and stdout must be two pipes
  or sockets; at most two requests are read ahead (the reader, and so the
  client, waits when the queue is full); SIGTERM is a flag checked before
  every request; stdout is non-blocking and a reply the client has not
  taken within 15 seconds counts as the client being gone, and the session
  ends with the restore. The log sockets are non-blocking too (an entry a
  flooded journal cannot take goes to stderr). The helper is built with
  unwinding (a `panic = "abort"` build does not compile), and a panic while
  restoring one drive does not skip the others.
- **Logs** every command sent (name, CDB and data bytes, result), every
  refusal and every restore to the journal, syslog identifier
  `drivesalvage-helper`, facility authpriv, with the polkit subject's uid
  (`PKEXEC_UID`, for the log only). An entry equal to the one before is
  counted instead of repeated, and routine entries (commands, refusals,
  restores the client asked for that worked) are limited to 60 per 30
  seconds with the number held back logged, so a flood cannot trip
  journald's rate limit; failed restores, the end-of-session restores and
  the session's last entry are always written.
- **Hardening**, applied after the drives are opened and before the first
  request is read: the environment cleared and PATH fixed (it never executes
  anything); umask 077; a new session with the terminal signals blocked (a
  Ctrl-C in the client's terminal cannot kill it before the restore; only
  SIGTERM ends it, after the restore); every capability dropped except
  CAP_SYS_RAWIO (bounding, permitted, effective, inheritable, ambient);
  no_new_privs; Landlock (only `/sys` may be read; no writes, no other
  reads, no execution, no TCP); a seccomp filter (an allow-list of system
  calls: `open`/`openat` only read-only and without O_CREAT, O_TRUNC,
  O_APPEND or O_TMPFILE, `sendto` only without an address, which leaves only
  the log socket connected at start, `tgkill` only within the helper,
  `ioctl` only with SG_IO; no `socket`, `connect`, `sendmsg`, `execve` or
  `kill`; everything else EPERM rather than a kill, so a missed system call
  cannot prevent the restore). The two layers overlap: seccomp alone already
  rules out writes, new connections and execution; Landlock limits what a
  read-only open can reach. The helper refuses to start when the kernel
  does not enforce Landlock at all (not built in, or missing from `lsm=`);
  drive settings then need drivesalvage to run as root, as before the
  helper. On kernels older than 6.10 Landlock enforces the file rules but
  not every right of its ABI v5 ruleset: truncate (before 6.2), TCP bind
  and connect (before 6.7) and device ioctls (before 6.10) are then left to
  seccomp, which does not permit `truncate`, `socket` or any ioctl but
  SG_IO. The helper verifies the result in `/proc/self/status` (opened
  before Landlock) and refuses to serve unless CapEff = CapPrm = CapBnd =
  CAP_SYS_RAWIO, NoNewPrivs = 1 and Seccomp = 2. It stays uid 0 rather than
  switching to the user's uid: as the user's uid the user could ptrace it
  or SIGKILL it before a restore. drivesalvage starts it as
  `/usr/bin/pkexec` by absolute path; the `DRIVESALVAGE_HELPER` launcher
  override exists in debug builds only.

### Threat model

A malicious **unprivileged client** (any program running as the user, in the
active local session, within the polkit `auth_admin_keep` window or after the
administrator authenticated) **can**:

- start the helper for any optical drive it names correctly, and change that
  drive's read speed (any value SET CD SPEED / SET STREAMING can express,
  write speed fields excluded) and its Read Retry Count (within the bits the
  drive reports as changeable) until the session ends;
- keep those settings in place while it lives, or kill the helper's client
  side at any time (which restores them);
- make the helper send allow-listed reads to the bound drive (INQUIRY, VPD
  80h, MODE SENSE page 01h, as part of its checks).

It **cannot**, through the helper:

- send any other command, any CDB field outside the allow-list, a MODE SELECT
  of its own (any other page, SP = 1, other bytes of page 01h), or any write,
  format, blank, eject, firmware or vendor command;
- reach a block disk, a tape drive, a USB stick or any non-optical device, or
  a drive other than the ones bound at start; a drive swapped under the same
  node is refused and not restored;
- make the helper open, read or write a file, execute a program, open a
  network connection, or gain a capability other than CAP_SYS_RAWIO (and that
  only inside the helper, behind the request checks); or learn through the
  helper whether a file outside `/dev` exists;
- bind one drive twice, so that two restores undo each other;
- keep the helper from restoring by flooding it with requests, by not
  reading its replies, or by making it panic;
- show a lookalike authorization prompt through PATH or the environment
  (pkexec is run by absolute path; release builds ignore
  `DRIVESALVAGE_HELPER`);
- change anything persistent: SP = 0 always; both settings are volatile and
  the drive drops them at power-off (the speed also when the medium is
  removed).

Residual risks: a drive firmware bug triggered by a valid SET STREAMING /
SET CD SPEED / MODE SELECT page 01h value (the same exposure as root running
`optical read --allow-drive-state`); polkit's `auth_admin_keep` lets any
process of the same session start the helper without a new prompt for a few
minutes (polkit's design); a root process can still SIGKILL the helper, in
which case the drive keeps the settings until power-off or medium removal.
The protocol parsers are covered by round-trip, malformed-input and
deterministic fuzz tests (`crates/transport/src/helper/tests.rs`).

## Audio ripping (`audio`)

`drivesalvage audio info|rip` adds one MMC command to the allow-list:
**READ SUB-CHANNEL (42h)**, `Effect::Read`, cited from MMC-3 r10g 5.22 (MMC-6
no longer describes the command; drives still implement it). It returns the
current position, the media catalog number or a track's ISRC from the Q
sub-channel and changes nothing on the drive or the medium. The allow-list
entry admits only SubQ=1 with formats 01h-03h, a track number only with format
03h, and an allocation length equal to the buffer; anything else is refused
before I/O. Every other command `audio` sends was already listed for `optical`
(INQUIRY, GET CONFIGURATION, MODE SENSE (10) page 2Ah, READ TOC formats 0, 2
and 5, READ CD). No speed, MODE SELECT, lock or eject command is sent; the
drive's cache is defeated by reading sectors far away, not by drive settings.

The optional AccurateRip lookup (`--accuraterip`, off by default) is one HTTP
GET whose URL contains only the disc ID (track count and two sums of track
offsets, and the CDDB-style ID). No checksums, no drive or user data are
sent.

Network access is always opt-in, per feature, and off by default. Besides
AccurateRip there are: MusicBrainz names (`audio names`, `rip --names`:
the MusicBrainz disc ID and track offsets; the cover from the Cover Art
Archive with `--cover`), and the alert sinks ntfy, webhook and e-mail
([ALERTS.md](ALERTS.md)), which send the alert text to a server you set.
All HTTP(S) goes through one client (`crates/net`) that checks certificates
against the system's authorities with no way to turn that off; e-mail is
never sent with a password over an unencrypted connection. Desktop
notifications stay on the computer (session D-Bus). Outputs never replace existing
files without `--force`, and an interrupted rip leaves no files behind.

## Batch archiving (`archive`)

`drivesalvage archive run|retry` ([ARCHIVE.md](ARCHIVE.md)) sends through
the transport TEST UNIT READY to wait for a disc (every second by
default), the identification commands of `optical identify`, READ (10) of
the volume descriptor and the first 512 sectors for the disc's
fingerprint, and the reads of `optical read`. With several drives each
drive gets its own commands from its own worker; nothing changes per
command.

For the copy-protection check at intake it adds one entry to the `optical`
allow-list: **READ DISC STRUCTURE (ADh)**, `Effect::Read`, cited from MMC-6
6.22. The entry admits only Media Type 0 (DVD), Format Code 01h (copyright
information: the copy-protection system type and the region byte), an
address of 0, layer 0 or 1, AGID 0, and an allocation length of exactly 8
bytes equal to the buffer; every other format (including the disc key and
BCA formats) is refused before I/O. The command only returns what the disc's
lead-in says; it starts no authentication and changes nothing on the drive
or the medium. A Blu-ray disc is checked by looking for an `AACS` directory
in its file system, read with READ (10) like any file listing. drivesalvage
never decrypts: a protected disc is either copied sector for sector as the
drive returns it or refused (`--protection skip`).

To open the tray after a disc it does not send START STOP UNIT itself (that
stays refused by the read allow-list). It asks the kernel's cdrom driver
with the `CDROMEJECT` ioctl on the block device, as `udisks` does; the
kernel sends ALLOW MEDIUM REMOVAL and START STOP UNIT (LoEj). When another
program keeps the medium locked (udev's `cdrom_id`, a desktop), the drive
refuses with 05/53/02 and the tray stays shut; then util-linux `eject` is
run once on the block device (it releases the lock and ejects), and the
tray is checked with TEST UNIT READY. The tray is only opened between discs,
after the read has ended and the device is closed, never during a read.
`--no-eject` sends nothing (the app's Disc library page always ejects).

The library is written with temporary files that are synced and renamed;
`catalogue/lock` keeps two programs from writing one library at a time.
No file outside the library is written; an existing export is replaced only
with `--force`.

## Camcorders over FireWire (`dv`)

`drivesalvage dv` ([DV-CAPTURE.md](DV-CAPTURE.md)) talks to DV/HDV
camcorders through `drivesalvage-firewire`, which has its own compile-time
allow-list (`crates/firewire/src/allow.rs`, checked by a `const` assertion)
and a new effect class:

- **`Effect::TapeMotion`** moves the tape or changes playback, or sets up
  the camera's volatile isochronous output connection. It never records and
  never writes to the tape or the camera's memory. Only the new policy
  **`Policy::ReadOnlyWithTapeMotion`** permits it (with `Read`); the default
  `ReadOnly` refuses it before any I/O. `dv list`, `dv status` and `dv info`
  run under `ReadOnly`; `dv control`, `dv capture` and `dv recover` under
  `ReadOnlyWithTapeMotion`, because moving the tape is what the operator
  asked for. `dv capture --no-control` sends no transport command.
- **Read** (AV/C STATUS / SPECIFIC INQUIRY): UNIT INFO, SUBUNIT INFO, PLUG
  INFO, TRANSPORT STATE, TIME CODE, MEDIUM INFO, OUTPUT SIGNAL MODE (AV/C
  General 4.2, Tape Recorder/Player Subunit 2.4); quadlet reads of the
  configuration ROM and the output plug registers (oMPR, oPCR, IEC 61883-1);
  isochronous reception.
- **TapeMotion** (AV/C CONTROL to the tape subunit only, exact operands):
  PLAY forward / forward pause / reverse / reverse pause / next frame /
  previous frame / fastest forward / fastest reverse; WIND stop / rewind /
  fast forward. Lock transactions on oPCR\[n\] only, changing only the
  point-to-point count by one (and the channel when establishing the first
  connection); allocating an isochronous channel and bandwidth at the IRM
  (released when the device is closed).
- **Never sent** (refused with a named reason): RECORD, INPUT SIGNAL MODE,
  LOAD MEDIUM (eject), POWER, VENDOR-DEPENDENT, any NOTIFY, anything not
  listed. The only bus writes are the checked AV/C frames to the FCP
  command register and the checked oPCR lock; no other write path exists
  (no iPCR, no configuration ROM, no other register).

Outputs: a capture always creates a new project folder; recovery replaces
frames in its own scene files in place, block by block, only with a better
copy, and keeps everything it received in `passes/`; MP4 and AVI files are
never overwritten (`convert --force` excepted). The work log records every
command sent with its effect and response. **Tested against the simulated
camcorder only; not yet run on a real camera or FireWire card.**

## Virtual drives (M9)

`drivesalvage vdrive` ([VDRIVE.md](VDRIVE.md)) adds devices to the system; it
sends nothing to any real device.

- **What it creates.** Each `vdrive mount` opens `/dev/vhba_ctl` once, which
  makes the vhba kernel module add one SCSI target; closing it (unmount,
  daemon stop, process exit, even SIGKILL) removes the target. No other device
  node is opened for writing. A user needs explicit access to `/dev/vhba_ctl`.
- **Direction of commands.** The bridge only *answers* commands the kernel
  queues for the virtual target, with the `vdrive` engine. The allow-list of
  `crates/transport` does not apply (nothing is sent), and the engine refuses
  every command that would change its medium: write, blank, format and
  similar commands fail with DATA PROTECT, WRITE PROTECTED. A future writable
  virtual recorder (M10) will change only its own recording file, never the
  image a drive was loaded with.
- **Inputs are read only.** Images, sample stores, mapfiles and `.dsr`
  projects are opened read-only (regular files only; a device path is
  refused). A raw CD project is exported once to BIN/CUE in
  `~/.cache/drivesalvage/vdrive/`; the project is not changed.
- **Data mounts are read-only at every layer**: the FUSE file system is
  mounted `ro,nodev,nosuid,noexec` and refuses opens for writing (EROFS); the
  udisks2 loop device is set up read-only and mounted `ro`. An unreadable
  sector fails with EIO and is never returned as zeros.
- **Mounted discs.** `vdrive unmount` and `vdrive eject` refuse while the
  drive's disc is mounted, unless `--force`.
- **Access.** The daemon's socket is mode 0600 in a 0700 directory under
  `$XDG_RUNTIME_DIR`; its state file is in the user's `$XDG_STATE_HOME`. It runs
  as the user, never as root, and the systemd user unit is not enabled by
  installation.
- **Grey line.** Replay is faithful only: captured failures and raw sectors,
  no invented errors, no protection-specific behaviour, no imitation of a
  real drive's identity, and nothing that hides the drive from programs that
  refuse virtual drives (the product is always `VIRTUAL OPTICAL`). The vendor
  string is configurable for test isolation (`DSTEST`), not for disguise.
## Device writing (write-image, opt-in)

`write-image IMAGE --to DEVICE` writes an image to a block device. It is the
only block-device write in drivesalvage (M10). User guide:
[WRITE-IMAGE.md](WRITE-IMAGE.md).

- **Effect and policy.** Writes and the cache flush are `Effect::WriteDevice`;
  only `Policy::WriteDevice` permits them, and only `write-image --write`
  chooses it, after the confirmation. The compile-time list
  `crates/transport/src/blockdev.rs` (`BLOCK_ALLOW_LIST`) names the three
  operations and cites SBC-4: BLOCK WRITE (`pwrite(2)`, which the sd driver
  sends as WRITE (10)/(16), 5.40/5.42), BLOCK FLUSH (`fsync(2)`, SYNCHRONIZE
  CACHE (10), 5.30), both WriteDevice, and BLOCK READ (READ (10)/(16),
  5.16/5.18, Read) for the verify. No SCSI passthrough command is involved.
- **Policy before open.** `BlockWriter::open` checks the policy before it
  touches the path; under `ReadOnly`, `ReadOnlyWithDriveState` or
  `WriteMedium` nothing is opened (tested). A writer can only come from that
  call, so no write is reachable without the check.
- **Dry run by default.** Without `--write` only system facts are read
  (`stat`, sysfs, `/proc/self/mountinfo`, `/proc/swaps`, `lsblk`, `zpool
  list`); the target is never opened.
- **Gates** (each refused before any open): the image is a regular file; the
  target is a whole, hardware-backed disk (not a partition, optical drive, loop,
  dm, MD or zram); not read-only; removable or on USB unless
  `--allow-fixed-disk`; no mounted filesystem on it or a partition (or, with
  `--unmount`, unmounted through udisks after the confirmation, then every gate
  again); no active swap; no holders (device mapper, LVM, MD, dm-crypt); not in
  an imported ZFS pool; not the disk of `/`, `/boot`, `/boot/efi`, `/usr`,
  `/var` or `/home`; not the disk the image file is stored on (the source is
  never the target); the image fits. An inactive ZFS/LVM/MD/swap signature is a
  warning.
- **Confirmation.** `--confirm` must equal the disk's identity (serial number,
  or `MODEL-SIZE` without one), shown with vendor, model and size by the dry
  run; on a terminal it can be typed at a prompt instead. `--yes` never
  replaces it.
- **The opened descriptor is checked.** `O_RDWR | O_EXCL | O_DIRECT`: the
  kernel refuses the exclusive open (EBUSY) while anything mounts or holds the
  disk; then the descriptor must be a block device with the confirmed device
  number and size, or nothing is written.
- **Bounds.** Only bytes 0 to the image length rounded up to the logical block
  size are written (the last block zero-padded); every request is whole,
  aligned logical blocks inside the device, checked before the call.
- **Stop and failure.** Ctrl-C stops between 4 MiB chunks; the written part is
  flushed and reported as a partial, not bootable image (exit 128+N). A write
  error is reported with its offset after a flush. A failed verify is exit 1
  with the number of differing blocks.
- Tested against `scsi_debug` disks only (see WRITE-IMAGE.md); not yet on a
  real USB stick.

## Burning (opt-in)

`burn DEVICE IMAGE|DIR` writes optical media. `burn --blank` and `--format`
erase them. These are the only medium writes in drivesalvage (M10). User
guide: [BURN.md](BURN.md).

- **Effect and policy.** Every command that changes a medium is
  `Effect::WriteMedium`, and only `Policy::WriteMedium` permits it. The
  commands are:
  - WRITE (10)/(12), SEND CUE SHEET, SEND OPC INFORMATION;
  - RESERVE TRACK, CLOSE TRACK/SESSION, BLANK, FORMAT UNIT, SYNCHRONIZE
    CACHE;
  - MODE SELECT (10) of the Write Parameters Page;
  - write speed (SET CD SPEED, SET STREAMING).

  They are listed with MMC-3/MMC-6 citations in a separate compile-time
  table, `crates/transport/src/allow_burn.rs` (`BURN_ALLOW_LIST`). The
  read-only tables are unchanged, so the read and drive-state paths cannot
  reach a write entry (tested). The burn queries (READ BUFFER CAPACITY, READ
  FORMAT CAPACITIES, GET PERFORMANCE write speeds, MODE SENSE page 05h) are
  `Effect::Read`.
- **Every field is checked before I/O:**
  - block sizes and transfer lengths;
  - the cue sheet: lead-in first, lead-out last, listed data forms, times in
    range and not going backwards, catalog and ISRC entries;
  - CLOSE functions 1, 2, 3, 5, 6; BLANK types; FORMAT UNIT list and format
    types;
  - MODE SELECT, which may change only the write fields of page 05h, within
    the drive's own changeable mask, read just before.

  A hostile-CDB fuzz loop runs in the tests.
- **Open after confirmation.** `LinuxDevice::open_for_burning` refuses unless
  the policy is WriteMedium. The CLI chooses that policy only with `--write`
  and after the confirmation. Before that, the drive is open read-only.
- **Dry run by default.** Without `--write`, only read-only queries are sent.
- **Confirmation.** `--confirm` must equal `SERIAL:MEDIUM`, the drive's serial
  number (or `VENDOR-PRODUCT` without one) and the medium kind. A terminal
  prompt can be used instead; `--yes` never replaces it. After opening for
  burning, the identity is probed again, so a swapped disc is not written.
- **Erasing needs `--erase`.** That covers BLANK, FORMAT UNIT, and
  overwriting a random-writable disc whose first blocks are not all zeros (a
  read error counts as data). A finalized or appendable disc is never
  blanked without it. Appending needs `--append-at` equal to the drive's
  next writable address.
- **The source is never the target.** A source that is the drive's node, or
  that sits on a file system whose device is the drive, is refused.
- **Stop and failure.** The stop flag is checked between WRITE commands. Track
  at once, incremental and sequential media get a flush, a closed partial
  track and a closed (appendable) session. Session and disc at once cannot be
  stopped cleanly, and the result says the disc is not usable. The reported
  state always comes from READ DISC INFORMATION afterwards.
- **Read-back.** Verification after the burn uses only read-only commands.
- **Testing so far.** Tested against the writable virtual recorder (in
  process and through the kernel), and on one real drive: on 2026-12-22 a
  CD-R was burned in two sessions (audio session at once with CD-TEXT, then
  a data session appended track at once and finalized), and both burns
  verified ([HWTEST.md](HWTEST.md#real-cd-test-2026-12-22)). DVD, BD and
  rewritable media have not been burned on a real drive yet. The hardware
  checklist is in BURN.md.

## Recovery engine read extensions (opt-in)

Three commands, each in its own allow-list in
`crates/transport/src/allow_ext.rs` that `mmc_in` never consults, each sent
only through its own transport method, all `Effect::Read` (they return data
and change nothing on the medium or in drive settings). Every field and the
buffer length are checked before sending; no policy change is needed.

- **FUA re-reads** (`optical read --fua-retries`, off by default): READ (12)
  (A8h) with FUA = 1, DPO = Streaming = 0 (MMC-6 6.15, 6.14.2.3: read from the
  medium, not the cache). FUA can make a drive first record cached data not
  yet written; on a medium nobody writes to there is none, so the CLI sends
  it only to ROM profiles (08h, 10h, 40h) and finalized discs (Disc Status
  2), and refuses otherwise. Sent by `Transport::mmc_read_fua`.
- **OmniDrive READ DISC RAW** (C0h, `optical read --omnidrive`, off by
  default): a vendor command, sent by `Transport::mmc_vendor_in` only with
  `VendorCommandSet::OmniDrive`, which the CLI passes only when
  `optical::special::special_firmware()` identified OmniDrive firmware by a
  documented read-only method (never, with the seed database). LBA addressing
  only, descrambled DVD/BD only, reserved bits zero. Fields and sources:
  docs/OMNIDRIVE.md. An unidentified drive never receives C0h (whose meaning
  on other firmware is unknown).
- **READ (16) through SG_IO** (`image --command-timeout MS`, off by default):
  SBC-3 5.13 READ (16) (88h), RDPROTECT = DPO = FUA = 0, group 0, whole
  512/1024/2048/4096-byte blocks, at most 65 535 per command, on an sd block
  device opened read-only, with the SG_IO timeout set per command. Sent by
  `Transport::scsi_read16`. A timeout leads the kernel to abort the command
  and possibly reset the device or bridge, as a timed-out `read(2)` would.

Tested against the virtual drive (FUA, OmniDrive emulation in
`crates/vdrive/src/omnidrive.rs`) and scsi_debug (READ (16)); **not yet run on
a real optical drive** (FUA, C0h).

## Desktop services holding a drive (`--release-desktop`, opt-in)

A desktop session mounts data discs (udisks automount) and opens audio CDs
(GNOME's `gvfsd-cdda` keeps `/dev/srN` open). Burners then fail with "busy"
and long reads get interrupted.

- **Detection** sends nothing to the drive. Before `optical read`, `archive
  run`/`retry` and `burn --write`, drivesalvage looks for mounts of the
  device in `/proc/self/mountinfo` (by device number) and for processes with
  the device open in `/proc/PID/fd`. What it finds is printed as a warning
  naming the mount points, programs and process ids.
- **`--release-desktop`** (`optical read`, `archive run`/`retry`) asks the
  services to let go: one udisks2 D-Bus `Filesystem.Unmount` call per
  mounted file system (through `gdbus`, or `udisksctl unmount` when gdbus is
  missing), and `gio mount -u cdda://srN/` when gvfsd-cdda holds the drive.
  These are the same requests the file manager's eject and unmount buttons
  make. drivesalvage **never kills a process**; other programs that hold
  the drive are named so you can close them.
- **The system's own probe of a new disc** is waited for, never released or
  killed. udev runs blkid (the file system probe) and cdrom_id on every
  inserted disc; on a damaged disc their reads can take minutes (the real CD
  test saw 121 medium errors at up to 27 s each). Before a command takes the
  drive (`optical read`, `audio rip`, `archive`, `burn --write`, the
  service's jobs, the app's rip), drivesalvage looks in `/proc` for a udev
  worker (`(udev-worker)`, or a child `systemd-udevd`), `blkid`, `cdrom_id`,
  `ata_id` or `scsi_id` with the drive open (readable as root), a helper
  naming the drive on its command line, or a udev worker while udev has
  events queued (`/run/udev/queue`) and the drive has requests in flight
  (`/sys/class/block/srN/inflight`). It then says "the system is still
  reading the disc (udev probe), waiting" and waits up to
  `DRIVESALVAGE_PROBE_WAIT` seconds (default 300; 0 does not wait), and
  warns if the probe is still running after that. Nothing is sent to the
  drive while it waits.
- **Optional udev rule** (not installed by drivesalvage): keeps the
  system's file system probe and the desktop off the discs in a drive kept
  for recovery, matched by its INQUIRY vendor and model as the kernel shows
  them (`cat /sys/class/block/srN/device/{vendor,model}`):

  ```
  # /etc/udev/rules.d/59-drivesalvage-recovery-drive.rules
  SUBSYSTEM=="block", KERNEL=="sr[0-9]*", ATTRS{vendor}=="BUFFALO*", \
    ATTRS{model}=="Optical Drive*", \
    ENV{UDEV_DISABLE_PERSISTENT_STORAGE_RULES_FLAG}="1", ENV{UDISKS_IGNORE}="1"
  ```

  Load it with `sudo udevadm control --reload` (it applies to the next disc).
  What it changes, for that drive only: the persistent-storage rules
  (`60-persistent-storage.rules`, which run the blkid probe and create the
  `/dev/disk/by-label`, `by-uuid` links) skip its discs, so no file system
  probe reads a damaged disc; udisks ignores it, so the desktop neither
  shows nor automounts its discs. cdrom_id still runs (it asks the drive
  about the medium, without reading the data area). Data discs in that
  drive then have to be mounted by hand. Check that your systemd version
  honours the flag (`grep UDEV_DISABLE_PERSISTENT_STORAGE_RULES_FLAG
  /usr/lib/udev/rules.d/60-persistent-storage.rules`); remove the file and
  reload to undo it.
- `burn --simulate --reload` opens and closes the tray with the kernel's
  cdrom driver (`CDROMEJECT`, `CDROMCLOSETRAY` ioctls, no MMC command) after
  a simulation, so the drive reads the disc afresh. It only runs when asked.

## ZFS recovery (`zfs`)

`drivesalvage zfs` reads pool members from images: opened read-only, never
written, never imported. Block devices are refused unless `--allow-device`
is given, and are then opened read-only too; no command is sent to them.
drivesalvage never calls `zpool` or `zfs`. Bytes a mapfile marks as not
rescued are never used as data. Encrypted datasets are listed, never
decrypted, and no key or passphrase is asked for. `extract` creates new
files only (`--force` to replace) and refuses to write through symlinks
([ZFS.md](ZFS.md)).

## Quality scans (`quality`)

`quality` reads the disc with READ CD (raw, with or without C2 error
pointers) or READ (10), all already on the read-only allow-list, plus the
identify commands of `optical identify`. It sends no MODE SELECT or SET
speed command, so the drive keeps its own settings, and no vendor command:
C1 counts, DVD PI/PO and BD LDC/BIS are therefore not available
([QUALITY.md](QUALITY.md)). Inside bad areas it skips ahead after 4
unreadable sectors in a row or `--area-time S` (default 60) per area, so a
damaged band does not keep the drive grinding for hours; `--no-skip` reads
every sector.

## SCSI disks and tapes

SCSI disks and tape drives ([SCSI.md](SCSI.md)) have their own
compile-time allow-list, `crates/transport/src/allow_scsi.rs`, checked
every field of the CDB against the buffer before any I/O; a `const`
assertion keeps each entry's effect what its table says. Disks and tapes
have separate lists (`ScsiTarget::Block`, `ScsiTarget::Tape`), and the
Linux transport sends tape commands only to a tape node and disk commands
only to a disk node.

- **Disks, `Effect::Read` only:** TEST UNIT READY, REQUEST SENSE, INQUIRY
  (standard; VPD 00h/80h/83h/89h/B0h/B1h), READ CAPACITY (10)/(16), LOG
  SENSE of pages 00h/02h/03h/05h/06h/0Dh/0Eh/10h/11h/15h/2Fh with PC=01b
  and SP=PPC=0 (nothing saved or reset), READ DEFECT DATA (10)/(12) of the
  grown list header only (the count), and READ (16) with RDPROTECT, DPO,
  FUA and the group number zero, 512 to 4096-byte blocks. ATA commands
  through a SAT layer keep using the ATA allow-list.
- **Tapes, `Effect::Read`:** TEST UNIT READY, REQUEST SENSE, INQUIRY, READ
  BLOCK LIMITS, MODE SENSE (6) of pages 0Fh/10h/3Fh (current values), REPORT
  DENSITY SUPPORT, READ ATTRIBUTE (attribute values, partitions 0-3), READ
  POSITION (short form), LOG SENSE of pages 00h/02h/03h/0Ch/0Dh/11h/12h/14h/
  17h/2Fh, READ (6) with SILI=0, and SPACE (6) **forward** over blocks or
  filemarks (it moves the tape the way reading does, never backwards and
  never to end of data).
- **Tapes, `Effect::DriveState` (opt-in, `--allow-drive-state`):** LOG
  SENSE of the TapeAlert page 2Eh, because reading it clears the drive's
  flags. Page 12h (TapeAlert response) is read instead when the drive has
  it.
- **Tapes, `Effect::TapeMotion` (opt-in, `--allow-tape-motion`,
  `Policy::ReadOnlyWithTapeMotion`):** REWIND and LOAD UNLOAD (load or
  unload only, no retension, no EOT). They move the tape without reading
  it.
- **Never sent** (refused before any I/O under every policy; tested with a
  list of such CDBs and 20 000 random ones): WRITE, WRITE FILEMARKS, ERASE,
  FORMAT UNIT / FORMAT MEDIUM, MODE SELECT (partitioning, block size,
  compression), LOCATE, SPACE backwards or to end of data, WRITE ATTRIBUTE,
  SEND DIAGNOSTIC (self-tests), LOG SELECT, background scans, REASSIGN
  BLOCKS, START STOP UNIT, PREVENT ALLOW MEDIUM REMOVAL, vendor commands.
- The rewinding tape node `/dev/stN` is refused (closing it rewinds the
  tape); `/dev/nstN` or the drive's `/dev/sgN` is required.
- `tape read` writes only into a new or empty directory; nothing on the
  tape or in the cartridge memory changes.
- `identify --type scsi` and auto-detection send ATA IDENTIFY DEVICE
  through ATA PASS-THROUGH once to a disk (a read on the ATA allow-list);
  a native SCSI disk refuses it with ILLEGAL REQUEST.

Tested on the kernel's `scsi_debug` (disks with injected medium errors, a
disk deleted and rescanned mid-run, a tape) and on a JMicron JM20337 USB
bridge with a SATA SSD (imaging, a real USB disconnect and reconnect;
[HWTEST.md](HWTEST.md#usb-sata-bridge-and-ssd-december-2026)). **Not yet run
on a native SCSI/SAS disk or a real tape drive.**

## Android images and dumps (`android`)

`android` only reads its input (an image file, or with
`--allow-device-source` a block device opened `O_RDONLY`) and sends no
command to any device. Outputs are created new; an existing file is
replaced only with `--force`, and an output that is the input is refused.
Encryption is detected and reported, never decrypted: no keys, no
passwords, no attempts (FDE, FBE, metadata encryption, encrypted `adb
backup` files). vbmeta and boot images are parsed and hashed, never
patched or re-signed ([ANDROID.md](ANDROID.md)).
## Multi-disk volumes (`raid`)

`raid` reads its members and writes only new files (`-o` image and its
mapfile, `--volume` volume file; no overwrite without `--force`). It never
writes to a member, never assembles anything in the kernel (no md or
device-mapper ioctl, no mdadm or lvm call), and never changes md or LVM
metadata, so a degraded array is not resynced or marked.

- Members are image files by default. A **block device** is read only when
  `--allow-device-members` is given (in a volume file: `allow-devices =
  yes`), opened `O_RDONLY` with plain reads, no ioctl or SCSI/ATA command.
  Otherwise `raid` refuses it and says to image the disk first: a failing
  disk should be read once, by `image`, not again on every `disk files`.
- A volume file is only a list of members and how to put them together:
  `disk` reading one reads the members, with the same rules.
- Metadata is parsed bounds-checked from bytes read into memory; hostile
  and random members are fuzz-tested (`md`, `lvm`, `guess`).

## Encrypted volumes (`unlock`, `disk --unlock`)

LUKS, BitLocker and VeraCrypt/TrueCrypt volumes in an image are opened only
with a key the user supplies, and only read: no command is sent to any
device, the image is never written, and the decrypted bytes stay in memory
unless `unlock export` writes them to a new file (never over an existing
one without `--force`; the output is plaintext and says so).

Key handling:

- Keys are read from a no-echo terminal prompt, the first line of standard
  input (`--password-stdin`) or a file (`--key-file`, at most 8 MiB). Option
  words that would put a key on the command line (`--password`,
  `--passphrase`, `--key`, `--recovery-password`) are refused, and no
  environment variable is read: both are visible to other users.
- Keys and derived keys live in buffers zeroed on drop. They never appear in
  output, `--json`, progress, errors, logs, the app's work log or job
  folders; only which key slot or protector opened is reported.
- Each supplied key is tried exactly once against each key slot, header copy
  or protector the volume lists. There is no password list, dictionary,
  brute force, cracking or key recovery, and no third-party unlock tool or
  closed-source component is bundled or called.
- Unreadable ciphertext stays unreadable: its whole encryption sector reads
  as zeros and is marked bad, so nothing is reported intact that was not
  read ([ENCRYPTED.md](ENCRYPTED.md)).

## Floppy images (`floppy`)

`floppy` reads files only: flux captures (SCP, KryoFlux stream files, HFE)
and sector images (IMD, TD0) made by other tools. It sends nothing to any
device and has no capture or write path; flux has to be captured with the
capture device's own software. Inputs are parsed bounds-checked from
memory with size caps (1 GiB SCP, 256 MiB HFE and stream files, 64 MiB
IMD/TD0 and Teledisk decompression, 16 M flux transitions and 48 M cells
per track, 64 MiB images) and are fuzz-tested. `floppy decode` creates the
image and its mapfile new (`create_new`), replaces them only with
`--force`, refuses an output that is the input and writes nothing when
cancelled.

## Damaged archives (`unpack`)

`unpack` only reads its input: an image or archive file opened read-only
(positional reads, no device; a block device or other non-regular file is
refused, image it first), a `tape read` folder's files and report, or a
ddrescue mapfile. Bytes the mapfile marks as not rescued, and tape blocks
that could not be read, are never used as data. Encrypted zip members are
listed as encrypted; nothing is decrypted and no password is tried.

Extraction (`unpack extract -o DIR`) writes only inside `DIR`:

- absolute paths (also `\`-rooted paths and drive letters) and any `..` component are
  refused, never rewritten;
- every parent folder is created by `unpack` or must be a real folder: a
  symlink as a parent is refused, so a crafted archive cannot write through
  a link it planted;
- symlinks are created only when the target is relative and, resolved from
  the link's folder, stays inside `DIR`;
- device nodes, FIFOs and sockets are never created; owners are not set;
  setuid, setgid and sticky bits are dropped;
- files are written to a new temporary file (`O_CREAT|O_EXCL`) and renamed
  into place; an existing file is replaced only with `--force`, and only a
  regular file or symlink; an output folder that is the input, or inside an
  input folder, is refused.

Limits stop decompression bombs and hostile metadata: total extracted bytes
(`--max-output`, default 64 GiB), decoded bytes per compression layer
(`--max-decoded`, 1 TiB), the expansion ratio (`--max-ratio`, 250 after
256 MiB), members listed (`--max-members`), zip members never decoding past
their recorded size, and size caps for names, pax headers, sparse maps, the
zip central directory and LTFS indexes. The readers are fuzz-tested with
truncated, bit-flipped and random input ([UNPACK.md](UNPACK.md)).

## Out of scope, permanently

- Defeating encryption or passwords (SED/Opal, ATA security), guessing or
  recovering keys of encrypted volumes (only the user's own key opens them).
- Modifying firmware or bypassing firmware signature checks.
