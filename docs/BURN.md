<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Burning optical discs

`drivesalvage burn` writes an image or a folder to a blank or appendable
optical disc. It then reads the disc back and compares it with the source.
`burn --info`, `--blank` and `--format` inspect or prepare the disc. To write
an image to a USB stick, see [WRITE-IMAGE.md](WRITE-IMAGE.md). The safety
rules are in [SAFETY.md](SAFETY.md#burning-opt-in).

```
drivesalvage burn <DEVICE> <IMAGE|DIR> [--write --confirm SERIAL:MEDIUM]
    [--erase] [--simulate] [--mode auto|tao|sao] [--multisession | --no-close]
    [--append-at LBA] [--speed max|Nx|Nk] [--no-verify] [--no-bufe] [--no-opc]
    [--ecc OUT.iso [--force]] [--timeout S]
    [--write-offset N|auto] [--read-offset N|auto] [--simulate --reload]
    [--progress text|jsonl|none] [--json] [MASTER OPTIONS for a DIR]
drivesalvage burn <DEVICE> --info [--json]
drivesalvage burn <DEVICE> --blank quick|full  --erase [--write --confirm ID]
drivesalvage burn <DEVICE> --format            --erase [--write --confirm ID]
```

## How it works

1. **Dry run by default.** Without `--write`, the drive is opened read-only.
   The tool identifies the drive and the medium, plans the burn and prints
   the plan and the **identity**. The identity is the drive's serial number, a
   colon, and the medium, for example `KZ3K1234:BD-R`. Nothing is written.
2. **`--write --confirm IDENTITY`** writes.
   - On a terminal you can type the identity at a prompt instead.
   - `--yes` never replaces the confirmation.
   - After the confirmation the drive is opened for burning, and the identity
     is checked again. If the disc was swapped, nothing is written.
3. **Anything that erases needs `--erase` as well.** That covers blanking a
   CD-RW or DVD-RW, formatting, and overwriting a DVD+RW, DVD-RAM or BD-RE
   that holds data.
4. **The source is never the target.** A source that is the drive's device
   node, or that sits on a file system mounted from that drive, is refused.
5. After the burn the disc is **read back and compared** unless you pass
   `--no-verify`:
   - every block is compared with the source;
   - each track gets a SHA-256 of the source and of the disc;
   - blocks that differ or do not read are listed;
   - for an ISO 9660/UDF data track, the files those blocks belong to are
     listed.

## Sources

- **Images.** ISO, CUE/BIN and CloneCD can hold data (Mode 1) and audio
  tracks, including mixed mode.
  - CUE `CATALOG`, `ISRC`, `TITLE`, `PERFORMER` and `SONGWRITER` are written
    as the catalog number, ISRC and CD-TEXT.
  - CloneCD CD-TEXT packs are written as they are.
  - Index points 02 to 99 inside a track (CUE `INDEX 02` and up) are
    written in the session-at-once cue sheet after INDEX 01, so players can
    jump to them; track-at-once writing cannot place them.
  - Refused, with a message: Mode 2 / CD-ROM XA tracks, images with more than
    one session, and images with missing sectors.
- **Folders.** A folder is mastered on the fly. The `master` options (`-J`,
  `-R`, `--udf`, `--volid`, `--boot-*` and so on) apply, and no image file is
  made.
- **`--ecc OUT.iso`** applies to an ISO source and needs `--write`. Before
  burning, it makes an ECC-augmented copy of the ISO (see [ECC.md](ECC.md))
  that fills the disc, then burns the copy.

## Media and write modes

| Medium | How it is written | Simulation |
|---|---|---|
| CD-R, CD-RW | Track at once (TAO), or session at once (SAO) with a cue sheet | yes |
| DVD-R, DVD-R DL, DVD-RW (sequential) | Incremental, or disc at once (`--mode sao`) | yes |
| DVD+R, DVD+R DL, BD-R | Sequential tracks, then finalized | no |
| DVD+RW, DVD-RAM, BD-RE, DVD-RW (restricted overwrite) | Formatted if needed, written from block 0 | no |

- **`--mode auto`** (the default) picks the write mode:
  - session at once when the program has audio, CD-TEXT, a catalog number
    or an ISRC;
  - otherwise track at once (CD) or incremental (DVD-R).
- Session at once lays the disc out as follows:
  - track 1 has a pregap of at least 2 seconds;
  - a track that changes between audio and data gets at least 2 seconds of
    pregap;
  - a data track followed by audio ends with a 2-second post-gap;
  - pregap audio stored in the image is written as it is.
- Track at once puts a 2-second gap before every track. CD-TEXT is not
  written in TAO.
- A CD track is at least 4 seconds long. In TAO a shorter track is padded
  with zeros; in SAO it is refused.
- DVD and BD writes are padded to whole ECC blocks: 16 blocks on DVD, 32 on
  BD.

## Closing, multisession, appending

- **By default the disc is finalized.**
  - CD and DVD-R: CLOSE SESSION with the Multi-session field 00b.
  - DVD+R: finalize function 05h.
  - BD-R: finalize function 06h.
- **`--multisession`** closes the session but leaves the disc appendable.
- **`--no-close`** closes only the track and leaves the session open (TAO,
  incremental, DVD+R, BD-R).
- **Appending** to an appendable disc needs `--append-at LBA`. The LBA must
  be the disc's next writable address, which `burn --info` shows.
  - The image must have been mastered for that address.
  - Appending writes one data track in track-at-once or sequential mode.
  - Appending a folder (which would need mastering at an offset) is not
    supported yet.

## Speed, under-run protection, calibration

- **`--speed`** takes one of three forms:
  - `max` (the default);
  - a multiple: 1x is 176 kB/s for CD, 1385 for DVD, 4495 for BD;
  - kB/s, such as `1411k`.

  The nearest speed the drive offers at or below the request is used. CD uses
  SET CD SPEED; DVD and BD use SET STREAMING.
- **Buffer under-run protection (BUFE)** is set when the drive lets the host
  set it. `--no-bufe` turns it off.
- **Optimum power calibration** (SEND OPC INFORMATION) runs before writing a
  CD or DVD-R/RW.
  - If the drive does not support it on request, this is noted.
  - If calibration fails, nothing is written.
  - `--no-opc` skips it.

## Stopping, failures, and what the disc looks like after

Ctrl-C (SIGINT, SIGTERM or SIGHUP) stops between WRITE commands. The result
describes the disc as the drive reports it afterwards (READ DISC
INFORMATION). What happens to the disc depends on the write mode:

- **Track at once, incremental, DVD+R, BD-R.**
  - The cache is flushed.
  - The partial track is closed and the session closed, leaving the disc
    appendable.
  - The files in the partial track are incomplete.
- **Session at once and disc at once.** These cannot be stopped cleanly. The
  drive leaves the disc damaged, and the result says so. A CD-RW or DVD-RW
  can be blanked again.
- **Random-writable media.** The disc holds a partial image: the first
  blocks are new and the rest is what was there before.
- **Simulation.** Nothing is recorded. Some drives (an ASUS BW-16D1HT on
  firmware 3.10) keep reporting the simulated layout ("appendable", one
  closed session, a different free block count) until the disc is
  reloaded; MMC says the drive clears it. When the drive reports a different
  disc after a simulation than before it, the result says so instead of
  printing that state (`reload_advised` in JSON, and the disc description
  starts with "as reported after the simulation"). `--reload` (with
  `--simulate`) opens and closes the tray through the kernel's cdrom driver
  after the simulation, waits for the drive and reports the real state
  (`after_reload`). Without it, eject and close the tray and run `burn
  DEVICE --info`.
- **A write error** (or the tray opening) is reported with the disc's state.
  If the drive no longer reports a disc, the state is "unknown".

Exit status:

| Status | Meaning |
|---|---|
| 0 | Burned and verified |
| 1 | Failed, refused, or verify mismatch |
| 2 | Usage error |
| 128 + N | Stopped by signal N |

## Output

- **Human text** goes to stderr while the burn runs (progress at most once a
  second). The final result is printed at the end.
- **`--json`** prints one report: the drive and medium, the program, the
  plan, the outcome (tracks, blocks written, disc state) and the
  verification.
- **Sessions.** READ DISC INFORMATION's session count includes the empty
  session an appendable disc keeps open for the next write. drivesalvage
  shows what is closed and whether the next session is open, as xorriso
  does: "appendable (1 session, next session open)". JSON has `sessions`
  (the drive's count), `sessions_closed` and `open_session`.
- **Media names.** Read-only media show their MMC profile name ("CD-ROM"
  for profile 0008h).
- **`--progress jsonl`** prints `{"type":"progress","progress":{...}}` lines,
  then the report with `"type":"result"`. The event names are:
  - `phase` (`blank`, `format`, `calibrate`, `cue sheet`, `lead-in`,
    `write`, `reserve`, `close`, `verify`);
  - `progress` (`done` and `total` in blocks; in 1/65536 units for blank,
    format and close);
  - `note`.

## Audio offsets: writing and verifying

Drives do not put audio exactly where they are told, and do not read it
back exactly from where they are asked. Both errors are a constant number of
samples (1 sample = 4 bytes, 588 per sector):

- The **read offset** is listed per drive by AccurateRip. A rip corrected
  for it is sample-exact.
- The **write offset** `W` is the shift an offset-corrected rip finds on a
  disc the drive burned without correction (negative: the audio is early).
  DAE Features lists write offsets per drive.

**`--write-offset N|auto`** corrects it. `auto` takes the value from the
drive database (`write_offset`, see [DB.md](DB.md)); a drive without one is
refused with a message. Audio is then sent shifted the standard way:

- sample `n + W` of the source is sent in place of sample `n`;
- past the ends of the audio, zeros are sent. With `W = -6` the audio starts
  with 6 zero samples and the last 6 samples of the session are left out;
- session at once shifts the session's audio as one stream, across track
  boundaries; track at once shifts each track on its own, because the drive
  writes a gap between tracks;
- data tracks are never shifted.

**Verification** compares audio sample-exact at the shift where it matches:

1. The expected shift of the raw read is the read offset, plus the drive's
   write offset, minus the correction applied. `--read-offset N|auto`
   (default `auto`, from the drive database) gives the read offset.
2. The shift is searched within 3000 samples of that, on an informative
   block (not silence) of the first audio track, then every block is
   compared at the shift found. Samples the shift moves past the ends are
   not compared and are counted (`edge_samples`).
3. The report (`verify.audio_shift` in JSON, the `Audio:` line in text) gives
   the raw shift and the shift after read-offset correction. 0 after
   correction means an offset-corrected rip is sample-exact. Anything else
   is named in a note with the `--write-offset` that would fix it.

**A raw verify on the burning drive cannot see a write offset.** A drive
reads its own uncorrected burn back at its read offset plus its write
offset, and on many drives these cancel. The raw comparison then passes
although every offset-corrected rip of the disc, on any drive, is off. Only
the read-offset-corrected comparison shows it, which is why verify applies
the read offset.

Measured on an ASUS BW-16D1HT, firmware 3.10 (2026-12-22): an audio CD-R
burned session-at-once without write offset correction verified
byte-for-byte raw. Ripped with read offset +6, the audio was identical to
the source at a shift of **-6 samples**: the drive's write offset is -6 (as
DAE Features lists for firmware 1.01), and its read and write offsets cancel
on a raw read. `--write-offset auto` uses -6 for this drive.

## Library use

- `drivesalvage_burn` is the engine:
  - `probe::probe`, `plan::plan`, `exec::burn`, `exec::blank`,
    `exec::format` and `verify::verify`;
  - `program::from_image` for images, `program::StreamData` for a folder or
    an ISO stream.
- `drivesalvage::burn` is the command: `parse`, `check_on` (read-only plan),
  `confirm` and `write_on` (the write, given a stop flag and an event sink).
- `api::run` routes `burn` for the desktop app.

## Testing

- **Writable virtual recorder.** `crates/vdrive/src/recorder` emulates
  CD-R/RW, DVD±R (DL), DVD±RW, DVD-RAM and BD-R/RE. `cargo test -p
  drivesalvage-burn` runs every write path against it through the
  allow-listed mock transport. The paths covered are TAO, SAO (mixed mode,
  CD-TEXT, catalog, ISRC), DVD-R incremental and DAO, DVD+R, BD-R, random
  writable, blank, format, simulation, multisession, stopping, faults (write
  error, under-run with and without BUFE, tray opened, OPC failure) and
  refusals. A folder is mastered and verified, and a corrupted block is
  traced to its file.
- **Recorder alone.** `cargo test -p drivesalvage-vdrive --test recorder`
  checks the recorder against the MMC reply parsers and with a loop of
  hostile CDBs.
- **Allow-list.** `cargo test -p drivesalvage-transport allow_burn` checks
  the burn allow-list. Every write is refused before I/O under every policy
  but WriteMedium, and hostile CDBs are fuzzed.
- **Saved discs.** `drivesalvage_vdrive::recorder::save` writes what a
  recorder holds as `BASE.json` (state, catalog, ISRC, decoded CD-TEXT),
  `BASE.iso` (user data) and for a CD `BASE.cue`/`BASE.bin` (raw sectors with
  the burned tracks, gaps, flags, catalog, ISRC, CD-TEXT titles and
  sessions). The burn tests open the saved cue sheet with the formats crate
  and compare every track address, the audio and the data with the source.

### Through the kernel, with other burners as oracles

`drivesalvage vdrive mount --recorder MEDIA --save BASE` serves the recorder
as a real `/dev/srN` through vhba (see [VDRIVE.md](VDRIVE.md#writable-recorders)),
so `burn` runs over SG_IO exactly as on a real drive, and independent
burners can write to the same emulation. `scripts/vtest/burntest.sh` runs
the matrix and checks each burn three ways: the verify pass, a read back
through the kernel after the tray is reloaded, and the saved disc:

```sh
DRIVESALVAGE=target/release/drivesalvage scripts/vtest/burntest.sh [WORKDIR]
```

| Case | Burner | Checked with |
|---|---|---|
| CD-R TAO data, DVD+R, DVD-R DAO, BD-R, BD-RE | `drivesalvage burn` | verify, `dd` through the kernel, `cd-info` (CD), saved ISO, saved state |
| CD-R SAO, 3 audio tracks, CD-TEXT, catalog, ISRC | `drivesalvage burn` | verify, `cd-info` CD-TEXT and MCN, `cdparanoia` bit-exact rip, saved CUE/BIN |
| Simulation, multisession append, Ctrl-C | `drivesalvage burn` | disc still blank, two sessions in the saved cue, defined state after the stop |
| CD-R TAO data | `wodim -tao` | `dd` through the kernel, saved ISO |
| CD-R, DVD+R, BD-R data | `xorriso -as cdrecord` (libburn) | the same |
| DVD+R data | `growisofs -Z` | the same |
| CD-R SAO audio with CD-TEXT | `cdrdao write` | `cd-info` CD-TEXT, saved BIN and CUE |

Result on the developers' test PC (Ubuntu 26.04), 2026-12-22: all 59 checks pass. Every device is
checked to be a `DSTEST VIRTUAL RECORDER` before anything is written.
`DRIVESALVAGE_VDRIVE_TRACE=1` logs every command the recorder gets, with its
status and sense, and parameter lists of up to 256 bytes (the script keeps
the log as `WORKDIR/CASE.fulltrace`).

The other burners found emulation gaps that in-process tests could not,
because each burner drives a recorder its own way. Each was checked against
MMC-3 and fixed in the recorder:

- A track-at-once track is complete after SYNCHRONIZE CACHE (the forced
  under-run of MMC-3 5.39). wodim writes, flushes and closes the session
  without a CLOSE TRACK.
- Writes go to whichever open track has that next writable address, so a
  track reserved with RESERVE TRACK is writable. libburn reserves first on
  DVD+R and BD-R.
- READ TRACK INFORMATION of track FFh (the invisible or incomplete track) on
  every medium, not only CD.
- MODE SELECT accepts a block descriptor (cdrecord sets 2048-byte blocks
  after a burn), and page 05h's Link Size and Host Application Code are
  changeable (libburn and growisofs send 0).
- READ TOC honours the starting track, so AAh returns the lead-out alone.
  This is how the kernel's `CDROMREADTOCENTRY` finds it.
- 10-byte commands padded to 12 bytes (ATAPI packets, sent by libcdio) are
  accepted.
- The CD Mastering feature reports R-W sub-channel recording, which cdrdao
  needs before it writes CD-TEXT.
- READ SUB-CHANNEL returns the catalog number and ISRCs.
- BLANK refuses reserved bits. udev's ATA PASS-THROUGH (12) uses the same
  opcode A1h and would otherwise have blanked a CD-RW while the drive was
  being probed.

As on a real drive, the kernel keeps the capacity it read when the disc was
inserted. Eject and reload (`eject DEV; eject -t DEV`) before mounting or
`dd`-ing a disc you have just burned; growisofs does this itself.

## Hardware validation checklist (BW-16D1HT or similar)

Burned on a real drive so far (2026-12-22, [HWTEST.md](HWTEST.md#real-cd-test-2026-12-22)):
one CD-R in two sessions. Session 1: audio, session at once, `--multisession`,
16x, with CD-TEXT, 171,345 blocks. Session 2: data, track at once with
`--append-at` and `--ecc`, finalized, 176,757 blocks. Both burns verified.
DVD and BD media, rewritable media and stopping a burn have not been tried
on a real drive yet. The following points are this implementation's reading
of the standards. Each one not covered by that CD-R needs a real disc to
confirm:

1. **Cue sheet times in binary**, not BCD (`cue.rs`). A BCD-expecting
   drive rejects the cue sheet (ILLEGAL REQUEST) or writes wrong gaps.
2. **CD-TEXT** uses lead-in DATA FORM 41h, four 18-byte packs per 96-byte
   block, six bits per byte (MMC-3 Annex J). The 8Fh size-information pack
   follows public format descriptions. Read it back with `cdrdao read-toc` or
   `cd-info` as black-box oracles.
3. **Finalize codes:** CLOSE TRACK/SESSION function 05h (DVD+R) and 06h
   (BD-R).
4. **DVD-R disc at once** (RESERVE TRACK, then SYNCHRONIZE CACHE) and
   **incremental** (Write Type 0).
5. **BUFE and Test Write** in page 05h's changeable mask on this drive.
6. **DVD+RW / BD-RE FORMAT UNIT** with types 26h / 30h, Immed, and polling.
   Check whether a DVD+RW background format needs a CLOSE after writing.
7. **Write speeds** (GET PERFORMANCE type 03h) and SET STREAMING for writing.
8. **Audio byte order:** audio is sent exactly as the BIN stores it (as
   READ CD returns it). Check that the burned disc plays at the right pitch,
   not as noise.
9. **Simulation of multi-track TAO.** The simulated next address is taken as
   the previous end + 152.

Public reports on the ASUS BW-16D1HT, the drive used for development
(collected 2026-12-22), add these points for that drive:

- **Write modes.** TAO, SAO, DAO, packet, RAW16 and RAW96 were reported for
  firmware 1.01 by wodim and Alcohol's drive database
  ([wodim report](https://askubuntu.com/questions/1022644/blank-cds-are-not-correctly-idd),
  [Alcohol](https://support.alcohol-soft.com/drivesupport.php?B1=Search&VendorName=ASUS&devicename=)).
  `burn` never assumes them. It reads them from GET CONFIGURATION, and step 0
  prints what firmware 3.10 offers. CD-TEXT recording on this model is
  unconfirmed publicly, which is what step 2 checks.
- **Blank CDs and READ TOC.** wodim mis-identified blank CDs on this model
  and got INVALID FIELD from READ TOC (same wodim report). `burn` does not send
  READ TOC. It takes the disc state from READ DISC INFORMATION and READ TRACK
  INFORMATION. The virtual recorder also refuses READ TOC on a blank disc
  (INVALID FIELD), and the probe and burns pass against it through the
  kernel.
- **Speed.** The advertised maximum write speeds are CD-R 48x, DVD±R 16x,
  DVD±R DL 8x, BD-R 16x, BD-R DL 12x and BD-RE 2x
  ([ASUS specifications](https://www.asus.com/motherboards-components/optical-drives/internal-blu-ray-drive/bw16d1ht/techspec/)).
  A 50 GB BD-R DL burned successfully with growisofs at an explicit 2x on
  firmware 3.10
  ([report](https://superuser.com/questions/462782/growisofs-warnings-when-writing-to-blu-ray-dual-layer-discs)).
  For these validation burns, set a conservative `--speed` rather than the
  default `max`: 16x CD-R, 8x DVD±R, 4x DVD±R DL, 4x BD-R, 2x BD-R DL. The
  verify pass afterwards then tells you about the disc, not the speed.
- **Audio write offset.** -6 samples were reported for firmware 1.01
  ([DAE Features](https://www.daefeatures.co.uk/search/3)) and measured on
  firmware 3.10 (see "Audio offsets" above). The read offset is +6
  ([AccurateRip](https://www.accuraterip.com/driveoffsets.htm)). Burn audio
  with `--write-offset auto` (or `-6`).
- **Desktop automount** can open the burner while it is in use
  ([ArchWiki](https://wiki.archlinux.org/index.php/Optical_disc_drive)).
  During these tests keep udisks off the drive with a rule such as
  `SUBSYSTEM=="block", ENV{ID_MODEL}=="BW-16D1HT*", ENV{UDISKS_AUTO}="0"` in
  `/etc/udev/rules.d/`, or close the file manager.

Set up once on the machine with the drive. `$DS` is the built binary, for
example from `cargo build --release -p drivesalvage`. Use the drive's
`/dev/srN` and keep the identity the dry run prints:

```sh
DS=./target/release/drivesalvage
DEV=/dev/sr0
W=$(mktemp -d)
# Test sources (generated): a data folder, its ISO, a 3-track audio CUE/BIN with CD-TEXT.
mkdir -p $W/data/sub && head -c 50000000 /dev/urandom > $W/data/big.bin && echo hello > $W/data/sub/a.txt
$DS master $W/data -o $W/data.iso -J -R
python3 - "$W" <<'EOF'
import math, struct, sys, os
w = sys.argv[1]
with open(os.path.join(w, "audio.bin"), "wb") as f:
    for tr, hz in enumerate((440, 554, 659)):
        for n in range(44100 * 20):
            v = int(12000 * math.sin(2 * math.pi * hz * n / 44100))
            f.write(struct.pack("<hh", v, v))
sec = 44100 * 20 * 4 // 2352
open(os.path.join(w, "audio.cue"), "w").write(
    'CATALOG 0000000000000\nTITLE "drivesalvage test"\nPERFORMER "generated"\n'
    'FILE "audio.bin" BINARY\n' + "".join(
        f'  TRACK {i+1:02d} AUDIO\n    TITLE "tone {i+1}"\n    INDEX 01 {sec*i//4500:02d}:{sec*i//75%60:02d}:{sec*i%75:02d}\n'
        for i in range(3)))
EOF
```

Run these one disc at a time. After each burn, the result line must say
`verified`:

```sh
# 0. What the drive reports (no disc, then each blank disc).
$DS burn $DEV --info

# 1. CD-R, data, track at once (dry run first, then the burn).
$DS burn $DEV $W/data.iso --mode tao
$DS burn $DEV $W/data.iso --mode tao --speed 16x --write --confirm '<IDENTITY>'
eject $DEV; eject -t $DEV          # the kernel reads the new capacity
cmp <(dd if=$DEV bs=2048 count=$(( $(stat -c %s $W/data.iso) / 2048 )) iflag=direct status=none) $W/data.iso

# 2. CD-R, audio with CD-TEXT, session at once; then check CD-TEXT and pitch.
$DS burn $DEV $W/audio.cue --write --confirm '<IDENTITY>'
eject $DEV; eject -t $DEV
cd-info --no-device-info --no-cddb -C $DEV | grep -i -A3 -e 'CD-TEXT' -e 'MCN'   # black-box oracle
# Play track 1 (440 Hz tone) in any player.

# 3. CD-R simulation (nothing recorded; --info shows the disc still blank).
$DS burn $DEV $W/audio.cue --simulate --write --confirm '<IDENTITY>'
$DS burn $DEV --info

# 4. CD-R multisession: the first session, then append at the NWA --info shows.
$DS burn $DEV $W/data.iso --mode tao --multisession --write --confirm '<IDENTITY>'
$DS burn $DEV --info
#    (master a second ISO for that LBA with an external tool, then:)
#    $DS burn $DEV second.iso --append-at <NWA> --write --confirm '<IDENTITY>'

# 5. DVD+R (or DVD-R): finalize; then DVD-R disc at once.
$DS burn $DEV $W/data --write --confirm '<IDENTITY>' -J -R
$DS burn $DEV $W/data.iso --mode sao --write --confirm '<IDENTITY>'     # DVD-R only

# 6. BD-R if available: finalize (function 06h), at a set speed.
$DS burn $DEV $W/data.iso --speed 4x --write --confirm '<IDENTITY>'

# 7. Rewritable media if available: blank / format, then overwrite.
$DS burn $DEV --blank quick --erase --write --confirm '<IDENTITY>'      # CD-RW / DVD-RW
$DS burn $DEV --format --erase --write --confirm '<IDENTITY>'           # DVD+RW / BD-RE
$DS burn $DEV $W/data.iso --erase --write --confirm '<IDENTITY>'

# 8. Stop handling: start a DVD+R/BD-R burn and press Ctrl-C half way;
#    the result must say "stopped", exit 130, and --info shows an appendable disc.

# 9. The burned discs read back with the read path too:
$DS optical identify $DEV
```

Record for each step: the medium, the result line, `--json` if anything
failed, and `dmesg | tail` for any SCSI error. If a step is refused with
ILLEGAL REQUEST, note the sense: it points at one of the checklist items above.
