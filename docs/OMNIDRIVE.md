<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# OmniDrive READ DISC RAW (M8.1)

`optical read --omnidrive` (and `--mode raw` on such a drive) reads with the
READ DISC RAW command (C0h) of the OmniDrive custom firmware for MediaTek
MT1959 drives: CD 2352 bytes + C2 + sub-channel, DVD 2064 bytes (ID, IED,
CPR_MAI, user data, EDC), BD as the documented raw sector.

## Sources (public documentation only)

- OmniDrive README, feature list: https://github.com/RibShark/OmniDrive
- OmniDrive wiki, "Custom ATAPI Commands":
  https://github.com/RibShark/OmniDrive/wiki/Custom-ATAPI-Commands (read
  2026-12-22)

No OmniDrive source, firmware or binary was read (docs/CLEANROOM.md).

## Fields used

| byte | bits | field (wiki) | we send |
|---|---|---|---|
| 0 | | Operation Code C0h | C0h |
| 1 | 7-5 | Restricted | 0 |
| 1 | 4 | Descramble (DVD/BD) | 1 for DVD/BD, 0 for CD |
| 1 | 3 | FUA | from `--fua-retries` on retry passes |
| 1 | 2 | Raw Addressing | 0 (LBA only) |
| 1 | 1-0 | Disc Type: 0 CD, 1 DVD, 2 BD | from the medium |
| 2-5 | | Logical Block Address | LBA |
| 6-9 | | Transfer Length | sectors |
| 10 | 2 | C2 (CD) | as `--no-c2` |
| 10 | 1-0 | Sub-Channels (CD): 1 raw P-W, 2 Sub-Q | 0 |
| 11 | | Control | 0 |

The allow-list entry `OMNIDRIVE READ DISC RAW` (`crates/transport/src/allow_ext.rs`)
checks every field above and that the buffer is exactly the transfer length
times the per-sector size. It is `Effect::Read`.

## Assumptions and ambiguities

The public pages do not state these; the emulation
(`crates/vdrive/src/omnidrive.rs`) and the tests follow our assumptions, so a
real OmniDrive drive may differ. All are flagged for the first real-drive run.

1. Byte order: address and length big-endian, as every MMC CDB.
2. Transfer Length counts sectors (as READ (12) bytes 6-9), not bytes.
3. C2 is 294 bytes per sector (one bit per byte, MMC-6 Table 355), raw P-W 96
   bytes and Sub-Q 16 bytes (MMC READ CD sizes), appended after the 2352 main
   bytes in the order main, C2, sub-channel.
4. **BD sector size: 2070 (wiki) or 2072 (README).** We follow the command
   page (2070, `OMNI_BD_RAW`). The BD bytes are stored but not verified (no
   public BD raw layout is implemented).
5. Non-descrambled DVD/BD reads are refused by our allow-list (not needed for
   recovery; scrambled bytes would be misread as damage).
6. **Detection.** No public, read-only way to identify OmniDrive firmware is
   documented. The command is sent only when
   `optical::special::special_firmware()` reports OmniDrive; with the seed
   database it never does, so `--omnidrive` currently refuses with an
   explanation. The C0h opcode is never sent to an unidentified drive.

## DVD raw verification

A 2064-byte DVD sector is checked with ECMA-267 (4th edition): ID (4 bytes:
sector info + PSN), IED (2 bytes, RS check over the ID, 16.2), CPR_MAI (6),
user data (2048), EDC (4, 16.5). The merge checker `dvd-ied-edc`
(`crates/merge/src/dvd.rs`) accepts a sample when IED and EDC match and the
PSN is LBA + 30000h. `dsr export --format user-data` writes bytes 12..2060.
