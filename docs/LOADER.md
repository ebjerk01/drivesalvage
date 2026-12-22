<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Robot disc loaders (`loader`)

A disc robot (autoloader) takes discs from an input stack, puts them in a
drive, and moves each one to an output or a reject bin when it is done.
drivesalvage talks to robots through one small interface, with two
implementations:

* **`sim`**: a simulated robot with no hardware, for trying things out and
  for tests.
* **`program:PATH`**: an external *driver program* that you (or someone
  with the robot) write, speaking the JSON contract below.

**No vendor protocol is implemented.** drivesalvage has no built-in driver
for any robot model: the manufacturers do not publish their protocols, and
none of the project's developers has such a robot to test with. The
contract is the place to connect one; the sample driver shows how.

```sh
drivesalvage loader list                               # robots the drivers report
drivesalvage loader test                               # 3 discs through the simulated robot
install -D -m 755 /usr/share/doc/drivesalvage/examples/loader-sample-driver.py \
    ~/.config/drivesalvage/loaders/sample
drivesalvage loader test --loader program:$HOME/.config/drivesalvage/loaders/sample
drivesalvage loader status --loader program:$HOME/.config/drivesalvage/loaders/my-robot
drivesalvage loader load --drive 0 --loader sim --sim-state /tmp/robot.json
```

`loader list` asks every executable in `~/.config/drivesalvage/loaders/`
and `/usr/lib/drivesalvage/loaders/` for its robots (`discover`).
`loader test` moves discs through drive 0 and out again without reading
them, and shows each step; with a real robot it moves one disc unless you
say `--discs N`.

## Driver contract (version 1)

One process per operation. drivesalvage starts the driver, writes one JSON
request line to its standard input, and reads its standard output; the
**last non-empty line** must be the JSON response (earlier lines are
ignored, so a driver may print progress). Standard error is kept for error
messages. The response may be at most 1 MiB. A move (`load`, `unload`,
`reject`, `home`, `recover`) may take 180 s, other operations 30 s; then the
driver is killed.

Request:

```json
{"contract": 1, "op": "load", "drive": 0, "robot": "sample-1"}
```

`drive` is present for `load`, `unload` and `reject`; `robot` when the user
chose one of several robots the driver reported (`program:PATH#ROBOT`).

Response and exit code:

| Exit code | Response | Meaning |
|---|---|---|
| 0 | `{"contract": 1, "ok": true, ...}` | done |
| 1 | `{"contract": 1, "ok": false, "error": {"kind": KIND, "message": TEXT}}` | the robot could not do it |
| 2 | as 1 | bad request or unsupported operation (kind `unsupported` if missing) |

Anything else (no JSON object, another exit code, `ok` not matching the exit
code, a newer `contract`) is a driver error.

Error kinds: `jam`, `input-empty`, `output-full`, `reject-full`,
`no-disc`, `busy`, `not-found`, `unsupported`, `aborted`, `driver`. `jam`,
`input-empty`, `output-full` and `reject-full` need a person (to clear the
jam, add discs or empty a bin): a run ends there and reports it, and an
archive batch raises a `loader-problem` alert ([ALERTS.md](ALERTS.md)).

## In an archive batch

```sh
drivesalvage archive run --drive /dev/sr1 --library ~/DiscLibrary --loader program:$HOME/.config/drivesalvage/loaders/my-robot --alert
```

With `--loader SPEC` (or the background service's `loader` setting) each
drive's worker cycles the robot: load a disc, archive it, then move it to
the output bin or the reject bin. A drive is matched to the robot's drive
by its `device` in `info` (else by its place in the batch). The tray is not
opened by the batch: the driver does that as part of its moves.

| The disc | Goes to |
|---|---|
| archived complete, already in the library, skipped | output |
| archived with damage, on the "needs another pass" list, failed, refused (copy-protected), or not in the drive in time (90 s) | reject |

A stop (or a drive stopped alone) rejects the disc in hand unless it was
finished. `input-empty` ends that drive's part of the batch ("the loader
has no more discs"); a jam, a full bin or a driver error puts the drive on
"needs attention" and the other drives go on. Each move's failure is a
`loader` line in `--progress jsonl` (`op`, `kind`, `error`,
`needs_person`).


Operations:

| `op` | Fields of a successful response |
|---|---|
| `discover` | `robots`: `[{"id", "name", "model"}]` |
| `info` | `name`, `model`, `drives`: `[{"index", "device", "name"}]` (`device`, e.g. `/dev/sr1`, when the driver knows it), `capabilities`: any of `home`, `reject`, `pause`, `recover`, `abort` |
| `status` | `state`: `ready`, `busy`, `paused`, `error` or `offline`; `input`, `output`, `reject` (disc counts, or null when unknown); `drives`: `[{"index", "disc": true/false/null}]`; `message` |
| `load` | (none) take a disc from the input into the drive; `input-empty` when there is none |
| `unload` | (none) take the disc from the drive to the output |
| `reject` | (none) take it to the reject bin; a robot without one answers `unsupported` and drivesalvage unloads instead |
| `home`, `pause`, `resume`, `recover`, `abort` | (none) |

If the robot needs the drive tray opened or closed for a move, the driver
does that as part of `load`, `unload` and `reject`.

## The sample driver

`packaging/loader/sample-driver.py` (installed as
`/usr/share/doc/drivesalvage/examples/loader-sample-driver.py`) implements
the whole contract for a pretend robot whose state is a JSON file
(`$DS_SAMPLE_LOADER_STATE`, else `$XDG_RUNTIME_DIR`). It drives no
hardware. To write a driver for a real robot, keep its request and response
handling and replace the parts marked `ROBOT` with calls to your robot's
own interface (its SDK, serial commands, or a vendor tool). Put the result,
executable, in `~/.config/drivesalvage/loaders/`.

## For programs

The `drivesalvage-loader` crate: the `Loader` trait (`info`, `status`,
`load`, `unload`, `reject`, `home`, `pause`, `resume`, `recover`,
`abort`; `Send`, no GUI main loop), `open(spec)`, `cycle(loader, drive,
process)` for one disc (load, process, unload or reject) and `run(loader,
drive, limit, stop, process)` for a run until the input is empty, a limit or
a stop. A batch with several drives in one robot shares it as
`Arc<Mutex<Box<dyn Loader>>>` and holds the lock only for a move.

## Testing

`cargo test -p drivesalvage-loader` drives the simulated robot (faults: a
jam on a given load, a full output bin) and the sample driver through the
program driver, plus a driver that hangs (killed at its time limit) and one
that answers garbage.
