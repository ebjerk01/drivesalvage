<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# File backup (`backup`)

drivesalvage rescues data; `drivesalvage backup` keeps it safe afterwards.
It makes regular, versioned and verifiable backups of folders, such as
rescued files or a photo library, into a **repository**: a folder on
another disk, a USB disk or a NAS mount. (Backing up *discs* is a different
thing: see [HANDBOOK.md](HANDBOOK.md) and [ARCHIVE.md](ARCHIVE.md).)

```sh
drivesalvage backup init /media/backup/repo --parity normal
drivesalvage backup run /media/backup/repo ~/Photos ~/Rescued --exclude '*.tmp'
drivesalvage backup list /media/backup/repo
drivesalvage backup restore /media/backup/repo latest -o ~/restored
drivesalvage backup verify /media/backup/repo --full
```

## What you get

- **Versions.** Every run is a **snapshot** of the folders as they were.
  Old snapshots stay until you prune them.
- **Deduplication.** Files are cut into chunks by their content
  (content-defined chunking, about 1 MiB each) and every chunk is stored
  once. A second run of an unchanged folder stores almost nothing, and does
  not even read files whose size, times and inode did not change. An edit
  in the middle of a big file stores only the chunks around the edit; a
  copy of a file under another name stores nothing new.
- **Compression** with LZ4 (default) or deflate, skipped for data that
  does not compress (photos, video).
- **Self-checking.** Everything is named by its SHA-256. `verify` proves
  the repository intact and lists exactly which backed-up files any damage
  affects.
- **Parity** (optional, `init --parity`): Reed-Solomon error-correction
  data for every pack file, the same codec as [`ecc`](ECC.md). Bit rot on
  the backup disk is repaired with `verify --full --repair`.
- **Crash safety.** A run that is stopped, killed or loses power never
  harms earlier snapshots. Data stored before the stop is reused by the
  next run.
- **Failing sources.** With `--skip-unreadable`, a file that cannot be
  read completely (a dying disk) is stored with zeros where reading failed,
  and the snapshot records exactly which bytes; everything else is backed
  up. Without it, the run stops at the first read error and says so.
  Tested against a `scsi_debug` disk with 8 KiB of bad sectors under
  ext4: the kernel fails whole page-cache pages, so 16 KiB were recorded
  as unreadable (and restored as zeros); every other byte came back.
- **Schedules** as systemd user timers, off until you switch them on, and
  **alerts** when a scheduled backup fails, is incomplete or is overdue.

What it does not do (yet): encryption (the format has room for it; see
[FBACKUP-FORMAT.md](FBACKUP-FORMAT.md)) and network repositories other than
a mounted folder. Hard links are kept (below), but only between names
backed up in the same source folder; hard-linked symlinks and device nodes
are restored as separate entries.

## Creating a repository

```sh
drivesalvage backup init REPO [--parity none|low|normal|high|N%]
                              [--compression lz4|deflate|none] [--chunk-size SIZE]
```

`REPO` must be a new or empty folder. Choose parity now: it applies to
every pack written later (`verify --repair` adds it to older packs).

| `--parity` | Extra space | Repairs per 255 blocks of a pack |
|---|---|---|
| `none` (default) | 0 | nothing (damage is still detected) |
| `low` | 6.7 % | 16 damaged 4 KiB blocks |
| `normal` | 14.3 % | 32 |
| `high` | 33.5 % | 64 |

`--chunk-size` sets the average chunk (a power of two, 4 KiB to 16 MiB;
default 1 MiB). Smaller chunks deduplicate small edits better and make the
index larger.

## Backing up

```sh
drivesalvage backup run REPO PATH... [--exclude GLOB]... [--include GLOB]...
    [--one-file-system] [--skip-unreadable] [--tag TAG]... [--no-parent]
    [--no-scan] [--wait] [--progress text|jsonl|none] [--json]
```

- Each `PATH` becomes one entry at the top of the snapshot, named by its
  last component (`~/Photos` → `Photos`). Two sources with the same name
  are refused. A symlink given as a `PATH` is followed; symlinks inside are
  stored as links.
- `--exclude GLOB`: a pattern without `/` matches names at any depth
  (`*.tmp`, `node_modules`, `.cache`); with `/` it matches the absolute path
  (`/home/me/Videos/**`, `**/build/*.o`). `*` and `?` stay within one
  path component, `**` spans components, `[a-z]` and `[!a-z]` are sets.
  An excluded folder is skipped entirely.
- `--include GLOB`: only files that match are backed up; folders are still
  searched and kept when something in them is.
- `--one-file-system`: mount points below a source are kept as empty
  folders, not entered.
- Metadata kept: permissions, owner and group, modification time
  (nanoseconds), symlink targets, extended attributes (up to 64 KiB per
  file), names that are not UTF-8. Fifos, sockets and device nodes are
  listed but not restored.
- **Hard links**: a file with more than one name records its link group
  (device and inode). Its content is read once per source and stored once;
  `restore` makes the names hard links again (see Restoring). The summary
  counts the further names. Snapshots with hard links cannot be read by
  drivesalvage versions before hard link support: they refuse them
  ("not supported: snapshot flags 0x0002") rather than restore the links
  as separate copies without saying so; snapshots without hard links stay
  readable by them.
- The **parent** snapshot (the newest one of the same job, or else of the
  same sources) tells which files are unchanged; `--no-parent` reads
  everything again (it still stores nothing that is already there).
- `--wait` waits when another backup or prune is using the repository;
  otherwise the run stops at once with a message.
- Ctrl-C (or the app's Stop) ends the run cleanly: no snapshot is written;
  what was stored is kept and reused.

The summary shows new, changed and unchanged files, how much was read and
how much was stored after deduplication and compression. Exit code 1 means
the snapshot was saved but is **incomplete** (some files could not be read;
they are listed). `--json` has every figure; `--progress jsonl` streams
progress lines.

## Looking at backups

```sh
drivesalvage backup list REPO [--job NAME]
drivesalvage backup info REPO          # sizes and the deduplication ratio
drivesalvage backup ls REPO SNAPSHOT [PATH] [-r] [-l]
drivesalvage backup cat REPO SNAPSHOT PATH > file
drivesalvage backup diff REPO SNAPSHOT SNAPSHOT
```

`SNAPSHOT` is an id (at least 4 hex digits of the id `list` shows),
`latest`, or `latest:JOB`. `ls -l` marks files that were unreadable when
they were backed up. A hard-linked file is marked
`[hard link group DEV:INODE, N names]`: names of one source with the same
group are one file (N counts its names at backup time, also those outside
the backed-up folders). `--json` has `link_group` and `nlink` on such
entries. `diff` prints `+` added, `-` removed, `M` content
changed, `U` only metadata changed, `T` type changed.

## Restoring

```sh
drivesalvage backup restore REPO SNAPSHOT -o NEW_FOLDER [--path PATH]...
    [--force] [--no-metadata]
```

Restores go into a **new** folder; an existing one needs `--force` (and
then files in it are replaced, never followed through symlinks).
`--path Photos/2020` restores only that part, at the same place below the
target. Every chunk is checked while it is read. Files are reported:

- **intact**: every byte came back as it was backed up;
- **damaged (repository)**: chunks are damaged or missing in the
  repository; those byte ranges are zeros. Run `verify --full --repair`, or
  restore the file from an older snapshot;
- **damaged (source)**: the file could not be read completely when it was
  backed up; those ranges are zeros.

Hard links: the names of a link group that one restore brings back
become hard links to the first of them restored, also across several
`--path` arguments of the same source; a name restored without the others
(for example a single `--path`) is a plain file. Names whose recorded
content differs are never linked (a warning says so), and when the target
file system refuses a link the name is restored as a copy. The report
counts them as `hard_links`. Snapshots made before hard link support
restore the names as separate files, as they always did.

Permissions, times and extended attributes are restored; owners only when
running as root. Runs of zeros are restored as holes (sparse files).
Restored files are not flushed one by one (that made a restore of 20,000
small files take a minute on ZFS); run `sync` before unplugging the target
disk.

## Checking and repairing

```sh
drivesalvage backup verify REPO [--full] [--repair]
```

- Quick (default): index files, every pack the index names is present,
  every snapshot file, and every folder listing of every snapshot is read
  and checked; every file chunk must be in the index.
- `--full`: reads every byte of every pack back and checks the pack's
  SHA-256 and every chunk's.
- `--repair`: repairs damaged packs from their parity (into a new file,
  checked against the pack's id before it replaces the damaged one),
  rebuilds a lost or damaged index from the packs, indexes packs left by an
  interrupted run, and creates missing parity.

The report names every backed-up file the remaining damage affects.
Exit code 1 when something is wrong.

## Keeping the right snapshots (prune)

```sh
drivesalvage backup prune REPO --keep-daily 7 --keep-weekly 4 --keep-monthly 12 --dry-run
drivesalvage backup prune REPO --keep-daily 7 --keep-weekly 4 --keep-monthly 12
```

Per group (a job, or else the same sources on the same computer) prune
keeps the newest `--keep-last N` snapshots, the newest snapshot of each of
the newest N hours / days / weeks (ISO) / months / years that have one
(`--keep-hourly`, `--keep-daily`, `--keep-weekly`, `--keep-monthly`,
`--keep-yearly`, local time), and every snapshot younger than
`--keep-within DAYS`. The rules add up: a snapshot is kept when any rule
wants it, and the output says which. `--job NAME` limits prune to one job.

Then it frees the space: packs nothing uses are deleted, packs that are at
least a quarter unused (`--repack-threshold`) are rewritten with what is
still used, and the index is rewritten. New packs and the new index are
written before anything is deleted, so an interrupted prune leaves a
working repository. Prune refuses to run on a repository whose index or
folder listings are damaged (run `verify --repair` first) and never removes
every snapshot (at least one rule is required). `--dry-run` shows the
decisions and the space that would be freed, and changes nothing.

## Jobs, schedules and alerts

A **job** saves a backup's settings under
`~/.config/drivesalvage/backup-jobs/NAME.json` (the same folder as the
app's settings and the alert settings), its last result next to it.

```sh
drivesalvage backup job add photos --repo /media/backup/repo ~/Photos \
    --exclude '*.tmp' --schedule daily --keep-daily 7 --keep-monthly 12
drivesalvage backup job run photos            # now
drivesalvage backup job list                  # health of every job
drivesalvage backup schedule install photos   # writes the timer, still off
drivesalvage backup schedule enable photos    # on (systemctl --user enable --now)
drivesalvage backup schedule list             # next run of each
```

- Job runs record unreadable files instead of failing
  (`--no-skip-unreadable` changes that), prune by the job's `--keep-*`
  rules after a successful run, and run a quick `verify` afterwards
  (`--verify none|quick|full`).
- `--schedule` is a systemd calendar expression: `hourly`, `daily`,
  `weekly`, `Mon..Fri 18:00`, `*-*-* 02:30`; it is checked with
  `systemd-analyze calendar`. The units are
  `~/.config/systemd/user/drivesalvage-backup-NAME.service` and `.timer`;
  the timer is `Persistent=true`, so a backup missed while the computer
  was off runs at the next start. `schedule install` never switches the
  timer on; `--enable` or `schedule enable` does. `schedule remove` (and
  `job remove`) switch it off and delete the units. The repository and its
  snapshots are never deleted by these commands.
- The timer runs `drivesalvage backup job run NAME --alert`. With
  `--alert`, a failed run, or one that could not read every file, sends a
  **`backup-failed`** alert, and any scheduled job without a successful
  run for two of its periods (plus an hour) sends **`backup-missed`**,
  once until it succeeds again ("is the backup disk connected?").
  `backup schedule check --alert` does the missed-check on its own. Where
  alerts go is set with `drivesalvage alert` ([ALERTS.md](ALERTS.md)).
- Health, as `job list` and the app show it: `never` (not run yet), `ok`,
  `partial` (some files unreadable), `failed`, `stopped`, `missed`,
  `running`.

The app's logic for the job list (last run, next run, health, errors), for
running a job with progress and for switching schedules is in
`crates/appcore/src/filebackup.rs`.

## Speed

Measured 2026-12-23 on the test PC (Intel i7-8086K, source and repository
on the same ZFS SSD, release build, `nice`/`ionice -c3`, other builds
running, so these are lower bounds) with 1.85 GB of generated data in
20,013 files: 1 GiB random, 400 MB base64 text, 20,000 small files of
0.2-8 KB, a 256 MiB sparse file. Default chunks (1 MiB average), LZ4.

| Step | Time | Notes |
|---|---|---|
| first run, parity `normal` | 35.3 s | 53 MB/s; stored 1.54 GB (text compressed) + 232 MB parity |
| first run, no parity | 23.6 s | 78 MB/s |
| second run, nothing changed | 0.31 s | 0 bytes read, 0 new |
| 100 bytes inserted into a 100 MB file, 100 small files changed, a 128 MiB file copied | 1.84 s | 2.09 MB new (the copy stored nothing) |
| same with `--no-parent` (read everything) | 16.9 s | 118 MB/s, 0 new |
| `verify` (quick) | 0.15 s | |
| `verify --full` | 13.6 s | 1.55 GB read, 113 MB/s |
| `restore` | 20.4 s (11.2 s at normal priority) | byte-identical (`diff -r`), times, modes, xattr, holes |

Four snapshots of 7.66 GB of files took 1.78 GB on disk (ratio 5.0).
The first run is bound by SHA-256, chunking and the parity encoder; runs
of unchanged folders only read metadata.

## Safety

`backup` reads files through the file system and writes only into the
repository folder (and, for restores, into the new target folder). It
sends nothing to any device, so [SAFETY.md](SAFETY.md) is unchanged. Two
runs can not write a repository at the same time (a lock file, `flock`);
readers (list, ls, restore, verify) can run while a backup runs. Readers
also work on a repository they cannot write, such as a backup disk mounted
read-only (`mount -o ro`), which is the careful way to restore from it.
