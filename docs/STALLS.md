<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# When a drive stops answering

A drive, or the USB bridge in front of it, can stop answering in a way the
kernel does not handle: the read command goes out and never comes back. It
has been seen over a USB-SATA bridge with an optical drive: the SG_IO call sat
in the kernel (process state `D`, uninterruptible) for several minutes, far
past its 30 s command timeout, and the kernel logged no reset. Before this
change the read simply froze; nothing on screen told a hang from slow
progress.

A command sent with SG_IO cannot be cancelled from a program. drivesalvage
therefore sends every command from an I/O thread of its own and watches it
from the thread that runs the read (`crates/transport/src/watchdog.rs`,
`crates/cli/src/stall.rs`).

## What you see

A command counts as **stalled** once it has been out for its own timeout
(`--timeout`, default 30 s; `image --command-timeout`) plus the **stall
grace** (default 60 s). Then, every 10 s while it lasts:

```
drivesalvage: drive not answering for 95 s (READ CD at LBA 123456, timeout 30 s); the
kernel has not returned the command. Ctrl-C (Stop) saves and ends the run; unplugging and
replugging the drive or its USB bridge usually frees it
```

With `--progress jsonl` the same report is a line on standard output
([PROGRESS.md](PROGRESS.md#stall-lines)):

```json
{"type":"stall","phase":"stalled","command":"READ CD","opcode":190,"lba":123456,"seconds":95,"timeout_s":30,"message":"drive not answering ..."}
```

If the command comes back, a last line says so (`"phase":"answered"`, "the
drive answered again after N s") and the read goes on.

Set the grace with `--stall-grace S` (`optical read`, `optical recover`) or,
for every command (`image --command-timeout`, `tape read`), the environment
variable `DRIVESALVAGE_STALL_GRACE=S` (1 to 86400). A command that is merely
slow, or that ends a little after its timeout, is not reported.

## Stopping during a stall

Press **Ctrl-C** (or Stop in the app). Once the command is past its own
timeout, the read stops waiting for it at once, writes what it has (the sample
store, the `.dsr` project, the mapfile), prints the report and ends with
**exit status 3**. A command still within its own timeout is waited for, as
before. A second Ctrl-C quits at once, as before.

The command is still held by the kernel. Two things follow:

- The drive settings that `--allow-drive-state` changed (read speed, retry
  count) **cannot be restored** while the drive does not answer: the report
  says `RESTORE FAILED` and the exit status says so too. The drive returns to
  its defaults at power-off.
- The process may not end until the kernel gives the command up: after the
  final message the shell prompt can take a while to return. The output is
  already complete and synced by then.

## What to do

The hang is in the bridge or the drive, not in the disc or in drivesalvage.

1. Stop the run (Ctrl-C). The work done so far is kept.
2. Unplug the drive's USB cable (or power-cycle the drive) and plug it in
   again. That ends the stuck command; the process then exits if it had not.
3. Re-run the same command: `optical read` with a store or project resumes,
   `image` continues from its mapfile.
4. If the drive hangs again at the same place, read around it: `optical read
   --range` (the report and the project's case log name the LBA), or try
   another drive (`optical recover --drive A --drive B`), or connect the drive
   directly (SATA) instead of through a bridge.

## Where it is recorded

- The read report (`--json`, and the human report's `Drive stall` lines)
  lists each stalled command: name, LBA, timeout, how long it was out, and
  whether it `answered` or was `abandoned`.
- An `optical read --project` run adds a `drive-stall` event per stall to the
  project's case log (`events.jsonl`). The next `optical read --project` on
  that project warns with the LBAs where the drive stopped answering before,
  so you can read around them with `--range` if it hangs there again.
- `image --command-timeout` lists them in the run's notes; `tape read` in the
  report's notes.

## Exit status

| status | meaning |
|---|---|
| 3 | stopped while the drive was not answering (a command is still held by the kernel) |

Other statuses are unchanged (0 done, 1 failure, 2 usage, 130 interrupted).

## Testing

Without hardware: the mock transport with a virtual drive whose read at a
given LBA blocks until the test releases it
(`crates/transport/src/watchdog/tests.rs`,
`crates/cli/src/optical/stall_tests.rs`): a command that never returns is
reported within the grace and abandoned on stop, the project and the case log
are saved, the drive state is reported as not restored, and a command that
returns just after its timeout is not reported. The real case (a bridge that
swallows a command) has not been reproduced on purpose; the watchdog does not
depend on how the kernel behaves while the command is out.
