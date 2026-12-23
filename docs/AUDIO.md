<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Audio CD ripping

`drivesalvage audio` rips audio CDs (CD-DA) securely: it corrects the drive's
read offset, reads every sector with C2 error pointers and the Q sub-channel,
re-reads what is in doubt, and tells you exactly which positions it could not
confirm. It writes WAV or FLAC files, a single-file image with a cue sheet, a
human-readable rip log and a JSON report, and checks the result against
AccurateRip when you ask it to.

Everything is built in (no external programs or C libraries): the FLAC encoder
and decoder, CD-TEXT, Q sub-channel and AccurateRip code are part of the
`drivesalvage-audio` crate.

## Quick start

```
drivesalvage audio info /dev/sr0
drivesalvage audio rip /dev/sr0 -o ~/rips/album --offset +6 --format flac
drivesalvage audio verify ~/rips/album/disc.json
```

`info` reads only the TOC, CD-TEXT and the Q sub-channel. `rip` writes into the
output directory:

| File | What |
| --- | --- |
| `NN - Title.flac` / `.wav` | one file per track, from index 01 to the next track's index 01 (gaps appended to the previous track) |
| `00 - Hidden track one audio.*` | audio before track 1 (HTOA), only when it is not silent |
| `disc.flac` / `disc.wav` + `disc.cue` | the whole audio session in one file, cue sheet with INDEX 00/01/02+, ISRC, CATALOG, FLAGS, CD-TEXT |
| `disc (tracks).cue` | cue sheet for the per-track files |
| `disc.log` | human-readable rip log: drive, options, TOC, per-track CRCs, AccurateRip, suspicious positions |
| `disc.json` | the same as a machine-readable report (used by `verify`) |
| `disc (track NN).bin/.map/.dsm` | with `--data`: data tracks of Enhanced/mixed-mode CDs, read by the optical data path |

`--name` changes `disc`; `--no-tracks` / `--no-image` skip one of the two
layouts; `--tracks 1,3-5` rips only some tracks (per-track files). Nothing is
overwritten without `--force`; all files are written to temporary names and
renamed into place at the end, so a failed or interrupted rip (Ctrl-C) leaves
nothing behind.

## Read offset

Almost every drive delivers the audio shifted by a fixed number of samples
(its *read offset*). Give the correction with `--offset N` (samples, e.g.
`+6`, `+667`, `-472`), or `--offset auto` to take it from drivesalvage's own
drive database (`crates/diag`, `db/optical`: a few drives, seed data with
public sources, not yet verified on hardware; refused when the drive is not
listed). Without `--offset` the rip uses 0 and the log names the database
value when there is one. No third-party offset database is shipped. Otherwise
find your drive's value in its documentation or in public lists, or rip a disc
that is in AccurateRip with `--accuraterip` and different offsets until it
matches.

With a correction, the first or last samples of the disc lie outside the
program area. drivesalvage tries to read into the lead-in or lead-out (some
drives can); when the drive refuses, those samples are written as silence and
the log says how many (`Padded: ...`). This is the usual behaviour of secure
rippers, and AccurateRip checksums skip those samples anyway. A drive that
refuses the lead-out (the Panasonic UJ272 does, at +103) is not damage: the
last real sector is not marked unreadable; the rip notes "lead-out not
readable on this drive: the last N samples rely on the drive's offset and are
silence in the rip", and the drive database records it as
`lead_out_overread: false`.

`--offset auto` uses only a database match on the drive's own INQUIRY or on
its enclosure's USB id. A drive behind an enclosure that reports a shared
INQUIRY (for example "BUFFALO / Optical Drive") is only a guess, so `auto` is
refused and the message names the likely drive and its offset to pass with
`--offset N`.

Convention: with `--offset V`, true sample *t* of the disc is read at drive
position *t + V* (positions count samples from LBA 0, 588 per sector).

## Modes

- `burst`: one read of every sector. Sectors with C2 errors are reported as
  suspicious, not fixed.
- `test-copy`: two complete reads (test and copy). The per-track
  CRC-32 of both is in the log; a difference marks the track
  `test-copy-mismatch`. The files are written from the copy pass.
- `paranoid` (default; on a clean disc it costs the same as test-copy):
  test & copy, then rounds of re-reads of every sector that had a
  C2 error, a read error, or differed between the passes. Before each round
  `--cache-defeat N` sectors (default 1024) far away are read so the drive's
  cache cannot answer. A sector is settled when `--confirm N` (default 2) reads
  without C2 errors agree and no other version has as many; with
  `--trust-c2` one C2-clean read settles it. Sectors that stay unsettled after
  `--max-reads N` (default 16) are decided per byte by a vote over all reads,
  weighted by C2 (the same merge engine as the optical data path); every
  sample whose vote is not confident is reported, with its time in the track
  (`Suspicious: 2:31.402 - 2:31.415`).

Without C2 support (or with `--no-c2`) paranoid mode relies on re-read
agreement alone.

## Drives whose C2 pointers cannot be trusted

Some drives conceal errors silently: they interpolate over a bad spot and
report neither a read error nor C2 flags, and they do it the same way on
every read. In the real CD test (docs/HWTEST.md) a Panasonic UJ272 returned 6
of 94 wrong sectors that way, identical in the test and the copy pass. The
drive database marks such drives `c2_unreliable: true`. A rip on one:

- carries the warning "this drive can return wrong audio without reporting
  it; verify with AccurateRip or a second drive (`audio compare`)" at the top
  of the log, in the JSON (`warnings`) and on the console;
- reports tracks that look clean as **unverified** instead of ok, unless
  AccurateRip matched them (`--accuraterip`); the exit status is 0 for ok and
  unverified;
- can be compared with a rip from another drive: `drivesalvage audio compare
  RIP_A RIP_B`.

`--verify-reads N` (opt-in, 1 to 8) reads every sector N more times after the
copy pass (with the cache-defeat read before each pass) and votes byte by
byte; a sector whose reads differ is re-read in paranoid mode and reported
if it stays doubtful. This catches concealment that varies from read to read.
It cannot catch a drive that conceals the same way every time: then every
read agrees on the same wrong data. Only AccurateRip or a second drive of a
different model can show that.

## Metadata

- **TOC and sessions**: READ TOC format 0, raw TOC (format 2) for sessions.
  Only the first audio session is ripped.
- **Pregaps and index points**: index 00 of every track is found from the Q
  sub-channel (READ SUB-CHANNEL and the Q returned with each sector); index
  02+ are taken from the Q of the rip.
- **HTOA**: when track 1 starts after LBA 0, the audio before it is ripped
  into its own file if it is not digital silence; the cue sheets refer to it
  as track 1 index 00 (image) or as its own FILE (per-track cue).
- **MCN and ISRC** from READ SUB-CHANNEL formats 2 and 3 (only when the
  MCVAL/TCVAL bit says the value is valid), and confirmed from the Q frames
  of the rip (mode 2 and 3 frames with a good CRC; a CRC-checked Q ISRC
  replaces a different READ SUB-CHANNEL value). A value is used only when
  it is well-formed: an ISRC has 2 letters, 3 letters or digits, then 7
  digits (ISO 3901), not all zeros and not a zero year with a zero
  designation; an MCN has 13 digits, not all zeros. One ISRC reported for
  several tracks is rejected too (drives repeat a placeholder for every
  track of a CD-R without ISRCs). Rejected values appear only as a detail
  (`isrc_rejected` / `mcn_rejected` in the JSON with the raw value and the
  reason, and "the drive's value was not accepted" in the log), never in the
  cue sheet or the tags.
- **CD-TEXT** from READ TOC format 5 (MMC-3 Annex J packs, CRC checked):
  album/track title, performer, songwriter, composer. Used for file names
  (made safe), cue sheet TITLE/PERFORMER/SONGWRITER and FLAC tags.
- **Pre-emphasis**, copy permitted and four-channel flags from the TOC CONTROL
  bits, written as cue FLAGS PRE/DCP/4CH and in the log. Pre-emphasised audio
  is kept as on the disc (no de-emphasis).
- **Data tracks** (Enhanced CD, mixed mode): with `--data` they are read with
  the optical data path (READ CD raw, C2, multi-pass, EDC/ECC merge) into
  `NAME (track NN).bin` with a mapfile, and appear in the cue sheets as
  `MODE1/2352` in their session. Mode 2 data tracks are written raw as well but
  the cue sheet still says MODE1/2352 (edit it if needed).

## AccurateRip

The log always lists the AccurateRip v1 and v2 checksums of every track and
the disc ID. With `--accuraterip` (off by default) the database is queried
over HTTP: the request URL contains only the disc ID, nothing else. Each track
is then reported as accurately ripped with its confidence (number of matching
submissions), or as not matched. `audio verify --accuraterip` does the same
for files ripped earlier.

The checksums follow the publicly documented algorithm (Spoon's posts on the
dBpoweramp forum and the Hydrogenaudio wiki): v1 = sum of sample x position;
v2 adds the high 32 bits of each product; the first 5 sectors minus one
sample of the first track and the last 5 sectors of the last track are
skipped. Disc IDs count every TOC track, including data tracks. Whether the
last-track rule applies to the last audio track of an Enhanced CD is not
confirmed by the public documentation; drivesalvage applies it only to the
last TOC track. CUETools DB (CTDB) is not supported.

## Names from MusicBrainz (opt-in)

Album and track names can come from the MusicBrainz database. Nothing is
looked up unless you ask: `audio names`, or `audio rip --names` (the app's
*Look up names on MusicBrainz* switch, off by default).

```sh
drivesalvage audio names /dev/sr0                       # the disc in the drive
drivesalvage audio names /dev/sr0 --release 2 -o names.json
drivesalvage audio names --library ~/DiscLibrary --disc 4f2a --save --cover
drivesalvage audio names --library ~/DiscLibrary --review
```

* The request carries only the MusicBrainz disc ID and the track offsets
  (for a fuzzy match), to `musicbrainz.org/ws/2/discid/`. The disc ID is the
  public algorithm (SHA-1 of the first and last track numbers, the lead-out
  and the track offsets); on an Enhanced CD the lead-out is the start of the
  data session minus 11400 sectors, as MusicBrainz defines it.
* At most one request per second (the MusicBrainz rule), with the
  User-Agent `drivesalvage/VERSION ( https://github.com/ebjerk01/drivesalvage )`.
* Several matching releases: the list is shown and `--release N|MBID`
  chooses. Without a choice (in a batch, or `--save` with several matches)
  the disc is kept as **needs a name**; `--review` lists those.
* `--cover` also fetches the front cover (500 px) from the Cover Art
  Archive.
* `rip --names` writes `NAME.names.json` next to the rip; it does not change
  the tags or file names of the rip. `--save` for a library disc writes
  `musicbrainz.json` (and `cover.jpg`) into its folder.
* In an archive batch: `archive run --names` (the Disc library page's
  *Name audio CDs from MusicBrainz* switch, the background service's `names`
  setting; all off by default) looks up each audio CD right after it is
  archived. One match names the disc (its title in the catalogue) and
  writes `musicbrainz.json`; several make it **needs a name**; none, or no
  network, leave it as it was. Each lookup is a `names` line in
  `--progress jsonl` (`id`, `status`: `named`, `needs-a-name`, `not-found`;
  `title`, `matches`, `error`). A failed lookup never fails the disc.

## Verify

`drivesalvage audio verify DIR/disc.json` re-reads the WAV/FLAC files (and the
image) of a rip, recomputes CRC-32 and AccurateRip checksums and compares them
with the report; it exits non-zero on any difference. FLAC files are fully
decoded and their MD5 checked.

## Compare a rip with its source

```
drivesalvage audio compare SOURCE RIP [--max-shift N] [--shift N] [--json]
```

checks whether a rip is sample-exact with the audio it came from, for
example a disc you burned from WAV files and ripped back. Each side is a WAV
or FLAC file, raw 16-bit stereo PCM, a folder of WAV/FLAC tracks (read in
name order, as one stream), or a disc image (`.cue`, `.ccd` and the other
image formats: its audio tracks in disc order).

The shift between the two is found first (within ±6000 samples by default):
`+6` means the rip's audio comes 6 samples later than the source. Then every
sample is compared at that shift, in constant memory. The report gives the
number of differing samples, how many of them are silence in the rip
(dropouts), the first 100 ranges in source sample positions, and the samples
only one side has (the shift at the edges), which are not differences. Exit
status 0 when every compared sample matches.

The shift found is what a write offset or a read offset moves the audio by:
a rip made with the correct read offset of a disc burned without write
offset correction shows the burner's write offset (docs/DB.md, `write_offset`).

## Progress and scripting

Every command has `--json`. `rip --progress jsonl` prints
`{"type":"progress","progress":{...}}` and `{"type":"event","event":{...}}`
lines on standard output, then one `{"type":"result",...}` line; `text`
(default) prints progress on standard error. Exit status: 0 no errors
detected, 1 errors (suspicious tracks, mismatches, failure), 2 usage error.

The library (`drivesalvage_audio::{disc::read_disc, session::rip_disc,
verify::verify}`) is what the CLI calls; another front end can call the
same functions with its own progress callback and stop flag.

## Commands sent to the drive

INQUIRY, GET CONFIGURATION (CD Read feature: C2 support), MODE SENSE (10)
page 2Ah, READ TOC formats 0/2/5, READ SUB-CHANNEL (42h, formats 1-3, new for
`audio`, see [SAFETY.md](SAFETY.md#audio-ripping-audio)) and READ CD
(CD-DA, raw, C2 flags, formatted Q). All `Effect::Read`; nothing changes
drive settings.

## Testing

- In process, `crates/vdrive/src/audio.rs` presents an audio CD with known
  PCM, Q sub-channel (indexes, ISRC, MCN), CD-TEXT, a read offset, optional
  lead-in/lead-out over-read and injected damage (C2-flagged, silent, flaky,
  unreadable). `crates/audio/tests/rip.rs` rips it in all modes and checks the
  PCM bit-exactly, the metadata, the cue sheets, FLAC, verify, AccurateRip
  through a local HTTP server, never-overwrite and cancellation.
- FLAC: our files pass `flac -t` and decode bit-exactly with `flac -d`; files
  made by `flac` decode bit-exactly with ours.
- Oracle on Linux (`scripts/audio-oracle/oracle.sh`, 2026-12-22: 19/19 pass):
  two authored BIN/CUE audio images (CATALOG, ISRC, CD-TEXT; HTOA, INDEX 00
  pregaps) in a private CDEmu daemon (vendor DSTEST), ripped in burst,
  paranoid and test-copy modes to FLAC and WAV and with cdparanoia. Image,
  tracks and HTOA match the source BIN and cdparanoia bit for bit;
  `--offset +30/-30` match the shifted source with silent edges; MCN, ISRCs,
  CD-TEXT, pregaps and HTOA are found; `flac -t` and `audio verify` pass.
  CDEmu (3.2.5) presents neither cue FLAGS PRE nor INDEX 02 (cdrdao agrees),
  so pre-emphasis and extra indexes are covered by the in-process tests only.

### Not yet tried on a real drive

C2 pointer behaviour, lead-in/lead-out over-read and READ SUB-CHANNEL on real
drives are implemented from MMC and tested against virtual drives only. A
first real-drive run should: rip a pressed CD that is in AccurateRip with the
drive's known offset (`--accuraterip`, expect matches), rip it again in
paranoid mode, rip a scratched disc in paranoid mode and compare the reported
suspicious positions with what you hear, and check `info` against the disc's
printed track list, ISRCs and catalog number.
