<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Drivesalvage GTK app (deprecated): user guide

> **Deprecated.** Since 1.0.0-rc3 the desktop app is `drivesalvage-gui`
> (docs/GUI.md); the package installs it as **Drivesalvage** in the app
> grid. The GTK app described here, `drivesalvage-ui`, is no longer in the
> package. It stays in the source tree, built and tested, for one more
> release candidate as a fallback and will be removed after 1.0.0-rc3. Both
> apps read the same settings, job index and work logs, so jobs started in
> one show up in the other. `drivesalvage-ui --help` and its About dialog
> say the same.

Drivesalvage's GTK app is a GTK4/libadwaita app for Linux. It backs up CDs, DVDs and
Blu-ray discs, rescues failing hard disks, SSDs and USB sticks into images,
inspects and repairs images and builds new ones. It only reads the disc or disk
you are saving; it never writes to it. Everything it does is also a
`drivesalvage` command, and every job keeps a work log.

## Install and start

On Ubuntu 24.04 or later (libadwaita 1.5 or newer):

```sh
sudo apt install libgtk-4-dev libadwaita-1-dev pkg-config udisks2
cargo build --release -p drivesalvage-ui
./target/release/drivesalvage-ui
```

Start it from your desktop session. Reading optical drives needs the `cdrom`
group (the default for desktop users). Reading whole disks needs the `disk`
group or root; SMART data and the disk-rescue options marked *Needs root* need
root.

## The window

The sidebar lists the pages; on a narrow window (a phone, a tiled half screen)
the sidebar becomes its own screen with a back button. The menu (☰, F10) has
Settings, Keyboard Shortcuts, About and Quit. When a job ends the app shows a
message and a desktop notification (Settings → Notify when a job ends).
Closing the window while a job runs asks first.

### Keyboard shortcuts

| Keys | Action |
|---|---|
| Ctrl+1 … Ctrl+9 | The first nine pages in sidebar order: Disc backup, Audio CD, Disc library, Disk rescue, Diagnose, Images, Salvage, Create image, Burn |
| Ctrl+, | Settings |
| Ctrl+O | Open an image (Images page) |
| Ctrl+Return | Start the page's job |
| Ctrl+. | Cancel the page's job |
| F5 | Refresh drives and lists |
| Ctrl+? | Keyboard shortcuts |
| Ctrl+Q | Quit |

## Disc backup

1. Choose a backup folder (remembered).
2. Pick the drive and insert the disc. The disc row shows its label and type.
3. Start Backup.

The first pass reads the whole disc forward; further passes (Read passes, 3 by
default) retry only the sectors that failed. The progress bar, speed and time
left are live, and the **sector map** fills in as the drive reads: green read,
blue read on a retry, grey not tried yet, amber failed with a retry pending,
red unreadable, and on a multi-session CD lilac for the sectors between two
sessions (they hold no data and are not read). Hover a cell for its sector range; the outlined cell is where
the drive is reading.

Each backup gets a job folder with a `.dsr` recovery project (every read is
kept), the image (`LABEL.iso`, or `LABEL.cue`+`LABEL.bin` for CDs), its map, a
SHA-256 file, the file report and, with Extract intact files on, a `files`
folder with every file that was read completely.

When it ends the page shows **Finished** (green), **Finished, with damage**
(amber) or **Stopped** (cancel or error), the verdict, and the file list:

* **Files** shows every file as *Intact*, *Intact (XA)*, *Damaged* (some bytes
  could not be read: how many and where) or *Lost* (its directory could not be
  read). Filter on *Damaged and lost*. Open File / Open Folder open the
  selection.
* **Save Damaged Files…** writes every file, including the damaged ones, into a
  new folder; unreadable bytes are zero-filled and listed next to each file in
  `NAME.damage.json`. A photo or video with a small hole is often still usable.
* **Read Damaged Areas Again** re-reads only the failed sectors of the same
  project. Insert the original disc first; the app checks the disc against the
  project. With several drives, read the disc again in another drive: drives
  fail on different sectors, and every read adds to the same project.
* **Re-export** writes a new image and report from the project without a disc.
* **Open Project…** picks an earlier `.dsr` folder to retry or re-export.

Cancel stops after the current read; the project keeps everything read so far.
The disc is ejected at the end only when every file is intact (Eject when
finished). Eject uses UDisks2 and falls back to the kernel's eject when UDisks2
refuses (for example when the app runs outside the active local session).

Disc types: CDs are read raw (2352-byte sectors). Video CDs and other CD-ROM XA
discs keep data in Mode 2 Form 2 sectors, which a 2048-byte read cannot return;
the app reports such files as *Intact (XA)* when the BIN holds them complete;
the file list and the extraction read the raw sectors directly (`disc files|extract
--raw`). Audio CDs are saved as BIN/CUE. Multi-session CDs are read one session
at a time and saved as a CloneCD image (`LABEL.ccd`, `LABEL.img` and its map,
every sector from the start of the disc, so the gaps between sessions too);
when that export is not possible, as a raw `LABEL.img`. The file list is the
last session's view. Unreadable
sectors outside all files (such as the run-out blocks of a track-at-once CD-R)
are reported but do not make the result damaged.

The verdict line says what was lost in plain words, leaving out zero counts:
"3 files damaged (135.2 kB missing), 66 unreadable sectors"; when retries
helped it shows the change, "80 → 12 unreadable sectors after retries".

**Error correction in a backup.** With *Also create error-correction data* on
(also in Settings, with the redundancy), a backup in which every sector was
read also writes `IMAGE.ecc` next to the image (the BIN for a raw CD). Keep it
on other media: a later, damaged copy can be repaired from it. A backup with
unreadable sectors gets none (the data would protect the holes). When a
project has unreadable sectors, **Repair with ECC…** rebuilds them from
error-correction data made earlier from a good copy (or from the image's
built-in error correction), adds the result to the project and re-exports.

## Audio CD

1. Pick the drive, insert the CD and press **Read Disc**: the tracks with
   their length, pregap and ISRC, CD-TEXT titles, the catalog number (MCN),
   hidden track one audio and the AccurateRip disc ID. Only the table of
   contents, CD-TEXT and the Q sub-channel are read.
2. Choose the folder (remembered), name, mode and format:
   * **Secure** (default): two reads compared, then re-reads of every
     doubtful sector until the reads agree; what stays uncertain is listed
     with its time in the track. As fast as test & copy on a clean disc.
   * **Test & copy**: two reads; a track whose checksums differ is marked.
   * **Burst**: one read; errors are reported, not fixed.
   * FLAC (lossless, remembered) or WAV.
3. **Read offset**: the drive's correction in samples. With *Read offset from
   the drive database* the database's value is used (the row says which and
   that it is seed data); otherwise enter it.
4. **Check with AccurateRip** is off by default. It goes online: the request
   carries the disc's AccurateRip ID (track count and
   checksums of the track layout), no files or audio. **Look up names on
   MusicBrainz** (off by default) keeps the album and track names in
   `NAME.names.json` after the rip; it sends the MusicBrainz disc ID and the
   track offsets.
5. **Rip** (Ctrl+Return). Each track shows its state live (waiting, reading,
   tested, copied, read errors, re-reading) and at the end ok, suspicious
   (with the positions) or test and copy differ, and the AccurateRip
   confidence when it was checked. Cancel keeps nothing.

The rip folder holds one file per track, the whole disc as one file with a
cue sheet, `NAME.log` and `NAME.json` (docs/AUDIO.md). **Verify a Rip…**
re-reads a finished rip's files and compares them with its `NAME.json`.

## Disc library

Archive a box of discs one after another into a library folder with a
searchable catalogue ([ARCHIVE.md](ARCHIVE.md)).

1. Choose the **library folder** (an empty folder starts a new library;
   remembered) and the drive, or **All N drives at once** when there are
   several. **Batch name** is optional and goes into the batch report.
   **Preset** fills the settings below from a preset kept in the library;
   **Save as Preset…** keeps the current settings under a name.
2. Set **Read passes**, **Minutes per disc** (the time budget: a disc that
   needs longer is saved as far as it got and put on the *needs another
   pass* list; 0 for no limit), what to do with **discs already in the
   library** (skip or finish, always skip, archive a copy), **Extract
   files**, **Sound when a disc is done** and **Copy-protected discs**
   (copy as is, or skip and eject; drivesalvage never decrypts). Under
   **Limits**: stop after a number of discs, and how many failed discs in
   a row stop a drive (it then needs attention; the others go on).
3. **Start Batch** (Ctrl+Return). While the batch waits, the page shows
   **Insert the next disc**; reading starts when the tray closes on a disc.
   Each disc shows the progress bar and the live sector map of the Disc
   backup page; when it is done, the tray opens, a sound plays (and a
   desktop notification, when notifications are on) and the disc is added
   to **This batch**: archived, needs another pass, skipped as already in
   the library, or failed, with a button to open its folder.
   With several drives the page shows a **card per drive** instead (its
   model, what it is doing, the disc in it, its progress, or why it needs
   attention) and the batch's totals; the queue says which drive read each
   disc.
4. **Stop Batch** (Ctrl+.) stops after the current step; a disc stopped
   mid-read resumes when inserted again. When the batch ends its **batch
   report** opens: the batch, the drives (vendor, model, firmware, serial),
   and every disc with its outcome, drive and image SHA-256; **Open Report
   Page** opens the HTML copy in the library. **Batch Reports…** (under the
   catalogue) lists every past batch.
5. **Retry Discs That Need Another Pass** accepts only discs from that list
   and reads them again where they failed; other discs are ejected.

The **Catalogue** lists every disc (photo thumbnail, medium, files, size,
dates, state). Search by words (labels, titles, notes, volume names, file
names, dates) and by kind (photos, videos, audio, documents). A disc opens
its details: identity, state and damage, when and with which drive it was
read, its folder, thumbnails, a title and notes you can edit, its audio
tracks or files (activate a file to open its extracted copy), and **Read
Again** for a disc on the retry list. **Duplicates…** lists discs archived
more than once and files on several discs with the space they waste.
**Export HTML Index** writes `LIB/html/index.html` (offline, with
thumbnails and links to the extracted files) and opens it. **Rebuild
Catalogue** writes the catalogue again from the disc folders, after a
folder was moved or deleted by hand.

Each disc's work log (`worklog.jsonl`, `worklog.txt`) is in its folder and
on the Work log page.

**Check Library…** opens the library check ([ARCHIVE.md](ARCHIVE.md),
"Checking the library"): choose *Only discs not checked in 30 days* (on),
*Repair damaged images into a copy* and *Add error-correction data*, then
**Check**. The progress bar counts discs; the result lists every file that
changed, is missing or cannot be read. Cancel stops after the current file;
the next check goes on from there.

The page's batches send alerts with the settings of **Settings → Alerts**
(ntfy, webhook, e-mail; the page shows its own desktop notifications).

**Background** (under the library folder), each off until you switch it on
([SERVICE.md](SERVICE.md)):

* **Keep archiving in the background** enables the background service's
  systemd user unit (`systemctl --user enable --now`) with this library;
  off disables it. While it runs, the page is its client: a batch the
  service runs (because a disc was inserted, or because you pressed
  **Start Batch**) shows on the page as an in-app batch does, with **Stop
  This Drive** on each drive card; **Stop Batch** stops the service's
  batch. With the service off the page runs batches itself.
* **Take in new discs** (only while the service runs): off pauses intake.
* **Name audio CDs from MusicBrainz**: each audio CD is looked up online
  after it is archived ([AUDIO.md](AUDIO.md)); several matches mark it
  *needs a name*.
* **Check the library every week**: the library-check timer of this
  library.

## Disk rescue

Copies a failing disk into an image file, reading the good areas first and
coming back for the hard ones (copy, trim, scrape, retry passes), with a map in
GNU ddrescue format.

* **Source**: the disk list shows model, size, bus, serial and SMART health
  (*good*, *warning*, *failing*, or *unknown* without root). Disks the running
  system uses or that are mounted are marked. You can also rescue an image
  file.
* **Destination**: each rescue gets its own folder (`NAME-DATE`) in the rescue
  folder, with `NAME.img`, `NAME.map`, a case log and a work log. Put it on a
  different disk than the source.
* **Resume an earlier rescue**: pick the folder of a stopped rescue; it
  continues where it stopped (the map says what is left).
* **Options**: *Wait for a disk that disconnects* (USB disks often drop off the
  bus on a bad area; the rescue waits for the same disk, checked by model,
  serial and size, and goes on), *Shorter read timeout* (gives up on a hanging
  read sooner; restored afterwards), retry passes, copy backwards, skip
  scraping, direct reads. The first two need root.
* **Safety checks** run while you choose. They are the checks of
  `drivesalvage image` on the command line: the source is readable, the image
  and map are not on the source disk, nothing is overwritten unless resuming,
  there is free space, the source is not a ZFS pool member, and so on. A red
  check stops the rescue before anything is read. For a disk you must also
  switch on *Allow reading this disk*; *Allow a ZFS pool member* and *Allow an
  unverified destination* override only those two checks.

The progress line shows the phase, what was rescued, unreadable bytes, speed
and time left; the map shows the disk (512-byte sectors, or larger units on big
disks), painted live from the rescue engine's own map updates. Cancel stops after the current read; starting again with the same name
on the same day, or Resume, continues.

## Files

The files of a rescued disk or memory card image (docs/DISKFS.md): FAT,
exFAT, NTFS and ext. Choose the image (raw, VHD or VHDX); its map is found
next to it (or choose one). **Read Files** (Ctrl+Return) reads the partition
table and every file system as a job with a work log; *Search for lost
partitions* also looks for volumes a wiped or damaged table no longer lists
(done anyway when nothing else is found). **Browse the Files** on the Disk
rescue page opens a finished rescue here.

The verdict says in plain words what is there ("7 photos intact, 4 other
files intact, 1 damaged, 1 deleted file can probably be recovered"), the
lines under it which map and partition table were used. The tree has one top
row per volume (partition number, label, file system, size, file count),
then folders first. *Status* is *Intact*, *Damaged*, *Lost* (the file's
record was not rescued) or, with **Show deleted files**, *Deleted,
recoverable* / *partly recoverable* / *overwritten*; the tooltip explains
each. Folders the reader made up for files found without a folder
(`LOST.DIR`, `lost+found-recovered`) are greyed with their own icon. The
search box lists the files whose name contains the text, with their path.
Selecting one intact photo shows a preview.

Select rows (Ctrl or Shift for more; a folder brings everything listed in
it) and **Copy Selected…**, or **Copy Everything…**, into a new or empty
folder: damaged files with zeros in the holes and a `.damage.json`, deleted
ones under `_deleted/` with a `.recovery.json`, overwritten deleted files
left out; several volumes go into `partition-N` folders. **Open Folder**
opens the result.

## Diagnose

Pick a disk or optical drive and press **Diagnose**, or open **Saved
Reports…** (`identify`, `logs`, `optical identify` or `smartctl --json -x`
output of one drive; no drive needed). Only the read-only identify and log
commands are sent; nothing is written and no self-test is started
(docs/DIAGNOSE.md).

The page shows the state (no problem found, degraded, failing, firmware
failure, no disc), the findings worst first, what can be recovered, the next
safe steps with their command lines, what not to do, and the firmware
(revision, update support, the drive database's chipset and audio read
offset, third-party firmware status). **Rescue This Disk…** or **Back Up This
Disc…** opens Disk rescue or Disc backup with the drive selected. A firmware
failure or an empty drive gets no such button: imaging would not help.
**Copy Report** copies it as text.

## Images

Open Image… (Ctrl+O) opens an ISO, BIN/CUE, CloneCD image or a rescued `.img`.
The page shows the layout, the map when one lies next to the image
(`NAME.map`), and the file list with the same statuses as a backup. From here:

* **Extract Intact Files…** copies the intact files into a folder; **Save
  Damaged Files…** (under the list) also writes the damaged ones zero-filled.
* **Convert…** writes another format (ISO, BIN/CUE…). *Repair while
  converting* fixes damaged raw CD sectors with their error-correction data
  where possible and lists every repair.
* **Verify** checks every sector (EDC/ECC of raw CD sectors) and reports what
  does not check out.

**Hashes** lists CRC32, MD5 and SHA-1 of every track the way redump.org
records them; **Check Against DAT…** compares the tracks with a DAT file you
downloaded (Logiqx XML or clrmamepro) and says which game matches, track by
track; nothing is sent over the network (docs/VERIFY.md). **Import redumper
Dump…** turns a redumper `.scram` (with its `.toc`/`.subcode`) into BIN/CUE.
**Convert to** chooses BIN/CUE, ISO, CloneCD, CHD, MDS/MDF or NRG. CHD,
MDS/MDF, NRG, CDI, DMG, VHD, VHDX and ISZ images open directly. **Salvage…**
opens the Salvage page on the image.

## Salvage

Gets what is still usable out of damaged files (docs/SALVAGE.md). Choose an
image; its map is found next to it (or choose one) and says which sectors
could not be read. Results go into a new folder (`NAME-salvage` next to the
image, or choose an empty one); the image and the map are only read.

For every damaged file the page lists how much decodes (a photo's rows before
the damage, and again after a restart marker; the frames of an MP3 or MPEG
file before the damage), with a preview thumbnail (rows that did not decode
are grey) and buttons to open the preview or the **shortened copy**: the part
before the damage, made into a file that ordinary programs open. *Preview
intact photos and media too* also checks the intact ones. *Carve the whole
image with PhotoRec* (on when PhotoRec, package testdisk, is installed) also
finds files the file system no longer lists; files carved from damaged areas
can be corrupt. **Open Folder** and **Open Carved Files** open the results;
`salvage-report.json` has everything.

## Create image

Builds a disc image from a folder: ISO 9660 (level 1–3) with Joliet and Rock
Ridge names, UDF, or a UDF bridge image; optionally bootable with your own BIOS
(El Torito) and UEFI boot images, with a hybrid partition table for USB
sticks. The preview shows the planned layout before anything is written. A
fixed date makes the output byte-for-byte reproducible. Name the image `.iso`,
or `.cue` for BIN/CUE.

## Burn

Writes an image (ISO, CUE/BIN, CloneCD) or a folder to a disc, or an image to
a USB stick or memory card (docs/BURN.md, docs/WRITE-IMAGE.md).

1. Choose what to write to (a disc or a stick), the source and the drive or
   stick. Sticks are listed only when they are removable or on USB and hold no
   file system the running system uses.
2. **Dry Run** asks the drive about itself and the disc (read-only; a stick is
   not opened at all) and shows the plan: the tracks, how many blocks are
   written of how many free, whether the disc is finalized, and for a stick
   every safety check. It ends with the **identity**: the drive's serial number
   and the medium (`KZ3K1234:BD-R`), or the stick's serial number.
3. Writing is off by default. With **Settings › Writing** on, type the
   identity exactly as shown and press **Write…**; one more question, then the
   write runs with live progress and reads the disc or stick back to compare
   (*Read back and compare*). Changing anything after the dry run needs a new
   dry run.

Options: *Test write* (nothing recorded; CD-R/RW and DVD-R/RW), *Erase a
rewritable disc* (needed to blank or overwrite a rewritable disc that holds
data), *Leave the disc appendable* (multisession), *Unmount the stick first*.
Cancel stops between two writes; a stopped burn can leave a disc unusable, and
the result says what state it is in. Writing to a stick needs write access to
it (root or the `disk` group); burning needs the `cdrom` group.

## Error correction

Reed-Solomon error-correction data (docs/ECC.md) for any image, made while it
is still good:

* **Create Error-Correction Data…** writes a separate `.ecc` file. Redundancy
  low, normal (recommended) or high: more repairs bigger scratches and costs
  more space; the row says how much.
* **Image for Burning…** writes a copy of the image with the error-correction
  data built in, as much as fits on the chosen disc.
* **Verify** checks the image block by block against its `.ecc` file (found
  next to the image, or choose one; cleared means the image's own built-in
  data). A rescue or backup map makes its unread areas count as known damage.
* **Repair…** writes a repaired copy and never changes the original.
  **Repair a Recovery Project…** rebuilds a `.dsr` project's unreadable
  sectors as a new pass in the project.

The Details expander shows the full report.

## Virtual drives

Puts a disc image or a recovery project in a virtual optical drive
(`/dev/srN`, through the vhba kernel module; docs/VDRIVE.md): players,
rippers and installers see a real drive. Nothing is written to the image.

* **Virtual drive service**: the per-user daemon that holds the drives. The
  app starts it when needed; Stop removes the drives until its next start,
  which brings them back. **Start at login** enables the systemd user unit
  `drivesalvage-vdrive.service` (shown as not available when the unit file is
  not installed).
* **Put in a Virtual Drive** adds a drive with the chosen image or project.
  For a project, **Replay damage** (off by default) makes its unreadable
  sectors fail again with the captured errors, to try recovery settings
  without wearing the disc; for an image choose a map or sample store.
* Each drive has Change disc, Eject / Close tray and Remove.
* **Open Its Files** opens the data track without a drive (FUSE plus a loop
  mount through UDisks2). The system allows the loop mount only in the active
  desktop session; elsewhere the page says so and how to attach it as root,
  and the data view stays available as a file.

Needs the vhba module and write access to `/dev/vhba_ctl`; the page explains
what is missing when it is not there.

## Drives

Lists optical drives and disks. Select one to see what it is (identity,
features, the inserted disc), its firmware (revision, how it can be updated,
known images in the drive database) and, for disks, SMART health and logs.
**Diagnose…** opens the Diagnose page on it. Reading
identity and SMART data of a disk needs root.

## Work log

Every job (backups, rescues, extracts, conversions, verifies, image creation)
is listed newest first with how it ended. Select one to read its work log: the
commands it ran with their options, every failed read and warning, and the
result. *Only problems* hides the rest. The folder button opens the job folder.
The index is `~/.local/state/drivesalvage/jobs.jsonl`; each job folder holds
`worklog.jsonl` and `worklog.txt`.

## Settings

Saved immediately in `~/.config/drivesalvage/settings.json`.

* **General**: appearance (follow system, light, dark), notifications.
* **Alerts** ([ALERTS.md](ALERTS.md)): desktop notifications, and the
  opt-in ntfy, webhook and e-mail ways with their fields (switching one on is
  refused until its fields are valid; text fields are saved with their
  apply button) and **Send a Test Alert**. Kept in `alerts.json`; passwords
  and tokens in `alerts-secrets.json`, readable only by you.
* **Audio CD**: the rip folder and format are remembered from the page.
* **Disc backup**: backup folder, read passes, extract intact files, eject,
  error-correction data after a backup and its redundancy.
* **Disk rescue**: rescue folder, default wait for a disconnected disk and
  read timeout.
* **Preservation options** (off by default): keep subchannel data and read
  timing in new backup projects. Some copy-protection schemes depend on them;
  drivesalvage keeps them for recovery only and never decrypts or removes a
  protection. The files get larger.
* **Drive speed and retries** (off by default): sets the drive's read speed and
  its own retry count for a backup and restores both at the end, also after an
  error or cancel (a second forced quit skips the restore; the drive returns to
  its defaults when the disc is removed or at power-off). Needs root. Tested on
  the virtual drive only.
* **Writing** (off by default): lets the Burn page write discs and USB sticks.
  Each write still needs its dry run and the typed identity.

## Tape capture

Copies MiniDV, Digital8 and HDV tapes from a camcorder over FireWire, one
file per scene named by the date it was filmed (the `dv` commands; see
[DV-CAPTURE.md](DV-CAPTURE.md)). Shown when the build includes them.

* **Camera** says what `dv list` found, in plain words: no FireWire card (fit
  one, a Texas Instruments chip works best), no camera on the cable (connect
  the 4-pin DV socket, PLAY / VCR mode, cassette in, mains power), a camera
  this account may not use (the commands that add you to the `video` group
  and install the udev rule, with **Copy Commands**), or the camera's vendor
  and model. *Details from the FireWire bus* has the raw hints. Refresh (F5)
  looks again; opening the page without a camera also does.
* **Tape** shows the cassette, the transport state and the time code, asked
  every 3 s while the page is shown and nothing runs, and has rewind, play,
  pause, stop and fast-forward buttons (`dv control`; a camera that refuses
  one gets a plain message suggesting manual playback). Nothing can record.
* **Capture** creates a new folder (*Tape name* in *Save in*, default
  `~/Videos/Tapes/tape01`, the next free number; an existing folder is never
  used). Options: start from the beginning (rewinds first) or where the tape
  is, stop after N seconds of blank tape (default 10), where a new scene
  starts (every new recording, only date jumps, or one file), *Press PLAY on
  the camera myself* (`--no-control`, for cameras that refuse remote
  control), and AVI files as well. While it runs: time code, scenes, frames,
  damaged frames and elapsed time, and the scene list fills in (recording
  date, length so far, damaged frames). **Cancel** stops the tape cleanly;
  what was captured is saved as a project.
* The verdict says what happened: "All 14 scenes captured, no damage" or
  "3 scenes have 25 damaged frames — try Recover". Each scene has a play
  button; **Open Folder** opens the project.
* **Recover** (with the number of passes, default 3) plays each damaged
  stretch again and keeps the best copy of every frame; the verdict gives the
  damaged frames before and after. **Make MP4 Copies** writes an MP4 per
  scene into `mp4/` (needs ffmpeg; without it the page says so and how to
  install it). **Open Project…** shows a tape captured earlier (`dv info`).
* Every capture, recovery and conversion is a job in the work log (with each
  scene found, status messages and warnings); transport button presses are
  recorded in the job index.

## The same on the command line

```sh
# disc backup
drivesalvage dsr init disc.dsr --sector-size 2352 --medium cd
drivesalvage optical read /dev/sr0 --project disc.dsr --mode raw --passes 3
drivesalvage dsr merge disc.dsr
drivesalvage dsr export disc.dsr -o disc.cue --format cue
drivesalvage dsr export disc.dsr -o disc-data.iso --format user-data --map disc-data.map
# disk rescue: the safety checks only, then the rescue
drivesalvage image /dev/sdX rescue.img rescue.map --allow-device-source --dry-run
drivesalvage image /dev/sdX rescue.img rescue.map --allow-device-source
```

`crates/appcore/examples/backup.rs` runs a disc backup without the window
(`cargo run --example backup -p drivesalvage-appcore -- /dev/sr0 FOLDER LABEL`).

## For developers and testers

* The logic lives in the toolkit-free `drivesalvage-appcore` crate
  (`crates/appcore`, see its README.md), with unit tests that run real jobs
  headless against the in-process virtual drive and generated images:
  `cargo test -p drivesalvage-appcore`. `crates/ui` holds only the GTK
  window, its pages and widgets, and the glib glue of the job runner;
  `scripts/check-appcore.sh` (part of `scripts/check.sh`) fails when the
  core gains a GUI toolkit dependency.
* `scripts/ui-screenshots-gtk.sh TARGET_DIR OUT_DIR` makes demo data
  (`crates/appcore/examples/demo_data.rs`, built by `cargo build -p
  drivesalvage-appcore --examples`: a damaged DVD backup from the virtual drive, a
  converted image, rescues, a fake `/sys` with two disks) and screenshots every
  page on a private headless Weston, including a rescue started from the UI,
  an error-correction verify, the about dialog, dark mode and a narrow window.
  It never uses your display or real devices. With `DS_SHOTS_VHBA=1` (and
  write access to `/dev/vhba_ctl`) it also puts an image in a real vhba drive
  with vendor `DSTEST` from the UI, in a private runtime dir, and removes the
  drive and daemon afterwards; it also mounts an authored audio CD
  (`scripts/audio-oracle/gen.py`) in a second DSTEST drive, reads and rips it
  on the Audio CD page and diagnoses that drive.
* Test hooks (environment): `DRIVESALVAGE_UI_PAGE` (start page id),
  `DRIVESALVAGE_UI_SCREENSHOT` (save a PNG and quit, after
  `DRIVESALVAGE_UI_SHOT_DELAY` ms), `DRIVESALVAGE_UI_SIZE` (WxH),
  `DRIVESALVAGE_UI_ACTIONS` (`MS:ACTION,…`, e.g. `2000:win.start`),
  `DRIVESALVAGE_UI_SYSROOT` (read `sys/` and `dev/` under a fake root),
  `DRIVESALVAGE_UI_PROJECT` (re-export a project at start),
  `DRIVESALVAGE_UI_OPEN` (open an image), `DRIVESALVAGE_UI_RESCUE_SOURCE`
  (preselect a rescue source), `DRIVESALVAGE_UI_SELECT_FIRST` (Drives page),
  `DRIVESALVAGE_UI_ECC_IMAGE` (Error correction image),
  `DRIVESALVAGE_UI_VDRIVE_IMAGE` (Virtual drives image),
  `DRIVESALVAGE_UI_VDRIVE_DATA_MS` (press Open Its Files after MS ms),
  `DRIVESALVAGE_UI_VDRIVE_VENDOR` (vendor string of new virtual drives),
  `DRIVESALVAGE_UI_AUDIO_DEVICE` (add a drive to Audio CD and read it),
  `DRIVESALVAGE_UI_AUDIO_DIR` (rip folder), `DRIVESALVAGE_UI_DIAGNOSE_FILES`
  (diagnose saved reports, `:`-separated), `DRIVESALVAGE_UI_DIAGNOSE_DEVICE`
  (add a device and diagnose it), `DRIVESALVAGE_UI_IMAGES_HASH_MS` (press
  Hashes after MS ms), `DRIVESALVAGE_UI_SALVAGE_IMAGE` (Salvage image) with
  `DRIVESALVAGE_UI_SALVAGE_RUN` (start it, without PhotoRec),
  `DRIVESALVAGE_UI_BURN_SOURCE` (Burn source) with
  `DRIVESALVAGE_UI_BURN_DEVICE` (add a drive and run the dry run: use a
  virtual recorder only), `DRIVESALVAGE_UI_TAPE` (show the Tape capture
  page even without the `dv` commands), `DRIVESALVAGE_UI_CLI` (the program that runs a confirmed
  write; default: the app itself).
* Burn test hooks, honoured **only** together with
  `DRIVESALVAGE_UI_SYSROOT` (so no real drive is listed) and the automatic
  dry run of `DRIVESALVAGE_UI_BURN_DEVICE`: `DRIVESALVAGE_UI_BURN_CONFIRM=MS`
  types the identity of the first good dry run, presses **Write…** MS ms
  later, answers the question with Write and logs every progress line to
  stderr (`burn progress: …`); `DRIVESALVAGE_UI_BURN_CANCEL_AT=F` presses
  Cancel when the write reaches the fraction F (0 to 1). They never bypass
  the Writing setting: with it off the Write button stays off (the hook
  prints `burn hook: Write is not available`) and the write checks it again.
* `scripts/vtest/ui-burntest.sh TARGET_DIR [WORKDIR] [SHOTS_DIR]` drives the
  Burn page on DSTEST virtual recorders (`vdrive mount --recorder cd-r
  --save BASE`) on a private headless Weston, with a private config and a
  fake device root, and prints PASS/FAIL lines: Writing off (nothing
  written); dry run, confirmed write with live progress and verify, and the
  recorder's saved `BASE.iso` equal to the source (SHA-256); Cancel at 30 %
  of a larger burn, leaving the disc in a defined state; and a two-session
  CD-R (burned by the CLI, saved as CUE/BIN, mounted read-only again) backed
  up on the Disc backup page. Every device is checked to be a `DSTEST
  VIRTUAL RECORDER` (or a read-only `DSTEST` drive) before use.
  `DS_SHOTS_VHBA=1 scripts/ui-screenshots-gtk.sh` runs it too, for the
  screenshots 26 to 29.
* `drivesalvage-ui burn|write-image ...` runs those commands from the app's
  own binary; the Burn page runs a confirmed write this way, in a process of
  its own, and stops it with SIGINT on Cancel.
* `drivesalvage-ui vdrive daemon [--detached|--stop]` runs the vdrive daemon
  from the app's own binary (the app starts it this way, so no separate
  `drivesalvage` binary is needed).
* Each page is one module in `crates/ui/src/pages/`, listed in `pages/mod.rs`.
  Long work runs through `runner::job` (the glib glue over
  `drivesalvage_appcore::task`: worker thread, updates over a channel,
  cancel), so the window never blocks.
* Tape capture without hardware: `DRIVESALVAGE_UI_DV_SIM=PRESET` passes
  `--sim PRESET` to every camera command (`demo`, `damaged`, `demo-ntsc`,
  `hdv`, ... with `:SECONDS` per scene, e.g. `damaged:4`); the page says it
  is simulated. The simulator keeps no state between commands, so the tape
  state after a transport button still reads "stopped".
  `DRIVESALVAGE_UI_DV_LIST=FILE` shows a saved `dv list --json` instead of
  the bus (the no-card, no-camera and permission states),
  `DRIVESALVAGE_UI_TAPE_DIR` (where new tapes go),
  `DRIVESALVAGE_UI_TAPE_PROJECT` (open a project at start),
  `DRIVESALVAGE_UI_TAPE_RUN=capture|recover|convert` (start it once the
  camera was looked for). `scripts/ui-screenshots-gtk.sh` shoots the page in
  each state (`30-tape-*.png`).
