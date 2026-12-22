<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# The background service (`service`)

Archiving a box of discs takes hours. The background service lets you feed
discs while the desktop app is closed: a disc you insert into one of its
drives starts a batch into your library, with the same engine as
`archive run` ([ARCHIVE.md](ARCHIVE.md)). It is **a choice, and off by
default**: the package installs its systemd user unit but never enables it.
Only you switch it on, in the app or with `service enable`.

```sh
drivesalvage service config set library ~/DiscLibrary   # needed
drivesalvage service enable        # start it now and at every login
drivesalvage service status        # what it does; the drives; the queue
drivesalvage service watch         # its events as JSON Lines, until Ctrl-C
drivesalvage service disable       # stop it and switch it off
```

In the desktop app, on the **Disc library** page, group **Background**:

* **Keep archiving in the background**: on runs `systemctl --user enable
  --now drivesalvage-service.service` (and gives the service the page's
  library); off runs `disable --now`. Nothing else starts it.
* **Take in new discs** (while it runs): off pauses intake; the discs in
  hand are finished, no new one is started.
* **Name audio CDs from MusicBrainz**: the app's batches and the service's
  look each audio CD up online after it is archived ([AUDIO.md](AUDIO.md)).
  Off by default; nothing is sent while it is off.
* **Check the library every week**: the `drivesalvage-library-check@`
  user timer for this library (`archive check`), off by default. Also
  `drivesalvage service library-check LIB on|off|status`.

While the service runs the page is its client: it shows the service's batch
live (the insert prompt, the drive cards with **Stop This Drive**, the
queue of discs, the report at the end), and **Start Batch** and **Stop
Batch** send requests to the service instead of reading in the app. When the
service is off the page runs batches itself, as before. The library lock
([ARCHIVE.md](ARCHIVE.md)) keeps the app and the service (or two of
anything) from running batches on one library at once.

## What it does

* **Watching**: while no batch runs and intake is on, every `poll-seconds`
  (3) it asks each of its drives whether a disc is in (TEST UNIT READY,
  the command a batch waits with). A disc in a drive that was empty since
  the last batch (or since the service started) queues a batch on all its
  drives. It polls rather than listen to udev: polling needs no extra
  permission, sees real and virtual drives alike, and costs one command per
  drive and poll. A disc that was already in a drive when the last batch
  ended does not start another batch until the drive has been empty.
* **Batches**: one at a time, from a queue. A batch ends like `archive run
  --wait`: when no new disc arrives for `idle-minutes` (10). Each batch has
  its report in the library (`batches/`), its alerts ([ALERTS.md](ALERTS.md))
  and, with a loader, its robot ([LOADER.md](LOADER.md)).
* **The queue** (`$XDG_STATE_HOME/drivesalvage/service-state.json`): queued
  jobs, the last 100 finished ones, "intake paused" and the limits survive a
  restart. A batch that was running when the service stopped is queued
  again at its next start, and its disc's read resumes where it was; a job
  that was interrupted by three restarts in a row fails instead. A damaged
  state file is set aside as `.bad` and the service starts empty.
* **Stopping**: SIGTERM (systemd's stop) stops the batch between steps, as
  Ctrl-C does with `archive run`; the unit gives it 90 s.

## Settings

`~/.config/drivesalvage/service.json`, read again before each batch and
poll. `drivesalvage service config` shows them, `service config set KEY
VALUE` changes one:

| Key | Value | Default |
|---|---|---|
| `library` | the disc library | none (needed) |
| `drives` | `all`, or `DEV,DEV` | all optical drives |
| `drive-vendor` | with `all`: only drives of this vendor | none |
| `preset` | a preset of the library for its batches | none |
| `idle-minutes` | end a batch after this long without a new disc (0.1 to 10000) | 10 |
| `poll-seconds` | look for a new disc this often | 3 |
| `alerts` | `on`/`off`: send alerts (the alert settings decide which and where) | on |
| `names` | `on`/`off`: name audio CDs from MusicBrainz (online) | off |
| `loader` | a robot loader (`sim`, `program:PATH`), or `none` | none |

## Files

| Path | What |
|---|---|
| `/usr/lib/systemd/user/drivesalvage-service.service` | the unit (installed, not enabled) |
| `$XDG_RUNTIME_DIR/drivesalvage/service.sock` | the control socket (folder 0700, socket 0600) |
| `~/.config/drivesalvage/service.json` | its settings |
| `$XDG_STATE_HOME/drivesalvage/service-state.json` | the queue and history |

Its log goes to the journal: `journalctl --user -u drivesalvage-service`.
The control API is in [API.md](API.md): `service call CMD [JSON]` sends one
request from the shell, e.g. `drivesalvage service call stop_drive
'{"drive":"/dev/sr1"}'`.

## Testing

`cargo test -p drivesalvage --lib service::` runs the whole service
in-process with fake drives: its socket in a temporary runtime folder,
hostile and oversized requests, discs inserted while it runs with the event
stream, a stop and a per-drive stop, and a queued job across a restart.
`scripts/vtest/servicetest.sh` does the same with the real binary and two
DSTEST virtual drives (vhba), as a plain process: it never enables a unit
([VTEST.md](VTEST.md)).
