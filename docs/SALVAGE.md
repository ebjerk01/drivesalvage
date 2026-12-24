<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Salvaging damaged files: `disc salvage`

`drivesalvage disc salvage` takes a disc image and its GNU ddrescue mapfile,
finds every file with unrescued sectors (the same listing as `disc files`), and
for each one works out how much of it is still usable. It writes a preview of
what decodes, a shortened copy that ordinary programs can open, and a JSON
report. If PhotoRec is installed it can also carve the whole image.

The image and the mapfile are only read. Everything goes into the output
directory.

```
drivesalvage disc salvage <IMAGE> --map MAPFILE -o <DIR> [--offset BYTES]
                   [--session-start LBA] [--view auto|udf|iso|hfs] [--all]
                   [--photorec | --no-photorec] [--photorec-timeout S]
                   [--max-file-size BYTES] [--force] [--json]
                   [--progress text|jsonl|none]
```

## What is analysed

The format comes from the file's magic number. When the first bytes of the file
are themselves unrescued, the file name extension is used instead. Unrescued
bytes count as damaged even where they happen to hold zeros.

| Format | Extensions | What the report gives |
| --- | --- | --- |
| JPEG (baseline, extended sequential; 8 and 12 bit) | jpg, jpeg, jpe, jfif | MCU rows in all; rows decoded before the first damaged byte; rows decoded again after each restart marker that follows a hole; the lost row ranges. |
| JPEG (progressive) | same | Scans in all and scans complete before the damage. The preview is a DC (1:8, blocky) image from the first scan. |
| PNG | png | Rows decoded before the damage. A CRC check runs on every chunk. Adam7 interlaced images are reported but not decoded. |
| GIF | gif | Frames in all and frames before the damage. Rows of the first frame decoded (interlaced row order handled). |
| MPEG audio (MP1, MP2, MP3) | mp3, mp2, mp1, mpa | Frames intact before the damage, frames found again after it, the frames estimated lost, and the seconds playable before the damage. A leading ID3v2 tag is skipped. |
| MPEG program stream (MPEG-1 / MPEG-2) | mpg, mpeg, vob, dat, m2p | Packs intact before the damage, packs found after it, and the packs estimated lost. |
| MP4 / QuickTime (ISO BMFF; H.264, H.265, AAC, PCM, ...) | mp4, mov, m4v, m4a, 3gp, 3g2 | Every sample of every track checked; keyframes intact; playable time ranges; a copy with the decodable samples and new sample tables. Fragmented files: every fragment. See [One file](#one-file-salvage). |
| WAV (RIFF, RF64, BW64), AIFF / AIFF-C | wav, aif, aiff, aifc | Sample frames present, holes as silence (seconds), header sizes fixed in the copy. |
| MPEG transport stream (188, 192 and 204-byte packets) | ts, mts, m2ts, m2t | Packets intact, resyncs, continuity errors per stream, PCR duration and the damaged time ranges; a copy of the intact packets of complete PES packets. |
| AVI (RIFF AVI 1.0; OpenDML read) | avi | Chunks per stream, intact and kept; a copy with a new `idx1` index. |
| Anything else | | "unknown format" and the offset of the first damaged byte. |

How decoding works:

- **JPEG.** The decoder works one minimum coded unit (MCU) at a time. An MCU
  counts only if it decoded without error and none of the bytes holding its
  bits is unrescued. The first MCU that fails stops the run. If the file has
  restart markers (a DRI segment), decoding starts again at the first intact
  restart marker after the hole. The marker's number (0-7) narrows down which
  interval follows it. The interval is then fixed exactly by decoding to the
  end of the scan and counting back. When that is not possible, for example
  when a second hole comes later, the position is estimated from the byte
  offset and the report marks it `estimated`. A damaged APPn or COM segment
  (Exif, thumbnails, comments) is skipped when its length field survived. The
  image data is still decoded. Damaged tables (DQT, DHT) or a damaged frame or
  scan header mean nothing can be decoded.
- **PNG.** A deflate stream cannot be resumed after a hole, so only the rows
  before the first damaged IDAT byte decode. Those rows are exact.
- **MP3 / MPEG-PS.** Frames and packs are found by their sync words and
  headers. After a hole, the reader resynchronises at the next valid header.
  For MP3 that header must be confirmed by the frame that follows it.

Safety limits: files larger than `--max-file-size` (default 512 MiB) are not
read. Images larger than 16384 pixels on a side, or larger than 100 megapixels,
are reported but not decoded. Previews are downscaled while they are decoded,
so their memory use stays bounded. Hostile or corrupt input never makes the
analysis panic or hang. Fuzz tests cover every parser.

## What is written

`DIR` must not exist, or must be empty, unless `--force` is given. `DIR` may not
be the image or the mapfile. Every path component is sanitised (`/`, NUL, `.`
and `..` cannot escape `DIR`), and existing directories that are symlinks are
not followed. Without `--force`, no existing file is replaced.

- `DIR/previews/<disc path>.png`: the decoded image, downscaled to at most
  1024 pixels on the long side (box filter). Rows that did not decode are
  grey (128). For JPEG, a whole MCU row is grey unless every MCU in it
  decoded. Previews are written for JPEG, PNG and GIF files when anything
  decoded.
- `DIR/partial/<disc path>`: the part of the file before the damage, made
  valid where that is cheap. A partial copy is written only for a damaged
  file:
  - **JPEG, single sequential scan.** The bytes up to the end of the last MCU
    row that decoded completely before the damage. The last partly used byte
    has its remaining bits set to 1 (T.81 padding), with a stuffed zero after
    it if that makes it 0xFF. An EOI marker follows, and the frame height in
    the SOF segment is set to the rows kept. Any JPEG reader opens this file
    as a complete, shorter image. Rows that decoded again after a resync
    appear only in the preview.
  - **JPEG, progressive or several scans.** The complete scans before the
    damage and an EOI marker. A progressive reader shows a lower-quality
    image of full size.
  - **PNG.** A new PNG of the rows decoded. It has the same width, bit depth,
    colour type, palette and tRNS, with the height set to the rows decoded.
    The scanlines are recompressed with filter type 0. Other ancillary chunks
    are not copied.
  - **MPEG audio.** The file, including the ID3v2 tag, up to the end of the
    last complete frame before the damage. If the first frame is a
    Xing/Info header, it still gives the original length, so some players
    show the old duration.
  - **MPEG program stream.** The complete packs before the damage and a
    program end code (00 00 01 B9).
  - **Unknown format.** The bytes before the first damaged byte.
  - **GIF.** No partial copy yet. Use the preview.
- `DIR/salvage-report.json`: everything, in the same envelope as the other
  `disc` commands (`tool`, `version`, `command`, `image`, `mapfile`, `offset`,
  `report`). The `report` part holds, for each file: `path`, `size`, `status`,
  `bad_ranges`, and `analysis`. `analysis` gives `format`, `first_damaged_offset`,
  `width`, `height`, `usable` (`unit`, `total`, `before_damage`, `decoded`,
  `lost`, `percent`), `summary`, `partial`, `notes`, and the format `details`,
  such as the JPEG scans and resyncs, PNG CRC mismatches and MP3 stream
  parameters. The report also has the `preview` and `partial` paths, any
  errors, and the PhotoRec outcome.
- `DIR/photorec/`: PhotoRec's output (see below).

`--all` also analyses intact files whose extension is one of the formats
above. They get a preview, which shows that they decode, and no partial copy.

## PhotoRec backend (optional)

[PhotoRec](https://www.cgsecurity.org/wiki/PhotoRec) (CGSecurity, GPL-2.0-or-later)
carves files by their content, without using the file system. drivesalvage
does not include it and does not link to it. If the `photorec` program is on
`PATH` (Debian/Ubuntu package `testdisk`), `disc salvage` runs it once over the
image file:

```
photorec /log /logname DIR/photorec/photorec.log /d DIR/photorec/recup \
         /cmd IMAGE partition_none,options,paranoid,wholespace,search
```

The options mean: no partition table, PhotoRec's own checks of recovered files
(paranoid), the file types PhotoRec enables by default, and the whole image.
Until December 2026 drivesalvage also passed `fileopt,everything,enable`; that
enables types PhotoRec leaves off because they match too easily, and on a wiped
SSD partition one of them carved every 80 KiB of zero-filled space as a file
(12,810 of them) and lost 21 of 24 photos inside them; with the default types
all 24 JPEGs and 8 PNGs came back byte for byte ([HWTEST.md](HWTEST.md)).
PhotoRec only reads the image, and `disc salvage` never passes it a device.
The recovered files end up in `DIR/photorec/recup.1/` (PhotoRec numbers the
directories), with PhotoRec's log and its terminal output
(`photorec.out`) next to them. The report counts the carved files and bytes
for each extension. PhotoRec's own `report.xml` is not counted.

PhotoRec ignores holes. It carves zero-filled holes as if they were data, so
files it recovers from damaged areas can be corrupt. Use them together with the
per-file analysis.

- Default: run PhotoRec if it is installed. If it is not, the report says
  `not_installed`, and that is not an error.
- `--photorec`: PhotoRec is required. The command fails before doing anything
  if PhotoRec is not installed.
- `--no-photorec`: never run it.
- `--photorec-timeout S`: kill PhotoRec after S seconds (default 3600). The
  files carved so far are kept and counted, and the run exits with 1.
- Ctrl-C (or SIGTERM / SIGHUP): the file being analysed finishes, PhotoRec is
  killed, the report is written with `cancelled: true`, and the run exits
  with 1.

## Progress

- `--progress text` (default): lines on stderr, for example
  `salvage: [3/12] /DCIM/IMG_0003.JPG (4.1 MB)`, and a line every 10 s while
  PhotoRec runs.
- `--progress jsonl`: JSON Lines on stdout,
  `{"type":"progress","progress":{"stage":"listed","files":12}}`, `{"stage":"file",
  "index":3,"total":12,"path":...,"bytes":...}` and `{"stage":"photorec",
  "elapsed_s":...}`. These are followed by one final line that holds the whole
  JSON envelope with `"type":"result"`.
- `--progress none`: no progress output.

## Exit codes

- 0: every file was analysed and its outputs written. PhotoRec, if it ran,
  finished.
- 1: refused (output directory not empty, or the image or mapfile given as the
  output), the image could not be read, no file system was found, a file
  could not be read or written, PhotoRec failed or timed out, or the run was
  cancelled. The report is still written whenever the run got that far.
- 2: usage error.

## Examples

```
# Image a scratched photo CD, then see what the damaged pictures still hold.
drivesalvage disc files photos.iso --map photos.map
drivesalvage disc salvage photos.iso --map photos.map -o photos-salvage

# Machine-readable, with live progress for a GUI, without PhotoRec.
drivesalvage disc salvage photos.iso --map photos.map -o out --no-photorec \
    --progress jsonl

# Check every picture on the disc (intact ones too) and require PhotoRec.
drivesalvage disc salvage photos.iso --map photos.map -o out --all --photorec \
    --photorec-timeout 600
```

## Library use

The desktop app (through `appcore::salvage`) calls `drivesalvage::salvage::salvage(&SalvageOptions,
&mut dyn FnMut(Progress), &AtomicBool) -> Result<SalvageReport, String>`. Format
analysis of a single file in memory is
`drivesalvage_salvage::analyze(name, bytes, damaged_ranges, &AnalyzeOptions)`.

## Validation

- Unit tests generate their own inputs: a small baseline JPEG encoder (grey,
  4:2:0, 4:2:2, 4:4:4, optional restart interval), a progressive DC-scan JPEG,
  PNGs with all five filters at every allowed bit depth and colour type, GIFs,
  MPEG audio frames and program-stream packs. Each test damages a known byte
  range and checks the exact row, frame or pack counts, the lost ranges, the
  resync positions, the previews and the partial copies. Fuzz loops feed every
  parser truncated, bit-flipped and random data.
- Oracle checks on images that ImageMagick (libjpeg) encoded, on a real ISO
  built with xorriso (2026-12-22). Results are given as PSNR between our
  decode and ImageMagick's:
  - Undamaged 4:4:4 JPEGs: about 61 dB, largest difference 3. Grey: 66 dB.
    4:2:0 and 4:2:2: 46-48 dB (our chroma upsampling is nearest-neighbour).
  - PNGs (1-bit, palette, RGBA) and GIFs (plain and interlaced): identical.
    16-bit PNG: largest difference 1.
  - Damaged JPEGs: ImageMagick opens every partial copy without warnings. Its
    rows match the reference (64-69 dB, identical for 4:4:4). The rows decoded
    again after a restart-marker resync match the undamaged decode (61.6 dB).
  - ffprobe reads the partial MP3 and MPEG files.
  - PhotoRec 7.2 ran with the command line above and carved the JPEG, PNG,
    GIF, MP3 and MPEG files from the image.

# One file: `salvage`

`drivesalvage salvage` repairs a single damaged or cut-off media file: the
phone, camera or drone video that no player opens because the recording
stopped (dead battery, pulled card) or the copy has holes. It reports what
survives and writes a repaired copy that ordinary players open, then decodes
that copy with FFmpeg (when installed) to check it.

```
drivesalvage salvage <FILE> -o <OUT> [--map MAPFILE] [--reference GOOD]
                   [--no-verify | --verify] [--verify-timeout S]
                   [--max-file-size BYTES] [--force] [--json]
                   [--progress text|jsonl|none]
drivesalvage salvage <FILE> --check [--map MAPFILE] [--reference GOOD] [--json]
```

- `--map MAPFILE`: a GNU ddrescue mapfile of the file itself (positions are
  file offsets). Blocks not marked `+` are holes; their bytes read as zeros.
  Without a mapfile, damage is found from the data (impossible headers,
  zeroed NAL length prefixes, lost sync).
- `--reference GOOD`: a healthy recording from the **same camera and
  settings**. It supplies what a cut-off file lacks: the codec
  configuration (`avcC`/`hvcC`, `esds`), the track layout, sample durations
  and what audio frames look like. For WAV/AIFF it supplies a damaged header.
- The input, the reference and the mapfile are only read. The copy is
  created new; an existing `OUT` is replaced only with `--force`. `--check`
  writes nothing.
- Exit status 0: a copy was written (or the file is intact); 1: nothing
  could be recovered, or `--verify` was given and FFmpeg reported errors.

## MP4 and QuickTime

The box structure is walked with damage awareness: a box header in a hole
or with an impossible size makes the walk search for the next known
top-level box (`moov`, `moof`, `mdat`, `free`, ...; `moof` must start with
`mfhd`). An `mdat` whose size was never written (0 or a placeholder) runs to
the end of the file. Then one of three paths:

1. **Sample map** (the `moov` is intact). The sample tables (`stsz`/`stz2`,
   `stco`/`co64`, `stsc`, `stts`, `ctts`, `stss`) are expanded into one entry
   per sample. A sample is intact when all its bytes are present and rescued,
   and, for H.264 / H.265, when its length-prefixed NAL units exactly fill it
   with valid headers (this finds zeroed areas the mapfile does not mark). A
   video sample is playable from an intact keyframe until the next damaged
   sample; audio and other samples are playable when intact. The report gives
   per track: samples, intact, playable, keyframes intact, duration and the
   playable time ranges.
2. **Fragments** (`moof` + `mdat`, as many cameras record). Every movie
   fragment whose header survived is read (`tfhd`, `tfdt`, `trun`, `trex`
   defaults, default-base-is-moof); its samples are checked as above. The
   copy joins all fragments into one plain (unfragmented) movie. When the
   `moov` at the start is lost, the reference supplies the tracks.
3. **Rebuild from the `mdat`** (the `moov` is missing, cut off or too
   damaged; needs `--reference`). The idea of the "untrunc" tool, written
   anew from the specifications: the `mdat` is walked from the start. Where
   a valid length-prefixed NAL unit that starts an access unit sits, the
   access unit is collected (H.264: AUD/SPS/PPS/SEI or a slice with
   `first_mb_in_slice` 0 starts a new picture; H.265: VPS/SPS/PPS/AUD/prefix
   SEI or `first_slice_segment_in_pic_flag`). Only the NAL unit types the
   reference's pictures contain are accepted, and a second coded slice only
   when the reference has pictures with several slices, so audio bytes that
   happen to look like a NAL unit do not extend a picture. IDR / IRAP
   pictures are keyframes. The bytes between pictures are audio chunks. They are split
   into AAC frames by what the reference's own frames show: the first bytes
   of a raw data block (`id_syn_ele`, `element_instance_tag`), the `ID_END`
   and zero padding that ends one, the frame sizes and, when every reference
   frame passes it, the first element's `ics_info` (reserved bit clear,
   `max_sfb` in range, no prediction data, `ms_mask_present` not 3); a dynamic program
   picks the split whose frame count fits the chunk size or the reference's
   frames per chunk, then the one with sizes nearest the reference's and
   fewest frames starting with a first byte the reference rarely shows. PCM audio is cut at the frame size. A file without video
   (an `.m4a` voice memo) is split frame by frame the same way. After a hole
   the walk resynchronises at the next confirmed picture and the time it hid
   is estimated from the data rate, so later pictures keep about the right
   time.

The copy (`ftyp`, a new `moov`, one `mdat`) keeps the playable samples in
their original order. Gaps keep their time: the sample before a gap lasts
over it, and a gap at the start becomes an empty edit (`elst` with
`media_time` -1), so audio and video stay in sync. Large copies get `co64`
and a 64-bit `mdat` size. The `ftyp` is the file's own, else the
reference's.

What is not done: no video or audio is decoded (only container, NAL and
frame headers are read), so a picture whose bytes are present but corrupt
is kept. For rebuilt H.264 video with B-frames, composition offsets
(`ctts`) come from each picture's `pic_order_cnt_lsb` (slice header, picture
order count type 0, ITU-T H.264 8.2.1.1), and the edit list delays the
video so the first picture shows at the start. H.265 and H.264 with other
picture order count types get no composition offsets; players decode such a
copy, but frame time stamps are in decode order (the report notes this). Tracks other than H.264/H.265
video and AAC/PCM audio (time code, GPS or other metadata tracks) are not
rebuilt from the `mdat`; their bytes count as unclassified. The reference
must match the camera's settings; a note warns when the stream's parameter
sets (SPS/PPS) differ from the reference's.

## WAV and AIFF

Recorders that stop without closing the file leave header sizes of 0, of
`0xFFFFFFFF`, or of the planned length. The copy gets the sizes of the audio
actually present (whole sample frames): the RIFF and `data` sizes (`RF64`
with `ds64` above 4 GiB) or the FORM and `SSND` sizes and the `COMM` frame
count. Holes become silence (0, or 0x80 for 8-bit WAV) and are listed in
seconds. Chunks before the audio (`LIST`, `bext`, ...) are kept when intact.
A damaged header is taken from `--reference`. Compressed WAV formats (ADPCM,
MP3 in WAV) get their sizes fixed, but zeroed holes in them are not silence.

## MPEG transport streams

The packet size (188, 192 with the 4-byte time code of AVCHD/BDAV `.mts`
and `.m2ts`, or 204) comes from sync bytes 0x47 at a constant spacing.
Packets in holes, with a lost sync byte or with the transport error
indicator are dropped; the walk resynchronises at the next position with
three syncs in a row. The PAT and PMT give the streams (H.264, H.265, AAC,
AC-3, LPCM, PGS, ...); continuity counters are checked per stream (the
duplicate-packet rule and discontinuity flag honoured); the PCR gives the
duration and the damaged time ranges. The copy holds the intact packets of
complete PES packets: a PES packet that lost a packet (damage, sync loss,
a continuity error) is left out whole, because its end cannot be trusted
unless it states its length (audio usually does, video usually does not).
After damage, a video stream that marks random access points (the
adaptation field's `random_access_indicator`) is copied again from the
next one, so pictures that refer to lost pictures are left out. Packets
wait in a bounded queue until the next start of their stream decides.

## AVI

The `hdrl` header and every `movi` list (also in OpenDML `RIFF AVIX` parts)
are read; chunks (`##dc`, `##db`, `##wb`, `##tx`) are walked, resynchronising
on the next valid chunk id after damage. Keyframes are found from start
codes (MPEG-4 part 2 VOP type, H.264 IDR, JPEG) when there is no index. The
copy is a plain AVI 1.0 file: header (`avih` frame count updated, OpenDML
super indexes removed), the kept chunks, and a new `idx1`. Video frames lost
or undecodable after damage become empty "drop" frames so the time line
holds. Copies stop at 4 GiB.

## Report and app use

`--json` prints `{tool, version, command: "salvage", report}`. The report
holds the analysis (format, `usable` in video or audio frames, packets or
sample frames, `seconds_before_damage`, `details` with the per-track or
per-stream data above and `recovered`: duration and per track the frames
written and first and last time stamps), the output path and size, and
`verify`: `clean` (with FFprobe's duration), `errors` (the first lines
FFmpeg printed), `timed_out` or `not_run`. `--progress jsonl` prints events
`analysing`, `writing` and `verifying` on standard output.

Library: `drivesalvage::salvage_file::salvage_file(&FileOptions, &mut dyn
FnMut(Progress), &AtomicBool)`; the app layer calls it through
`drivesalvage_appcore::salvage::repair_file`. The format code is
`drivesalvage_salvage::repair(name, &dyn ReadAt, damaged, &RepairOptions)`;
it reads through positioned reads, keeps at most a bounded sample table in
memory (8 million samples) and returns the copy as a plan of new bytes and
input ranges, written in one pass. `disc salvage` uses the same analysis for
media files on discs.

## Media validation

- Unit tests build their own files: MP4s with fake H.264 / H.265 access
  units and AAC frames (valid boxes and NAL / frame headers, random
  payload; `moov` last, faststart, fragmented), PCM WAV and AIFF, transport
  streams with PAT/PMT/PCR, AVIs. They cut, punch holes and zero areas and
  check exact sample counts, playable ranges, keyframe recovery and that the
  copies analyse as intact. Fuzz loops feed truncated, bit-flipped and random
  data to every parser (with and without a reference).
- `scripts/media-oracle.sh` makes clips with FFmpeg (test patterns, libx264
  with and without B-frames, libx265 in MOV, AAC, PCM; plain, faststart and
  fragmented MP4, TS, M2TS, AVI, WAV, AIFF), damages them and checks the
  copies by decoding them with FFmpeg as a black box.

Oracle results (2026-12-23, FFmpeg 8.0.1 on Ubuntu, 320x240 clips of 4 s
references and 8 s recordings): 18 of 18 cases decode without a single
FFmpeg error line.

| Case | Result |
| --- | --- |
| H.264 (no B-frames), H.264 with B-frames, H.265 in MOV, AAC `.m4a`: cut off at 60 %, `moov` rebuilt with a reference | 4.9 s each; every rebuilt video and audio sample has the original's exact size and time stamp (B-frames: 121 of 123 presentation times equal) |
| Same without `--reference` | exit 1, asks for a reference |
| 20 kB hole in the `mdat` (H.264, H.264 B-frames, H.265, faststart), mapfile | 8.0 s, 167-171 of 200 frames (the frames until the next keyframe are left out) |
| Faststart file cut off at 70 % | 5.65 s, 141 frames |
| Fragmented MP4 cut at 80 % plus a hole | 6.6 s, 140 frames |
| Fragmented MP4 with `ftyp`/`moov` zeroed, reference | 7.0 s, 175 frames (the first fragment is lost with the `moov`) |
| WAV (sizes zeroed by a dead recorder) and AIFF cut at 50 % with a hole | 5.0 s each, hole as silence |
| TS and M2TS with a 30 kB hole | 8.0 s, 175 / 176 of 200 frames |
| AVI (MPEG-4 Part 2 + PCM) with a hole / cut at 70 % | 8.0 s, 172 frames / 5.56 s, 139 frames |

Fixes the oracle forced: audio bytes taken for an H.265 NAL unit (now only
the reference's NAL unit types and slice count are accepted), ambiguous AAC
splits (now `ics_info` checks and a cost for rare first bytes), and partial
PES packets in transport streams (now left out whole).

## Provenance

The code was written only from public specifications: ITU-T T.81, JFIF 1.02,
Adobe Technical Note 5116, the W3C PNG specification (2nd edition), GIF89a,
ISO/IEC 11172-3 / 13818-3 (audio frame header), ISO/IEC 11172-1 / 13818-1
(pack header, transport packets and PSI), ISO/IEC 14496-12 (ISO base media
file format), 14496-15 (AVC/HEVC file format), 14496-3 (AAC raw data block
syntax), Apple's QuickTime File Format Specification, ITU-T H.264 / H.265
(NAL unit syntax; for H.264 also the parameter set and slice header fields
up to `pic_order_cnt_lsb`), Microsoft's RIFF, WAVE and AVI references, OpenDML
1.02, EBU Tech 3306 (RF64), Apple AIFF 1.3 / AIFF-C, and PhotoRec's public
documentation for its command line. The moov rebuild follows the idea that
the untrunc tool's README describes; its source was not read. No source
code of any decoder, demuxer, repair tool or carver (FFmpeg/libav, GPAC,
Bento4, mp4v2, VLC, untrunc, ...) was read; FFmpeg and FFprobe were run only
as black-box oracles on our outputs. One question was settled by
observation instead: when GIF's LZW code width grows. Code widths were
compared against GIFs that ImageMagick wrote.
