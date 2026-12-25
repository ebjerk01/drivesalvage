<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# The drivesalvage handbook

This guide is for people who want to keep their family photo CDs and DVDs
safe, and who may one day need to get pictures off a scratched disc or a
dying hard disk. It covers the desktop app first and gives the matching
command-line (CLI) commands where they help. The command examples are real
and can be copied. For more detail, each section links to a guide in
`docs/`. After installation those guides are in `/usr/share/doc/drivesalvage/`.

Version: 1.0.0-rc3, a release candidate.

Contents

1. [What drivesalvage does](#1-what-drivesalvage-does)
2. [Installing](#2-installing)
3. [Your first backup of a CD or DVD](#3-your-first-backup-of-a-cd-or-dvd)
4. [What the results mean](#4-what-the-results-mean)
5. [Damaged discs](#5-damaged-discs)
6. [Getting files out of a backup](#6-getting-files-out-of-a-backup)
7. [Disk rescue: failing hard disks, SSDs and USB sticks](#7-disk-rescue-failing-hard-disks-ssds-and-usb-sticks)
8. [Images and conversion](#8-images-and-conversion)
9. [ECC protection for your archive](#9-ecc-protection-for-your-archive)
10. [Audio CDs](#10-audio-cds)
11. [Burning discs and writing USB sticks](#11-burning-discs-and-writing-usb-sticks)
12. [Tape capture (FireWire DV)](#12-tape-capture-firewire-dv)
13. [Diagnostics](#13-diagnostics)
14. [Where logs and files are](#14-where-logs-and-files-are)
15. [The safety model in one page](#15-the-safety-model-in-one-page)
16. [Troubleshooting](#16-troubleshooting)

---

## 1. What drivesalvage does

drivesalvage copies discs and disks into files on your computer, called
*images*, and tells you exactly what it could and could not read.

- **Disc backup.** Copies a CD, DVD or Blu-ray disc into an image. A damaged
  disc is read several times, and only the sectors that failed are tried
  again. Every read is kept in a *recovery project* (a folder ending in
  `.dsr`), so you can stop at any time and continue later, even in another
  drive.
- **File report.** Lists every file on the disc as intact, damaged (with the
  exact bytes that are missing) or lost. Intact files can be copied out right
  away.
- **Damaged photos.** Works out how much of a damaged JPEG, PNG, GIF, MP3 or
  MPEG file is still usable, and saves a preview and a shortened copy that
  normal programs can open.
- **Disk rescue.** Copies a failing hard disk, SSD, memory card or USB stick
  into an image. It reads the easy parts first and keeps a map that is
  compatible with GNU ddrescue.
- **Images.** Inspects, checks, converts, hashes and builds disc images
  (ISO, BIN/CUE, CloneCD, CHD, MDS/MDF, NRG and more).
- **Error-correction data (ECC).** Adds repair data to an image, so that a
  future scratch does not cost you any files.
- **Audio CDs.** Secure ripping to WAV or FLAC with AccurateRip checks.
- **Virtual drives.** Makes an image look like a real CD/DVD drive to every
  program on the computer.
- **Burning.** Writes images to CD, DVD and Blu-ray, and writes images to USB
  sticks. Both are off by default and need an explicit confirmation.
- **File backups.** Versioned backups of folders with parity and retention
  (the app's **File backup** page, `drivesalvage backup`;
  [FBACKUP.md](FBACKUP.md)).

What it does **not** do:

- It does not remove copy protection and does not decrypt protected discs.
  Protection features are only reported. Encrypted disks (LUKS, BitLocker,
  VeraCrypt) are opened only with a key you give; passwords are never
  guessed ([ENCRYPTED.md](ENCRYPTED.md)).
- It does not write to the disc or disk you are saving. Everything is
  read-only by default. Only `burn` and `write-image` can write, and only to a
  target you name and confirm (see [section 15](#15-the-safety-model-in-one-page)).
- It does not "repair" a failing disk. It copies what can still be read, so
  you can work on the copy.

## 2. Installing

### The Debian/Ubuntu package

One package, `drivesalvage`, for Ubuntu 26.04 and Debian 13 (amd64):

```sh
sudo apt install ./drivesalvage_1.0.0.rc3-1_amd64.deb
```

`SHA256SUMS` on the release page holds the package's checksum (rc3 lists the file
name with `~rc3` in place of `.rc3`). Releases after rc3 are built by GitHub
Actions and come with a signed build provenance attestation: the release
notes give the `gh attestation verify` command that checks the package was
built by the project's release workflow from that release's tag (see the
README, Installing).

To remove it again:

```sh
sudo apt remove drivesalvage
```

Removing the package does not delete your backups, settings or logs (see
[section 14](#14-where-logs-and-files-are)).

**Upgrading from 1.0.0-rc1 or rc2.** Those versions had a different
desktop app (built with GTK) behind the same **Drivesalvage** menu entry.
The desktop can keep the old entry in memory until you log out: if
**Drivesalvage** in the app menu does nothing after the upgrade, log out
and back in once (or start `drivesalvage-gui` from a terminal until then).
Your settings, the job index, work logs, disc library, alerts and timers
carry over unchanged.

What it installs:

| What | Where |
|---|---|
| The command-line tool | `/usr/bin/drivesalvage` |
| The desktop app | `/usr/bin/drivesalvage-gui`, shown in the app grid as **Drivesalvage** (app ID `org.drivesalvage.Backup`) |
| Drive-state helper | `/usr/libexec/drivesalvage/drivesalvage-helper` and the polkit action `org.drivesalvage.drive-state`, used only for the opt-in drive speed and retry settings ([HELPER.md](HELPER.md)) |
| Manual pages | `man drivesalvage`, `man drivesalvage-gui` |
| Shell completion | bash, zsh and fish |
| Documentation | `/usr/share/doc/drivesalvage/` (this handbook and the `docs/*.md` guides) |
| Device permissions | `/usr/lib/udev/rules.d/70-drivesalvage.rules` |
| Virtual drive service | the systemd user unit `drivesalvage-vdrive.service` (installed, not enabled) |

### Device permissions

The udev rules give access to:

- **Optical drives** (`/dev/sr*` and the matching `/dev/sg*`): the `cdrom`
  group, plus the user sitting at the local desktop.
- **FireWire AV/C devices** such as DV camcorders (`/dev/fw*`): the `video`
  group, plus the user at the desktop.
- **`/dev/vhba_ctl`** (virtual drives): the user logged in at the desktop.

They grant **no** access to hard disks or SSDs. So:

- At the desktop, the app and the CLI can read your CD/DVD drive without
  extra steps.
- Over SSH (not at the desktop), add yourself to the `cdrom` group, then log
  out and back in:

  ```sh
  sudo usermod -aG cdrom $USER
  ```

- Rescuing a hard disk (`image` with a device as the source) and reading a
  disk's identity and SMART logs (`identify`, `logs`, `diagnose`) still need
  root, so run those commands with `sudo`.

### Virtual drives at login (optional)

The systemd user unit is installed but not enabled. Without it,
`drivesalvage vdrive mount` starts the virtual drive service when it is
needed. To bring your virtual drives back automatically at every login:

```sh
systemctl --user enable --now drivesalvage-vdrive.service
```

### Optional helpers

The package *recommends* `udisks2` (eject, mounting) and `fuse3` (data
mounts). It *suggests* these optional backends:

| Package | Used for |
|---|---|
| `vhba-dkms` | virtual optical drives (`vdrive mount`). On a Secure Boot system DKMS may ask you to enrol a MOK key; see [Troubleshooting](#secure-boot-and-vhba-dkms). |
| `gddrescue` | `image --engine ddrescue` (GNU ddrescue instead of the built-in engine) |
| `testdisk` | PhotoRec file carving in `disc salvage` |
| `dvdisaster` | not needed by drivesalvage, but its `.ecc` files can be read by `ecc verify` and `ecc repair` |

### Checking the version

```sh
drivesalvage --version
```

prints the version and the git commit it was built from, for example
`drivesalvage 1.0.0-rc3 (commit 0123456789ab)`. The app shows the same on
its **About** page (in the sidebar, or **⋮** menu / F10 › About). Include this line when you report a problem.

### Building from source

```sh
cargo build --release
scripts/release.sh        # builds the .deb and SHA256SUMS into dist/
```

The desktop app (`drivesalvage-gui`) needs Rust 1.96 or later and the
fontconfig development files (`libfontconfig-dev`, `pkg-config`).
`scripts/release.sh` also needs `cargo-deb` (`cargo install cargo-deb`), `python3` and `dpkg-dev`, and
for its checks `lintian`, `desktop-file-utils` and `appstream`.
`scripts/release-container-test.sh dist/drivesalvage_*.deb` installs the
package into a throwaway podman container, checks it and removes it again.
A `.deb` built on a newer system needs that system's glibc; the published
packages are built by GitHub Actions with `scripts/release-in-container.sh`,
which runs `scripts/release.sh` in a pinned Debian 13 image (podman or
docker; see CONTRIBUTING.md).

## 3. Your first backup of a CD or DVD

### In the desktop app

Open **Drivesalvage** from the app grid. The window has a sidebar on the
left with the pages in four groups:

| Group | Pages |
|---|---|
| BACKUP | Disc backup, Audio CD, Disc library, File backup |
| RESCUE | Disk rescue, Files, Diagnose |
| IMAGES | Images, Salvage, Data tapes & archives, Create image, Burn, Error correction, Virtual drives |
| SYSTEM | Drives, Work log, Tape capture, Settings, About |

Below them, **DRIVES** lists your optical drives with a light each (green:
ready, amber: working or damage found). Each page has its title and a
one-line description at the top and its main button (*Start backup*,
*Start rescue*, *Start batch* …) at the top right or at the end of its
options, with a status chip such as READY or FINISHED · DAMAGE.

Keys: Ctrl+1 to Ctrl+9 open Disc backup, Audio CD, Disc library, Disk
rescue, Files, Diagnose, Images, Salvage and Create image (the sidebar shows
each key), Ctrl+, opens Settings, Ctrl+Return starts the page's job and
Ctrl+. stops it, F5 looks for drives again. The **⋮** button next to the
name (or F10) opens the menu: Settings, Keyboard shortcuts, About
drivesalvage, Quit.
Ctrl+? shows every shortcut. In a narrow window the sidebar becomes a
drawer (F9). Settings › General › *Colour scheme* switches between dark,
light and the desktop's choice.

1. Open **Disc backup**. Each drive is a card at the top; click the one
   with the disc. With one drive it is already chosen.
2. Insert the disc. The **MEDIUM** panel on the right shows its label,
   type, size and sessions. If the card says *Insert a disc* or the medium
   is blank, there is nothing to back up yet.
3. **BACKUP** panel: *Backup folder*: click **Choose…** and pick where
   backups go, ideally a disk with plenty of space. The app remembers it.
4. Leave **Read passes** at 3 to start with. This is one forward pass, then
   retries of the sectors that failed.
5. Leave **Extract intact files** on. Every file that was read completely is
   then copied into a `files` folder.
6. Click **Start backup** (or press Ctrl+Return).

While it runs you see the step, progress, speed and time left, and a
**SECTOR MAP** that fills in as the drive reads. The legend under the map
counts each state:

| Colour | Legend | Meaning |
|---|---|---|
| green | Read | read |
| blue | Read on retry | read on a later pass |
| dark grey | Not tried | not read yet |
| orange | Retry pending | failed, a retry is still to come |
| red | Unreadable | could not be read |
| violet | Between sessions | the gap between two sessions of a CD |

Hover over a cell to see its sector range; click it (or press Return) to
zoom in, Backspace to zoom out. The outlined cell is where the drive is
reading now. **Cancel** (Ctrl+.) stops after the current read. Nothing is
lost, because everything read so far is kept in the project. Below the map,
**WORK LOG** shows what the job does, and after the backup **FILES** lists
every file of the disc.

Each backup gets its own folder named `LABEL-DATE-TIME` inside the backup
folder. It holds:

- the `.dsr` recovery project (every read of every pass);
- the image: `LABEL.iso` for DVDs and data discs, or `LABEL.cue` + `LABEL.bin`
  for CDs (CDs are read raw, 2352 bytes per sector);
- its map (which parts were read);
- a SHA-256 checksum file;
- the file report;
- the `files` folder with the intact files (with *Extract intact files* on);
- `worklog.jsonl` and `worklog.txt`, the job's work log.

When every file is intact the disc is ejected (*Eject when finished*, on
the page and in Settings › Jobs).

A multi-session CD is read one session at a time and saved as a raw
`LABEL.img` with its map, plus the data ISO. The file list shows the last
session, which is what a computer normally shows. Audio CDs are saved as
BIN/CUE. For proper audio rips see [section 10](#10-audio-cds).

### The same on the command line

```sh
# What is in the drive?
drivesalvage optical identify /dev/sr0

# Read the disc into a recovery project (created on first use).
# Default: 3 passes; raw reads on a CD when the drive supports C2 error pointers, else 2048-byte reads.
drivesalvage optical read /dev/sr0 --project photos-2009.dsr

# Resolve all reads into one image and map.
drivesalvage dsr merge photos-2009.dsr

# Write the data as an ISO with its map (photos-2009.iso.map by default) ...
drivesalvage dsr export photos-2009.dsr -o photos-2009.iso --format user-data
# ... and, for a CD, also as BIN/CUE.
drivesalvage dsr export photos-2009.dsr -o photos-2009.cue --format cue

# Which files are intact?
drivesalvage disc files photos-2009.iso --map photos-2009.iso.map
```

`optical read` sends only read commands to the drive. Ctrl-C stops cleanly.
Running the same command again continues where it stopped. `dsr export`
never overwrites a file, so pick a new name or move the old export away
first. Detail: [RECOVERY.md](RECOVERY.md).

### Archiving a box of discs

For a shoebox of photo CDs, use the **Disc library** page instead of one
backup at a time:

1. **LIBRARY** panel: **Choose…** an empty folder for the library (it is
   remembered).
2. **BATCH** panel: switch on the drives to use under **DRIVES**. How long
   one disc may take (*Time per disc*, 20 minutes by default) is set in
   **Settings › Jobs › Disc library**; the read passes and *Extract intact
   files* are those of **Settings › Jobs › Disc backup**.
3. **Start batch** (top right, or Ctrl+Return) and insert the first disc.
   The **BATCH CONSOLE** shows one card per drive (its light, its disc and
   what it is doing) and says **Insert the next disc** whenever a drive is
   waiting.
4. Each disc is identified, backed up, its files extracted and checked,
   catalogued, and the tray opens (with a sound if *Sound when a disc is
   done* is on in Settings). Put the next disc in and close the tray;
   nothing else to click. The **CONSOLE** tab's queue lists the discs of
   the batch as they finish.
5. A disc the library already has is skipped and ejected (*A disc already
   in the library*: **Auto** reads a copy that needs another pass again and
   skips a complete one; **Skip** and **Copy** do what they say). A damaged
   disc, or one that takes longer than its time, is saved as far as it got
   and goes on the **needs another pass** list, so it does not hold up the
   box. **Retry N discs** (next to Start batch) reads only those again,
   later or in another drive.
6. **Stop batch** whenever you like; a disc stopped half-way continues
   where it stopped when you insert it again.

With more than one drive, switch them all on: you feed whichever drive
opens, and the same disc in two drives is read once. A drive whose discs
fail too often in a row (*Failures before a drive stops*, 3) stops and says
it **needs attention**; the others go on. *Stop after discs* ends the batch
at a count (0: no limit), and *Batch name* names it in the reports.

Copy-protected DVDs and Blu-ray discs are recognised (from what the drive
and the disc report) and, by default, copied as they are: drivesalvage
never decrypts. Switch on **Refuse copy-protected discs** to leave them
out: they are recorded in the batch report and ejected.

Settings you use for a kind of box can be kept as a **preset** in the
library: type a name under *Save these settings as a preset* and press
**Save as preset**; the *Preset* list applies one, **Delete preset…**
removes it. When a batch ends the page shows its **batch report**: every
disc, how it ended, which drive read it and the image's SHA-256, also saved
as a page in the library's `batches` folder (the **REPORTS** tab lists them;
**Open report** shows one in the browser).

The **CATALOGUE** tab lists every disc. Search for a label, a file name, a
title or your own notes ("Grandma"), or pick a *Kind* (photos only, for
example); select a disc for its record, its tracks and files (**CONTENTS**)
and its last bit-rot check, with **Open folder**, **Edit notes…** (a title
and notes that search finds) and **Read again**. **Duplicates…** shows
discs and files you have more than once, **Export HTML…** writes a page you
can open in any browser, offline, and **Rebuild catalogue** reads the
library folder again.

On the command line:

```sh
drivesalvage archive run --drive /dev/sr0 --library ~/Discs
drivesalvage archive run --drive /dev/sr0 --drive /dev/sr1 --library ~/Discs
drivesalvage archive retry --drive /dev/sr0 --library ~/Discs
drivesalvage archive batches ~/Discs
drivesalvage archive search ~/Discs lofoten --type photo
drivesalvage archive export ~/Discs --html ~/Discs/html
```

Now and then, the **BIT-ROT CHECK** tab's **Check library** (`drivesalvage
archive check ~/Discs`) reads everything in the library again and tells you
about files that changed, went missing or cannot be read, so you notice a
failing disk while the discs are still there. *Only discs due for a check*
keeps it short; with *Repair damaged images into a copy* images with
error-correction data are repaired into a copy. **Check the library every
week** on the same tab switches on a weekly check (a systemd user timer).

To be told when a disc or a batch needs you, use **Settings › Alerts**:
desktop notifications, and if you like ntfy (your phone), a webhook or
e-mail; **Save alerts**, then **Send a test alert** ([ALERTS.md](ALERTS.md)). Disc robots: [LOADER.md](LOADER.md).

Audio CDs can get their album name from MusicBrainz as they are archived:
switch on **Name audio CDs from MusicBrainz** in **Settings › Jobs › Disc
library** (it goes online only then).

To feed discs without keeping the app open, switch on **Background
service** in **Settings › Jobs › Disc library**, or hand a batch over with
**Run in service** on the page. A small background service then starts a
batch whenever you insert a disc, and ends it after ten minutes without a
new one; the Disc library page shows its batch and controls it (stop the
service's batch, stop a drive, eject) whenever you open the app. It is off
until you switch it on, and switching it off removes it from your login
([SERVICE.md](SERVICE.md)). On the command line:

```sh
drivesalvage service config set library ~/Discs
drivesalvage service enable
drivesalvage service status
```

Detail: [ARCHIVE.md](ARCHIVE.md).

## 4. What the results mean

### The end of a disc backup (app)

The drive's card and the status chip show one of three endings, and the
**RESULT** panel the verdict, the counts (unreadable sectors, recovered,
files intact and damaged, time) and the **NEXT STEPS**:

| Ending | Meaning |
|---|---|
| **Finished** (green) | Everything that matters was read. |
| **Finished with damage** (amber) | Some files could not be read completely. |
| **Stopped** or **Cancelled** | An error stopped the job, or you cancelled. The project keeps what was read. |

Typical verdict lines:

- `All 412 files intact`: every file was read completely. If you also see
  `· 7 unreadable sectors, all outside the files`, the unread sectors hold
  no file (for example the run-out blocks at the end of a track-at-once
  CD-R). They do not make the result damaged.
- `3 files damaged (96 KiB missing), 120 unreadable sectors`: three files
  have holes. `2 files of unknown state` could not be judged, and
  `1 file system area lost` means a part of the directory structure could
  not be read.
- `Filesystem unreadable; file integrity unknown`: the directory structure
  could not be read. The image is still saved. Try more passes or another
  drive ([section 5](#5-damaged-discs)).
- `120 → 8 unreadable sectors after retries`: after *Read damaged areas
  again*, how many sectors were unread before and after (`all 120
  unreadable sectors read on retry` when none are left).
- `· 2 sessions`: a multi-session disc.

**Open folder** shows the job folder, **New backup** goes back to the
options.

### File statuses

On the Disc backup page's **FILES** tab (filter: *All files*, *Damaged and
lost*, *Intact*; the folders form a tree):

| Status | Meaning |
|---|---|
| *Intact* | every byte was read |
| *Intact (XA)* | a Video CD / CD-ROM XA file, complete in the BIN |
| *Damaged* | some bytes could not be read; the list says how many and where |
| *Lost* | the file's directory could not be read |

`disc files` on the CLI uses the same idea: **intact**, **damaged** (with the
exact byte ranges and disc sectors) and **unknown** (its metadata was lost).
`intact/XA` marks complete XA files, and **RECON** marks files that were
found by scanning the image after the directory structure was damaged. Check
RECON names and sizes before you trust them ([DISCFS.md](DISCFS.md)).

### Disk rescue results (app)

The Disk rescue page's **SUMMARY** tab and status line say one of:

- `Everything rescued (…)`
- `X of Y rescued; Z unreadable in N areas`
- `Stopped: X of Y rescued so far. Start again to resume.`
- `The rescue failed; see the work log`

### Health

The Drives page (**HEALTH (SMART)**) and the Disk rescue page's disk list
show SMART health as *good*, *warning*, *failing* or *unknown* (*unknown*
usually means the app was not run as root); the disk list also marks the
system disk and the kind of disk. The CLI's
`diagnose` gives `no_problem_found`, `degraded`, `failing`,
`firmware_failure` or `no_medium`. See [section 13](#13-diagnostics).

### Map letters (CLI and mapfiles)

| Letter | Discs (`optical`) | Disks (`image`, ddrescue mapfile) |
|---|---|---|
| `+` | recovered | finished |
| `-` | bad (read failed or did not verify) | bad sector |
| `?` | not tried | not tried |
| `*` | | not trimmed yet |
| `/` | | not scraped yet |
| `M` | *wrong mode*: audio, Form 2 or a session gap refused by a 2048-byte read. This is **not** damage. | |

## 5. Damaged discs

A scratched or ageing disc usually still gives up most of its data. Retries,
a different drive and patience recover more. Every read is added to the same
`.dsr` project, and the merge keeps the best data for each sector.

### Read the damaged areas again

**App:** after a backup with damage, click **Read damaged areas again**
under the result's **NEXT STEPS**. Put the original disc in first (in the
same or another drive, chosen by its card), because the app checks that it
is the same disc. To continue an older backup, use **Open project…** next
to *Start backup* and pick its `.dsr` folder. **Re-export** writes a fresh
image and report from the project without a disc, and **Repair with ECC…**
rebuilds unreadable sectors from error-correction data made from a good copy
([section 9](#9-ecc-protection-for-your-archive)).

**CLI:** run `optical read` on the same project again. Later passes re-read
only the sectors that are still missing:

```sh
drivesalvage optical read /dev/sr0 --project photos-2009.dsr --passes 5
drivesalvage dsr merge photos-2009.dsr
```

A badly scratched area does not hold up the rest of the disc: the first
pass jumps over chunks that fail and reads everything else first; the next
passes fill the skipped gaps from both edges, then retry what is still bad
(docs/RECOVERY.md). `--gap-time S` limits the time per gap per pass. If the
summary reports slow sectors (each failed read took the drive many seconds
of its own retries), `--allow-drive-state --drive-retries 1` makes bad
sectors fail fast (see *Drive speed and retry count* below).

Retry options (all off by default):

| Option | What it does |
|---|---|
| `--reverse-retries` | retry passes go from the end of the disc to the start |
| `--vary-retries` | approach each bad sector from below and above with different read sizes |
| `--retry-budget N` | at most N retry reads per bad range in this run; the rest is left for another drive or run |
| `--fua-retries` | make the drive read the disc instead of its cache (pressed or finalized discs only) |

### Check how a disc is doing: quality scans

```sh
drivesalvage quality /dev/sr0 --graph disc-scan.svg
```

reads the whole disc once and says *good*, *fair*, *poor* or *damaged*. On
CDs it counts C2 errors (bytes the drive could not correct); on DVDs and
Blu-rays, and with drives without C2 reporting, it times the reads and
counts retries instead. Scan a disc again later with the same drive to see
whether it gets worse. See [QUALITY.md](QUALITY.md).

### Use several drives

Drives fail on different sectors. A cheap second drive often reads what the
first could not. **App:** put the disc in another drive, click that drive's
card on the Disc backup page and use *Read damaged areas again*: every
drive's reads are merged into the same project. **CLI:**

```sh
drivesalvage optical recover --project photos-2009.dsr --drive /dev/sr0 --drive /dev/sr1
```

The first drive reads the whole disc once. Each following drive then retries
only the ranges that are still bad, and the project is merged after each
drive. No drive can outvote the others by returning the same wrong data many
times. See [RECOVERY.md](RECOVERY.md).

### Drive speed and retry count (opt-in)

Some discs read better slowly. drivesalvage can set the drive's read speed
and its own internal retry count for one run, and puts both back at the end,
also after an error or Ctrl-C. These are temporary drive settings. Nothing is
written to the disc, and the drive forgets them at power-off. A second Ctrl-C
quits without restoring them, and the drive then returns to its defaults
when the disc is removed or the power goes off.

- **App:** Settings › Opt-in › **Drive speed and retries**: *Change drive
  settings during a read* (off by default), then the read speed, the retry
  speed and the drive's retry count.
- **CLI:** `--allow-drive-state` with `--read-speed`, `--retry-speed` and/or
  `--drive-retries`:

  ```sh
  drivesalvage optical read /dev/sr0 --project photos-2009.dsr \
      --allow-drive-state --read-speed max --retry-speed min --drive-retries 5
  ```

Note that it has only been tested on the virtual drive so far, not yet on a
real drive.

#### Drive speed and retries without sudo

Linux lets only root (the CAP_SYS_RAWIO capability) send these commands.
You do not need to run drivesalvage as root for them: run it as yourself, and
when the read starts the desktop asks once for an administrator password
(polkit). A small separate program, `drivesalvage-helper`, then sends only
the speed and retry commands to the drive you chose; the read and every file
it writes stay yours.

- The dialog names the drive. The password is remembered for a few minutes.
- If drivesalvage quits early or crashes, the helper restores the drive on
  its own.
- Over SSH or from a session that is not the active one at the computer,
  polkit says no. Use `sudo` there; the files it creates then belong to root.
- The helper logs every command it sends: `journalctl -t drivesalvage-helper`.
- Details and error messages: [HELPER.md](HELPER.md).

### What to expect

- Wrong-mode sectors (`M`) on Video CDs, mixed-mode or multi-session discs are
  normal and are not damage.
- When retries stop making progress, try another drive, then look at what
  the damaged files still hold ([section 6](#6-getting-files-out-of-a-backup)).
- Keep the `.dsr` project. You can retry or re-export it later.

## 6. Getting files out of a backup

### Intact files

**App:** with *Extract intact files* on, they are already in the job's
`files` folder; on the Disc backup page's **FILES** tab **Open file** opens
the selected one and **Open files folder** shows them all. For any image,
open the **Images** page: **Open…** (Ctrl+O from anywhere) opens an ISO,
BIN/CUE, CloneCD image or a rescued `.img`; under **TOOLS**, *New files go
to* picks the folder (the image's folder if empty) and **Extract intact**
copies the intact files into a new folder there. **Open folder** shows the
result.

**CLI:**

```sh
drivesalvage disc extract photos-2009.iso --map photos-2009.iso.map -o ~/Recovered/photos-2009
```

The folder tree of the disc is kept. Nothing is overwritten unless you add
`--force`.

### Damaged files too

A photo with a small hole is often still usable.

**App:** **Save damaged files…** on the Disc backup page's **FILES** tab
(or **Extract all** on the Images page) writes every file, including the
damaged ones, into a new folder. Unreadable bytes are zero-filled and
listed in `NAME.damage.json` next to each file.

**CLI:**

```sh
drivesalvage disc extract photos-2009.iso --map photos-2009.iso.map \
    -o ~/Recovered/photos-2009-all --include-damaged
```

### See how much of a damaged photo survives

`disc salvage` works out, file by file, how much of each damaged JPEG, PNG,
GIF, MP3 or MPEG file decodes. It writes:

- `DIR/previews/<path>.png`: what decodes, with lost rows in grey;
- `DIR/partial/<path>`: the file cut just before the damage and made valid,
  so any viewer opens it as a complete, shorter picture;
- `DIR/salvage-report.json`: the details.

If PhotoRec is installed (package `testdisk`), it also carves the whole image
into `DIR/photorec/`.

```sh
drivesalvage disc salvage photos-2009.iso --map photos-2009.iso.map -o ~/Recovered/photos-2009-salvage
```

PhotoRec does not know where the holes are, so files it carves from damaged
areas can be corrupt. Use them together with the per-file report. In the
app, open the **Salvage** page (or **Salvage partial files…** on the Images
page): choose the image and its **Map…**, a folder for the results, and
whether to include *Also intact files* and *Carve with PhotoRec*, then
**Salvage**. The **FILES** list shows each damaged file with a preview and
how much of it is usable; **Open preview** and **Open partial file** open
the selected one, **Carved files** shows what PhotoRec found. See
[SALVAGE.md](SALVAGE.md).

### Older sessions of a multi-session disc

Files that were deleted or replaced in a later session are often still on
the disc:

```sh
drivesalvage disc sessions photos-2009.iso --map photos-2009.iso.map -o ~/Recovered/older-sessions
```

### Use the backup as if it were the disc

**Virtual drive** (needs the `vhba` kernel module, package `vhba-dkms`). This
makes an image or a `.dsr` project a real-looking drive (`/dev/srN`) that
every program can use: file managers, players, old installers:

```sh
drivesalvage vdrive mount photos-2009.dsr     # prints the new /dev/srN
drivesalvage vdrive list
drivesalvage vdrive unmount 0
```

A `.dsr` project mounts as the disc was: sectors that could not be recovered
fail with a read error, as they did on the original. The drive identifies
itself honestly as `VIRTUAL OPTICAL`.

**Data mount** (no kernel module; needs `fuse3` and `udisks2`). This shows the
files of the data track read-only, like opening a disc image in the file
manager:

```sh
drivesalvage vdrive data-mount photos-2009.dsr    # prints where it is mounted
drivesalvage vdrive data-unmount 0
```

Unreadable sectors give a read error (never silent zeros), so copying a
damaged file fails loudly instead of quietly producing a broken copy. Run it
from your desktop session, because udisks2 refuses mounts from SSH (see
[Troubleshooting](#16-troubleshooting)).

**App:** the **Virtual drives** page does both. Under **ADD** choose an
image or **Backup project…** (a `.dsr` folder), switch on *Replay damage*
if unread sectors should fail as on the original, and press **Add drive**
(top right);
**Open files** makes a read-only data view instead. **VIRTUAL DRIVES**
lists the drives (**Change disc…**, **Eject**, **Remove**), **OPENED FILES** the data
views (**Show files**, **Remove**). The **SERVICE** panel starts and stops
the virtual drive service, and *Start at login* brings your drives back at
every login. Detail: [VDRIVE.md](VDRIVE.md).

## 7. Disk rescue: failing hard disks, SSDs and USB sticks

The rule: **copy the disk first, then work on the copy.** Every hour a failing
disk runs may cost more data. Do not run `fsck`/`chkdsk` on it, do not write
to it, and power a clicking disk down until you are ready.

### In the desktop app

1. Open **Disk rescue**.
2. **SOURCE**: pick the disk. The list shows model, size, bus, serial and a
   badge for its health or role (*FAILING*, *SYSTEM*, ...); below it the
   selected disk's SMART findings. **Image file…** picks an image file
   instead, **Refresh** (F5) looks for disks again.
3. Switch on **Allow reading this disk**. drivesalvage only reads it. The
   switch confirms that you picked the right disk.
4. **DESTINATION**: a *Rescue folder* on a **different disk** from the
   source, and a *Name*. Each rescue gets its own folder with `NAME.img`,
   `NAME.map`, `case-log.jsonl` and the work log.
5. Read the **SAFETY CHECKS** on the right (source, same disk, system disk,
   ZFS member, free space). A failed check stops the rescue before anything
   is read; they are re-run after every change and are the same checks as
   `drivesalvage image` on the CLI. The **SAFETY** panel's *Allow a ZFS pool
   member* and *Allow this destination* override the two checks that can be
   overridden.
6. **Start rescue** (top right, or Ctrl+Return).

The **SECTOR MAP** tab shows every area of the source (rescued, not tried
yet, slow or retried, unreadable), **EVENTS** what happened and **SUMMARY**
the result. **Stop rescue** stops after the current read; the map is kept.

**READING** options: *Extra passes over bad areas*, *Skip the scrape pass*,
*Read backwards*, *Direct reads*, *Wait for a disk that drops out* (USB
disks often drop off the bus at a bad area; the rescue waits up to *Wait at
most* seconds for the same disk, checked by model, serial and size) and
*Read timeout*. The last two need root.

To continue a stopped rescue, use **Continue a rescue…** and pick its
folder. The map says what is left. **New rescue** goes back to a new folder.

Reading a whole disk needs read access to its device node. The package does
not grant that, so you need root (or membership of the `disk` group, which
gives access to every disk). Without root, SMART health shows as *unknown*.

### On the command line

Always do a dry run first. It prints the plan and the safety report and
reads nothing:

```sh
sudo drivesalvage image /dev/sdX rescue.img rescue.map --allow-device-source --dry-run
sudo drivesalvage image /dev/sdX rescue.img rescue.map --allow-device-source --case-log rescue-case.jsonl
```

- `rescue.img` and `rescue.map` must be on another disk than `/dev/sdX`. The
  pre-checks refuse otherwise. On ZFS and btrfs they find the disks through
  the pool's devices (`zpool list`) or `/sys/fs/btrfs`; where no disk can be
  found (tmpfs, a network share), the check refuses until you add
  `--allow-unverified-placement`.
- **Resume:** Ctrl-C saves the map. Run the same command again to continue.
- Phases: copying (skipping over trouble), trimming, sweeping, scraping, then
  retrying (`--retry-passes N`; default 0 with the built-in engine).
- A USB disk that keeps dropping off: add `--wait-reconnect` (waits up to 600
  s for the *same* disk, recognised by model, serial and size) and
  `--read-timeout 10`. Both need root.
- A disk whose reads hang for a long time: `--command-timeout 5000` reads
  an sd disk (SATA, USB, UAS) with SCSI READ (16) and gives up on each
  command after 5000 ms instead of the kernel's 30 s. A block that times
  out is skipped and tried again in a later phase. Off by default; details
  in [RECOVERY.md](RECOVERY.md#disks-image---command-timeout-ms).
- `--engine ddrescue` runs GNU ddrescue (package `gddrescue`) with the same
  plan. The map is a normal GNU ddrescue mapfile either way, so you can switch
  between drivesalvage and ddrescue on the same rescue.
- `--allow-zfs-member` and `--allow-unverified-placement` override only those
  two checks, and the override is written to the case log.

drivesalvage opens the source read-only and **never writes to it**. An
existing image without its mapfile is refused, so a finished copy cannot be
overwritten by mistake.

Afterwards:

```sh
drivesalvage map stats rescue.map        # how much was rescued, where the bad areas are
```

To find out what is likely wrong with the disk before or after, use
`diagnose` ([section 13](#13-diagnostics)). The rescued `rescue.img` can be
opened on the app's **Images** page. For a disc image of a CD/DVD, use
`disc files` / `disc extract` with `--map rescue.map`. More: [RECOVERY.md](RECOVERY.md),
[SAFETY.md](SAFETY.md).

### Getting files back from a rescued disk or memory card

The rescued image holds the disk's partitions and file systems (FAT and
exFAT on memory cards and USB sticks, NTFS on Windows disks, ext on Linux
disks). drivesalvage reads them from the image, so the failing disk is not
needed again and nothing is mounted.

In the app: after the rescue, **Browse files** (or open **Files**, choose
the image under **SOURCE** › **Disk image** and its **Map…**), then **Read
files** (top right, or Ctrl+Return). The page says in one line what is there ("1,204 photos
intact, 12 damaged, 37 deleted files can probably be recovered") and lists
the partitions and files as a tree with their *State*. Each file is
*Intact*, *Damaged* (parts were not rescued), *Lost* (its record is gone)
or, with the **Deleted** switch on, *Deleted* with how likely it comes
back; a selected photo shows a preview. Pick *Copies go to* (a new or empty
folder), then select a file or folder and **Copy selected**, mark several
rows with Space and **Copy N marked**, or **Copy everything**: damaged files
get zeros where nothing could be read and a `.damage.json` listing the
holes; deleted files go into `_deleted/` with a `.recovery.json`;
overwritten ones are left out. The Files page also reads ZFS pools from
their disks' images and Android images (**ZFS pool** and **Android** under
**SOURCE**).

On the command line:

```sh
drivesalvage disk info rescue.img                    # what is on it, in plain words
drivesalvage disk files rescue.img --deleted         # every file and its state
drivesalvage disk extract rescue.img -o recovered --include-damaged --deleted
```

If no partition shows up (a wiped or damaged partition table), add
`--search`; the app searches by itself when it finds nothing, or when
*Search for lost partitions* is on. Deleted files
whose records are gone can still be found by content with the **Salvage**
page's PhotoRec option. Details: [DISKFS.md](DISKFS.md).

A disk from a ZFS pool shows up as *ZFS* with its pool name. Its files are
read with `drivesalvage zfs`, from the images of all the members you have,
also when the pool will not import or was destroyed:

```sh
drivesalvage zfs info disk1.img disk2.img            # pool, members, state
drivesalvage zfs extract disk1.img disk2.img --dataset tank/home -o recovered
```

Details: [ZFS.md](ZFS.md).

### Encrypted disks (LUKS, BitLocker, VeraCrypt)

A partition encrypted with LUKS (Linux), BitLocker (Windows) or VeraCrypt /
TrueCrypt shows up without a file system. With **your own key** drivesalvage
reads it through a decrypted, read-only view; sectors the rescue could not
read stay unreadable, and files touching them are reported as damaged.

```sh
drivesalvage unlock info disk.img                  # format, key slots/protectors, header copies; no key needed
drivesalvage disk files disk.img --unlock          # asks for the password (no echo)
drivesalvage disk extract disk.img --key-file BitLocker-recovery-key.txt -o recovered
drivesalvage unlock export disk.img -o plain.img --password-stdin < pw.txt   # decrypted copy + map
```

BitLocker opens with the 48-digit recovery password, the user password, the
`.BEK` startup key or the recovery key text file Windows saves. The key is
never accepted on the command line, is tried once per key slot or protector,
and never appears in any output or log. There is no guessing or password
recovery. Details: [ENCRYPTED.md](ENCRYPTED.md).

### Acronis True Image backups

A `.tibx` backup (True Image 2020 and later) opens like a disk image: the
newest version of its disk, or another with `--backup-version`, one
partition with `--backup-part`. Differential and split files next to it are
found by name. A damaged or missing part of the backup stays unreadable:
the files touching it are reported as damaged.

```sh
drivesalvage acronis info MyPC.tibx                   # versions, disks, partitions
drivesalvage disk files MyPC.tibx --backup-version 2  # files as they were then
drivesalvage disk extract MyPC.tibx --backup-part 3 -o recovered --password-stdin < pw.txt
drivesalvage acronis export MyPC.tibx -o disk.img     # raw image + disk.img.map
drivesalvage unpack extract Docs_full_b1_s1_v1.tib -o recovered   # a .tib file backup
```

Encrypted backups open with their password (AES-128/192/256), tried once.
Details and what is not supported: [ACRONIS.md](ACRONIS.md).

## 8. Images and conversion

**App:** the **Images** page opens an image (**Open…**) and shows, in its
tabs, the **FILES** with intact / damaged / lost and a filter, the **MAP**
when one lies next to it (`NAME.map`), the **LAYOUT** (sessions, tracks,
notes) and the last tool's **REPORT**. Under **TOOLS**: *Convert to* and
**Convert** write another format next to the original, and *Repair sector
headers* fixes damaged raw CD sectors with their own error-correction data
where possible; **Verify** checks every sector, **Hashes** gives CRC32, MD5
and SHA-1 per track, **DAT check…** compares with a Redump or No-Intro DAT,
and **Import dump…** makes a BIN/CUE from a redumper `.scram` dump.

**CLI:**

```sh
drivesalvage inspect photos-2009.cue              # sessions, tracks, files
drivesalvage inspect photos-2009.cue --verify     # check every sector; exit 1 if damaged
drivesalvage convert photos-2009.cue photos-2009.iso
drivesalvage convert old-backup.nrg old-backup.cue
drivesalvage convert photos-2009.cue photos-2009-fixed.iso --repair
```

`convert` lists every lossy step and never replaces an input. It replaces an
existing output only with `--force`. Supported formats and what each conversion
drops: [FORMATS.md](FORMATS.md).

**Checksums.** The app writes a SHA-256 file with each backup. `hash` gives
redump-style CRC32/MD5/SHA-1 per track, and `verify` compares against a DAT
file:

```sh
drivesalvage hash photos-2009.cue --dat-out photos-2009.dat
drivesalvage verify copy-of-photos.cue --dat photos-2009.dat
```

This is a handy way to check that a second copy is identical. See
[VERIFY.md](VERIFY.md).

**Making an ISO from a folder** (**Create image** page in the app, or
`master`):

```sh
drivesalvage master ~/Pictures/2024 --dry-run
drivesalvage master ~/Pictures/2024 -o family-2024.iso --joliet --rock-ridge --volid FAMILY_2024
```

`--dry-run` shows the layout and size. Joliet and Rock Ridge keep long file
names readable on Windows and Linux. Files of 4 GiB or more need
`--iso-level 3`, or UDF (`--udf 2.60 --bridge`). `master` never writes over an
existing file without `--force`.

### Data tapes and damaged archives (app)

Open **Data tapes & archives**. On **READ A TAPE**, choose the drive (LTO,
DDS, DLT, AIT on SAS or SCSI; the page shows the drive, the cartridge, its
density and any TapeAlert flags such as *Clean now*), choose where the tape
files go under *Save tape files in* (a new folder `tape-DATE` is made
inside), and press **Read tape** (Ctrl+Return). Every tape file becomes a
`file-NNNN.bin` with its bad blocks listed; the counts move as it reads,
and **Stop** (Ctrl+.) asks first and keeps what was read. The tape is read
from where it is: rewinding, loading and unloading (and *Rewind first*)
only work after you switch on **Allow tape motion**, which is off by
default because every pass wears an old tape. Nothing is ever written to
the tape.

When the read ends, each tape file shows its format; **Open** opens it on
the **ARCHIVES** tab (an NTBackup / Backup Exec or LTFS tape opens as a
whole with **Open MTF backup**). On that tab you can also open an archive
file, a `.bkf` or a tape read folder yourself. It lists every member as
intact, damaged, lost, encrypted or unsupported (*Show* filters them;
selecting one shows the missing byte ranges), and NTBackup backups show
their backup sets. A backup that goes on on another tape or file says so:
**Add next tape/file…** reads them together. Encrypted or
password-protected sets are listed and explained, never decrypted. Select
a folder or mark rows with Space, then **Extract chosen** or **Extract
all**: the files go into a new folder next to the archive (or where you
choose), damaged files only with *Include damaged files* (missing bytes
as zeros, with a note). The same as `drivesalvage tape read` and
`drivesalvage unpack` ([SCSI.md](SCSI.md#tapes), [UNPACK.md](UNPACK.md)).

## 9. ECC protection for your archive

ECC (error-correction data) is extra data computed from an image. If the disc
later gets scratched, the missing parts can be rebuilt from it. Reasonable
practice for family archives:

1. Make an ISO of what you want to keep (`master`, or your backup's ISO).
2. Create an ECC file next to it and **keep it on a different medium** (for
   example on your backup hard disk, while the ISO goes on a DVD):

   ```sh
   drivesalvage ecc create family-2024.iso                 # writes family-2024.iso.ecc
   drivesalvage ecc create family-2024.iso --redundancy high
   ```

   | `--redundancy` | Extra space | Repairs a scratch covering up to |
   |---|---|---|
   | `low` | 6.7 % | 6.3 % of the image |
   | `normal` (default) | 14.3 % | 12.5 % |
   | `high` | 33.5 % | 25.1 % |

3. Or put the ECC data **on the disc itself**, using the space the disc has
   left:

   ```sh
   drivesalvage ecc augment family-2024.iso -o family-2024-ecc.iso --medium dvd
   ```

   Burn `family-2024-ecc.iso` instead of the plain ISO. `--medium` takes
   `cd74`, `cd`, `dvd`, `dvd-dl`, `bd` or `bd-dl`.

4. Every year or so, read the disc back and check it:

   ```sh
   drivesalvage ecc verify family-2024.iso --ecc family-2024.iso.ecc
   drivesalvage ecc verify family-2024-ecc.iso        # an augmented disc: no --ecc needed
   ```

5. If a disc is damaged, back it up as usual (sections 3 and 5) and repair the
   result:

   ```sh
   drivesalvage ecc repair photos-2009.iso --map photos-2009.iso.map \
       --ecc family-2024.iso.ecc -o photos-2009-repaired.iso
   drivesalvage dsr repair photos-2009.dsr --ecc family-2024.iso.ecc    # straight into the project
   ```

   Repair writes only blocks whose rebuilt content matches the stored
   checksums. It lists anything it could not repair and exits 1 if damage
   remains.

**dvdisaster.** If you protected discs with dvdisaster, its RS01 and RS03
`.ecc` files work with `ecc verify` / `ecc repair --ecc FILE`, and RS03
augmented images work with `ecc verify`. RS02 is not supported. Use
dvdisaster for those.

**App:** the **Error correction** page does the same: choose the image,
its *Error-correction data* (an `.ecc` file) and optionally its *Map*,
then the *Action*: **Verify**, **Repair** (into a new file; the image is
never changed), **Protect** (creates `IMAGE.ecc`, with a *Redundancy*),
**For a disc** (an augmented copy sized for the chosen disc, to burn) or
**Project** (repair a backup project's `disc.dsr` folder), and start it with
the button at the top right, named after the action. The **STEPS** show what it does and the **RESULT** the verdict.
The Disc backup page's *Also create error-correction data* makes the
`.ecc` file with each backup.

ECC has been tested on generated images and files, not yet on burned discs.
See [ECC.md](ECC.md).

## 10. Audio CDs

```sh
drivesalvage audio info /dev/sr0
drivesalvage audio rip /dev/sr0 -o ~/Music/album --format flac --offset +6
drivesalvage audio verify ~/Music/album/disc.json
```

- `info` shows tracks, pregaps, hidden track one audio, CD-TEXT, the catalog
  number (MCN) and ISRCs. It reads no audio.
- `rip` writes one file per track and a whole-disc file with a cue sheet,
  plus `disc.log` (a human-readable rip log) and `disc.json`. `--name`
  changes `disc`.
- **Modes:** `paranoid` (the default; re-reads anything in doubt and reports
  the exact time of every position it could not confirm), `test-copy` (two
  reads, compared) and `burst` (one read).
- **Read offset:** most drives deliver audio shifted by a fixed number of
  samples. Give your drive's correction with `--offset N`. `--offset auto`
  takes it from drivesalvage's small built-in database and refuses if your
  drive is not listed. The default is 0.
- **AccurateRip:** `--accuraterip` checks your rip against the online
  database. Only the disc ID is sent. It is off by default.
- **Names:** `--names` (or `drivesalvage audio names /dev/sr0`) looks the
  album and track names up in MusicBrainz, sending only the disc ID and the
  track offsets. Off by default ([AUDIO.md](AUDIO.md)).
- `--format wav` (default) or `flac`. Nothing is overwritten without
  `--force`, and an interrupted rip leaves no files behind.

In the app, the **Audio CD** page rips with the same options: pick the
**Drive** (the tracks and CD-TEXT appear; **Read disc** reads a new disc),
then under **RIP** the mode (**Secure**, the CLI's `paranoid`; **Test &
copy**; **Burst**), the read offset (*Drive database offset*, or your own in samples),
the *File format*, *Check with AccurateRip*, *Names from MusicBrainz* (when
several releases match, *MusicBrainz release* picks one), the folder and
the name, and **Start rip** (top right). The **TRACKS** tab shows each track's progress
and checksums, **SECTOR MAP** the sectors read and re-read, and **PROBLEMS**
the positions that could not be confirmed; **Verify files** checks a
finished rip's files against its report, and **Verify a rip…** an earlier
one. See [AUDIO.md](AUDIO.md).

## 11. Burning discs and writing USB sticks

Burning is **off by default**. On the command line each write needs
`--write` and a confirmation that names the target. In the app, the
**Burn** page always starts with a **Dry run** (top right): choose **Disc**
or **USB stick**, the drive or stick, the **Image…** or **Folder…** and the
**OPTIONS** (speed, *Test write*, *Erase a rewritable disc*, *Leave the disc
appendable*, *Read back and compare*, the write offset for audio). The
**DRY RUN** panel shows the plan and the checks. A real write needs
**Settings › Opt-in › Writing** (*Allow burning discs and writing USB
sticks*) switched on, the identity shown under **CONFIRM** typed exactly,
and one more question after **Write…**. **Stop writing** asks first; the
**EVENTS** show the write's phases and the read-back. See [BURN.md](BURN.md).

### Burning a CD, DVD or Blu-ray

1. **Dry run** (writes nothing). It identifies the drive and the blank disc,
   prints the plan and the **identity** to confirm (the drive's serial
   number, a colon and the medium, for example `KZ3K1234:DVD-R`; copy it
   exactly as the dry run prints it):

   ```sh
   drivesalvage burn /dev/sr0 --info
   drivesalvage burn /dev/sr0 family-2024.iso
   ```

2. **Optional: simulate** (CD-R/RW and DVD-R/RW only; nothing is recorded):

   ```sh
   drivesalvage burn /dev/sr0 family-2024.iso --simulate --write --confirm 'KZ3K1234:DVD-R'
   ```

3. **Burn**, using the identity from the dry run:

   ```sh
   drivesalvage burn /dev/sr0 family-2024.iso --write --confirm 'KZ3K1234:DVD-R'
   ```

   On a terminal you may leave out `--confirm` and type the identity when
   asked. `--yes` never replaces the confirmation.

After burning, the disc is **read back and compared** with the source (skip
with `--no-verify`, but don't). Blocks that differ are listed, together with
the files they belong to. Exit status 0 means burned and verified.

More:

- A folder can be burned directly. It is mastered on the fly, and the `master`
  options apply.
- `--ecc OUT.iso` (ISO source, with `--write`) first makes an ECC-augmented
  copy that fills the disc and burns that copy ([section 9](#9-ecc-protection-for-your-archive)).
- Anything that erases a rewritable disc (`--blank quick|full`, `--format`,
  or overwriting a DVD+RW/DVD-RAM/BD-RE that holds data) also needs `--erase`.
- By default the disc is finalized. `--multisession` leaves it appendable.
- The source can never be the disc being written.

Burning has been tested against a virtual recorder and on one real drive
with a CD-R: an audio session with CD-TEXT, then a data session appended
and finalized, both verified ([HWTEST.md](HWTEST.md#real-cd-test-2026-12-22)).
DVD, Blu-ray and rewritable discs have not been burned on a real drive yet.
Make your first burns with discs you can afford to lose. Detail:
[BURN.md](BURN.md).

### Writing an image to a USB stick

```sh
drivesalvage write-image debian.iso --to /dev/sdb          # dry run: checks + identity
sudo drivesalvage write-image debian.iso --to /dev/sdb --write --confirm '4C530001234567890123'
```

The dry run prints every check and the disk's identity (its serial number,
or `MODEL-SIZE`). It refuses partitions, optical drives, mounted or in-use
disks, system disks and internal (fixed) disks unless `--allow-fixed-disk`,
and it refuses the disk the image itself is stored on. `--unmount` unmounts
the stick's partitions after the confirmation. After writing, the stick is
read back and compared. A stick that reads back differently is failing or
fake. Writing needs root (or the `disk` group). See
[WRITE-IMAGE.md](WRITE-IMAGE.md).

## 12. Tape capture (FireWire DV)

drivesalvage copies MiniDV, Digital8 and HDV tapes from a camcorder over
FireWire, bit for bit, one file per scene named by the date it was filmed.
You need a FireWire card (a Texas Instruments chipset is best) and a 4-pin
to 6-pin FireWire 400 cable; put the camera in PLAY/VCR mode on mains power.

```sh
drivesalvage dv list                       # is the camera seen, and may I use it?
drivesalvage dv capture -o ~/Video/tape01  # rewind, play, split into scenes, stop at the end
drivesalvage dv recover ~/Video/tape01     # re-read damaged frames, keep the best copy
drivesalvage dv convert ~/Video/tape01     # MP4 copies for watching (needs ffmpeg)
```

**In the app:** open **Tape capture**. The **CAMERA** panel says whether a
camera is found and, if not, exactly what to do (fit a card, connect and
switch on the camera, or run the shown commands for permission: **Copy
commands** puts them on the clipboard). Its **TAPE** buttons rewind, play,
pause, stop and wind the tape. Under **CAPTURE** give the *Tape name* and
where to *Save in*, press **Capture** and watch the **SCENES** appear;
**Stop** stops cleanly and keeps what was captured. If the status reports
damaged frames, use **Recover damaged frames** (on the **REPAIR & COPIES**
tab, **Recover**); **Make MP4 copies** gives files that play anywhere
(needs ffmpeg). A camera that refuses the app's play button: switch on
*Press PLAY on the camera myself*. **Open project…** shows a tape captured
earlier.

The tape is only ever played, wound and stopped; drivesalvage never records
to it. The udev rules installed by the package give the desktop user access
to FireWire DV camcorders (`/dev/fw*`). **Status:** tested against a
simulated camcorder only; the first run with a real camera is still to
come. See [DV-CAPTURE.md](DV-CAPTURE.md) for the full guide and a first-run
checklist for the Panasonic NV-GS180 and Canon MV890.

## 13. Diagnostics

**What is wrong with this drive?**

```sh
sudo drivesalvage diagnose /dev/sdX
drivesalvage diagnose /dev/sr0
```

`diagnose` reads what the drive reports (identity, SMART, logs), compares it
with the built-in database of known controllers and firmware defects, and
explains in plain language what is likely wrong, what can be recovered and the
next safe step, with the exact commands. For a disk the advice always starts
with imaging it. The result is one of `no_problem_found` (not a guarantee),
`degraded`, `failing`, `firmware_failure` or `no_medium` (an optical drive
without a readable disc). The exit status is 1 for degraded, failing or
firmware failure. It sends only the read-only identify and log commands.

Raw data:

```sh
sudo drivesalvage identify /dev/sdX     # identity (ATA or NVMe)
sudo drivesalvage logs /dev/sdX         # SMART and standard logs
drivesalvage optical identify /dev/sr0  # drive, features, the inserted disc
```

You can also diagnose saved output, for example from another computer:
`drivesalvage diagnose --from-json smart.json` (any `--json` output of
`identify`, `logs`, `optical identify`, or `smartctl --json`).

**Firmware.** `sudo drivesalvage firmware identify /dev/sdX` shows the firmware
revision, how the drive can be updated and the known images in the database.
It never flashes anything. See [DIAGNOSE.md](DIAGNOSE.md).

**The database.** `drivesalvage db list`, `drivesalvage db show ID`. The
database is compiled in, works offline and cites public sources. Much of it
is seed data that has not been checked on hardware yet. See [DB.md](DB.md).

**App:** the **Drives** page lists optical drives and disks; select one to
see what it is, its **CAPABILITIES** (media profiles, what it writes), what
the **DRIVE DATABASE** knows about it, its **HEALTH (SMART)** (root needed
for disks), its **CONNECTION** from the host controller to the device and
its **FIRMWARE**. **Check again** asks the device again; **Diagnose…** opens
the **Diagnose** page with it chosen. There, the diagnosis (also from
**Saved reports…** of another computer) shows the state, **FINDINGS**,
**WHAT TO DO** (still recoverable, next steps, do not) and the whole
**REPORT** as text; **Copy report** puts it on the clipboard, and the next
step's button opens the page for it with the device chosen.

## 14. Where logs and files are

### Desktop app

| What | Where |
|---|---|
| Settings | `~/.config/drivesalvage/settings.json` (`$XDG_CONFIG_HOME/drivesalvage/`), saved immediately |
| Job index (Work log page) | `~/.local/state/drivesalvage/jobs.jsonl` (`$XDG_STATE_HOME/drivesalvage/`) |
| Each job's work log | `worklog.jsonl` and `worklog.txt` in the job's folder |
| Work logs of jobs without an output folder of their own | `~/.local/state/drivesalvage/jobs/KIND-TIME/` |
| Disc backups | one folder per backup in your backup folder |
| Disk rescues | one folder per rescue in your rescue folder (`NAME.img`, `NAME.map`, `case-log.jsonl`, work log) |

The **Work log** page lists every job newest first, with a search and a
*Kind* filter. Select one to read the exact commands it ran, every failed
read and warning, and the result. *Only problems* hides the rest, the work
log has its own search, and **Open folder** shows the job folder.

### Command line

- **Case logs.** `image --case-log PATH` appends the safety report, the plan,
  every pass, SMART snapshots and the end of the run (JSON Lines). A `.dsr`
  project keeps its own case log in `events.jsonl`.
- **`.dsr` project essentials.** A folder with `manifest.json` (the entry
  point), `events.jsonl` (case log), `observations/log-NNNN.dsm` (every read)
  and `resolved/gen-NNNNNN/` (`image`, `image.map`, `report.jsonl` with one
  line per sector, `summary.json`). Use `dsr info` to see it and `dsr verify`
  to check every checksum. Copy or move the whole folder, never single files.
  Format: `crates/dsr/DSR-FORMAT.md` in the source.
- **Virtual drives.** State: `$XDG_STATE_HOME/drivesalvage/vdrive-state.json`
  (usually `~/.local/state/drivesalvage/`). Daemon log:
  `vdrive-daemon.log` in the same folder. Socket:
  `$XDG_RUNTIME_DIR/drivesalvage/vdrive.sock`. Data-mount files:
  `$XDG_RUNTIME_DIR/drivesalvage/data/`. CD projects exported for a virtual
  drive: `~/.cache/drivesalvage/vdrive/` (safe to delete; they are
  re-created when needed).
- **Audio rips.** `NAME.log` and `NAME.json` in the output folder.
- **Machine-readable output.** Most commands take `--json` (one JSON report).
  `image`, `optical read`, `optical recover`, `disc salvage`, `hash`, `ecc`,
  `audio rip`, `burn` and `write-image` take `--progress jsonl` for live JSON
  Lines on stdout ending in one `"type":"result"` line. See
  [PROGRESS.md](PROGRESS.md).

## 15. The safety model in one page

The first rule of recovery is **do not make it worse**.

- **Read-only by default.** Every command drivesalvage can send to a device is
  in a compile-time allow-list, and each entry is marked with its effect and
  the standard it comes from. The default policy permits only reads. Unknown
  commands count as writes and are refused before anything is sent.
- **Optical drives** get only allow-listed read commands: no eject, no tray
  lock, no write, no blank, no format, no vendor commands. There is no
  decryption of any kind.
- **Disks** are opened read-only. `image` needs `--allow-device-source` before
  it reads a real disk, and `--allow-zfs-member` for a disk in an imported ZFS
  pool. Both are recorded in the case log. The pre-checks refuse outputs on
  the source disk.
- **Explicit opt-ins:**
  - `--allow-drive-state`: temporary read speed and retry count, restored at
    the end;
  - `--fua-retries`, `--omnidrive`, `image --command-timeout`: extra read
    methods, off by default;
  - `--wait-reconnect`, `--read-timeout`: for disks that drop off the bus;
  - `burn --write` and `write-image --write`: the only writes. Each needs a
    confirmation naming the exact drive/medium or disk, and `--yes` never
    replaces it. Erasing a rewritable disc also needs `--erase`.
- **No overwriting.** Outputs are never replaced without `--force`, and some,
  like `dsr export`, are never replaced at all. Many commands write to a
  temporary name and rename at the end, so Ctrl-C leaves no half-written
  output.
- **The source is never the target.** Outputs may not land on the disk being
  rescued. `burn` refuses a source on the disc being burned, and
  `write-image` refuses a stick that holds the image.
- **Encrypted volumes** open only with your own key, tried once per key
  slot; keys are never taken from the command line and never logged.
- **Virtual drives** never send anything to a real device, and refuse every
  write to their medium. Data mounts are read-only at every layer, and
  unreadable sectors are errors, never zeros.
- **Network.** Nothing goes online unless you switch it on: AccurateRip and
  MusicBrainz lookups send only disc IDs and track offsets; ntfy, webhook
  and e-mail alerts send the alert to the server you set.

The full policy: [SAFETY.md](SAFETY.md).

## 16. Troubleshooting

### "Permission denied" on `/dev/sr0` or `/dev/sg*`

- At the desktop the udev rules give you access. Right after installing, log
  out and back in, or restart once, so they apply to drives that were already
  connected.
- Over SSH: `sudo usermod -aG cdrom $USER`, then log out and in.
- Check with `ls -l /dev/sr0 /dev/sg*` and `getfacl /dev/sr0`.
- Hard disks (`/dev/sdX`, `/dev/nvme…`) are *not* covered by the rules. Use
  `sudo`.
- `--allow-drive-state` needs root, or the polkit prompt of
  `drivesalvage-helper` at the desktop
  ([Drive speed and retries without sudo](#drive-speed-and-retries-without-sudo)).

### The disc is not detected

- Press F5 in the app (refresh). Wait until the drive stops spinning up.
- `drivesalvage optical identify /dev/sr0` shows what the drive reports.
  `Insert a disc` means that the drive reports no readable disc, and *Blank
  disc* means that there is nothing to back up.
- No `/dev/sr0` at all: check the cable or USB connection. `sudo modprobe
  sr_mod` loads the kernel's CD driver.
- Some discs read in one drive and not in another. Try a second drive
  ([section 5](#5-damaged-discs)).

### `vdrive mount` refuses

| Message | What to do |
|---|---|
| `/dev/vhba_ctl does not exist` | Install `vhba-dkms` and run `sudo modprobe vhba`. |
| `no permission to open /dev/vhba_ctl` | Use the desktop session (the udev rule gives the desktop user access), or join the group that owns it. Log out and in. |
| `the kernel made no block device` | `sudo modprobe sr_mod` |
| `drive N's disc is mounted at ...` | Unmount it first, or use `--force`. |

If you don't need a whole drive, `vdrive data-mount` works without vhba.

### Secure Boot and vhba-dkms

On a computer with Secure Boot, the kernel only loads signed modules. When
`vhba-dkms` is installed, DKMS may ask you to choose a password and enrol a
Machine Owner Key (MOK). At the next reboot a blue *MOK management* screen
appears. Choose to enrol the key and enter that password. Until that is done,
`sudo modprobe vhba` fails, and `vdrive mount` reports that `/dev/vhba_ctl`
does not exist.

### `data-mount` fails

- It needs `fuse3` and `udisks2` (both recommended by the package).
- `udisks refused ...`: udisks2 allows mounts only from the active local
  desktop session. Run the command there. The view itself still works, and
  [VDRIVE.md](VDRIVE.md) shows how to attach it as root instead.
- "Transport endpoint is not connected" on a data view folder: the process
  serving it was killed. Run `fusermount3 -u DIR`, or wait for the next start
  of the daemon, which clears it.

### A run was interrupted

Nothing is lost. Run the same command again:

- `optical read --project` continues in the same project, and the app's
  *Read damaged areas again* (or *Open project…*) does the same.
- `image` continues from its mapfile, and the app's *Continue a rescue…*
  does the same.
- Interrupted `convert`, `ecc`, `audio rip` and `master` runs leave no
  partial output. Just start again.

A stopped `burn` or `write-image` is different: the disc or stick then holds
a partial copy and must be written again.

### "Output exists" / refused to overwrite

drivesalvage never replaces files silently. Choose a new output name, or add
`--force` where the command offers it (`disc extract`, `disc sessions`,
`disc salvage`, `convert`, `master`, `hash --dat-out`, `ecc`, `audio rip`).
`dsr export` has no `--force`: export to a new name. For `image`, an existing
image without its mapfile is refused on purpose. Give the matching mapfile to
resume, or pick a new name.

### The app shows SMART health as *unknown*

Reading SMART data needs root. The rescue itself only needs read access to
the disk ([section 7](#7-disk-rescue-failing-hard-disks-ssds-and-usb-sticks)).

### Reporting a problem

Include:

- the output of `drivesalvage --version` (or the app's **About** page,
  whose **DIAGNOSTICS BUNDLE** collects version, settings without secrets,
  drives and the last jobs into a folder of plain-text files);
- the work log of the job (`worklog.txt` in its folder, or the **Work log**
  page), the case log (`case-log.jsonl`, `events.jsonl` of a `.dsr`
  project), or the command's `--json` output;
- `drivesalvage optical identify /dev/srN --json` or `drivesalvage identify
  /dev/sdX --json` for the drive;
- for kernel errors, the end of `sudo dmesg`.

Before you share logs, check them. They contain drive serial numbers and the
names of files on your discs.
