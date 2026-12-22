<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Diagnose, firmware identification and optical firmware status

`drivesalvage diagnose` looks at what a drive reports about itself, compares
it with the community database (see [DB.md](DB.md)) and says, in plain
language, what is likely wrong, what can be recovered and the next safe step.
`drivesalvage firmware` identifies the firmware a drive runs and hashes
firmware images inside vendor update packages. `optical identify` and
`diagnose` report an optical drive's firmware status, including the
third-party firmwares LibreDrive and OmniDrive.

## Safety: what is sent

Nothing new. A live `diagnose`/`firmware identify` sends exactly the
allow-listed, read-only commands that `identify` and `logs` send (ATA/SATA,
USB-SAT, NVMe) or that `optical identify` sends (optical), and IDENTIFY only
once. No self-test is started, SMART is not enabled, no vendor command and no
firmware command (DOWNLOAD MICROCODE, Firmware Commit, OmniDrive's READ DISC
RAW) is ever sent. Firmware facts come from fields the identify data already
holds. Everything else (the database, the rules, carving update packages) is
offline. The device is opened read-only. See [SAFETY.md](SAFETY.md).

## diagnose

```
drivesalvage diagnose /dev/sdX [--type ata|nvme|optical] [--timeout S] [--json]
drivesalvage diagnose --from-json FILE... [--json]
```

* The device class comes from the device node (`sdX` = ATA through SAT,
  `nvmeXnY` = NVMe, `srX` or SCSI peripheral type 5 = optical); `--type`
  overrides it.
* `--from-json` diagnoses saved outputs instead of a device: any mix of
  `identify --json`, `logs --json`, `optical identify --json`,
  `vdrive probe --json`, an earlier `diagnose --json`, and
  `smartctl --json -x` (ATA and NVMe). Files of different drives (serial
  or model mismatch) or of different device classes are refused. Suggested
  commands then use the placeholder `/dev/DEVICE`.
* Exit status: 0 = nothing points to a fault (or an optical drive without a
  disc), 1 = degraded, failing or firmware failure, or an error, 2 = usage.

The verdict (`state`) is one of:

| state | meaning |
|---|---|
| `no_problem_found` | nothing in the data read points to a fault (not a guarantee) |
| `degraded` | readable now, with signs of wear or errors |
| `failing` | unreadable sectors, a failed self-test, critical NVMe warnings |
| `firmware_failure` | the drive shows a ROM-mode, safe-mode or failure identity |
| `no_medium` | optical drive without a readable disc |

What is looked at:

* **Identity**: model, serial, firmware revision, capacity. Database
  identities match ROM-mode, safe-mode and failure identities (for example
  Phison `SATAFIRM S11`, SandForce `{200026BB}`, Intel 320 `BAD_CTX` with
  8 MiB, WD `ROM MODEL-*`). Identify data anomalies (no model, blank
  serial, a capacity below 64 MiB) count as a firmware-failure sign even
  without a database entry.
* **Controller**: NVMe PCI vendor ID and model patterns against the
  database's controller families; the built-in heuristic guess is shown
  as a guess.
* **ATA SMART**: reallocated (5), spin retries (10), uncorrectable (187),
  pending (197), offline uncorrectable (198), CRC errors (199, cabling),
  attributes at or below threshold (from smartctl input), the self-test log
  (a failed read element is "failing"), power-on hours, temperature.
* **NVMe**: critical warning bits (spare, temperature, reliability,
  read-only, volatile backup), available spare against threshold,
  percentage used, media and data integrity errors, the error log.
* **Known firmware defects**: database failure modes match by model and
  firmware revision (affected, fixed, or revision unknown) and by
  power-on-hour triggers (for example the Crucial m4 5184-hour bug or the
  HPE SAS SSD 32768-hour bug); the output says how many hours remain.
* **Optical**: whether a disc is loaded and readable, the profile, the
  drive's database entry (chipset, AccurateRip read offset, quirks) and
  the special-firmware status (below).

The advice always puts imaging first. For a disk it prints the exact
`image` command (first with `--dry-run`), with `--wait-reconnect` for USB
or failing drives and `--read-timeout 10` for failing ATA drives, then
`map stats`. It also lists what not to do: no `fsck`/`chkdsk` on the
drive, no writes, no TRIM on an SSD, power a clicking disk down. For an
optical disc it prints `optical read --project disc.dsr` (raw for CDs,
cooked otherwise), `dsr merge` and `dsr export`. Every suggested command
is tested to parse.

`--json` prints the whole diagnosis: `state`, `summary`, `controller`,
`identities`, `failure_modes`, `findings` (severity, code, title,
detail), `recoverable`, `next_steps` (text and command), `do_not`,
`firmware`, `optical`, the collected `facts`, `db_entries_used` and
`uses_seed_data`.

## firmware (M12.1)

```
drivesalvage firmware identify <DEVICE | --from-json FILE...> [--json]
drivesalvage firmware hash-package FILE [--json] [--all] [--extract DIR [--force]]
             [--db-entry] [--min-size N] [--max-depth D] [--progress text|jsonl|none]
drivesalvage firmware match <DEVICE | --from-json FILE...> [--package FILE]... [--sha256 HEX]... [--json]
```

**identify** reports the running revision and how the drive can be updated:

* ATA: the firmware revision (words 23-26) and DOWNLOAD MICROCODE support
  (word 83 bit 0, DMA variant word 69 bit 8, segmented mode word 119 bit 4,
  minimum and maximum transfer size words 234-235; ACS-4 7.7).
* NVMe: FR, FRMW (slot count, slot 1 read-only, activation without reset)
  and the Firmware Slot Information log (active slot, next-reset slot,
  revision per slot) from `logs`.
* Optical: the INQUIRY revision and, when the drive reports it, the
  Firmware Information feature (010Ch) date.
* Known images: database hashes for this model and revision.

**hash-package** carves candidate firmware images out of an update package
the user downloaded, offline, and prints their SHA-256. It reads generic
containers only: ZIP (stored, deflate, ZIP64, data before the archive),
CAB (stored, MSZIP, LZX), 7z, gzip, PE executables (sections and the
overlay; the signature table is excluded) and archives embedded in other
files. Members that are not archives are candidates by size and content
heuristics (at least `--min-size`, default 4096 bytes; not text,
documentation or tools; not one repeated byte; reasons such as
power-of-two size, entropy, names and extensions are listed). Limits stop
archive bombs: nesting depth (default 4), 512 MiB per member, 2 GiB in
total, 20 000 members; the package itself is at most 2 GiB. Ctrl-C stops
the walk (exit status 1, the list is marked incomplete).

* `--all` also lists the members that are not candidates.
* `--extract DIR` writes the candidates into a new directory (refused if
  it exists unless `--force`). They stay on your disk: never commit them.
* `--db-entry` prints `firmware:` entries for the database with every
  field you must fill in marked `FILL-IN` (`db validate` refuses them).
* `--progress text` (default) prints a status line a second on standard
  error; `--progress jsonl` prints `{"type":"progress",...}` lines on
  standard output (at most four a second) and ends with the JSON result as
  one line with `"type": "result"`, like `image --progress jsonl`.

Vendor-specific formats (signed or encrypted blobs, proprietary headers)
are not parsed: such a file is a candidate as a whole.

**match** compares candidate hashes (`--sha256`, or carved from
`--package`) with the database for the drive: `running_image` (the hash
belongs to the revision the drive runs), `other_revision`, `other_model`
(do not use it on this drive) or `unknown` (not in the database). It
never flashes anything.

## Optical drive firmware status

`optical identify` (human and `--json` as `firmware_status`) and
`diagnose` show the revision, the firmware date, the database entry
(chipset, read offset, quirks) and, for each third-party firmware that the
drive's chipset can run, `detected`, `not_detected` or `unknown` with the
reason.

* **OmniDrive** (https://github.com/RibShark/OmniDrive): the public README
  and wiki document its own command, READ DISC RAW (C0h), but no
  read-only identity marker. Detecting it would mean sending C0h, which is
  not on the allow-list, so the status is **unknown**.
* **LibreDrive** (MakeMKV; for example
  https://forum.makemkv.com/forum/viewtopic.php?p=92859): MakeMKV shows the
  status ("Enabled", "Possible, not yet enabled", "Possible (with patched
  firmware)"), but no public document describes a method another program
  could use, so the status is **unknown**.

The database can describe a read-only method (`inquiry_revision` or
`inquiry_vendor_specific` patterns, from public documentation) per
firmware; the status then becomes `detected`/`not_detected`. No such
method is documented today. Private research is never used.

### Hook for raw-read engines

```rust
// crates/cli/src/optical/special.rs
pub fn special_firmware(r: &DriveReport) -> Option<SpecialFirmware>;

// drivesalvage_diag::special
pub struct SpecialFirmware { pub kind: SpecialFirmwareKind, pub basis: String }
pub enum SpecialFirmwareKind { LibreDrive, OmniDrive }
```

`Some` means the drive is known, by a documented read-only method, to run
that firmware; `basis` says which. `None` means unknown or absent: a
caller must then not send firmware-specific commands (such as OmniDrive's
READ DISC RAW). With the seed database it always returns `None`. The
function sends nothing; it reads the `DriveReport` of `optical identify`.

## Library

Every command is a library function in the `drivesalvage` crate
(`diagnose::run_diagnose`, `diagnose_disk_with`, `diagnose_optical_with`,
`diagnose_facts`, `firmware_identify`, `hash_package`, `firmware_match`,
`run_db`) on top of `drivesalvage-diag` (`facts::from_documents`,
`engine::diagnose`, `firmware::identify`, `firmware::match_candidates`,
`carve::carve`, `db::Db`).

## Limits

* The diagnosis is only as good as what the drive reports; a drive can
  fail with clean SMART data. It does not test the medium (that is what
  `image` does, safely).
* USB bridges without SAT passthrough answer nothing: use `--type`, another
  bridge, or `--from-json` with smartctl output.
* The seed database is small, cited and marked as seed data; see
  [DB.md](DB.md) to add to it.
* LZX CAB folders are tested with hostile input only (no free encoder to
  generate test archives); Quantum CAB compression is not supported.
* 7z: LZMA, LZMA2 and copy (with the BCJ and delta filters). Other 7z
  methods (BZip2, PPMd, Deflate) and encrypted members are reported as a
  warning and not unpacked. Zip members compressed with other methods than
  stored and deflate (Deflate64, BZip2, LZMA) and encrypted members are
  skipped with a warning likewise.

Tested against archives made by Info-ZIP `zip` (stored, deflate), `7z`
(LZMA2, copy), GNOME `gcab` (stored, MSZIP), `gzip`, and a
zip embedded after other data: every carved hash equals `sha256sum` of the
original file.

Provenance: ATA/ATAPI Command Set (ACS-4) and SAT for identify, SMART and
logs; NVM Express Base Specification 2.0 for SMART/Health and Firmware Slot
logs; MMC-6 for INQUIRY and feature 010Ch; PKWARE APPNOTE 6.3.10, [MS-CAB],
[MS-PE], RFC 1951/1952 and the 7-Zip format documentation for carving;
the public sources cited in each database entry.
