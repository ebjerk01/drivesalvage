<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# The community database

`db/` holds what drivesalvage knows about drives: controller families,
ROM-mode and safe-mode identities, known firmware defects, firmware image
hashes, optical drives and their chipsets, and third-party optical
firmwares. It is YAML, compiled into the binary at build time (the tool
works offline), and every entry cites public sources.

```
drivesalvage db list [--kind KIND] [--json]
drivesalvage db show ID [--json]
drivesalvage db validate [DIR] [--json]
```

`db validate db/` checks a working copy (exit status 1 on any problem);
without `DIR` it checks the compiled-in copy. `cargo test -p
drivesalvage-diag` runs the same checks over every entry
(`crates/diag/tests/db_valid.rs`).

## Rules

1. **Public sources only.** Standards, vendor pages and advisories,
   public registries, project READMEs and wikis, press, public forum
   threads, recovery companies' public articles. Cite each with URL,
   title, kind and the date you read it. No leaked documents, NDA material,
   vendor tool internals or private research. Disassembly of firmware is
   not a source.
2. **Hashes only.** Never commit firmware, firmware fragments, disc images
   or dumps. `firmware:` entries hold the SHA-256 and size of an image and
   where the public package came from.
3. **Seed data is marked.** Entries written from the literature, not
   checked on a drive, have `seed: true`. Set `seed: false` only when you
   checked the entry on a drive you own (add an `observation` source
   saying which).
4. **Say how sure you are**: `confidence: low | medium | high`. One forum
   post is `low`; a vendor advisory is `high`.
5. **Read-only detection.** Detection methods (identity patterns,
   special-firmware detection) may only use data that drivesalvage already
   reads with allow-listed commands. A method that needs a new command
   is out of scope for the database.

## Layout

Any `*.yaml` below `db/` is loaded; the folders are for people:

| folder | holds |
|---|---|
| `controllers/` | controller families and their ROM/safe-mode identities |
| `hdd/` | hard disk identities |
| `failures/` | known firmware defects (failure modes) |
| `firmware/` | firmware image hashes |
| `optical/` | optical chipsets, drives and special firmwares |

Every file starts with `schema: 1` and has any of the lists below.
Unknown fields are refused (typos do not pass silently).

## Common fields

* `id`: 1-64 characters of `a-z`, `0-9` and inner `-`, unique across the
  database.
* `seed`, `confidence`: see the rules.
* `sources`: at least one of
  ```yaml
  - url: https://...          # http(s)
    title: "what the page is"
    kind: standard | vendor | registry | readme | wiki | press | forum | lab | observation
    accessed: 2026-12-22       # YYYY-MM-DD
    note: optional remark
  ```
* Patterns (models, serials, firmware revisions, INQUIRY strings) are
  globs: `*` any run, `?` one character, case-insensitive, runs of white
  space count as one space, at least 3 literal characters.
* Text fields must not be empty and must not contain `TODO`, `FIXME` or
  `FILL-IN`.

## controllers

```yaml
controllers:
  - id: phison-ps3111-s11
    name: Phison PS3111-S11
    vendor: Phison
    interfaces: [sata]          # sata, pata, nvme, sas, usb
    pci_vendor_ids: []          # NVMe Identify Controller VID, 4 lower-case hex digits
    model_patterns: []          # optional
    notes: optional
    seed: true
    confidence: medium
    sources: [...]
```

## identities

A ROM-mode, safe-mode, factory-alias or failure identity: what a drive
reports when its own firmware or data did not load.

```yaml
identities:
  - id: phison-satafirm-s11
    kind: rom_mode              # rom_mode, safe_mode, factory_alias, failure_state
    controller: phison-ps3111-s11   # optional, must exist
    match:                      # every given criterion must hold
      model: ["SATAFIRM*S11*"]
      serial: []
      firmware: []
      capacity_max_bytes: 16777216  # optional: the reported capacity is at most this
    severity: critical          # info, warning, critical
    meaning: what the identity means
    recoverable: what can be recovered and how
    next_step: the next safe step
    do_not: [things not to do]
    seed: true
    confidence: medium
    sources: [...]
```

At least one of `model`, `serial`, `firmware` is required.

## failure_modes

```yaml
failure_modes:
  - id: crucial-m4-5184-hours
    title: one line
    controllers: []             # optional ids
    models: ["M4-CT*"]
    affected_firmware: ["0001", "0002", "0009"]   # patterns; empty = all
    fixed_firmware: ["0309"]
    trigger:                    # optional
      power_on_hours: 5184
    severity: critical
    symptoms: [what the user sees]
    explanation: why
    recoverable: what can be recovered
    next_step: the next safe step
    do_not: []
    seed: true
    confidence: high
    sources: [...]
```

A drive matches by model; its revision then says `affected`, `fixed` or
`revision_unknown`. A revision may not be both affected and fixed.

## firmware

```yaml
firmware:
  - id: vendor-model-rev
    vendor: Vendor
    models: ["Model*"]
    revision: "EXA7302Q"        # what the drive reports when running it
    sha256: 64 lower-case hex digits
    size: 1048576
    package: "update-1.2.zip"   # optional: the public package
    package_sha256: optional, 64 hex digits
    carve_path: "update-1.2.zip!fw/EXA7302Q.bin"   # from hash-package
    seed: false
    confidence: high
    sources: [the vendor download page]
```

Hashes are unique. To make entries:

```
drivesalvage firmware hash-package update-1.2.zip --db-entry > db/firmware/vendor.yaml
```

Then edit every `FILL-IN`, delete the candidates that are not firmware,
and run `drivesalvage db validate db/`. The seed database ships no
hashes: making them needs the vendor's package, which the project does
not download or redistribute.

## optical_chipsets, optical_drives, special_firmware

```yaml
optical_chipsets:
  - id: mediatek-mt1959
    name: MediaTek MT1959
    vendor: MediaTek
    notes: optional
    seed: true
    confidence: medium
    sources: [...]

optical_drives:
  - id: asus-bw-16d1ht
    name: ASUS BW-16D1HT
    vendor: ["ASUS"]            # INQUIRY vendor patterns
    product: ["BW-16D1HT*"]     # INQUIRY product patterns
    chipset: mediatek-mt1959    # optional, must exist
    read_offset: 6              # AccurateRip offset in samples, optional, -3000..3000
    write_offset: -6            # audio write offset in samples, optional, -3000..3000
    special_firmware: [omnidrive]   # ids, optional
    quirks: [plain-language notes]
    seed: true
    confidence: medium
    sources: [...]

special_firmware:
  - id: omnidrive               # libredrive and omnidrive are known to the code
    name: OmniDrive
    chipsets: [mediatek-mt1959]
    detection:
      method: none              # none, inquiry_revision, inquiry_vendor_specific
      why: why it cannot be detected read-only
      # method: inquiry_revision
      # patterns: ["..."]       # only from public documentation
    capabilities: [what it adds]
    seed: true
    confidence: medium
    sources: [...]
```

More optical drive fields:

```yaml
    c2_unreliable: true         # conceals some errors without C2 flags (rips: "unverified")
    lead_out_overread: false    # true/false when known: reads into the lead-out
    enclosures:                 # USB (or other) enclosures that hide the drive's INQUIRY
      - name: Buffalo BRXL-PT6U2V USB 2.0 enclosure
        usb_ids: ["0411:028e"]  # matched through sysfs (vvvv:pppp, lowercase hex)
        vendor: ["BUFFALO"]     # the enclosure's INQUIRY, when the USB id is unknown
        product: ["Optical Drive"]
        inquiry_ambiguous: true # other enclosures report the same string: only a guess
```

A drive is matched by its own INQUIRY first, then by an enclosure's USB
VID:PID (read from sysfs, `/sys/class/block/srN/device` up to the USB
device), then by an enclosure's INQUIRY. `identify`, `diagnose` and `audio
rip` show how it matched; a match by an ambiguous enclosure INQUIRY is a
guess, and `audio rip --offset auto` and `burn --write-offset auto` do not
use it.

## usb_bridges

`db/bridges.yaml`: what a USB-to-ATA/ATAPI bridge does to commands behind
it, shown by `identify`, `diagnose` and `optical special` when the drive's
USB id matches.

```yaml
usb_bridges:
  - id: jmicron-jm20337
    name: JMicron JM20337
    usb_ids: ["152d:2338"]
    chip: JMicron JM20337       # optional
    usb_speed: USB 2.0          # optional
    sat: true                   # SCSI/ATA Translation (ATA PASS-THROUGH) works
    error_hang_seconds: 30      # optional: how long a bad sector can stall it
    resets_on_timeout: true     # the kernel resets the USB device after that
    short_transfer_on_error: false
    c2_single_sector_short: false
    notes: [plain-language notes]
    seed: false
    confidence: medium
    sources: [...]
```

A USB id belongs to one bridge entry only. Observations from our own
hardware tests cite the test write-up (`url: docs/HWTEST.md#...`, `kind:
observation`) and never carry serial numbers.

`write_offset` follows the DAE Features and EAC convention: the shift, in
samples, at which an offset-corrected rip finds the audio of a disc this
drive burned without correction (negative: early). `burn --write-offset
auto` uses it (see [BURN.md](BURN.md#audio-offsets-writing-and-verifying)).
Cite the list you took it from, or measure it: burn an audio CD-R without
correction, rip it with the AccurateRip read offset, and compare with the
source (`drivesalvage audio compare SOURCE RIP` prints the shift).

## Contributing

1. Add or edit a YAML file under `db/`, following the rules above.
2. Run `drivesalvage db validate db/` (or `cargo test -p drivesalvage-diag`).
3. In the change description, say how you checked the entry (sources read,
   drive owned) and keep each entry's citations next to it.

**Licence:** the database under `db/` is dedicated to the public domain under
[CC0 1.0](../LICENSES/CC0-1.0.txt), unlike the code (GPL-3.0-or-later), so
that other recovery tools can reuse the drive facts. By contributing an entry
you agree to release it under CC0. Copy facts, not prose: write quirks and
notes in your own words and cite where you read them.

The schema version is `1`; a build refuses files of other versions.
