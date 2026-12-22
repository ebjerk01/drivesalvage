<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Clean-room process

drivesalvage talks to proprietary hardware and reads proprietary formats: disk and
SSD controllers (ATA, NVMe, NAND), optical drives and discs (MMC commands, CD/DVD/BD
sector and file-system layouts), disc image formats, and DV/HDV camcorders over
FireWire. To keep the code free of anyone else's copyright, research and
implementation are separated. The rules below apply to all of these areas.

## Roles

- **Researchers** may study firmware, vendor tools and drive behaviour, within the law
  where they live. They do that work outside this repository. Their only output into
  the project is a **spec** in `docs/specs/`.
- **Implementers** write the code. They work only from:
  - specs in `docs/specs/`,
  - public standards (ATA/ACS, SAT, SCSI/SPC, MMC, NVMe, ONFI and JEDEC NAND,
    ECMA-119/-130/-167, OSTA UDF, IEC 61883 and the 1394 TA AV/C
    specifications) and public format documentation,
  - published papers and public write-ups (cited),
  - their own captures and observations of drives, discs and devices they own,
  - other tools run as black boxes (their inputs and outputs compared), never
    their source code; the only exceptions are interface definitions with no
    other public form (Linux UAPI headers, the vhba module's control device),
    recorded in [PROVENANCE.md](PROVENANCE.md#interface-definitions-read-from-source),
  - dependencies under licences compatible with GPL-3.0-or-later, used as
    dependencies, with attribution.

One person must not act as both researcher and implementer for the same component.

## What a spec may contain

- Facts: command opcodes and fields, data layouts, state machines, timings, identity
  strings, error behaviour.
- Prose and tables.

## What a spec may not contain

- Disassembly or decompiled code.
- Copied vendor source, comments or strings beyond short identifiers.
- Constants blobs (tables, keys) lifted from firmware or vendor tools.
- Firmware or tool binaries, or parts of them.

Every spec states where its facts came from ("observed on our own drive X, firmware Y,
using a bus capture"; "published in paper Z"). See [specs/TEMPLATE.md](specs/TEMPLATE.md).

## Sources implementers must not use

- Vendor firmware, update packages, mass-production tools and their output.
- Commercial recovery tools and their output.
- Projects without a licence, or projects that contain vendor binaries or
  disassembly. Their public write-ups may be cited in a spec by the researcher.

## Provenance

Each controller plug-in and each non-trivial module begins with a provenance header.
The header lists the specs and standards it was written from and the drives and
firmware versions it was validated on.

[PROVENANCE.md](PROVENANCE.md) summarises the sources, the black-box oracles and
the limits of the process per component. `scripts/check-provenance.sh` (run by
`scripts/check.sh`) fails when a non-test source file has no provenance note.

Initial scaffold (M0, 2026-12-14): written from general knowledge and public standards
only. Its author had read no firmware, vendor tools or unlicensed code.
