<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# SPEC-NNNN: <controller family> — <topic>

| | |
|---|---|
| Status | draft / reviewed / implemented |
| Author (researcher) | |
| Reviewer (clean-room check) | |
| Applies to | controller, firmware versions, drive models |

## Sources

Where each fact below comes from. Use only these kinds of source:
- "Observed on our own drive X, firmware Y, using a bus capture or behaviour test"
- "Published in Z (link)"
- "Standard W, section V"

## Facts

Use prose and tables only:
- opcodes and fields,
- data layouts,
- state machines,
- timings,
- identity strings,
- error behaviour.

Do not include disassembly, decompiled code, copied vendor strings or constants
blobs.

## Effect on the drive

For each command, give:
- its `Effect` (Read or Write),
- the evidence (for example: a sacrificial drive, before/after hashes of the readable
  area and the SMART/log state, N repetitions).

## Open questions

## Clean-room review checklist

- [ ] No disassembly, decompiled code or copied vendor text
- [ ] No constants blobs lifted from firmware or tools
- [ ] Every fact has a source
- [ ] Every command has a recorded Effect and evidence
