<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Archiving a box of discs (`archive`)

`drivesalvage archive` backs up disc after disc into one **library**: a
folder with one sub-folder per disc and a searchable **catalogue**. You
insert a disc, close the tray, and the batch does the rest: it identifies
the disc, checks whether the library already has it, backs it up, verifies
and extracts its files, catalogues it and opens the tray for the next one.
The desktop app's **Disc library** page runs the same engine
([HANDBOOK.md](HANDBOOK.md#archiving-a-box-of-discs)).

Nothing is written to a disc. The batch sends the same read-only commands
as a disc backup, plus the tray commands described under
[Ejecting](#ejecting).

## Quick start

```sh
# Archive discs until you press Ctrl-C (or nothing is inserted for 10 min).
drivesalvage archive run --drive /dev/sr0 --library ~/Discs --wait 600

# What is in it, and what needs another pass?
drivesalvage archive list ~/Discs
drivesalvage archive list ~/Discs --retry

# Read the damaged ones again, in this or another drive.
drivesalvage archive retry --drive /dev/sr1 --library ~/Discs

# Three drives at once, one library; stop after 50 discs.
drivesalvage archive run --drive /dev/sr0 --drive /dev/sr1 --drive /dev/sr2 \
    --library ~/Discs --max-discs 50 --name "Attic box 3"

# Settings for a kind of box, kept in the library.
drivesalvage archive preset save ~/Discs "Scratched CDs" --passes 7 --minutes 60
drivesalvage archive run --drive /dev/sr0 --library ~/Discs --preset "Scratched CDs"

# What did the last batches do?
drivesalvage archive batches ~/Discs
drivesalvage archive batch show ~/Discs 20261222-101500

# Find things.
drivesalvage archive search ~/Discs lofoten 2004 --type photo
drivesalvage archive duplicates ~/Discs
drivesalvage archive show ~/Discs 3f2a9c

# An offline index to browse (open html/index.html in any browser).
drivesalvage archive export ~/Discs --html ~/Discs/html
```

Every command has `--json`; `run` and `retry` also have
`--progress jsonl` (below). The library functions are
`drivesalvage::api::archive_batch` (the batch) and the
`drivesalvage-archive` crate (catalogue, search, duplicates, export).

## One disc, step by step

1. **Wait for a disc.** The drive is polled with TEST UNIT READY (MMC-6
   sense 02/3A: no medium, 02/04: becoming ready, 06/28: medium changed).
   After a disc is done the batch waits for a *different* one: the tray
   must open, or the table of contents must change.
2. **Identify.** The drive report (as `optical identify`), the table of
   contents, the ISO 9660 primary volume descriptor (sector 16, ECMA-119
   8.4) and a SHA-256 of the first 512 sectors (1 MiB) of the first data
   track. Only READ (10) is used here; it stops at the first sector that
   fails, so a damaged disc is still recognised.
3. **Copy protection?** See [Copy protection](#copy-protection).
4. **Already in the library?** See [Identity](#identity-and-duplicates).
5. **Back up** into `disc.dsr` in the disc's folder: one fast forward pass,
   then retries of the sectors that failed, for at most `--passes` passes
   and `--minutes` minutes (the time budget). CDs are read raw (2352-byte
   sectors), DVDs and Blu-ray discs in 2048-byte sectors, each session of
   a multi-session CD on its own, as the Disc backup page does.
6. **Eject**, so the next disc can go in while this one is finished.
7. **Export** the image (ISO; BIN/CUE for a CD; CloneCD for a multi-session
   CD), its map and SHA-256; list the files (`file-report.json`) and
   extract the intact ones into `files/` (`extract-report.json`); then
   re-hash every extracted file against the image.
8. **Catalogue** it: sizes, dates, kinds, SHA-256 of every file and up to
   six photo thumbnails.

A disc ends in one of three states:

| State | Meaning |
|---|---|
| `complete` | every sector read, every file intact |
| `damaged` | unreadable sectors or damaged files after all passes |
| `interrupted` | the time budget ran out, the batch was stopped mid-read, or the run was cut off |

`damaged` and `interrupted` discs are on the **"needs another pass"**
list. `archive retry` accepts only discs from that list (or the one given
with `--disc ID`) and ejects any other disc. Their project keeps every
earlier read, so a retry only reads what is still missing, in any drive,
and reads from all drives are merged.

An audio CD (no data tracks) is read in one pass and saved as BIN/CUE.
Audio sectors carry no checksum, so no read of them can be verified; the
disc counts as complete when every sector was returned by the drive. For a
secure rip with AccurateRip use `audio` ([AUDIO.md](AUDIO.md)).

## Several drives at once

Give `--drive` once per drive, or `--drives all` for every optical drive
(`--drive-vendor V` keeps those whose INQUIRY vendor is V). Each drive
has a worker of its own that waits for a disc, identifies, reads and
ejects it; you feed each drive as it opens. All drives share one library,
one lock and one catalogue:

* Decisions are made one disc at a time: the same disc inserted in two
  drives at the same moment is read once. The second drive skips it
  ("being read in /dev/sr0 right now") and ejects it; it counts as a
  duplicate. With `--duplicates copy` both are read, into two folders.
* Catalogue writes are serialized, so no index row is lost.
* A damaged disc in one drive only holds up that drive.
* `--max-failures N` (default 3): a drive whose discs fail to load or read
  N times in a row stops and **needs attention** (a dirty lens, a drive
  that stopped answering); the other drives go on. Blank discs and discs
  skipped as duplicates do not count. 0 never stops a drive.
* `--max-discs N` counts discs of all drives together; `--wait SECONDS`
  ends each drive that gets no new disc for that long.

In text mode each line starts with the drive (`sr1: `); every JSONL line
has a `drive` field.

## Presets

A preset is a named set of batch settings kept in the library
(`LIB/presets.json`): read passes and `optical read` options (retry
strategy, drive state), the time budget, duplicates, extraction,
ejecting, sound, the limits and the protection policy. Names are matched
without regard to case.

```sh
drivesalvage archive preset save LIB NAME [RUN OPTIONS] [--description TEXT] [--force]
drivesalvage archive preset list LIB
drivesalvage archive preset show LIB NAME
drivesalvage archive preset delete LIB NAME
drivesalvage archive run --preset NAME ...   # options given here override it
```

`preset save` checks the settings as `run` would and refuses an empty
preset; `--force` replaces one of the same name. The app's **Preset** row
fills the page from a preset and **Save as Preset** stores the page's
settings.

## Batch reports

Every `run` and `retry` writes a report into `LIB/batches/`:
`ID.json` (for programs), `ID.txt` and `ID.html` (to read; plain HTML,
no scripts). The id is the start time (`20261222-101500`, `-2` for a
second batch in the same second). It is written after every disc, so a
batch that is cut off still has a report up to its last disc.

A report holds the batch's name and notes, its preset and settings, start
and end time and why it ended, the software version, every drive used
(vendor, model, firmware, serial number when the drive has one, its
discs, and why it needs attention), and one line per disc: its outcome,
drive, id, folder, the image file and its SHA-256, the copy-protection
check and the time it took. Outcomes:

| Outcome | Meaning |
|---|---|
| `done` | archived, complete |
| `done-with-errors` | archived, unreadable sectors or damaged files remain |
| `needs-another-pass` | the time budget ran out or the batch stopped mid-read |
| `failed` | could not be loaded or read (counts toward `--max-failures`) |
| `refused` | copy-protected and `--protection skip` |
| `duplicate` | already in the library, or being read in another drive |
| `skipped` | blank, or not on the retry list |

`archive batches LIB` lists the reports; `archive batch show LIB ID`
prints one (`--json` for the JSON). The app shows the report when a batch
ends, and lists past ones under **Batch Reports**.

## Copy protection

At intake each disc is checked with standard information only:

* **DVD**: READ DISC STRUCTURE (MMC-6 6.22, format 01h, copyright
  information). Its copy-protection system type says CSS/CPPM (01h),
  CPRM (02h) or none (00h); the region byte is recorded with it.
* **Blu-ray**: an `AACS` directory in the disc's UDF (or ISO 9660) file
  system means AACS.
* **CD**: CSS, CPRM and AACS do not exist on CDs: not protected.

The result (`protected`, `not-protected`, `unknown`, with the system and
how it was found) goes into the disc's record (`archive show`), the
catalogue and the batch report. A drive that refuses the command, or a
file system that cannot be read, gives `unknown`; an uncertain check
never stops a batch.

`--protection copy` (default) archives a protected disc like any other:
the image is a copy of the sectors as the drive returns them, still
encrypted where the disc is. `--protection skip` records it as refused,
ejects it and goes on. **drivesalvage never decrypts** CSS, CPRM, AACS or
BD+, holds no keys and does not work around any protection.

## Stopping and resuming

Ctrl-C (or **Stop Batch** in the app) stops between steps and inside a
read; the disc's project keeps what was read and the disc is marked
`interrupted`. Insert it again (with `run` or `retry`) and the read
continues where it stopped. A disc is listed in the catalogue from the
moment its folder is created, so a run cut off by a crash or a power loss
leaves it on the "needs another pass" list as well.

Only one program works on a library at a time: `catalogue/lock` holds the
process id; a lock whose process is gone is taken over.

## Identity and duplicates

A disc's **fingerprint** is the SHA-256 of its layout (medium, capacity,
track starts and types, session lead-outs, volume identifier, volume set,
creation and modification dates and the volume size) and of the first
1 MiB of data. Two fingerprints are the same disc when the layout matches
and the data hashes match (or one of them could not be read completely).

The disc's **id** is the first 12 hexadecimal digits of the fingerprint;
a second copy of the same disc gets `ID-2`, `ID-3`.

What happens to a disc that is already in the library (`--duplicates`):

| Choice | Already complete | Still needs a pass |
|---|---|---|
| `auto` (default) | skipped and ejected | read again into the same project |
| `skip` | skipped | skipped |
| `copy` | archived again, separately | read again into the same project |

Duplicate **files** across different discs are found by their SHA-256:
`archive duplicates` lists discs archived more than once and every file
that is on several discs, with the space they take more than once.

## The library

```
LIB/
  library.json                  marks the folder as a library
  HOLIDAY_2004-20261222-193741/ one folder per disc (the Disc backup layout)
    archive-disc.json           the disc's record: the source of truth
    disc.dsr/                   the recovery project (every read)
    HOLIDAY_2004.iso, .map      or .cue/.bin/.bin.map, or .ccd/.img/.sub
    HOLIDAY_2004.sha256
    file-report.json            every file and its status
    files/                      the extracted files
    extract-report.json
    worklog.jsonl, worklog.txt  the work log (as the desktop app writes it)
  catalogue/
    index.json                  one row per disc
    discs/ID.json               one entry per disc: the record and its files
    thumbs/ID/*.png             photo thumbnails
    batch.jsonl                 one line per disc of every batch
    lock
  batches/
    ID.json, ID.txt, ID.html    one report per batch
  presets.json                  the library's presets
  html/                         an exported index (optional)
```

Everything in `catalogue/` is derived from the disc folders.
`archive rebuild LIB` writes it again from them (and removes entries of
folders that are gone); the result is identical to the catalogue it
replaces. `--rehash` hashes every extracted file again instead of reusing
the hashes of files whose size did not change.

Every file is written to a temporary name, synced and renamed, so an
interruption leaves the old file or the new one, never half of one. A
folder that is not a library and not empty is refused.

## Search, notes and export

* `archive search LIB WORDS...` matches every word against the disc's
  label, title, notes, volume names and dates, and against file paths and
  dates. A disc that matches by itself is listed whole; otherwise the
  matching files are listed. `--type photo|video|audio|document|other`
  keeps files of one kind (by extension).
* `archive note LIB ID TEXT` adds a line to the disc's notes;
  `--title TITLE` names it ("Grandma's photos"), `--clear` removes the
  notes. Notes and titles are searched and shown everywhere.
* `archive export LIB --html DIR` writes a static, offline `index.html`
  (plain HTML and CSS with a small inline filter script, no network) with
  the thumbnails; placed directly inside the library (`LIB/html`), its
  file links open the extracted files. `--csv FILE` writes one row per
  file (RFC 4180). An existing, non-empty folder or file is refused
  unless `--force`.

## Progress lines (`--progress jsonl`)

One JSON object per line on standard output; the summary is the last line
(`"type":"result"`). The read lines are those of `optical read` with an
`id` added ([PROGRESS.md](PROGRESS.md)). Every line has `drive`: the
drive's path for a drive's line, `null` for the batch's own lines
(`batch_started`, `batch_ended`, `result`). Lines of different drives are
interleaved.

| `type` | Fields |
|---|---|
| `batch_started` | `batch` (its id), `name`, `kind` (`run`, `retry`), `drives` |
| `drive_found` | `vendor`, `model`, `firmware`, `serial` (once per drive) |
| `waiting` | `state` in plain words: "no disc", "tray open", "disc spinning up", "take the finished disc out", ... |
| `disc` | `label`, `medium`, `profile`, `bytes`, `sectors`, `sessions` (`[start, end)` pairs), `passes` |
| `decision` | `id`, `action` (`new`, `copy`, `improve`), `matched`, `reason`, `folder` |
| `step` | `id`, `step` ("Read disc", "Merge samples", "Export ISO", ...) |
| `pass_start`, `progress`, `failed`, `pass_end` | as `optical read`, plus `id` |
| `disc_done` | `id`, `label`, `folder`, `state`, `verdict`, `files` |
| `protection` | `label`, `status` (`protected`, `not-protected`, `unknown`), `system`, `how`, `refused` |
| `refused` | `label`, `id`, `reason` (`--protection skip`) |
| `skipped` | `label`, `matched`, `reason`, `outcome` (`duplicate`, `skipped`) |
| `ejected` / `eject_failed` | `how` / `error` |
| `disc_failed` | `label`, `error` (the batch goes on) |
| `names` | `id`, `status` (`named`, `needs-a-name`, `not-found`), `title`, `matches`, `error` (`--names`) |
| `loader` | `op` (`load`, `unload`), `kind`, `error`, `needs_person` (`--loader`) |
| `attention` | `reason`: the drive stopped and needs a person |
| `drive_done` | `reason`, `attention`: the drive's part of the batch ended |
| `batch_ended` | see below |
| `result` | `library`, `batch`, `report`, `archived`, `skipped`, `failed`, `refused`, `drives`, `ended`, `needs_another_pass` |

### The `batch_ended` event

The last line before `result`, once per batch, also when the batch was
stopped. It is a stable interface for alerts and other programs:
`event_version` is raised only when a field changes meaning or goes away;
new fields may be added.

```json
{"type":"batch_ended","event_version":1,"drive":null,
 "batch":"20261222-101500","name":"Attic box 3","kind":"run",
 "library":"/home/me/Discs","started":"2026-12-22T10:15:00Z",
 "ended":"2026-12-22T12:40:12Z","reason":"no new disc arrived","discs":12,
 "counts":{"done":9,"done_with_errors":1,"needs_another_pass":0,"failed":1,
           "refused":0,"duplicates":1,"skipped":0},
 "needs_another_pass":["3f2a9c0d1e2b"],
 "attention":[{"drive":"/dev/sr2","reason":"3 discs in a row could not be loaded or read in this drive; ..."}],
 "drives":[{"path":"/dev/sr0","name":"VENDOR MODEL","discs":6}],
 "report":"/home/me/Discs/batches/20261222-101500.json",
 "report_html":"/home/me/Discs/batches/20261222-101500.html",
 "software":"drivesalvage 0.9.0"}
```

`reason` is in plain words ("stopped", "50 discs done", "no new disc
arrived", "every drive needs attention"). `discs` is the sum of `counts`.
`needs_another_pass` lists the library's discs on that list now (not only
this batch's). In Rust the same object is
`drivesalvage::archive::engine::batch_ended_json`, and the event is
`BatchEvent::BatchEnded`.

## The desktop and the drive

A desktop that automounts discs or opens audio CDs holds the drive, and
reads can fail with "busy". `archive run` warns when it sees that (mounts of
the drive and programs with it open). `--release-desktop` asks udisks and
gvfs to let go first, the way the file manager's unmount button does; it
never kills programs. See [SAFETY.md](SAFETY.md#desktop-services-holding-a-drive---release-desktop-opt-in).

## Ejecting

After the read the batch opens the tray with the kernel's `CDROMEJECT`
ioctl on the block device, which sends ALLOW MEDIUM REMOVAL and START STOP
UNIT (LoEj). When a desktop helper (udev's `cdrom_id`, udisks) keeps the
medium locked, the drive refuses with 05/53/02 (medium removal prevented)
and the tray stays shut; then util-linux `eject` is run, which releases
the lock first. If both fail, the batch says so and waits for you to open
the tray. `--no-eject` leaves the tray alone: take the disc out by hand.
See [SAFETY.md](SAFETY.md#batch-archiving-archive).

## Checking the library (`archive check`)

Disks and USB drives decay too. `archive check` reads every archived image
and extracted file again and compares it with the SHA-256 recorded when the
disc was archived; it reports files that **changed** (bit rot, or edited by
hand), went **missing** or **cannot be read**. It only reads, unless you ask
for a repair or for ECC data.

```sh
drivesalvage archive check ~/DiscLibrary                       # everything
drivesalvage archive check ~/DiscLibrary --older-than 30 --sample 50
drivesalvage archive check ~/DiscLibrary --disc 1e16a8 --repair
drivesalvage archive check ~/DiscLibrary --create-ecc --redundancy normal
```

* `--older-than DAYS` checks only discs not checked in that many days;
  `--sample N` at most N discs, those checked longest ago first. Together
  they spread a large library over several runs.
* Images with error-correction data (`IMAGE.ecc` or an augmented image,
  [ECC.md](ECC.md)) are also verified against it. `--repair` repairs a
  damaged one into a new file next to it (`NAME.repaired.EXT`), so you can
  compare before replacing anything; `--in-place --force` repairs the image
  itself, holding the library lock.
* `--create-ecc` makes `IMAGE.ecc` for images that have none, only after
  their hash checked out.
* Ctrl-C stops after the current file; the next run goes on where it
  stopped (`--restart` starts over). The state is in
  `catalogue/check-state.json`.
* Each disc's last check is kept in its folder (`archive-check.json`: when,
  the result, the files involved), so a later run knows what is due.
* `--alert` sends a `disc-attention` alert per disc with problems
  ([ALERTS.md](ALERTS.md)). Exit code 1 means something did not match or the
  check was stopped.

In the app: **Disc library → Check Library…**, with *Only discs not checked
in 30 days*, *Repair damaged images into a copy* and *Add error-correction
data*.

### Checking on a schedule (optional)

The package installs a systemd **user** timer that is not enabled. It runs
`archive check LIB --older-than 30 --sample 50 --alert` once a week, at low
I/O priority. To switch it on for a library:

```sh
systemctl --user enable --now "drivesalvage-library-check@$(systemd-escape --path ~/DiscLibrary).timer"
```

`systemctl --user disable --now` with the same name switches it off again.
The same from drivesalvage: `drivesalvage service library-check ~/DiscLibrary
on|off|status`, or the Disc library page's *Check the library every week*
switch.

## Alerts, names and the background service

* `--alert` sends alerts with your alert settings ([ALERTS.md](ALERTS.md)):
  a disc archived (with errors), a protected disc refused, a drive that
  needs attention, all drives idle, little free space (checked between
  discs), a loader problem, and the batch completed. The desktop app's
  batches always pass it.
* `--names` names audio CDs from MusicBrainz after they are archived
  (online, opt-in; [AUDIO.md](AUDIO.md)). An unattended batch never asks:
  a disc with several matching releases is marked "needs a name" (`audio
  names --library LIB --review`).
* `--loader SPEC` lets a robot feed the drives ([LOADER.md](LOADER.md)).
* The opt-in background service runs batches when you insert discs, also
  while the app is closed, and the app controls it ([SERVICE.md](SERVICE.md),
  [API.md](API.md)).

## Robot loaders

A disc robot can feed discs to the drives of a batch. drivesalvage has a
simulated robot and a JSON contract for driver programs, but no built-in
driver for any robot model; see [LOADER.md](LOADER.md).

## Testing without a drive

`scripts/vtest/archivetest.sh` runs the whole thing on a DSTEST virtual
drive (vhba) with a vdrive daemon of its own: a photo CD-R, a DVD, a
two-session CD-R burned on a virtual recorder, an audio CD, a duplicate,
a disc with replayed damage that lands on the retry list and is fixed by
`retry`, a stop in the middle of a read and its resume, a disc whose time
budget runs out, `rebuild` (identical index), the HTML export (parsed,
thumbnails present) and CSV. It compares the SHA-256 of every extracted
file with its source. `scripts/vtest/archivemulti.sh` runs three DSTEST
drives at once (a duplicate across two drives, a damaged disc, a DVD
reporting CSS, a drive that goes away, a preset, `--max-discs`) and checks
the catalogue, the batch report and the `batch_ended` line. The unit tests (`cargo test -p drivesalvage-archive`,
`cargo test -p drivesalvage --lib archive`) feed discs to an in-process
virtual drive.

## Limitations

* One batch per library at a time (the lock); use several drives in one
  batch instead of several batches.
* Encrypted video discs are copied as they are: no CSS, AACS, BD+ or CPRM
  decryption, ever. The protection check reads only what the drive and
  the file system report; CPRM on recordable DVDs shows only when the
  drive reports it in the copyright information.
* The fingerprint needs the first data sectors or the volume descriptor to
  tell apart two discs with the same layout; two blank-labelled discs whose
  first 1 MiB is unreadable and whose layout is identical look the same.
  Use `--duplicates copy` for such a box.
* Thumbnails are made for JPEG, PNG and GIF photos the salvage decoders
  can read; other files are catalogued without one.
