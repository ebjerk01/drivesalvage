<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# drivesalvage-helper: drive settings without root

`optical read --allow-drive-state` (and the app's **Drive speed and retries**
setting) changes two temporary drive settings: the read speed and the
drive's Read Retry Count. Linux sends these commands (SET CD SPEED, SET
STREAMING, MODE SELECT) only for a process with the CAP_SYS_RAWIO
capability; normally that means root. drivesalvage itself never runs as root
for this. Instead a small, separate program, `drivesalvage-helper`, does only
this one job, started through polkit.

## For users

Nothing to set up when drivesalvage is installed from the package: it
installs the helper to `/usr/libexec/drivesalvage/drivesalvage-helper` and
the polkit action `org.drivesalvage.drive-state` to
`/usr/share/polkit-1/actions/`.

- Turn drive settings on as before (`--allow-drive-state` with
  `--read-speed`, `--retry-speed` and/or `--drive-retries`, or the app
  setting). Run drivesalvage as yourself, **without sudo**.
- When the read starts, the desktop asks for an administrator password once
  (polkit). The dialog shows the command, including the drive's path and
  name. The answer is remembered for a few minutes (`auth_admin_keep`).
- The read itself, and every file it writes, stays yours. Only the speed and
  retry commands go through the helper.
- The settings are restored at the end of the read, as before. If
  drivesalvage quits early, crashes or is killed, the helper restores them
  on its own and exits.
- Over SSH or in a session that is not the active local one, polkit refuses
  (the action allows only an administrator at the local, active session).
  Run the command with `sudo` there, as before; with root no helper is used.

Errors, and what they mean:

| Message | Meaning |
|---|---|
| `drivesalvage-helper is not installed` | Install the package, or run as root. |
| `pkexec (polkit) is not installed` | Install `pkexec` (Debian/Ubuntu), or run as root. |
| `the polkit authorization was dismissed` | The dialog was cancelled; nothing was changed. |
| `polkit did not authorize it` | Not an administrator, not the active local session, or the helper could not run. |
| `refused by drivesalvage-helper: …` | The helper refused a command; nothing was sent. |
| `the kernel does not enforce Landlock` | The helper will not run without its file-access sandbox (kernel built without Landlock, or `landlock` missing from the `lsm=` boot parameter). Run drivesalvage as root for drive settings on this system. |
| `the drive is not the one it was started for` | The drive was unplugged or replaced since the read began; the helper refuses it for the rest of the run. |

The helper logs every command it sends, every refusal and every restore to
the system journal:

```sh
journalctl -t drivesalvage-helper
```

## How it works

- **Start.** drivesalvage reads the drive's INQUIRY name itself, then runs
  `pkexec /usr/libexec/drivesalvage/drivesalvage-helper --policy drive-state
  --device /dev/srN --model "VENDOR PRODUCT"` with its stdin and stdout as a
  private channel. Only when the process lacks CAP_SYS_RAWIO and drive
  settings are requested; as root nothing changes.
- **Binding.** The helper accepts `/dev/srN` and `/dev/sgN` only (or a
  symlink inside `/dev` to one, such as `/dev/cdrom`). While following the
  path it looks only inside `/dev`, and only into directories owned by root
  that no one else can write: not into `/dev/shm` or `/dev/mqueue`, and
  never outside `/dev`. It maps an `srN` to its `sgN` through sysfs and
  opens that node read-only. A drive named twice is refused; two drives
  with the same vendor and product and no serial number cannot be told
  apart, so they count as one drive and the second is refused too (it
  fails safe: start one read per drive). It refuses
  block disks, tape drives (for now) and anything that is not an optical
  drive (SCSI type 04h or 05h, from sysfs and INQUIRY, which must agree), and
  a drive whose INQUIRY name differs from `--model`. The identity it keeps:
  the sg node, the SCSI device's sysfs path, the device type, INQUIRY vendor
  and product, and the unit serial number (VPD page 80h).
- **Requests.** Framed binary messages (a 2-byte length, then the message;
  `crates/transport/src/helper/proto.rs`): Hello, a SET CD SPEED or SET
  STREAMING command, a Read Retry Count, a Restore. Nothing else can be
  expressed: no paths, no other commands.
- **Checks.** For each request: the session's policy and the request's
  policy must both be drive-state; the command must pass the same
  allow-list and field validation the client uses
  (`crates/transport/src/allow_mmc.rs`); the drive's identity is observed
  again and must be unchanged (a mismatch disables the drive for the rest of
  the session). Only then is the command sent, through the same sealed
  transport, which checks it once more. The helper never forwards a MODE
  SELECT: for a Read Retry Count it reads page 01h and builds the command
  itself.
- **Restore.** The helper keeps the page 01h it read before its first change
  and notes a non-default speed. When the channel closes (the client
  finished, crashed or was killed, or stopped reading replies for 15
  seconds), on SIGTERM, on a malformed request, or after an internal error,
  it sets the speed back to the drive's default and the Read Retry Count to
  its original value, verifies page 01h, logs the result and exits. It uses
  the restore primitives of `optical read`
  (`crates/transport/src/drivestate.rs`). If drivesalvage already restored
  everything itself, there is nothing left to do.
- **Lifetime.** One helper per read (per app job). With nothing changed it
  exits after an idle timeout (5 minutes, `--idle-timeout`); while a change
  is in place it stays as long as its client lives.

## Testing without pkexec

Tests start the helper with `sudo -n` instead of pkexec. In debug builds
(`cargo build` without `--release`) the launcher can be set for any
drivesalvage run with the environment variable `DRIVESALVAGE_HELPER` (the
whole command line; the helper's arguments are appended). Release builds
ignore the variable and always run `/usr/bin/pkexec` by its absolute path,
so nothing in the environment can put a lookalike password prompt in front
of the user:

```sh
DRIVESALVAGE_HELPER="sudo -n $PWD/target/debug/drivesalvage-helper" \
    drivesalvage optical read /dev/srN --store s.dsm \
    --allow-drive-state --read-speed 4x --drive-retries 3
```

Only use DSTEST virtual drives for this (docs/VTEST.md). The live test,
`crates/helper/tests/live.rs`, does it all on a vhba drive, including killing
the client with SIGKILL:

```sh
DS_VHBA_LIVE=1 DS_HELPER_LIVE=1 cargo test -p drivesalvage-helper --test live -- --nocapture
```

The threat model is in [SAFETY.md](SAFETY.md#privileged-helper-drivesalvage-helper).
