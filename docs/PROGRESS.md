<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Live progress and the sector-map feed

`--progress jsonl` makes `image`, `optical read` and `optical recover` write
JSON Lines to stdout: progress and event lines, map lines, and one final
result line. Every line is one JSON object with a `type`. Unknown types and
unknown fields must be ignored (the format only grows).

Implementation: `crates/cli/src/mapfeed.rs` (map lines and a hostile-input-safe
parser, `mapfeed::parse_line`), `crates/cli/src/optical.rs` `event_json`,
`crates/cli/src/image_run.rs` (image lines).

## Map lines

```json
{"type":"map","v":1,"seq":0,"unit":"lba","first":0,"end":1000,"sector_size":2048,"full":true,"runs":[[0,1000,"?"]]}
{"type":"map","v":1,"seq":1,"unit":"lba","first":0,"end":1000,"sector_size":2048,"full":false,"runs":[[0,32,"+"],[32,1,"-"]]}
```

| field | meaning |
|---|---|
| `v` | format version, 1 |
| `seq` | 0 for a full snapshot, then counts up |
| `unit` | `lba` (optical: sector addresses) or `byte` (image: byte offsets) |
| `first`, `end` | the mapped range `[first, end)` in `unit` |
| `sector_size` | bytes per sector (optical) or the device sector size (image) |
| `full` | `seq == 0`: the runs cover all of `[first, end)`; drop any earlier map |
| `runs` | `[start, count, state]`, sorted, non-overlapping within one line |

Apply lines in order: a later run overrides earlier state for the addresses it
covers. A line holds at most 4096 runs; more changes arrive in several lines.
Lines are coalesced and written at most every 500 ms, plus once at the end.

A new `seq 0` line can arrive mid-stream: `optical read` sends one per pass
range, `optical recover` one per drive turn and one after each merge (the
merged state of the whole project). Treat it as a reset.

States:

| state | optical (`unit` lba) | image (`unit` byte, ddrescue mapfile states) |
|---|---|---|
| `?` | not tried | non-tried |
| `+` | recovered (a good sample, or merged) | finished |
| `-` | bad (read failed or did not verify) | bad sector |
| `M` | wrong mode: refused at once with ILLEGAL REQUEST 05/64/00, not damage (audio, Form 2 or session gap under a cooked read) | - |
| `*` | - | non-trimmed |
| `/` | - | non-scraped |

`optical recover` adds `"drive": N` (1-based, the `--drive` order) to its
event lines; its map lines are per project, not per drive.

## Event lines (optical)

```json
{"type":"pass_start","pass":1,"forward":1000,"retries":0}
{"type":"progress","pass":1,"lba":512,"done":512,"total":1000,"failed":3}
{"type":"failed","pass":1,"lba":515,"sense":[3,17,0]}
{"type":"pass_end","pass_report":{...}}
```

The last line is the command's `--json` result (`{"tool":...,"command":...,"result":...}`).

## Stall lines

`optical read`, `optical recover` and `image --command-timeout` send a
`stall` line when a command has been out longer than its timeout plus the
stall grace (default 60 s), again every 10 s while it lasts, and once more
when it ends ([STALLS.md](STALLS.md)):

```json
{"type":"stall","phase":"stalled","command":"READ CD","opcode":190,"lba":1234,"seconds":95,"timeout_s":30,"message":"drive not answering for 95 s (...)"}
{"type":"stall","phase":"answered","command":"READ CD","opcode":190,"lba":1234,"seconds":131,"timeout_s":30,"message":"the drive answered again after 131 s (...)"}
```

| field | meaning |
|---|---|
| `phase` | `stalled` (still out), `answered` (it came back), `abandoned` (the run was stopped and no longer waits; the kernel still holds the command) |
| `command`, `opcode` | the command's allow-list name and operation code |
| `lba` | first logical block of a read command, else `null` |
| `seconds` | how long the command has been out |
| `timeout_s` | the command's own timeout |
| `message` | the human message |

A consumer shows the message in its status line until the next
`progress` line or a `stall` line with another phase. The final result
lists the stalls (`result.stalls`).

## Image lines

`image --progress jsonl` keeps its progress/event/result lines (unchanged) and
adds map lines with `unit` `byte`: one full snapshot when the rescue starts
(the mapfile as loaded), then deltas as blocks change state.

## Consuming the feed (UI)

A consumer keeps a run map per stream (an interval map such as
`mapfeed::paint`), resets it on `full`, paints each run, and redraws on a
timer. This replaces polling the mapfile; mapfile polling is still the
fallback when a run was started without `--progress jsonl`. `dsr merge` and
`dsr export` do not stream a map (they finish in seconds); `optical recover`
sends the merged map after each merge.
