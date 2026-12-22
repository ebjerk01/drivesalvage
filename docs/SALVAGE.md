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
         /cmd IMAGE partition_none,options,paranoid,fileopt,everything,enable,wholespace,search
```

The options mean: no partition table, PhotoRec's own checks of recovered files
(paranoid), every file type PhotoRec enables by default, and the whole image.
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

The GTK app calls `drivesalvage::salvage::salvage(&SalvageOptions,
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

## Provenance

The code was written only from public specifications: ITU-T T.81, JFIF 1.02,
Adobe Technical Note 5116, the W3C PNG specification (2nd edition), GIF89a,
ISO/IEC 11172-3 / 13818-3 (audio frame header), ISO/IEC 11172-1 / 13818-1
(pack header), and PhotoRec's public documentation for its command line. No
source code of any decoder or carver was read. One question was settled by
observation instead: when GIF's LZW code width grows. Code widths were
compared against GIFs that ImageMagick wrote.
