<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# drivesalvage-dsr

The native recovery project format (`.dsr`): one directory holding everything a
disc recovery learned. Every read attempt of every drive (sector bytes, C2
pointers, sense, timestamps), the drives and per-pass read settings, the disc
layout, the resolved image with a ddrescue mapfile and a per-sector confidence
and provenance report, CRC-32 chunk checksums of all of it, and a case log. The
byte-level specification, complete enough to write an independent reader, is
[DSR-FORMAT.md](DSR-FORMAT.md); observation logs are sample stores, version 2
([../merge/FORMAT.md](../merge/FORMAT.md)).

This crate never talks to a device. Our own design; std plus `serde`/`serde_json`.

## Guarantees

- **Crash safe.** Observations are appended to a CRC-per-record log and
  committed by an atomic manifest replace (temp file, fsync, rename, dir fsync).
  A crash during a read loses nothing that reached the disk: on the next open
  uncommitted records are adopted, a torn last record is truncated, and an
  interrupted manifest or merge is rolled back. Damage inside committed data is
  never truncated away; the open is refused and `verify` says where.
- **Checked.** Committed log bytes and every resolved and extra file carry
  16 MiB CRC-32 chunk checksums; `verify` and every export check them.
- **Forward compatible.** Unknown manifest members and record extensions are
  preserved on rewrite; newer format versions are refused, not misread.
- **Contained.** Manifest paths must be plain relative paths, so a manifest can
  never name a device or a file outside the project. Exports never overwrite.
- **Opt-in grey data.** Subchannel and timing data are kept only when the project
  was created with `preserve_subchannel` / `preserve_timing`.

## API

```rust
use drivesalvage_dsr::{CreateOptions, DriveInfo, ExportKind, ExportPaths,
                       MergeOptions, PassSettings, Project};

let mut p = Project::create(dir, &CreateOptions::new("cd", 2352))?;
let drive = p.ensure_drive(&DriveInfo::identity("VENDOR PRODUCT 1.00 SERIAL"))?;
let pass = p.begin_pass("read", Some(drive), PassSettings::default())?;
p.add_records(records)?;          // drivesalvage_merge::Record, pass = `pass`
p.end_pass(pass)?;
p.commit()?;                      // durable
let out = p.merge(&MergeOptions::default())?;   // resolved/gen-000001
p.export(ExportKind::Image, &ExportPaths { image: out_img, mapfile: None })?;
let report = drivesalvage_dsr::verify(dir)?;     // errors / warnings
```

- `Project::create`, `open` (writable, takes `LOCK`, runs crash recovery),
  `open_read_only`; `manifest()`, `notes()` (what recovery did).
- Drives and passes: `ensure_drive`, `begin_pass`, `add_pass`, `pass_mut`,
  `end_pass`, `next_pass_id` (project-unique).
- Observations: `add_records`, `commit`, `lbas`, `records(lba)` (all logs, with
  timestamps and extensions), `total_records`.
- Medium: `set_lba_range`, `set_layout`; opt-in data: `add_extra`.
- `merge` → new resolved generation (EDC/ECC check for 2352-byte sectors, cooked
  for 2048); `resolved_is_current`.
- `import_store` (a bare `.dsm`, passes remapped to new ids), `import_image`
  (image + GNU ddrescue mapfile).
- `export`: `Image` (image + mapfile), `UserData` (2048-byte user data + mapfile),
  `Cue` (BIN/CUE, raw CD, single session). The report lists what was dropped.
- `verify(dir)` → `VerifyReport { errors, warnings, logs, .. }`; changes nothing.

## CLI

```
drivesalvage dsr init   DISC.dsr --sector-size 2352 --medium cd
drivesalvage optical read /dev/sr0 --project DISC.dsr --mode raw --passes 3
drivesalvage dsr import DISC.dsr --store other-drive.dsm
drivesalvage dsr import DISC.dsr --image old.iso --map old.map
drivesalvage dsr merge  DISC.dsr
drivesalvage dsr export DISC.dsr -o disc.bin --format cue
drivesalvage dsr info   DISC.dsr
drivesalvage dsr verify DISC.dsr        # exit 1 on damage
```

`optical read --project` creates the project if needed (sector size from
`--mode`), records the drive's INQUIRY identity, the TOC and capacity, and one
pass per read pass with its settings (speed, method, C2 field/order/shift, chunk,
retry direction, range, timeout, start/end times). With `--allow-drive-state`
the settings also hold the requested and accepted read speed (forward and
retry), the Read Retry Count set for the run (`drive_retry_count_set`), and the
case log a `drive-state` event with what was set and restored.

## Limits

- One sector size per project.
- Passes adopted after a crash have no drive or settings in the manifest (the
  records still carry drive identity, speed and method).
- BIN/CUE export: single session, raw 2352-byte projects only.
- The reader does not yet produce subchannel or timing extensions, and does not
  measure the read offset.
- Identical reads are not deduplicated.
- Image import: a `+` sector past the end of the image file is recorded as a
  failed read.
