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

What it does **not** do:

- It does not decrypt anything and does not remove copy protection. Protection
  features are only reported.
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
name with `~rc3` in place of `.rc3`).

To remove it again:

```sh
sudo apt remove drivesalvage
```

Removing the package does not delete your backups, settings or logs (see
[section 14](#14-where-logs-and-files-are)).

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
its **About** page (**⋮** menu or F10 → About). Include this line when you report a problem.

### Building from source

```sh
cargo build --release
scripts/release.sh        # builds the .deb and SHA256SUMS into dist/
```

The desktop app (`drivesalvage-gui`) needs Rust 1.96 or later and the
fontconfig development files (`libfontconfig-dev`, `pkg-config`). The deprecated GTK app still in the source tree needs
the GTK 4 and libadwaita development files (`libgtk-4-dev`,
`libadwaita-1-dev`, `pkg-config`) for a plain `cargo build`; leave it out
with `cargo build --release -p drivesalvage -p drivesalvage-gui -p
drivesalvage-helper`. `scripts/release.sh` also needs `cargo-deb` (`cargo install cargo-deb`), `python3` and `dpkg-dev`, and
for its checks `lintian`, `desktop-file-utils` and `appstream`.
`scripts/release-container-test.sh dist/drivesalvage_*.deb` installs the
package into a throwaway podman container, checks it and removes it again.
A `.deb` built on a newer system needs that system's glibc; the published
packages are built with `scripts/release-in-container.sh`, which runs
`scripts/release.sh` in a pinned Debian 13 image (see CONTRIBUTING.md).

## 3. Your first backup of a CD or DVD

### In the desktop app

Open **Drivesalvage** from the app grid. The sidebar lists the pages; Ctrl+1
to Ctrl+9 open the first nine (Disc backup, Audio CD, Disc library, Disk
rescue, Files, Diagnose, Images, Salvage, Create image), Ctrl+? shows every
shortcut.

1. Open **Disc backup**.
2. **Backup folder**: click *Choose…* and pick where backups go, ideally a
   disk with plenty of space. The app remembers it.
3. Insert the disc. The *Disc* row shows its label and type. If it says
   *Insert a disc* or *Blank disc*, there is nothing to back up yet.
4. Leave **Read passes** at 3 to start with. This is one forward pass, then
   retries of the sectors that failed.
5. Leave **Extract intact files** on. Every file that was read completely is
   then copied into a `files` folder.
6. Click **Start backup** (or press Ctrl+Return).

While it runs you see progress, speed, time left and a **sector map** that
fills in as the drive reads:

| Colour | Meaning |
|---|---|
| green | read |
| blue | read on a retry |
| grey | not tried yet |
| amber | failed, a retry is still to come |
| red | unreadable |

Hover over a cell to see its sector range. The outlined cell is where the drive
is reading now. **Cancel** (Ctrl+.) stops after the current read. Nothing is
lost, because everything read so far is kept in the project.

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

When every file is intact the disc is ejected (Settings → *Eject when
finished*).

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

1. **Choose** an empty folder for the library (it is remembered), pick the
   drive, and set how long one disc may take (*Minutes per disc*, 20 by
   default).
2. **Start Batch** and insert the first disc. The page says **Insert the
   next disc** whenever it is waiting.
3. Each disc is identified, backed up, its files extracted and checked,
   catalogued, and the tray opens (with a sound, if you like). Put the next
   disc in and close the tray; nothing else to click.
4. A disc the library already has is skipped and ejected. A damaged disc,
   or one that takes longer than its time, is saved as far as it got and
   goes on the **needs another pass** list, so it does not hold up the box.
   **Retry Discs That Need Another Pass** reads only those again, later or
   in another drive.
5. **Stop Batch** whenever you like; a disc stopped half-way continues
   where it stopped when you insert it again.

With more than one drive, choose **All drives at once**: each drive gets a
card (what it is doing, its disc, its progress) and you feed whichever
drive opens. The same disc in two drives is read once. A drive whose discs
fail three times in a row stops and says it **needs attention**; the
others go on. **Stop after this many discs** ends the batch at a count.

Copy-protected DVDs and Blu-ray discs are recognised (from what the drive
and the disc report) and, by default, copied as they are: drivesalvage
never decrypts. Set **Copy-protected discs** to *Skip and eject* to leave
them out.

Settings you use for a kind of box (more passes for scratched CDs, a
longer time per disc) can be kept as a **preset** in the library. When a
batch ends the page shows its **batch report**: every disc, how it ended,
which drive read it and the image's SHA-256, also saved as a page in the
library's `batches` folder (**Batch Reports…** lists them).

Below the batch, the **catalogue** lists every disc with its photos. Search
for a label, a file name, a date or your own notes ("Grandma"), or show only
photos; open a disc for its files, damage, notes and folder.
**Duplicates…** shows discs and files you have more than once, and
**Export HTML Index** writes a page you can open in any browser, offline.

On the command line:

```sh
drivesalvage archive run --drive /dev/sr0 --library ~/Discs
drivesalvage archive run --drive /dev/sr0 --drive /dev/sr1 --library ~/Discs
drivesalvage archive retry --drive /dev/sr0 --library ~/Discs
drivesalvage archive batches ~/Discs
drivesalvage archive search ~/Discs lofoten --type photo
drivesalvage archive export ~/Discs --html ~/Discs/html
```

Now and then, **Check Library…** (`drivesalvage archive check ~/Discs`)
reads everything in the library again and tells you about files that
changed, went missing or cannot be read, so you notice a failing disk while
the discs are still there. Images with error-correction data can be
repaired into a copy. A weekly check can be switched on as a systemd user
timer.

To be told when a disc or a batch needs you, switch on **Settings →
Alerts**: desktop notifications, and if you like ntfy (your phone), a
webhook or e-mail ([ALERTS.md](ALERTS.md)). Disc robots: [LOADER.md](LOADER.md).

Audio CDs can get their album name from MusicBrainz as they are archived:
switch on **Name audio CDs from MusicBrainz** in the page's **Background**
group (it goes online only then). The weekly library check is the
**Check the library every week** switch there.

To feed discs without keeping the app open, switch on **Keep archiving in
the background**. A small background service then starts a batch whenever
you insert a disc, and ends it after ten minutes without a new one; the
page shows its batch and controls it whenever you open the app. It is off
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

The page shows one of three endings with a one-line verdict:

| Ending | Meaning |
|---|---|
| **Finished** (green) | Everything that matters was read. |
| **Finished, with damage** (amber) | Some files could not be read completely. |
| **Stopped** | You cancelled, or an error stopped the job. The project keeps what was read. |

Typical verdict lines:

- `All 412 files intact`: every file was read completely. If you also see
  `· 7 unreadable sectors outside all files`, the unread sectors hold no file
  (for example the run-out blocks at the end of a track-at-once CD-R). They do
  not make the result damaged.
- `3 files damaged, 96 KiB missing, 0 unknown, 0 lost areas`: three files
  have holes. *Unknown* files could not be judged, and *lost areas* are parts
  of the directory structure that could not be read.
- `Filesystem unreadable; file integrity unknown`: the directory structure
  could not be read. The image is still saved. Try more passes or another
  drive ([section 5](#5-damaged-discs)).
- `… — failed sectors 120 → 8`: after *Read Damaged Areas Again*, how many
  sectors were still unread before and after.
- `· 2 sessions`: a multi-session disc.

### File statuses

In the app's **Files** list (filter: *All files*, *Damaged and lost*,
*Intact*):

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

- `Everything rescued (…)`
- `X of Y rescued; Z unreadable in N areas`
- `Stopped: X of Y rescued so far. Start again to resume.`
- `The rescue failed; see the work log`

### Health

The Drives and Disk rescue pages show SMART health as *good*, *warning*,
*failing* or *unknown* (*unknown* means the app was not run as root). The CLI's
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

**App:** after a backup with damage, click **Read Damaged Areas Again**. Put
the original disc in first, because the app checks that it is the same disc.
To continue an older backup, use **Open Project…** and pick its `.dsr`
folder. **Re-export** writes a fresh image and report from the project
without a disc.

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
first could not. **App:** read the disc again in another drive (pick it as the
*Optical drive*) with *Read Damaged Areas Again*. **CLI:**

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

- **App:** Settings → **Drive speed and retries** (off by default).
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
`files` folder. On the **Images** page, **Open Image…** (Ctrl+O) opens an
ISO, BIN/CUE, CloneCD image or a rescued `.img`, and **Extract Intact Files…**
copies them into a folder of your choice. *Open File* and *Open Folder*
open the selected file or its folder.

**CLI:**

```sh
drivesalvage disc extract photos-2009.iso --map photos-2009.iso.map -o ~/Recovered/photos-2009
```

The folder tree of the disc is kept. Nothing is overwritten unless you add
`--force`.

### Damaged files too

A photo with a small hole is often still usable.

**App:** **Save Damaged Files…** writes every file, including the damaged ones,
into a new folder. Unreadable bytes are zero-filled and listed in
`NAME.damage.json` next to each file.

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
app, open the **Salvage** page (or **Salvage…** on the Images page): it shows
each damaged file with a preview and how much of it is usable. See
[SALVAGE.md](SALVAGE.md) and [UI.md](UI.md#salvage).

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
[Troubleshooting](#16-troubleshooting)). The app has no virtual drive page.
Use the CLI. Detail: [VDRIVE.md](VDRIVE.md).

## 7. Disk rescue: failing hard disks, SSDs and USB sticks

The rule: **copy the disk first, then work on the copy.** Every hour a failing
disk runs may cost more data. Do not run `fsck`/`chkdsk` on it, do not write
to it, and power a clicking disk down until you are ready.

### In the desktop app

1. Open **Disk rescue**.
2. **Source**: pick the disk. The list shows model, size, bus, serial and
   SMART health. Disks the running system uses or that are mounted are
   marked. You can also pick an image file.
3. **Destination**: a rescue folder on a **different disk** from the source.
   Each rescue gets its own folder `NAME-DATE` with `NAME.img`, `NAME.map`,
   `case-log.jsonl` and the work log.
4. Switch on **Allow reading this disk**. drivesalvage only reads it. The
   switch confirms that you picked the right disk.
5. Read the **Safety checks**. A red check stops the rescue before anything is
   read. These are the same checks as `drivesalvage image` on the CLI.
6. Start the rescue (Ctrl+Return).

Options: *Wait for a disk that disconnects* (USB disks often drop off the bus
at a bad area; the rescue waits for the same disk, checked by model, serial
and size), *Shorter read timeout*, retry passes, copy backwards, skip
scraping, direct reads. The first two need root.

To continue a stopped rescue, use **Resume an earlier rescue** and pick its
folder. The map says what is left.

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
  pre-checks refuse otherwise.
- **Resume:** Ctrl-C saves the map. Run the same command again to continue.
- Phases: copying (skipping over trouble), trimming, sweeping, scraping, then
  retrying (`--retry-passes N`; default 0 with the built-in engine).
- A USB disk that keeps dropping off: add `--wait-reconnect` (waits up to 600
  s for the *same* disk, recognised by model, serial and size) and
  `--read-timeout 10`. Both need root.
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

In the app: after the rescue, **Browse the Files** (or open **Files** and
choose the image; the map is found next to it), then **Read Files**. The
page says in one line what is there ("1,204 photos intact, 12 damaged, 37
deleted files can probably be recovered") and lists the files as a tree.
Each file is *Intact*, *Damaged* (parts were not rescued), *Lost* (its
record is gone) or, with **Show deleted files**, *Deleted* with how likely
it comes back. Select files or folders, or nothing, and use **Copy
Selected…** or **Copy Everything…** into a new folder: damaged files get
zeros where nothing could be read and a `.damage.json` listing the holes;
deleted files go into `_deleted/` with a `.recovery.json`; overwritten ones
are left out.

On the command line:

```sh
drivesalvage disk info rescue.img                    # what is on it, in plain words
drivesalvage disk files rescue.img --deleted         # every file and its state
drivesalvage disk extract rescue.img -o recovered --include-damaged --deleted
```

If no partition shows up (a wiped or damaged partition table), add
`--search`; the app searches by itself when it finds nothing. Deleted files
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

## 8. Images and conversion

**App:** the **Images** page opens an image and shows its layout, the map
when one lies next to it (`NAME.map`) and the file list. **Convert…** writes
another format, and *Repair while converting* fixes damaged raw CD sectors
with their own error-correction data where possible. **Verify** checks every
sector.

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

In the app, the **Audio CD** page rips with the same options. See
[AUDIO.md](AUDIO.md) and [UI.md](UI.md#audio-cd).

## 11. Burning discs and writing USB sticks

Burning is **off by default**. On the command line each write needs
`--write` and a confirmation that names the target. In the app, the **Burn**
page always starts with a dry run; a real write needs **Settings › Writing**
switched on, the identity typed exactly, and one more confirmation. See
[UI.md](UI.md#burn).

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

Burning has been tested against a virtual recorder only, not yet on a real
drive. Make your first burns with discs you can afford to lose. Detail:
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

**In the app:** open **Tape capture**. The Camera box says whether a camera
is found and, if not, exactly what to do (fit a card, connect and switch on
the camera, or run the shown commands for permission). Give the tape a name,
press **Capture** and watch the scenes appear; Cancel stops cleanly and
keeps what was captured. If the verdict reports damaged frames, press
**Recover**; **Make MP4 Copies** gives files that play anywhere (needs
ffmpeg). A camera that refuses the app's play button: switch on *Press PLAY
on the camera myself*.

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

**App:** the **Drives** page lists optical drives and disks and shows the
identity, features, the inserted disc and, for disks, SMART health and logs
(root needed for disks).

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

The **Work log** page lists every job newest first. Select one to read the
exact commands it ran, every failed read and warning, and the result.
*Only problems* hides the rest, and the folder button opens the job folder.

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

- `optical read --project` continues in the same project, and the app's *Read
  Damaged Areas Again* does the same.
- `image` continues from its mapfile, and the app's *Resume an earlier
  rescue* does the same.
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

- the output of `drivesalvage --version` (or the About dialog);
- the work log of the job (`worklog.txt` in its folder, or the **Work log**
  page), the case log (`case-log.jsonl`, `events.jsonl` of a `.dsr`
  project), or the command's `--json` output;
- `drivesalvage optical identify /dev/srN --json` or `drivesalvage identify
  /dev/sdX --json` for the drive;
- for kernel errors, the end of `sudo dmesg`.

Before you share logs, check them. They contain drive serial numbers and the
names of files on your discs.
