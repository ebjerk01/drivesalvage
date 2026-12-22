<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# drivesalvage-vdrive

A virtual optical drive: an MMC target engine that executes SCSI CDBs against a
disc image and answers with the data, status and sense data a CD/DVD/BD drive
would. It is the first part of milestone M9 (see `docs/ROADMAP.md`).

It runs **in process only**. Nothing is attached to the operating system: no
device node, no kernel module, no root. Tests and `drivesalvage vdrive probe` put
it behind the transport crate's mock (`adapter::in_process`), so drivesalvage's
own `optical identify/read/merge` code runs against it unchanged, through the
same MMC allow-list as a real drive.

License: GPL-3.0-or-later. Written from public standards only (MMC-6 r2g, MMC-3
r10g for what MMC-6 dropped, SPC-4, ECMA-130); see the provenance notes at the
top of each module.

## Media

`Medium::open(path, kind)` loads an image with `drivesalvage-formats`:

| Image | Presented as |
| --- | --- |
| ISO (2048-byte sectors) | CD-ROM; DVD-ROM above 360 000 blocks; BD-ROM above the dual-layer DVD size; or as chosen (`--media`) |
| CUE/BIN (data, audio, mixed mode, stored and unstored pregaps, `MOTOROLA`, `CDG`) | CD-ROM or CD-R |
| CloneCD CCD/IMG/SUB (multi-session, raw TOC, subchannel, CD-TEXT packs) | CD-ROM or CD-R |

- Cooked reads come straight from 2048-byte images; raw reads of them are
  synthesized (sync, header, EDC/ECC via `drivesalvage-cdsector`; Mode 2 tracks
  as Form 1 with a data subheader).
- Cooked reads of raw images return the user data of Mode 1 and Mode 2 Form 1
  sectors; other sector types are ILLEGAL MODE FOR THIS TRACK.
- Unstored gaps read as silence or empty data sectors of the track's mode; the
  2-second pregap before track 1 (LBA -150..0) as an empty sector of track 1's
  mode.
- Subchannel comes from the image (`.sub`, CD+G) or is generated: P during index
  00, a mode 1 position Q with CRC.
- The medium is read-only: write, blank and format commands fail with DATA
  PROTECT / WRITE PROTECTED (07h/27h/00h).

## Commands

| Opcode | Command | Notes |
| --- | --- | --- |
| 00h | TEST UNIT READY | MEDIUM NOT PRESENT (tray closed / tray open) |
| 03h | REQUEST SENSE | returns and clears a pending unit attention; fixed or descriptor format |
| 12h | INQUIRY | standard data (96 bytes), VPD 00h, 80h, 83h |
| 1Ah / 5Ah | MODE SENSE (6) / (10) | pages 01h, 2Ah, 3Fh; current, changeable (only the page 01h Read Retry Count, FFh, if configured changeable), default; saved → 05h/39h/00h; page 2Ah bytes 8-9 / 14-15 carry the maximum / current read speed |
| 1Bh | START STOP UNIT | virtual load and eject, power conditions accepted, lock honoured (05h/53h/02h) |
| 1Eh | PREVENT ALLOW MEDIUM REMOVAL | prevent and persistent bits |
| 25h | READ CAPACITY | last LBA, 2048 |
| 28h / A8h | READ (10) / (12) | 2048-byte blocks; DPO/FUA accepted, RDPROTECT refused |
| 2Bh | SEEK (10) | sets the current position |
| 35h | SYNCHRONIZE CACHE | no-op |
| 42h | READ SUB-CHANNEL | current position, media catalog number, track ISRC |
| 43h | READ TOC/PMA/ATIP | formats 0 (LBA/MSF), 1, 2 (raw TOC: A0/A1/A2, tracks, B0; CloneCD TOC verbatim), 5 (CD-TEXT); fabricated TOC for DVD/BD per MMC-6 |
| 46h | GET CONFIGURATION | RT 00b/01b/10b; profiles BD-ROM, DVD-ROM, CD-R, CD-ROM; features below |
| 4Ah | GET EVENT STATUS NOTIFICATION | polled; operational change and media classes; eject request, new media, media removal |
| 51h | READ DISC INFORMATION | complete, finalized disc |
| 52h | READ TRACK INFORMATION | by LBA, track or session |
| 55h | MODE SELECT (10) | PF = 1, SP = 0 only (SP = 1, PF = 0 → 05h/24h/00h); page 01h only, changes outside the changeable mask → 05h/26h/00h; short list → 05h/1Ah/00h; applied only if the whole list is valid |
| ACh | GET PERFORMANCE | type 00h: one nominal descriptor at the current read speed, no exceptions |
| B6h | SET STREAMING | type 0 Performance Descriptor: RDD = 1 restores the default speed; otherwise Read Size / Read Time selects a speed (Exact = 1 with an unsupported speed → 05h/26h/00h); other types → 05h/24h/00h |
| B9h / BEh | READ CD MSF / READ CD | every sector type and main channel selection of MMC-6 Table 354, C2 (294 bytes, or block error byte + pad + 294), sub-channel raw P-W, formatted Q, R-W |
| BBh | SET CD SPEED | selects the slowest supported speed at or above the request (FFFFh: the default, fastest); NOT READY without a medium |

Features: Profile List, Core, Morphing, Removable Medium (tray, load, eject,
lock), Random Readable, Multi-Read, CD Read (CD-Text; C2 only with replayed raw
evidence), DVD Read, BD Read, Real Time Streaming (SET CD SPEED, page 2Ah), Drive
Serial Number.

State: tray open/closed, lock, a pending unit attention (MEDIUM MAY HAVE CHANGED
after `insert` or a load; optionally POWER ON at start), queued media events,
the current position for READ SUB-CHANNEL, and the volatile drive settings: the
read speed (CD 4x-40x, DVD 2x-16x, BD 2x-8x; back to the fastest on a medium
change) and the Read Retry Count (`DriveConfig::drive_state`). `power_cycle`
resets both and the lock and reports POWER ON, RESET. For tests,
`DriveStateModel::conditional` makes chosen sectors readable only at or below a
speed or with at least a retry count (opt-in, off by default). Unit attentions are reported by
every command except INQUIRY, REQUEST SENSE, GET CONFIGURATION and GET EVENT
STATUS NOTIFICATION; NOT READY by the commands of MMC-6 Table 6 only.

Other opcodes are INVALID COMMAND OPERATION CODE (20h), including READ DISC
STRUCTURE, REPORT KEY, SEND KEY, MECHANISM STATUS and MODE SELECT (6). There is no
decryption and no key exchange of any kind.

The identity is fixed: vendor `DSALVAGE`, product `VIRTUAL OPTICAL`, revision
`VD01`, "drivesalvage vdrive" in the vendor-specific bytes. Only the serial
number is configurable. The drive does not pretend to be any real drive.

## Faithful replay (opt-in, off by default)

A `Replay` attached to the medium makes reads return evidence captured from a
real disc instead of the image's clean sectors:

- **Sample store** (`drivesalvage-merge`): for an LBA with samples, each read
  returns one of them. Failed samples fail the read with the captured sense
  (MEDIUM ERROR, HARDWARE ERROR or ILLEGAL REQUEST; anything else becomes
  UNRECOVERED READ ERROR 03h/11h/00h), with the LBA in INFORMATION. Raw
  (2352-byte) samples come back as captured, with their C2 pointers, through
  READ CD; READ (10) runs them through EDC/ECC correction with the C2 pointers as
  erasures, like a drive's decoder, and reports L-EC UNCORRECTABLE (03h/11h/05h)
  when that fails. 2048-byte samples serve cooked reads.
- **ddrescue mapfile** over the image: sectors overlapping a block not marked
  finished fail with 03h/11h/00h.
- Which sample answers is deterministic: `rotate` (the n-th read of an LBA gets
  sample n mod count), a fixed index, or `seed:N` (a generator seeded with N, the
  LBA and the read count). `Replay::rewind` restarts the sequence.

Guard rails (by design; see "Out of scope" in `docs/ROADMAP.md`):

- Off unless explicitly attached (`--replay` on the command line).
- Replay returns only what was captured: it never invents errors, patterns,
  timing or signatures, and has no protection-specific behaviour of any kind.
- It does not change how the drive identifies itself, and nothing hides the
  virtual drive from detection. The only visible difference is the C2 flag in
  the CD Read feature and page 2Ah when raw evidence with C2 is loaded.
- Replay files are opened read-only.

## Attaching to the system (plan only, not implemented)

The engine is transport-independent: anything that delivers CDBs and a data
buffer can drive `VirtualDrive::command`. Ways to give other programs a device:

| Route | What the system sees | What it needs | Fit |
| --- | --- | --- | --- |
| vhba (virtual SCSI host adapter module from the CDEmu project) | `/dev/srN` + `/dev/sgN`, full MMC passthrough to a userspace daemon | out-of-tree kernel module (DKMS), root to load it, access to its control device | Best fidelity: every CDB reaches the engine, including READ CD, C2 and subchannel. Needs a clean-room description of the control-device protocol written from public documentation first (no CDEmu source may be read for this project). |
| ublk (`ublk_drv`, Linux 6.0+) | a block device `/dev/ublkbN` | the module loaded; root (unprivileged devices from 6.5 only with udev rules allowing it) | Block reads only: no TOC, READ CD or subchannel. Mounting the data track (ISO 9660/UDF) with replayed read errors. |
| loop (`losetup --sector-size 2048`) | a block device over the image file | root (or udisks) | Data track only, straight from the file: no replay at all. Useful as the trivial baseline. |
| USB gadget, `f_mass_storage` with `cdrom=1` | a USB CD-ROM on another computer | a USB device controller (UDC, e.g. a Raspberry Pi in OTG mode), configfs + `libcomposite`, root on the gadget | The kernel's own CD-ROM emulation answers the commands from a 2048-byte backing file, so neither this engine nor replay is used. A FunctionFS gadget (bulk-only transport in userspace) would put this engine behind a real USB drive instead, with the same root and UDC requirements. |

Each of these needs root or a kernel module and changes the system, which this
crate deliberately does not do; the vhba route is implemented separately in
`crates/vhba`.

## Limitations

- R-W sub-channel (READ CD 100b) is returned as the raw symbols' low six bits,
  not de-interleaved and corrected into packs.
- The lead-in is not readable; LBAs between sessions are LOGICAL BLOCK ADDRESS
  OUT OF RANGE.
- READ TRACK INFORMATION for track 0 (lead-in), the invisible track and the
  OPEN bit are INVALID FIELD (a finalized disc has none of these).
- DVD and BD media come from single-track ISO images only; no layer, BCA or
  disc structure data. READ CD on them is ILLEGAL MODE FOR THIS TRACK.
- Audio play, MODE SELECT (6) and READ BUFFER CAPACITY are not implemented;
  MODE SELECT (10) accepts page 01h only.
- Speeds have no effect on timing; only conditional sectors react to them.
  GET PERFORMANCE reports one descriptor for the whole disc (a real drive may
  report a CLV/CAV curve).
- No timing: every command completes immediately.

## Writable recorder

`recorder::VirtualRecorder` (vendor `DSTEST`, product `VIRTUAL RECORDER`) is
a separate MMC target for testing `burn`. It is also served through the
kernel (`drivesalvage vdrive mount --recorder MEDIA --save BASE`, see
docs/VDRIVE.md), where wodim, cdrdao, growisofs and xorriso burn to it as
oracles (`scripts/vtest/burntest.sh`). `recorder::save` writes a disc out as
`BASE.json`, `BASE.iso` and for a CD `BASE.cue`/`BASE.bin`. Its media start
blank:

- **Media.** CD-R/RW, DVD-R/DL, DVD-RW (sequential), DVD+R/DL, DVD+RW,
  DVD-RAM, BD-R, BD-RE (`BlankMedia`).
- **Recording.** Track at once and session at once with cue sheets,
  including catalog/ISRC entries and a host-written CD-TEXT lead-in (form
  41h, decoded back with `Disc::cd_text_packs`). Also sequential DVD/BD
  tracks and sessions, DVD-R disc at once (RESERVE TRACK), and
  random-writable media after FORMAT UNIT.
- **Commands.** BLANK; test write (nothing recorded, the address still
  advances); write speeds (GET PERFORMANCE 03h, SET CD SPEED, SET
  STREAMING); page 05h through MODE SENSE/SELECT (10) with a changeable mask.
- **Read-back.** READ DISC/TRACK INFORMATION, READ TOC formats 0/1/5, READ
  CAPACITY, READ FORMAT CAPACITIES, READ (10)/(12) and READ CD.
- **Immediate operations** report NOT READY with sense-key-specific progress
  for `busy_polls` polls.
- **Faults** (`Faults`): a write error at an LBA, a buffer under-run (fatal
  without BUFE, counted with it), the tray opening after N writes, an OPC
  failure.
- **Damage.** A session- or disc-at-once recording stopped part way leaves
  the disc damaged, as on a real drive.

Not modelled: timing, overburn, packet writing, Mode 2 / XA data forms,
background formatting, layer jump recording.

## Tests

`cargo test -p drivesalvage-vdrive` (CDB conformance against the
`drivesalvage-core` parsers, mixed-mode CUE, CloneCD with subchannel and multi
session, unit attention, tray and lock, replay, drive state) and `cargo test -p
drivesalvage vdrive` (the optical read and merge pipeline against a replaying
drive) and `cargo test -p drivesalvage drivestate` (speed and retry count set
and restored on every path). All test
images are generated in the tests.

`cargo test -p drivesalvage-vdrive --test recorder` checks the writable recorder;
`cargo test -p drivesalvage-burn` burns through it.
