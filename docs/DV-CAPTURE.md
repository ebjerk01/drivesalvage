<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# DV tape capture (`dv`)

Rescue home videos from MiniDV, Digital8 and HDV tapes: play the tape in the
camcorder, receive the digital stream over FireWire (IEEE 1394), and keep it
bit for bit, one file per scene, named by the date and time it was filmed.
Damaged stretches can be re-read several times; the best copy of every block
wins. MP4 copies for watching come last and are optional.

Everything is native Rust: the kernel's `firewire-ohci` driver and its
character devices (`/dev/fw*`, the firewire-cdev interface) are all it needs.
No libraw1394, libiec61883, libavc1394, libdv or dvgrab. ffmpeg is used only
for `dv convert` (MP4) and is optional.

**Status (2026-12-22): built and tested against a simulated camcorder only.**
The first run on real hardware is still to come; see the checklist below and
"What the simulation assumes".

## Hardware

- **A FireWire card.** Prefer a Texas Instruments chipset (TI XIO2213A/B;
  TSB82AA2 / TSB43AB22A behind a bridge), or LSI/Agere FW643. VIA VT6315 is a
  budget option to test in your machine. **Avoid JMicron JMB38x** (documented
  isochronous quirks); Ricoh is lower priority. In Norway the DeLOCK 89153
  (TI, 1 x FW400 + 2 x FW800, ~523 NOK at Proshop) includes a 4-to-6-pin cable;
  confirm the TI chip before buying. The StarTech three-port card is
  advertised with the XIO2213B.
- **A cable: IEEE 1394a FireWire 400, 4-pin male (camera) to 6-pin male
  (card).** The camera's "DV" jack is the 4-pin end. Canon's original is
  the CV-250F. A 9-pin (FW800) card port needs a 9-to-4-pin cable instead.
- **The camcorder in VCR/PLAY mode** (Panasonic: Tape Playback mode; Canon:
  PLAY), on mains power, cassette inserted. Both target cameras (Panasonic
  NV-GS180, Canon MV890, PAL) have DV **OUT**; drivesalvage never needs or
  uses DV IN and never records.
- **Linux with `firewire-ohci`.** Check: `lsmod | grep firewire_ohci` and
  `dmesg | grep -i firewire` after inserting the card. If the module is
  missing, `sudo modprobe firewire-ohci`; on Ubuntu it ships in
  `linux-modules-extra-$(uname -r)` on some kernels.

## Permissions

Each FireWire node is a device file: `/dev/fw0` is usually the card itself,
`/dev/fw1` the camera. drivesalvage needs read/write access to the camera's
node (FCP commands, plug registers, isochronous reception go through it).
`drivesalvage dv list` shows every node with its owner, group, mode and why
it cannot be opened. Most distributions put AV/C units in the `video` group
already; if `dv list` reports "Permission denied":

```sh
sudo usermod -aG video $USER          # then log out and in again
echo 'SUBSYSTEM=="firewire", ATTR{units}=="*0x00a02d:0x01*", GROUP="video", MODE="0660"' \
  | sudo tee /etc/udev/rules.d/60-drivesalvage-dv.rules
sudo udevadm control --reload && sudo udevadm trigger   # then replug the camera
```

(`0x00a02d:0x01xxxx` is the IEEE 1394 Trade Association AV/C unit
signature in the camera's configuration ROM.)

## Commands

```sh
drivesalvage dv list                       # nodes, camcorders, permission hints
drivesalvage dv status                     # transport, time code, cassette, plug
drivesalvage dv control play|pause|stop|rewind|ff|reverse|next-frame|prev-frame
drivesalvage dv capture -o ~/Video/tape01  # rewind, play, split, stop at the end
drivesalvage dv recover ~/Video/tape01     # re-read damaged frames (3 passes)
drivesalvage dv convert ~/Video/tape01     # MP4 per scene into tape01/mp4/
drivesalvage dv info ~/Video/tape01        # what is in a project or file
drivesalvage dv avi scene.dv -o scene.avi  # DV-AVI type 2 for editors that want it
```

All take `--json`; `capture`, `recover` and `convert` take `--progress
text|jsonl|none` and stop cleanly on Ctrl-C (the project is saved). Nothing
is ever overwritten (`convert --force` replaces MP4s only). With several
cameras, choose one with `--device /dev/fwN`. `--sim PRESET` replaces the
camera with the simulator (below), for trying things out.

### Capture

`dv capture -o DIR` creates the project folder DIR (never an existing one):

```text
DIR/project.json        device, settings, scenes, passes
DIR/index.jsonl         one line per frame: scene, time code, date, damage
DIR/scenes/*.dv         raw DV, one file per scene, e.g. 2004-07-14_15-32-10.dv
DIR/passes/pass-NNN.*   what each recovery pass received
DIR/worklog.txt         every step and every command sent to the camera
DIR/capture.m2t         HDV tapes: the MPEG-2 transport stream
```

By default it rewinds to the start, plays, and stops after 10 s of blank
tape (`--max-blank S`), at the end of the tape, at `--max-time S`, or on
Ctrl-C; then it stops the tape. `--from here` starts where the tape is.

A scene starts where a recording starts: the recording date/time jumps
(more than `--date-gap`, default 2 s) or goes backwards, the time code
breaks, the format changes (PAL/NTSC, 4:3/16:9, 16-bit/12-bit audio), the
recording-start flag is set, or recorded tape follows blank tape. Choose
rules with `--split date,timecode,format,rec-start` or `--split none`.
Unreadable dates or time codes never split a scene. Repeated still frames
(the camera repeats a frame while starting playback or pausing) are dropped.
`--avi` also writes each scene as DV-AVI type 2 (OpenDML, past 1 GiB).

**Manual playback** (`--no-control`): drivesalvage sends no transport
command at all; press PLAY on the camera. Useful if a camera rejects AV/C
transport commands. `--channel N` listens on a fixed isochronous channel
without touching the camera's output plug (63 is the usual broadcast
channel).

### Recovery

Tape dropouts show up in DV as blocks whose error status (STA) says the
camera concealed or could not decode them, as audio error samples, or as
blocks that never arrived over FireWire. `dv recover DIR` groups the damaged
frames into ranges, winds to 3 s before each (`--preroll`), plays through
it, recognises every frame by time code and recording time, and keeps block
by block the better copy in the scene file. Several passes (`--passes`,
default 3) over what is still damaged; a frame only gets better. Every frame
received is kept in `passes/`. Run it again later (after cleaning the
heads, or on another camera) to add passes.

Transitions between recordings, SP/LP, 12/16-bit audio, 4:3/16:9 and blank
tape are where camcorders glitch (the Panasonic manual warns about exactly
these): drivesalvage treats them as scene boundaries and resynchronises, it
does not count them as damage.

### Convert

`dv convert DIR|FILE.dv` runs ffmpeg per scene: bwdif deinterlacing
(`--deinterlace yadif|none`), display aspect from the DV flags, H.264 CRF 18
(`--crf`, `--preset`), AAC 192k, recording date as `creation_time`. 12-bit
tapes can carry a second stereo pair: `--audio-pair 2`. The output appears
under its final name only when ffmpeg succeeded.

## First run checklist (real camera)

Do this with a tape you do not mind playing a few times first.

1. Card in, `dmesg | grep -i firewire` shows the controller; camera off.
2. `drivesalvage dv list` shows `/dev/fw0 controller` and no camcorder.
3. Connect the cable (4-pin to the camera), switch the camera to VCR/PLAY
   (Panasonic NV-GS180: Tape Playback mode; Canon MV890: PLAY), insert the
   cassette, mains power.
4. `drivesalvage dv list` shows the camcorder (vendor and model from its
   configuration ROM, AV/C subunits: tape recorder/player, maybe camera).
   If not: the permission hints above.
5. `drivesalvage dv status`: transport "stopped", cassette "inserted", a time
   code, output signal "SD 625-50 (DV, PAL)", an output plug.
6. `drivesalvage dv control play`, then `pause`, `stop`, `rewind`, `stop`.
   Watch the camera. Note anything REJECTED or NOT IMPLEMENTED (`--json`
   shows each command and response).
7. A short capture: `drivesalvage dv capture -o /tmp/test1 --from here
   --max-time 30`. Then `drivesalvage dv info /tmp/test1` and play a scene
   file (`ffplay` or VLC): picture, sound, the right aspect, the right date.
8. If 6 failed: `drivesalvage dv capture -o /tmp/test2 --no-control` and
   press PLAY on the camera; Ctrl-C to stop.
9. A whole tape: `drivesalvage dv capture -o ~/Video/tape01`. On the Canon,
   do not rely on the camera's own end search on tapes with blank stretches
   (its manual warns it misbehaves); drivesalvage stops on blank tape itself.
10. If frames are damaged: `drivesalvage dv recover ~/Video/tape01`, compare
    `dv info` before and after.
11. Report back: `dv list --json`, `dv status --json`, the work log and
    anything that differed from the above.

## What the simulation assumes (verify on hardware)

Tests run a simulated camcorder (`--sim`, `crates/firewire/src/sim.rs`) with
synthetic tapes (`crates/dv/src/synth.rs`): real DV frames (flat colours that
encode the tape position, sine tones, time code, recording date/time,
4:3/16:9, 16-bit 48 kHz and 12-bit 32 kHz four-channel audio, blank
stretches, dropouts that heal on replay, head clogs, unreadable subcode,
packets lost on the bus), AV/C responses, plug registers, IRM allocation,
bus resets, transport timing. ffmpeg and ffprobe check the output as
independent decoders (frame counts, aspect, decoded colours and audio
samples, AVI segments, MP4 streams). Not yet confirmed on a real camera:

- byte order of quadlet reads and lock transactions through firewire-cdev
  (big-endian assumed, as on the wire);
- which AV/C commands each camera implements (TRANSPORT STATE, TIME CODE,
  MEDIUM INFO, OUTPUT SIGNAL MODE; frame steps), and the cassette codes
  of MEDIUM INFO;
- whether the cameras broadcast on channel 63 by themselves or need a
  point-to-point connection (both are implemented);
- wind speed and how exactly a camera resumes after winding (recovery
  measures and corrects, but real tapes may need longer pre-roll);
- the camera's behaviour at blank tape (blank DV frames, no packets, or a
  blue screen) - all three end a capture correctly in the simulator;
- HDV is implemented (IEC 61883-4 transport stream to `capture.m2t`) but
  neither target camera records HDV; Digital8 cameras send ordinary DV.

## Sources

IEC 61883-1/-2/-4 (CIP, DV and MPEG-2 TS over 1394), IEC 61834-2/-4 (DV
format, packs) as described in ITU-R BT.1618 and RFC 6469, SMPTE 314M; 1394
TA AV/C General 4.0 (1999026) / 4.2 (2004006), AV/C Tape Recorder/Player
Subunit 2.2 (2001017) / 2.4 (2004005), IEC 61883-1 CMP (plug registers);
the Linux firewire-cdev ABI (`<linux/firewire-cdev.h>`); DVRescue's public
documentation (STA error codes, multi-pass comparison; documentation only);
the OpenDML AVI 1.02 extensions; the Panasonic NV-GS180 and Canon MV890
manuals. ffmpeg, ffprobe were used as black boxes only. A research note
summarising these public sources was kept outside this repository.
