// SPDX-License-Identifier: GPL-3.0-or-later
//! Command-line parsing. Hand-written: clap's current releases need a newer Rust
//! than the workspace MSRV (1.82), and the grammar is small.
//!
//! Provenance: original code; the command grammar and help text are our own.

use std::path::PathBuf;

pub const HELP: &str = "\
drivesalvage - open-source disc and drive recovery toolkit

USAGE:
    drivesalvage identify <DEVICE> [--json] [--type ata|nvme|scsi]
    drivesalvage logs <DEVICE> [--json] [--type ata|nvme|scsi]
    drivesalvage map stats <MAPFILE> [--json] [--buckets N] [--gap BYTES]
    drivesalvage map check <MAPFILE>
    drivesalvage image <SOURCE> <DEST> (<MAPFILE> | --map MAPFILE) [--dry-run]
                       [--engine native|ddrescue] [--case-log PATH]
                       [--allow-device-source] [--allow-zfs-member]
                       [--allow-unverified-placement] [--progress text|jsonl|none]
                       [--json] [RESCUE OPTIONS]
    drivesalvage nand reconstruct <DUMP> <METADATA> -o <OUT> [--descramble MODE]
                       [--mapping ftl|static] [--interleave chip-first|plane-first]
                       [--json]
    drivesalvage nand synth --seed N -o <DIR>
    drivesalvage cd check <IMAGE> [--json]
    drivesalvage disc files <IMAGE> [--map MAPFILE] [--offset BYTES]
                       [--session N | --session-start LBA] [--layout PATH]
                       [--raw [--first-lba N]] [--view auto|udf|iso|hfs]
                       [--scan auto|always|never] [--json]
    drivesalvage disc extract <IMAGE> -o <DIR> [--map MAPFILE] [--offset BYTES]
                       [--session N | --session-start LBA] [--layout PATH]
                       [--raw [--first-lba N]] [--view auto|udf|iso|hfs]
                       [--scan auto|always|never] [--include-damaged] [--force]
                       [--json]
    drivesalvage disc sessions <IMAGE> [--map MAPFILE] [--offset BYTES]
                       [--layout PATH] [--raw [--first-lba N]]
                       [-o <DIR> [--include-damaged] [--force]] [--json]
    drivesalvage disc salvage <IMAGE> --map MAPFILE -o <DIR> [--offset BYTES]
                       [--session-start LBA] [--view auto|udf|iso|hfs] [--all]
                       [--photorec | --no-photorec] [--photorec-timeout S]
                       [--max-file-size BYTES] [--force] [--json]
                       [--progress text|jsonl|none]
    drivesalvage salvage <FILE> (-o <OUT> | --check) [--map MAPFILE]
                       [--reference GOOD] [--no-verify] [--force] [--json]
                       (repair one MP4/MOV, WAV, AIFF, TS, AVI or photo file;
                       see drivesalvage salvage --help)
    drivesalvage disk parts <IMAGE> [--map MAPFILE] [--search] [--json]
    drivesalvage disk files <IMAGE> [--map MAPFILE] [--partition N | --offset BYTES]
                       [--search] [--deleted] [--json]
    drivesalvage disk extract <IMAGE> -o <DIR> [--map MAPFILE]
                       [--partition N | --offset BYTES] [--search] [--deleted]
                       [--include-damaged] [--path PREFIX] [--force] [--json]
                       [--progress text|jsonl|none]
    drivesalvage disk info <IMAGE> [--map MAPFILE] [--search] [--json]
    drivesalvage android info|files|extract|unsparse|dump|boot|vbmeta|backup ...
                       (see drivesalvage android --help)
    drivesalvage zfs info|labels|uberblocks|datasets|ls|extract|scan <MEMBER>...
                       [--txg N] [--dataset D] [--snapshot S] [-o DIR] [--json]
    drivesalvage unpack info|list|extract <IMAGE> [--map MAPFILE] [-o DIR]
                       [--include-damaged] [--force] [--json]
                       [--progress text|jsonl|none]
    drivesalvage acronis info|verify|export <BACKUP> [-o OUT.img] [--backup-version N]
                       [--backup-part N] [--key-file F | --password-stdin] [--json]
    drivesalvage raid examine|lvm|guess MEMBER... [--json]
    drivesalvage floppy info|decode|map <INPUT> [-o OUT.img] [--map OUT.map]
                       [--format NAME] [--json] (flux .scp/.hfe/KryoFlux,
                       .g64, sector .imd/.td0; writes raw, .d64, .dc42;
                       see drivesalvage floppy --help)
    drivesalvage raid assemble MEMBER... (-o OUT.img | --volume OUT.dsvol) [--layout SPEC] [--lv VG/LV]
    drivesalvage unlock info|test|export <IMAGE> [--partition N] [--key-file F | --password-stdin]
    drivesalvage inspect <IMAGE> [--verify] [--json]
    drivesalvage hash <IMAGE> [--name NAME] [--dat-out FILE.dat] [--force]
                       [--json] [--progress text|jsonl|none]
    drivesalvage verify <IMAGE> --dat FILE.dat [--name NAME] [--json]
                       [--progress text|jsonl|none]
    drivesalvage redumper import <DUMP[.scram]> -o <OUT.cue>
                       [--write-offset SAMPLES] [--force] [--json]
                       [--progress text|jsonl|none]
    drivesalvage convert <IN> <OUT>
                       [--to cue|iso|ccd|raw|chd|chd-cd|chd-dvd|mds|nrg]
                       [--repair] [--multi-bin] [--keep-protection-data]
                       [--force] [--json]
    drivesalvage master <DIR> (-o <IMAGE.iso|IMAGE.cue> | --dry-run)
                       [--iso-level 1|2|3] [--joliet] [--rock-ridge]
                       [--udf 1.02|2.01|2.50|2.60] [--bridge] [--volid ID]
                       [--date RFC3339 | --source-date-epoch] [--boot-bios IMG]
                       [--boot-efi IMG] [--hybrid mbr|gpt] [--cue] [--force]
                       [--json] [MASTER OPTIONS]
    drivesalvage optical identify <DEVICE> [--json] [--timeout S]
    drivesalvage optical read <DEVICE> (--store <FILE> | --project <DIR.dsr>)
                       [--mode raw|cooked|auto]
                       [--range FIRST..END|FIRST..=LAST] [--passes N]
                       [--reverse-retries] [--chunk N] [--no-c2 | --c2-block]
                       [--c2-order msb|lsb] [--c2-shift N] [--read12]
                       [--max-samples N] [--timeout S] [--json]
                       [--allow-drive-state [--read-speed SPEED]
                        [--retry-speed SPEED] [--drive-retries N]
                        [--sweep-drive-retries N]]
                       [--no-raw-fallback] [--fua-retries] [--vary-retries]
                       [--retry-budget N] [--omnidrive] [--agree N]
                       [--no-skip | --skip-max N] [--gap-time S]
                       [--stall-grace S] [--progress text|jsonl|none]
    drivesalvage optical recover --project <DIR.dsr> --drive <DEVICE>
                       [--drive <DEVICE> ...] [--passes N] [READ OPTIONS]
                       [--progress text|jsonl|none] [--json]
    drivesalvage optical merge --store <FILE> -o <IMAGE> --map <MAPFILE>
                       [--report R.jsonl] [--user-data] [--range ...]
                       [--no-address-check] [--agree N] [--json]
    drivesalvage quality <DEVICE> [--json] [--graph OUT.svg] [--zones N]
                       [--range ...] [--method auto|c2|speed] [--retries N]
                       (disc quality scan: C2 errors on CDs, read speed and
                       retries on DVD/BD; see drivesalvage quality --help)
    drivesalvage audio compare <SOURCE> <RIP> [--json]   (is a rip sample-exact
                       with its source? finds the shift; WAV, FLAC, raw,
                       a folder of tracks or a disc image)
    drivesalvage audio info|rip|verify ...   (secure audio CD ripping;
                       see drivesalvage audio --help)
    drivesalvage dv list|status|control|capture|recover|convert|info|avi ...
                       (DV/HDV camcorder capture over FireWire;
                       see drivesalvage dv --help)
    drivesalvage archive run|retry|list|show|search|duplicates|rebuild|export|note ...
                       (archive a box of discs into a searchable library;
                       see drivesalvage archive --help)
    drivesalvage archive check <LIB> [--older-than DAYS] [--sample N] [--repair]
                       [--create-ecc] [--alert] [--json]   (bit-rot check;
                       see drivesalvage archive check --help)
    drivesalvage backup init|run|list|info|ls|cat|restore|diff|verify|prune|job|schedule ...
                       (versioned, deduplicating file backups with parity and
                       schedules; see drivesalvage backup --help)
    drivesalvage alert test|send|storage|events|config ...
                       (desktop, ntfy, webhook and e-mail alerts;
                       see drivesalvage alert --help)
    drivesalvage loader list|status|load|unload|test ...
                       (robot disc loaders; see drivesalvage loader --help)
    drivesalvage service enable|disable|status|config|call|watch|run ...
                       (opt-in background archiving and its control API;
                       see drivesalvage service --help)
    drivesalvage dsr init <DIR.dsr> --sector-size N [--medium cd|dvd|bd|unknown]
                       [--lba-range FIRST..END] [--preserve-subchannel]
                       [--preserve-timing] [--json]
    drivesalvage dsr info <DIR.dsr> [--json]
    drivesalvage dsr import <DIR.dsr> (--store <FILE.dsm> | --image <IMAGE>
                       --map <MAPFILE> [--first-lba N] [--drive NAME]) [--json]
    drivesalvage dsr merge <DIR.dsr> [--range ...] [--no-address-check] [--agree N]
                       [--json]
    drivesalvage dsr export <DIR.dsr> -o <OUT>
                       [--format image|user-data|cue|ccd]
                       [--map MAPFILE] [--json]
    drivesalvage dsr verify <DIR.dsr> [--json]
    drivesalvage dsr repair <DIR.dsr> [--ecc FILE] [--track N] [--scan] [--json]
    drivesalvage ecc create <IMAGE> [-o FILE.ecc] [--redundancy low|normal|high|N%|N]
                       [--block-size N] [--method rs02] [ECC OPTIONS]
    drivesalvage ecc augment <IMAGE> -o <OUT> (--medium NAME | --capacity SECTORS)
                       [--roots N] [--method rs02] [ECC OPTIONS]
    drivesalvage ecc verify <IMAGE> [--ecc FILE] [--map MAPFILE] [--scan]
                       [ECC OPTIONS]
    drivesalvage ecc repair <IMAGE> [--ecc FILE] [--map MAPFILE]
                       (-o <OUT> | --in-place) [--map-out MAPFILE] [--scan]
                       [ECC OPTIONS]
    drivesalvage ecc repair --project <DIR.dsr> [--ecc FILE] [--track N] [--scan]
                       [ECC OPTIONS]
    drivesalvage ecc info <FILE> [--scan] [--json]
    drivesalvage vdrive probe <IMAGE> [--replay <STORE|MAPFILE>]
                       [--sample rotate|N|seed:S] [--media cd|cdr|dvd|bd] [--json]
    drivesalvage vdrive mount <IMAGE|DIR.dsr> [--replay <STORE|MAPFILE>]
                       [--sample S] [--media M] [--no-replay] [--drive N]
                       [--vendor V] [--serial S] [--dvd-copyright css|cprm|none]
                       [--foreground] [--json]
    drivesalvage vdrive mount --recorder MEDIA [--save BASE [--force]] [--drive N]
                       [--serial S] [--foreground] [--json]
    drivesalvage vdrive unmount (<N> | --all) [--force] [--json]
    drivesalvage vdrive list [--json]
    drivesalvage vdrive eject <N> [--force] | load <N> [<IMAGE> ...] [--json]
    drivesalvage vdrive daemon [--stop]
    drivesalvage vdrive data-mount <IMAGE|DIR.dsr> [--track N] [--replay ...]
                       [--no-attach] [--allow-root] [--foreground] [--json]
    drivesalvage vdrive data-unmount (<N> | --all) [--force] [--json]
    drivesalvage diagnose (<DEVICE> [--type ata|nvme|optical] [--timeout S]
                       | --from-json FILE...) [--json]
    drivesalvage firmware identify (<DEVICE> | --from-json FILE...) [--json]
    drivesalvage firmware hash-package <FILE> [--extract DIR [--force]]
                       [--all] [--db-entry] [--min-size N] [--max-depth N]
                       [--progress text|jsonl|none] [--json]
    drivesalvage firmware match (<DEVICE> | --from-json FILE...)
                       [--package FILE]... [--sha256 HEX]... [--json]
    drivesalvage db list [--kind KIND] [--json]
    drivesalvage db show <ID> [--json]
    drivesalvage db validate [DIR] [--json]
    drivesalvage burn <DEVICE> <IMAGE|DIR> --write [--erase] [--simulate]
                       [--mode auto|tao|sao] [--multisession] [--no-close]
                       [--speed SPEED] [--no-verify] [--confirm IDENTITY]
                       [--yes] [--progress text|jsonl|none] [--json]
                       [--write-offset N|auto] [--read-offset N|auto]
                       [--simulate --reload] [MASTER OPTIONS for a DIR]
    drivesalvage burn <DEVICE> --info | --blank quick|full | --format
                       [--write --erase --confirm IDENTITY] [--json]
    drivesalvage write-image <IMAGE> --to <DEVICE> --write
                       [--confirm IDENTITY] [--yes] [--allow-fixed-disk]
                       [--unmount] [--no-verify] [--progress text|jsonl|none]
                       [--json]
    drivesalvage --help | --version

COMMANDS:
    identify   Read the drive's identity (ATA IDENTIFY DEVICE, NVMe Identify
               Controller and Namespace, or SCSI INQUIRY, VPD pages and READ
               CAPACITY with the transport path) and guess the controller
               family. Without --type, a SCSI disk is told from an ATA one
               behind a SAT bridge by probing ATA IDENTIFY.
    logs       Read SMART data and standard logs (ATA: SMART data, SMART
               self-test log, log directory, device statistics; NVMe: SMART /
               health, error information, firmware slots; SCSI: LOG SENSE
               error counters, temperature, start-stop, self-tests, SSD
               endurance, background scan, informational exceptions and the
               grown defect count, with a good/watch/failing summary).
    map stats  Summarise a GNU ddrescue mapfile: bytes per status, bad areas,
               the largest error clusters and a text heat map.
    map check  Validate a mapfile. Errors name the line; exits 1 if invalid.
    image      Copy SOURCE (an image file, or a block device with
               --allow-device-source) into DEST, reading every sector it can,
               driven by a GNU ddrescue mapfile that is saved atomically as it
               goes and can be resumed by drivesalvage or GNU ddrescue. Phases:
               copying (with skipping), trimming, sweeping, scraping, retrying.
               The safety pre-checks run first; a refusal stops the run. With
               --dry-run, only prints the ddrescue passes and the pre-check
               report. Ctrl-C saves the mapfile; run the same command again to
               resume. Exits 0 when finished, 1 on refusal or error, 128+N when
               stopped by signal N.
    nand reconstruct
               Rebuild a linear image from a raw NAND dump and its metadata
               file (BCH ECC, descrambling, spare-area FTL), write it to OUT and
               print a summary. OUT must not exist yet.
    nand synth Write a small synthetic dump (dump.raw), its metadata
               (dump.meta) and the logical image it holds (expected.img) into
               the new directory DIR, to try out nand reconstruct.
    cd check   Classify every 2352-byte sector of a raw CD image (BIN): mode,
               EDC/ECC good, repairable, unrepairable. Read-only.
    disc files List the files of an optical disc image (ISO 9660 with Joliet /
               Rock Ridge, UDF 1.02-2.60, bridge discs, HFS / HFS+ including
               Apple partition maps and hybrid ISO/HFS discs) and, with the
               image's ddrescue mapfile, which files are intact, damaged
               (exact byte ranges) or unknown (metadata lost). IMAGE is a
               2048-byte-sector image (also inside DMG/VHD/VHDX/ISZ), a raw CD
               image (.cue, .ccd/.img, or .bin/.img of 2352-byte sectors), or
               a .chd/.mds/.nrg/.cdi image (data tracks; unreadable sectors
               come from the image itself). For raw images, files in CD-ROM
               XA Mode 2 Form 2 sectors (Video CD, Picture CD) are read from
               the raw sectors (2324 bytes each). A multi-session disc is
               listed from its last session. When directories or descriptors
               are unreadable, the image is scanned for directories and UDF
               file entries; what is found is marked RECON, unattached
               directories go to /lost+found. HFS resource forks appear as
               AppleDouble ._name files. See docs/DISCFS.md.
    disc extract
               Copy the intact files into DIR, keeping the tree. With
               --include-damaged, damaged files too, holes zero-filled, each
               with a <name>.damage.json sidecar. Never overwrites without
               --force; never writes to the image or the mapfile.
    disc sessions
               List every session of a multi-session disc: its volume
               descriptors and file tree, and the files only older sessions
               hold (deleted or replaced later). With -o DIR, copy those files
               into DIR/session-N/.
    disc salvage
               For each damaged file: how much is usable (JPEG MCU rows, with
               resync at restart markers; PNG / GIF rows; MP3 frames; MPEG-PS
               packs), a preview DIR/previews/<path>.png (lost rows grey), a
               partial copy DIR/partial/<path> cut before the damage and made
               valid, and DIR/salvage-report.json; runs PhotoRec over the image
               into DIR/photorec/ when installed. See docs/SALVAGE.md.
    android    Android flash dumps and images: GPT partitions with their
               Android role and A/B slots, sparse images, dynamic partitions
               (super), boot / vendor_boot images, AVB vbmeta, ext4 / F2FS /
               EROFS files (listing and extraction), userdata encryption
               (detected, never decrypted) and adb backups. See
               drivesalvage android --help and docs/ANDROID.md.
    disk parts / files / extract / info
               The partitions (MBR, GPT, none; --search finds lost ones) and
               files (FAT12/16/32, exFAT, NTFS, ext2/3/4, btrfs, XFS, HFS,
               HFS+, APFS) of a rescued disk image, raw .img, a VHD/VHDX/DMG
               container or a qcow2, VMDK, VDI or E01 image, with the mapfile
               (--map, or IMAGE.map next to it): which files are intact or
               damaged, deleted files (--deleted) rated good / partial / poor,
               and copying them out (deleted ones to DIR/_deleted/). See
               drivesalvage disk --help and docs/DISKFS.md. A volume file
               from `raid assemble --volume` opens like an image.
    zfs info / labels / uberblocks / datasets / ls / extract / scan
               Read-only ZFS pool recovery from member images or devices
               (any subset): labels, every uberblock, datasets and
               snapshots, files with per-file damage (every block's
               checksum verified), mirror and RAID-Z rebuild of missing
               members, older txgs (--txg) and destroyed datasets
               (datasets --history, scan). See drivesalvage zfs --help and
               docs/ZFS.md.
    unpack info / list / extract
               Files out of damaged tar, cpio and zip archives, also inside
               gzip, bzip2, xz or zstd, and LTFS tapes, from an image with
               holes (mapfile), a `tape read` file or folder: per-file
               damage, resync after damage, bomb limits, safe extraction.
               See drivesalvage unpack --help and docs/UNPACK.md.
    floppy info / decode / map
               Floppy disks from flux captures (SuperCard Pro .scp,
               KryoFlux stream folders, HxC .hfe, G64) and sector images
               (ImageDisk .imd, Teledisk .td0): PLL clock recovery, IBM
               MFM/FM, Amiga MFM, Apple II, Macintosh and Commodore GCR,
               multi-revolution voting with weak sector report, a sector
               image (raw, D64, DiskCopy 4.2) plus mapfile for disk files.
               See drivesalvage floppy --help and docs/FLOPPY.md.
    acronis info / verify / export
               Acronis True Image backups, read-only: .tibx disk and
               partition images (every version, incremental and
               differential, split files, AES with your password) open in
               disk parts/files/extract or export as an image plus mapfile;
               .tib file backups list and extract with unpack. Damaged or
               missing chunks stay unreadable. See drivesalvage acronis
               --help and docs/ACRONIS.md.
    unlock info / test / export
               Encrypted volumes opened with your own password, key file or
               recovery key: LUKS1, LUKS2, VeraCrypt, TrueCrypt, BitLocker.
               Header copies and key slots (info, no key needed), testing a
               key, writing the decrypted volume plus mapfile (export); `disk
               files/extract --unlock` read the files in place. Unrescued
               sectors stay unreadable. No guessing, no brute force. See
               drivesalvage unlock --help and docs/ENCRYPTED.md.
    raid examine / assemble / lvm / guess
               Multi-disk volumes, read-only: Linux md RAID (superblocks 0.90
               and 1.x; linear, RAID 0/1/4/5/6/10) assembled from member images
               or devices with missing members rebuilt from parity, LVM2 volume
               groups and LVs (older metadata copies too), and hardware RAID
               without metadata (raid guess ranks level, rotation, chunk, order
               and offset). Writes an image plus mapfile, or a volume file
               that disk parts/files/extract read in place. See drivesalvage
               raid --help and docs/RAID.md.
    inspect    Show the layout of a disc image (.cue, .ccd/.img, .iso, bare
               .bin, .chd, .mds/.mdf, .nrg, .cdi): sessions, tracks, indexes,
               gaps, flags, files. With --verify, check every sector (EDC/ECC,
               header address, Q subchannel CRC; for CHD also every hunk and
               the recorded SHA-1s); exits 1 if damaged or missing sectors
               exist. MDX and BlindWrite B5T/B6T are refused (no public
               format documentation).
    hash       Redump-style CRC32/MD5/SHA-1 of each track (from its index 00,
               in the stored form: 2352-byte raw or 2048-byte sectors) and of
               the cue sheet; --dat-out writes a clrmamepro/redump DAT (XML).
               Images include DMG, VHD, VHDX and ISZ containers. See
               docs/VERIFY.md.
    verify     Hash the tracks and match them against a DAT file (Logiqx XML
               or clrmamepro text) by size and hashes; reports each track.
               Exits 0 only when one game's files match every track.
    redumper import
               Turn a redumper dump (.scram, plus .subcode or a raw .toc)
               into redump-style BIN/CUE: layout from subchannel Q, write
               offset measured at data sectors, data sectors descrambled.
    convert    Convert between CUE/BIN, ISO, CloneCD CCD/IMG/SUB, MAME CHD
               (CD or DVD), Alcohol MDS/MDF and Nero NRG; NRG, CDI and CHD
               are also read (target from OUT's extension or --to). Recorded
               MDS protection data (DPM) is copied to MDS output only with
               --keep-protection-data, never generated. Every lossy step is listed
               (subchannel dropped or generated, raw fields generated, tracks
               dropped, ...). ISO output verifies each raw sector and lists
               the damaged ones; --repair fixes what the ECC can (reported).
               --multi-bin writes one BIN per track. Writes to temporary
               files and renames at the end; never replaces an input, and an
               existing output only with --force. Exits 1 if the output holds
               damaged or missing sectors. Inputs may also be DMG (UDIF), VHD,
               VHDX, ISZ, AaruFormat, qcow2, VMDK, VDI or E01 images (read by
               signature); --to raw
               (or an OUT named .raw) writes the plain image a container
               holds.
    master     Build an image file of 2048-byte sectors from DIR: ISO 9660
               (levels 1-3; files of 4 GiB and more at level 3) with Joliet
               and Rock Ridge, UDF 1.02-2.60 alone or with ISO 9660
               (--bridge), El Torito entries for BIOS / UEFI boot images you
               supply, and hybrid MBR / GPT tables. -o NAME.cue (or --cue)
               writes BIN/CUE (Mode 1). File data is streamed from DIR; the
               same files with --date (or SOURCE_DATE_EPOCH) give the same
               bytes. --dry-run prints the layout and size only. Never
               writes a medium, an output inside DIR, or over an existing
               file without --force.
    optical identify
               Identify a CD/DVD/BD drive (/dev/srN or /dev/sgN) and its disc:
               INQUIRY, GET CONFIGURATION, mode pages 2Ah/01h, capacity, disc
               and track information, TOC. Reads no sector.
    optical read
               Read the disc into a sample store in several passes: raw
               2352-byte READ CD with C2 pointers (CD only) or cooked 2048-byte
               READ (10). Pass 1 reads forward in chunks; later passes re-read
               only sectors not yet recovered, one at a time. Re-running
               resumes; Ctrl-C stops cleanly. No decryption of any kind.
               By default the drive's settings are left alone; with
               --allow-drive-state the read speed and the drive's own read
               retry count can be set for the run and are restored at its end
               (not yet tried on a real drive).
    audio      Secure audio CD ripping: read offset correction, burst,
               test & copy or paranoid (C2 re-reads and voting) modes,
               AccurateRip v1/v2 (lookup opt-in), CD-TEXT, MCN, ISRC,
               pregaps, HTOA, WAV/FLAC per track or image + cue, rip log.
    salvage    Repair one damaged or cut-off media file: MP4/MOV sample maps
               and rebuilt sample tables, a lost moov rebuilt from the media
               data with a reference recording, fragmented MP4, WAV/AIFF
               header sizes, MPEG-TS packet resync, AVI index rebuild; the
               copy is decoded with FFmpeg when installed. See docs/SALVAGE.md.
    dv         Capture DV/Digital8/HDV tapes from a camcorder over FireWire:
               camera control (never RECORD), scene split by recording date,
               multi-pass dropout recovery, DV-AVI, MP4 via ffmpeg.
    tape       SCSI tape drives (LTO, DDS, DLT): identify the drive and
               cartridge (densities, cartridge memory, TapeAlert), and read a
               tape file by file into images with a map; bad blocks are
               retried, spaced over and recorded. Never writes; rewind and
               load/unload need --allow-tape-motion. See docs/SCSI.md.
    archive    Batch disc archiving: insert disc after disc; each is
               identified, checked for duplicates, backed up (damaged ones go
               on a retry list), its files extracted and catalogued, and
               ejected. Search the catalogue, find duplicate files, export a
               browsable offline HTML index. See docs/ARCHIVE.md.
               `archive check` re-hashes the library against the catalogue
               (bit rot) and repairs images from their ECC data.
    alert      Alerts when a disc or a batch needs you: desktop
               notifications, and opt-in ntfy, webhook and e-mail. See
               docs/ALERTS.md.
    loader     Robot disc loaders through a documented driver program
               contract, and a simulated loader. See docs/LOADER.md.
    service    Opt-in background archiving (off by default): discs inserted
               into its drives are archived into its library; a local
               control API for the app and scripts. See docs/SERVICE.md.
    optical merge
               Merge every read of each sector (EDC/ECC for raw CD sectors)
               into a new image and ddrescue mapfile; --user-data writes the
               2048-byte user data instead, for disc files / disc extract.
    dsr        The native recovery project (a DIR.dsr directory; format in
               crates/dsr/DSR-FORMAT.md): every read of every drive with C2,
               sense and timestamps, drives and per-pass read settings, the
               TOC, the resolved image with a ddrescue mapfile and a per-sector
               confidence/provenance report, chunk checksums and a case log.
               init creates one; optical read --project reads into it; import
               adds a bare sample store or an image with its mapfile; merge
               resolves all reads; export writes the image + mapfile, a
               user-data image or BIN/CUE (never overwriting); verify checks
               every checksum and exits 1 on damage. Subchannel and timing data
               are kept only with --preserve-subchannel / --preserve-timing.
    dsr repair Rebuild the project's unrecovered sectors from ECC data (a
               drivesalvage ECC file, or the ECC area of an augmented disc):
               same as ecc repair --project.
    ecc        Reed-Solomon error-correction data, so a future scratch loses
               nothing (format: docs/ECC-FORMAT.md, guide: docs/ECC.md).
               create writes a sidecar ECC file for any image or file;
               augment writes the image followed by its ECC area, as much as
               fits on the medium (--medium cd74, cd, dvd, dvd-dl, bd, bd-dl,
               or --capacity in 2048-byte sectors), for burning; verify
               locates damaged blocks (checksums, a short image, --map) and
               says what can be repaired; repair rebuilds them into -o OUT
               (or --in-place) and reports what could not be, never writing a
               block it cannot confirm; --map-out writes the mapfile with the
               repaired blocks marked finished; repair --project adds the
               rebuilt sectors to a .dsr project as an ecc-repair pass and
               marks them ecc_recovered in its report (a raw CD project is
               searched track by track: the 2048-byte user data of each Mode 1
               or Mode 2 Form 1 data track; --track N names the track; rebuilt
               blocks become full raw sectors again); info shows the
               parameters. Without --ecc, the ECC area inside the image (an
               augmented disc) is used; --scan searches every sector for it.
               dvdisaster RS01/RS03 ecc files and RS02/RS03 augmented images
               are verified and repaired too; --method rs02 makes create
               (-o required) and augment write a dvdisaster RS02 augmented
               image instead. Exit 1 when damage remains.
    vdrive probe
               Load an image (ISO, CUE/BIN, CCD) into the virtual optical drive
               and run the optical identify queries against it, in process
               (nothing is attached to the system). --replay serves captured
               evidence instead of clean sectors (off by default): a sample
               store (failed reads, raw sectors with C2; --sample picks among
               several) or a ddrescue mapfile (unfinished blocks fail).
    vdrive mount
               Make an image (any supported format, or a .dsr project) a real
               optical drive, /dev/srN and /dev/sgN, through the vhba kernel
               module; every program sees a disc. --replay serves captured
               damage (failed reads with their sense) through the kernel; a
               .dsr project replays its unrecovered sectors unless
               --no-replay. Held by your vdrive daemon (started on demand,
               state kept in $XDG_STATE_HOME so drives come back at login);
               --foreground serves from this process until Ctrl-C. Vendor
               DRVSALV unless --vendor. unmount/list/eject/load manage them.
               --recorder MEDIA (cd-r, cd-rw, dvd-r, dvd-rw, dvd+r, dvd+r-dl,
               dvd+rw, dvd-ram, bd-r, bd-re) makes a writable recorder
               (DSTEST VIRTUAL RECORDER) with a blank disc instead, to burn
               through the kernel; --save BASE keeps the burned disc as
               BASE.json/.iso (and .cue/.bin for a CD) when the tray opens or
               the drive stops. load <N> --recorder MEDIA puts in a new blank.
               --dvd-copyright makes a DVD report a copy-protection system in
               its copyright information, to test detection (nothing is
               scrambled, there are no keys).
    vdrive data-mount
               Without vhba: a data track's 2048-byte user data as a file
               (FUSE), attached read-only as a loop device with udisks2 and
               mounted. Unreadable sectors fail with EIO, never zeros.
    diagnose   Match a drive against the community database and the standard
               health data, and explain in plain language what is likely
               wrong, what can be recovered and the next safe step (with the
               exact commands). Sends only what identify + logs (or optical
               identify) send, IDENTIFY once. --from-json reads saved --json
               outputs of identify, logs, optical identify or diagnose, or
               smartctl --json, instead of a device. Exits 1 when the drive is
               degraded, failing or in a firmware-failure state.
    firmware identify
               The firmware revision and what the drive reports about its
               firmware (NVMe firmware slots, ATA DOWNLOAD MICROCODE fields,
               the optical firmware date), and the known images in the
               database. Standard commands only.
    firmware hash-package
               Carve candidate firmware images out of an update package you
               supply (ZIP, CAB, 7z, gzip, PE overlays, archives embedded in
               blobs), offline, and hash them (SHA-256). --extract writes the
               candidates into the new directory DIR; --db-entry prints
               database entries to fill in. The project stores hashes only.
    firmware match
               Compare a drive's revision, and the candidates of --package
               files or --sha256 hashes, with the database's firmware hashes.
    db         The community database compiled into this build (db/ in the
               source tree): list its entries, show one, or validate the
               compiled-in files or a directory of YAML files (exits 1 on any
               problem). Format and contribution guide: docs/DB.md.
    burn       Write an image (ISO, CUE/BIN with data, audio or mixed mode
               tracks and CD-Text, CloneCD) or a folder (mastered on the fly)
               to a blank or appendable CD-R/RW, DVD±R (DL), DVD±RW,
               DVD-RAM or BD-R/RE, then read it back and compare. Needs
               --write and a confirmation naming the drive and the medium;
               RW media are blanked or formatted only with --erase. The
               source is never the target. See docs/BURN.md.
    backup     Versioned, deduplicating backups of folders (rescued files, a
               photo library) into a repository folder on another disk:
               content-defined chunks stored once, every object checked by
               its SHA-256, optional Reed-Solomon parity that repairs bit
               rot, retention (prune), saved jobs and systemd user timers
               (off until enabled). Restores go into a new folder. Never
               touches devices; see docs/FBACKUP.md.
    write-image
               Write a hybrid ISO or raw image to a USB stick or other
               removable disk (bootable USB), verify it by reading back.
               Needs --write and a confirmation naming the disk's model,
               serial and size; refuses mounted, ZFS/LVM/MD/swap and system
               disks, and fixed disks unless --allow-fixed-disk.

OPTIONS:
    --json         Machine-readable output.
    --type KIND    ata (SATA/SAT, e.g. /dev/sda or /dev/sg2) or nvme
                   (/dev/nvme0 or /dev/nvme0n1). Inferred from the device name
                   when omitted.
    --buckets N    Heat map cells (default 128).
    --gap BYTES    Merge error areas at most this far apart into one cluster
                   (default 1048576). Decimal, or hex with 0x.
    --dry-run      image: plan and check only; nothing is read or written.
                   master: print the layout and size; nothing is written.
    --engine E     image: native (default, built in) or ddrescue (runs the
                   planned GNU ddrescue passes; must be installed).
    --allow-device-source
                   image: confirm that a block-device source may be read. Off
                   by default: reading a real drive needs the owner's approval.
    --allow-zfs-member
                   image: warn instead of refusing when the source belongs to
                   an imported ZFS pool or carries a ZFS label.
    --progress P   image, disc salvage: text status lines on stderr (default), jsonl (JSON
                   Lines on stdout: progress, events and a final result) or
                   none.
    --case-log PATH
                   Append the pre-check report (and the plan, the run's start,
                   passes, SMART snapshots and end) to this JSON Lines case log
                   (only where the pre-checks place it safely).

ECC OPTIONS:
    --threads N    Worker threads (default: one per CPU).
    --progress P   text (stderr, default), jsonl (stdout) or none.
    --force        Replace an existing output.
    --json         Machine-readable output.

MASTER OPTIONS:
    --publisher S, --preparer S, --application S
                   Volume identifiers (ISO 9660, Joliet, UDF).
    --normalize-ownership
                   Owner and group 0, plain permissions: the image does not
                   depend on who built it.
    --boot-info-table, --boot-load-size N
                   Patch a boot information table into the BIOS image; 512-byte
                   sectors the BIOS loads (default 4).
    --mbr-code FILE
                   MBR boot code for --hybrid (its first 440 bytes).
    --follow-symlinks, --no-hidden, --include-special, --max-file-size BYTES
                   Directory scan (default: links recorded as links, hidden
                   names kept, FIFOs and device nodes skipped).
    --oversize error|skip|udf-only
                   Files too large for ISO 9660 at the chosen level.

RESCUE OPTIONS (image, as in GNU ddrescue; sizes in bytes unless noted):
    --sector-size N      Sector size (default: the device's, else 512).
    --cluster-size N     Sectors per read while copying (default 64 KiB).
    --skip-size [I][,M]  Initial and maximum skip on error or slow read
                         (default 64 KiB or size/32768, and 1% of the size).
    --min-read-rate N    Bytes/s below which a read counts as slow.
    --retry-passes N     Retry passes over bad sectors (-1: until stopped;
                         default 0 native, 3 for --engine ddrescue).
    --reverse            Copy backwards.
    --unidirectional     Copy in one direction only (no reverse pass).
    --no-trim, --no-sweep, --no-scrape
                         Skip that phase.
    --idirect            Read the source with O_DIRECT (falls back if refused).
    --sparse             Do not write all-zero blocks into a new DEST.
    --input-position N, --size N
                         Rescue only this part of the source.
    --domain-mapfile F   Rescue only the finished (+) areas of mapfile F.
    --mapfile-interval S Seconds between mapfile saves (default 30).
    --wait-reconnect[=S] When a device source goes away (a USB bridge reset,
                         an unplug), save the mapfile and wait up to S seconds
                         (default 600) for the SAME drive to come back, under
                         any node name, then go on. Same drive means: same size
                         and the same ATA model, serial and IDENTIFY capacity
                         (NVMe: model, serial, namespace and its size), read at
                         the start with the read-only identify commands (needs
                         root). Every pre-check runs again on the new node.
                         The read that was under way counts as failed and is
                         skipped past. Off by default.
    --max-reconnects N   With --wait-reconnect: stop when the source goes
                         away for the (N+1)th time (default 20).
    --reconnect-by-link  With --wait-reconnect: when the drive cannot be
                         identified (no SAT, not root), match it by its
                         /dev/disk/by-id link names and size instead (weaker:
                         some USB bridges name their own serial there).
    --read-timeout S     Set the kernel's SCSI command timeout of the source
                         disk (/sys/block/DISK/device/timeout, default 30 s)
                         to S seconds for the run, and restore it at the end,
                         also after an error, Ctrl-C or a reconnect. A read
                         that times out counts as failed for now and is skipped
                         past and read again in a later phase. A host setting
                         (nothing is sent to the drive); needs root and an sd
                         disk (SATA, USB, UAS); the kernel still resets the
                         bridge on a timeout, so pair it with --wait-reconnect.
                         Off by default.
    --command-timeout MS Read an sd disk with SCSI READ (16) through SG_IO,
                         each command aborted after MS milliseconds (100 to
                         600000), instead of read(2) under the kernel's
                         timeout. Needs read access to the disk node; the
                         kernel's error handling still runs on a timeout.
                         Off by default (docs/RECOVERY.md).
    --allow-unverified-placement
                   When the disk behind an output cannot be resolved (ZFS,
                   btrfs, unresolvable devices), warn instead of refusing. The
                   warning and this override are recorded in the case log.
    -o PATH        nand reconstruct: the image to create. nand synth: the
                   directory to create.
    --descramble MODE
                   none (default), static-estimate or page-in-block-estimate.
    --mapping M    ftl: spare-area records, newest copy wins (default);
                   static: no FTL, undo the interleave only.
    --interleave O chip-first (default) or plane-first.
    --seed N       Seed of the synthetic dump (decimal, or hex with 0x).
    --map MAPFILE  disc: the ddrescue mapfile of the image (areas not marked
                   finished are treated as unreadable).
    --offset BYTES disc: image position of the disc's sector 0 (e.g. a track).
    --session-start LBA
                   disc: read the ISO 9660 descriptors of the session starting
                   at LBA (its first track), for a multi-session CD whose image
                   covers the whole disc; file locations stay absolute.
                   Default: the last session (see --session).
    --session N    disc: list session N (from the image's cue / CCD, --layout,
                   or a scan for volume descriptor sets). Default: the last.
    --layout PATH  disc: the disc's session layout from a cue sheet, CCD file
                   or .dsr project (for an image of 2048-byte sectors).
    --raw          disc: IMAGE is a bare raw image of 2352-byte sectors (also
                   detected from .bin / .img contents); --first-lba N is the
                   LBA of its first sector (default 0). Its mapfile describes
                   the raw file.
    --view V       disc: auto (UDF if readable, else ISO 9660, else HFS), udf,
                   iso or hfs.
    --scan M       disc: auto (scan the image for directories and file
                   entries when the tree is unreadable or has lost areas;
                   default), always (also finds older, overwritten trees) or
                   never.
    --include-damaged
                   disc extract / sessions: also write damaged files.
    --force        disc extract / sessions / salvage: replace existing
                   regular files.
    --all          disc salvage: also analyse intact image and media files.
    --photorec, --no-photorec
                   disc salvage: require / skip the PhotoRec carving run
                   (default: run it when installed).
    --photorec-timeout S
                   disc salvage: kill PhotoRec after S seconds (default 3600).
    --max-file-size BYTES
                   disc salvage: skip larger files (default 512 MiB).
    --store FILE   optical: the sample store (created by read if missing).
    --mode M       optical read: raw (READ CD, CD only), cooked (READ (10)) or
                   auto (raw on CD with C2 support, else cooked; default).
    --range R      optical: LBAs FIRST..END (end exclusive) or FIRST..=LAST.
                   Default: the whole disc (read), the stored LBAs (merge).
    --passes N     optical read: passes in this run (default 3).
    --reverse-retries
                   optical read: retry passes go from the last LBA down.
    --no-raw-fallback
                   optical read (cooked CD): do not re-read sectors the drive
                   refuses as the wrong mode (05/64/00: audio, Form 2, the
                   session gap) with READ CD raw; record them as wrong mode.
    --fua-retries  optical read: retry reads bypass the drive's cache (READ
                   (12) FUA=1; OmniDrive's FUA bit). ROM or finalized discs
                   only. Off by default (docs/SAFETY.md).
    --vary-retries optical read: retry reads use windows of 1-16 sectors,
                   approaching from below and above in turn.
    --retry-budget N
                   optical read: at most N retry reads per bad range per run.
    --no-skip      optical read/recover: read a failed chunk sector by sector
                   at once. By default the first pass jumps over failed
                   chunks (the jump doubles after each failure and halves
                   after each success) and later passes fill the gaps
                   inwards from both edges, so a scratched area cannot hold
                   up the rest of the disc (docs/RECOVERY.md).
    --skip-max N   optical read/recover: the largest jump, in sectors
                   (default 1/128 of the range, at most 65536).
    --gap-time S   optical read/recover: at most S seconds per gap per pass
                   while filling; the rest of a gap waits for the next pass.
    --stall-grace S
                   optical read/recover: a command still out S seconds after
                   its own timeout means the drive stopped answering (default
                   60; DRIVESALVAGE_STALL_GRACE sets it for every command):
                   reported every 10 s, Ctrl-C then saves and exits with
                   status 3 (docs/STALLS.md).
    --agree N      optical read/recover/merge, dsr merge: an audio sector (no
                   EDC to check) counts as recovered once N reads without C2
                   errors are identical and no clean read differs; it is then
                   not re-read. Default 2; 0 turns it off.
    --release-desktop
                   optical read, archive run/retry: ask udisks (D-Bus unmount)
                   and gvfs (gio mount -u cdda://srN/) to let go of a drive
                   the desktop holds; never kills programs. Without it,
                   desktop use is only reported.
    --omnidrive    optical read: raw reads with OmniDrive READ DISC RAW (C0h);
                   refused unless the drive is identified as OmniDrive
                   (docs/OMNIDRIVE.md).
    --drive DEV    optical recover: a drive, in order: the first reads the
                   whole disc once, the others retry only the bad ranges;
                   the project is merged after each (docs/RECOVERY.md).
    --c2-order O, --c2-shift N
                   optical read: C2 pointer bit order (msb = MMC, default) and
                   byte shift, for drives that differ from MMC.
    --user-data    optical merge: write 2048-byte user data, not raw sectors.
    --allow-drive-state
                   optical read: permit the three options below. They change
                   volatile drive settings (not on the disc, gone at power-off)
                   for this run only; the originals are saved first and
                   restored and verified at the end, also after an error or
                   Ctrl-C (a second Ctrl-C quits without restoring). A failed
                   restore is a loud warning and a non-zero exit. Needs root
                   or CAP_SYS_RAWIO on a real drive.
    --read-speed SPEED
                   optical read: read speed for every read: max (the drive's
                   default), min (1x), N (kB/s) or Nx / N.Mx (times 1x of the
                   medium). SET CD SPEED on CD, SET STREAMING on DVD/BD; the
                   speed the drive reports back is shown.
    --retry-speed SPEED
                   optical read: speed for retry reads only (default:
                   --read-speed).
    --drive-retries N
                   optical read: the drive's Read Retry Count (mode page 01h,
                   0-255) for the run, through MODE SELECT (10) of that one
                   byte (never saved: SP = 0).
    --sweep-drive-retries N
                   optical read: the Read Retry Count for the sweep and fill
                   reads only (0 or 1: bad sectors fail in a fraction of a
                   second); the retry reads use --drive-retries, or the
                   drive's own count.

identify and logs send only allow-listed, read-only commands (see
docs/SAFETY.md); the device is opened read-only and passthrough needs root
(CAP_SYS_RAWIO / CAP_SYS_ADMIN). map, nand, cd, disc, inspect, convert, master and ecc open no
device and refuse device paths as input files. image opens its source read-only
and only reads it; a block-device source is refused without
--allow-device-source, and one in an imported ZFS pool without
--allow-zfs-member. The pre-checks refuse outputs on the source's disk and an
existing DEST without its mapfile. optical sends only allow-listed MMC read
commands (no eject, lock or write command) and works for any user with read
access to the drive (e.g. the cdrom group); only with --allow-drive-state does
it also send the allow-listed drive-state commands (SET CD SPEED, SET
STREAMING, MODE SELECT (10) of the page 01h Read Retry Count).";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Identify,
    Logs,
}

impl Op {
    pub fn name(self) -> &'static str {
        match self {
            Op::Identify => "identify",
            Op::Logs => "logs",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interface {
    Ata,
    Nvme,
    /// SCSI disk (SPC/SBC): SAS, parallel SCSI, USB-to-SCSI, or any disk
    /// queried with SCSI commands.
    Scsi,
}

impl Interface {
    pub fn name(self) -> &'static str {
        match self {
            Interface::Ata => "ata",
            Interface::Nvme => "nvme",
            Interface::Scsi => "scsi",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub op: Op,
    pub device: PathBuf,
    pub json: bool,
    pub interface: Option<Interface>,
}

/// Default number of heat map cells for `map stats`.
pub const DEFAULT_BUCKETS: usize = 128;
/// Most heat map cells accepted.
pub const MAX_BUCKETS: usize = 1 << 16;
/// Default `--gap` for `map stats`: 1 MiB, as `ClusterOptions::default`.
pub const DEFAULT_GAP: u64 = 1 << 20;

/// `map stats`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapStatsArgs {
    pub mapfile: PathBuf,
    pub json: bool,
    pub buckets: usize,
    pub gap: u64,
}

/// `image`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageArgs {
    pub source: PathBuf,
    pub dest: PathBuf,
    pub mapfile: PathBuf,
    pub case_log: Option<PathBuf>,
    pub allow_unverified_placement: bool,
    pub json: bool,
    /// Everything about the real run (and `--dry-run` itself).
    pub run: ImageRun,
}

/// `image --engine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageEngine {
    /// drivesalvage's own engine (default).
    #[default]
    Native,
    /// External GNU ddrescue, run as planned by `--dry-run`.
    Ddrescue,
}

/// `image --progress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProgressMode {
    /// One status line per second on stderr (default).
    #[default]
    Text,
    /// JSON Lines on stdout: progress, events, and a final result line.
    Jsonl,
    /// Nothing until the end.
    None,
}

/// `image` options for the run itself. Native-engine options mirror GNU
/// ddrescue's long options of the same name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImageRun {
    pub dry_run: bool,
    pub engine: ImageEngine,
    /// The owner's explicit approval to read a real block device.
    pub allow_device_source: bool,
    pub allow_zfs_member: bool,
    pub progress: ProgressMode,
    pub sector_size: Option<u32>,
    pub cluster_size: Option<u32>,
    pub skip_size: Option<(Option<u64>, Option<u64>)>,
    pub min_read_rate: Option<u64>,
    /// `None`: engine default. `Some(u32::MAX)`: `--retry-passes=-1` (forever).
    pub retry_passes: Option<u32>,
    pub reverse: bool,
    pub unidirectional: bool,
    pub no_trim: bool,
    pub no_sweep: bool,
    pub no_scrape: bool,
    pub idirect: bool,
    pub sparse: bool,
    pub input_position: Option<u64>,
    pub size: Option<u64>,
    pub domain_mapfile: Option<PathBuf>,
    pub mapfile_interval: Option<u64>,
    /// `--wait-reconnect`: seconds to wait per disappearance.
    pub wait_reconnect: Option<u64>,
    /// `--max-reconnects` (`None`: the default, 20).
    pub max_reconnects: Option<u32>,
    /// `--reconnect-by-link`: match by `/dev/disk/by-id` names and size.
    pub reconnect_by_link: bool,
    /// `--read-timeout`: the source disk's SCSI command timeout, seconds.
    pub read_timeout: Option<u32>,
    /// `--command-timeout`: read through SG_IO READ (16), milliseconds.
    pub command_timeout_ms: Option<u32>,
}

impl ImageRun {
    /// The native-only options given, by name (refused with `--engine ddrescue`).
    pub fn native_only(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        let mut add = |set: bool, name| {
            if set {
                v.push(name);
            }
        };
        add(self.cluster_size.is_some(), "--cluster-size");
        add(self.skip_size.is_some(), "--skip-size");
        add(self.min_read_rate.is_some(), "--min-read-rate");
        add(self.reverse, "--reverse");
        add(self.unidirectional, "--unidirectional");
        add(self.no_trim, "--no-trim");
        add(self.no_sweep, "--no-sweep");
        add(self.no_scrape, "--no-scrape");
        add(self.idirect, "--idirect");
        add(self.sparse, "--sparse");
        add(self.input_position.is_some(), "--input-position");
        add(self.size.is_some(), "--size");
        add(self.domain_mapfile.is_some(), "--domain-mapfile");
        add(self.mapfile_interval.is_some(), "--mapfile-interval");
        add(self.progress != ProgressMode::Text, "--progress");
        add(self.wait_reconnect.is_some(), "--wait-reconnect");
        add(self.max_reconnects.is_some(), "--max-reconnects");
        add(self.reconnect_by_link, "--reconnect-by-link");
        add(self.read_timeout.is_some(), "--read-timeout");
        add(self.command_timeout_ms.is_some(), "--command-timeout");
        v
    }
}

/// `--wait-reconnect` without a value: seconds.
pub const DEFAULT_WAIT_RECONNECT: u64 = 600;
/// Largest `--wait-reconnect`: a day.
pub const MAX_WAIT_RECONNECT: u64 = 86_400;
/// Largest `--read-timeout`: an hour.
pub const MAX_READ_TIMEOUT: u32 = 3600;

/// `nand reconstruct --descramble`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DescrambleMode {
    #[default]
    None,
    StaticEstimate,
    PageInBlockEstimate,
}

/// `nand reconstruct --mapping`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MappingMode {
    #[default]
    Ftl,
    Static,
}

/// `nand reconstruct --interleave`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InterleaveMode {
    #[default]
    ChipFirst,
    PlaneFirst,
}

/// `nand reconstruct`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconstructArgs {
    pub dump: PathBuf,
    pub metadata: PathBuf,
    pub out: PathBuf,
    pub descramble: DescrambleMode,
    pub mapping: MappingMode,
    pub interleave: InterleaveMode,
    pub json: bool,
}

/// `nand synth`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SynthArgs {
    pub seed: u64,
    pub out: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    Run(Target),
    MapStats(MapStatsArgs),
    MapCheck(PathBuf),
    /// Boxed: much larger than the other variants.
    Image(Box<ImageArgs>),
    NandReconstruct(ReconstructArgs),
    NandSynth(SynthArgs),
    CdCheck(crate::cd::CheckArgs),
    /// `disc ...`: arguments after `disc`, parsed by `disc::parse`.
    Disc(Vec<String>),
    /// `disk ...`: arguments after `disk`, parsed by `disk::parse`.
    Disk(Vec<String>),
    /// `android ...`: arguments after `android`, parsed by `android::parse`.
    Android(Vec<String>),
    /// `raid ...`: arguments after `raid`, parsed by `raid::parse`.
    Raid(Vec<String>),
    /// `unlock ...`: arguments after `unlock`, parsed by `unlock::parse`.
    Unlock(Vec<String>),
    /// `inspect ...`: arguments after `inspect`, parsed by `convert::parse_inspect`.
    Inspect(Vec<String>),
    /// `convert ...`: arguments after `convert`, parsed by `convert::parse_convert`.
    Convert(Vec<String>),
    /// `master ...`: arguments after `master`, parsed by `master::parse_master`.
    Master(Vec<String>),
    /// `optical ...`: arguments after `optical`, parsed by `optical::parse`.
    Optical(Vec<String>),
    /// `dsr ...`: arguments after `dsr`, parsed by `dsr::parse`.
    Dsr(Vec<String>),
    /// `vdrive ...`: arguments after `vdrive`, parsed by `vdrive::parse`.
    Vdrive(Vec<String>),
    /// `audio ...`: arguments after `audio`, parsed by `audio::parse`.
    Audio(Vec<String>),
    /// `dv ...`: arguments after `dv`, parsed by `dv::parse`.
    Dv(Vec<String>),
    /// `salvage ...`: one file, parsed by `salvage_file::parse`.
    SalvageFile(Vec<String>),
    /// `tape ...`: SCSI tape drives, parsed by `scsitape::run_with`.
    Tape(Vec<String>),
    /// `archive ...`: arguments after `archive`, parsed by `archive::parse`.
    Archive(Vec<String>),
    /// `ecc ...`: arguments after `ecc`, parsed by `ecc::parse`.
    Ecc(Vec<String>),
    /// `archive check ...`: arguments after `check`, parsed by
    /// `archive_check::parse`.
    ArchiveCheck(Vec<String>),
    /// `alert ...`: arguments after `alert`, parsed by `alert::run_with`.
    Alert(Vec<String>),
    /// `loader ...`: arguments after `loader`, parsed by `loader::parse`.
    Loader(Vec<String>),
    /// `service ...`: arguments after `service`, parsed by `service::run`.
    Service(Vec<String>),
    /// `diagnose ...`, `firmware ...`, `db ...`: parsed by `diagnose`.
    Diagnose(Vec<String>),
    Firmware(Vec<String>),
    Db(Vec<String>),
    /// `hash`, `verify`, `redumper`: the command word and the arguments after
    /// it, parsed by `imagetools::run`.
    ImageTool(String, Vec<String>),
    /// `burn ...`: arguments after `burn`, parsed by `burn::parse`.
    Burn(Vec<String>),
    /// `quality ...`: arguments after `quality`, parsed by `quality::parse`.
    Quality(Vec<String>),
    /// `write-image ...`: arguments after `write-image`, parsed by
    /// `write_image::parse`.
    WriteImage(Vec<String>),
    /// `zfs ...`: arguments after `zfs`, parsed by `zfs::parse`.
    Zfs(Vec<String>),
    /// `backup ...` (file backups): arguments after `backup`, parsed by
    /// `fbackup::run`.
    Backup(Vec<String>),
    /// `unpack ...`: arguments after `unpack`, parsed by `unpack::parse`.
    Unpack(Vec<String>),
    /// `floppy ...`: arguments after `floppy`, parsed by `floppy::parse`.
    Floppy(Vec<String>),
    /// `acronis ...`: arguments after `acronis`, parsed by `acronis::parse`.
    Acronis(Vec<String>),
}

fn parse_kind(s: &str) -> Result<Interface, String> {
    match s {
        "ata" | "sata" | "sat" => Ok(Interface::Ata),
        "nvme" => Ok(Interface::Nvme),
        "scsi" | "sas" => Ok(Interface::Scsi),
        other => Err(format!(
            "unknown --type '{other}' (expected ata, nvme or scsi)"
        )),
    }
}

pub fn parse(args: &[String]) -> Result<Command, String> {
    let mut it = args.iter();
    let op = match it.next().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => return Ok(Command::Help),
        Some("-V" | "--version") => return Ok(Command::Version),
        Some("identify") => Op::Identify,
        Some("logs") => Op::Logs,
        Some("map") => return parse_map(&args[1..]),
        Some("image") => return parse_image(&args[1..]),
        Some("nand") => return parse_nand(&args[1..]),
        Some("cd") => return crate::cd::parse(&args[1..]),
        Some("disc") => return Ok(Command::Disc(args[1..].to_vec())),
        Some("disk") => return Ok(Command::Disk(args[1..].to_vec())),
        Some("android") => return Ok(Command::Android(args[1..].to_vec())),
        Some("raid") => return Ok(Command::Raid(args[1..].to_vec())),
        Some("unlock") => return Ok(Command::Unlock(args[1..].to_vec())),
        Some("inspect") => return Ok(Command::Inspect(args[1..].to_vec())),
        Some("convert") => return Ok(Command::Convert(args[1..].to_vec())),
        Some("master") => return Ok(Command::Master(args[1..].to_vec())),
        Some("optical") => return Ok(Command::Optical(args[1..].to_vec())),
        Some("dsr") => return Ok(Command::Dsr(args[1..].to_vec())),
        Some("vdrive") => return Ok(Command::Vdrive(args[1..].to_vec())),
        Some("audio") => return Ok(Command::Audio(args[1..].to_vec())),
        Some("dv") => return Ok(Command::Dv(args[1..].to_vec())),
        Some("salvage") => return Ok(Command::SalvageFile(args[1..].to_vec())),
        Some("tape") => return Ok(Command::Tape(args[1..].to_vec())),
        Some("archive") if args.get(1).map(String::as_str) == Some("check") => {
            return Ok(Command::ArchiveCheck(args[2..].to_vec()))
        }
        Some("archive") => return Ok(Command::Archive(args[1..].to_vec())),
        Some("alert") => return Ok(Command::Alert(args[1..].to_vec())),
        Some("loader") => return Ok(Command::Loader(args[1..].to_vec())),
        Some("service") => return Ok(Command::Service(args[1..].to_vec())),
        Some("ecc") => return Ok(Command::Ecc(args[1..].to_vec())),
        Some("diagnose") => return Ok(Command::Diagnose(args[1..].to_vec())),
        Some("firmware") => return Ok(Command::Firmware(args[1..].to_vec())),
        Some("db") => return Ok(Command::Db(args[1..].to_vec())),
        Some(c @ ("hash" | "verify" | "redumper")) => {
            return Ok(Command::ImageTool(c.to_string(), args[1..].to_vec()))
        }
        Some("burn") => return Ok(Command::Burn(args[1..].to_vec())),
        Some("quality") => return Ok(Command::Quality(args[1..].to_vec())),
        Some("write-image") => return Ok(Command::WriteImage(args[1..].to_vec())),
        Some("zfs") => return Ok(Command::Zfs(args[1..].to_vec())),
        Some("backup") => return Ok(Command::Backup(args[1..].to_vec())),
        Some("unpack") => return Ok(Command::Unpack(args[1..].to_vec())),
        Some("floppy") => return Ok(Command::Floppy(args[1..].to_vec())),
        Some("acronis") => return Ok(Command::Acronis(args[1..].to_vec())),
        Some(other) => return Err(format!("unknown command '{other}'")),
    };
    let mut device = None;
    let mut json = false;
    let mut interface = None;
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => json = true,
            "--type" => {
                let v = it
                    .next()
                    .ok_or("--type needs a value (ata, nvme or scsi)")?;
                interface = Some(parse_kind(v)?);
            }
            s => {
                if let Some(v) = s.strip_prefix("--type=") {
                    interface = Some(parse_kind(v)?);
                } else if s.starts_with('-') {
                    return Err(format!("unknown option '{s}'"));
                } else if device.replace(PathBuf::from(s)).is_some() {
                    return Err("only one device may be given".into());
                }
            }
        }
    }
    let device = device.ok_or_else(|| format!("{}: missing <DEVICE>", op.name()))?;
    Ok(Command::Run(Target {
        op,
        device,
        json,
        interface,
    }))
}

/// One word of a subcommand's arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Word<'a> {
    /// An option, with its value when given as `--name=value`.
    Flag(&'a str, Option<&'a str>),
    Positional(&'a str),
}

/// Splits arguments into options and positionals. `--` ends the options.
struct Scanner<'a> {
    args: std::slice::Iter<'a, String>,
    only_positional: bool,
}

impl<'a> Scanner<'a> {
    fn new(args: &'a [String]) -> Self {
        Scanner {
            args: args.iter(),
            only_positional: false,
        }
    }

    fn next_word(&mut self) -> Option<Word<'a>> {
        let a = self.args.next()?.as_str();
        if self.only_positional {
            return Some(Word::Positional(a));
        }
        if a == "--" {
            self.only_positional = true;
            return self.next_word();
        }
        if a.starts_with("--") {
            return Some(match a.split_once('=') {
                Some((k, v)) => Word::Flag(k, Some(v)),
                None => Word::Flag(a, None),
            });
        }
        if a.len() > 1 && a.starts_with('-') {
            return Some(Word::Flag(a, None));
        }
        Some(Word::Positional(a))
    }

    /// The value of `flag`: inline (`--flag=v`) or the next argument.
    fn value(&mut self, flag: &str, inline: Option<&'a str>) -> Result<&'a str, String> {
        match inline {
            Some(v) => Ok(v),
            None => self
                .args
                .next()
                .map(String::as_str)
                .ok_or_else(|| format!("{flag} needs a value")),
        }
    }
}

/// An option that takes no value.
fn switch(flag: &str, inline: Option<&str>) -> Result<(), String> {
    match inline {
        Some(_) => Err(format!("{flag} takes no value")),
        None => Ok(()),
    }
}

/// A non-negative integer: decimal, or hexadecimal with `0x`.
pub fn parse_u64(flag: &str, s: &str) -> Result<u64, String> {
    let r = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => s.parse(),
    };
    r.map_err(|_| format!("{flag}: '{s}' is not a non-negative integer"))
}

fn unknown_option(cmd: &str, flag: &str) -> String {
    format!("{cmd}: unknown option '{flag}'")
}

/// Exactly `N` positionals, or an error naming the missing ones.
fn positionals<const N: usize>(
    cmd: &str,
    got: Vec<&str>,
    names: [&str; N],
) -> Result<[PathBuf; N], String> {
    if got.len() > N {
        return Err(format!(
            "{cmd}: too many arguments (expected {})",
            names.join(" ")
        ));
    }
    if got.len() < N {
        return Err(format!("{cmd}: missing {}", names[got.len()..].join(" ")));
    }
    Ok(std::array::from_fn(|i| PathBuf::from(got[i])))
}

fn parse_map(args: &[String]) -> Result<Command, String> {
    let mut sc = Scanner::new(args);
    let sub = match sc.next_word() {
        Some(Word::Positional(s @ ("stats" | "check"))) => s,
        Some(Word::Flag("-h" | "--help", _)) => return Ok(Command::Help),
        Some(Word::Positional(s)) | Some(Word::Flag(s, _)) => {
            return Err(format!(
                "map: unknown subcommand '{s}' (expected stats or check)"
            ))
        }
        None => return Err("map: missing subcommand (stats or check)".into()),
    };
    let cmd = format!("map {sub}");
    let mut pos = Vec::new();
    let (mut json, mut buckets, mut gap) = (false, DEFAULT_BUCKETS, DEFAULT_GAP);
    while let Some(w) = sc.next_word() {
        match w {
            Word::Flag("-h" | "--help", _) => return Ok(Command::Help),
            Word::Flag("--json", v) if sub == "stats" => {
                switch("--json", v)?;
                json = true;
            }
            Word::Flag("--buckets", v) if sub == "stats" => {
                let n = parse_u64("--buckets", sc.value("--buckets", v)?)?;
                if n == 0 || n > MAX_BUCKETS as u64 {
                    return Err(format!("--buckets must be between 1 and {MAX_BUCKETS}"));
                }
                buckets = n as usize;
            }
            Word::Flag("--gap", v) if sub == "stats" => {
                gap = parse_u64("--gap", sc.value("--gap", v)?)?;
            }
            Word::Flag(f, _) => return Err(unknown_option(&cmd, f)),
            Word::Positional(p) => pos.push(p),
        }
    }
    let [mapfile] = positionals(&cmd, pos, ["<MAPFILE>"])?;
    Ok(if sub == "stats" {
        Command::MapStats(MapStatsArgs {
            mapfile,
            json,
            buckets,
            gap,
        })
    } else {
        Command::MapCheck(mapfile)
    })
}

/// A `u32` option.
fn parse_u32(flag: &str, s: &str) -> Result<u32, String> {
    u32::try_from(parse_u64(flag, s)?).map_err(|_| format!("{flag}: '{s}' is too large"))
}

/// `--skip-size=[INITIAL][,MAX]`.
fn parse_skip(s: &str) -> Result<(Option<u64>, Option<u64>), String> {
    let (a, b) = s.split_once(',').unwrap_or((s, ""));
    let opt = |t: &str| {
        (!t.is_empty())
            .then(|| parse_u64("--skip-size", t))
            .transpose()
    };
    let r = (opt(a)?, opt(b)?);
    if r == (None, None) {
        return Err("--skip-size needs INITIAL, ,MAX or INITIAL,MAX".into());
    }
    Ok(r)
}

/// Options of the real run; `Ok(false)` when `flag` is not one of them.
fn parse_image_run<'a>(
    run: &mut ImageRun,
    flag: &str,
    v: Option<&'a str>,
    sc: &mut Scanner<'a>,
) -> Result<bool, String> {
    let val = |sc: &mut Scanner<'a>| sc.value(flag, v).map(str::to_owned);
    match flag {
        "--dry-run" => {
            switch(flag, v)?;
            run.dry_run = true;
        }
        "--allow-device-source" => {
            switch(flag, v)?;
            run.allow_device_source = true;
        }
        "--allow-zfs-member" => {
            switch(flag, v)?;
            run.allow_zfs_member = true;
        }
        "--engine" => {
            run.engine = match val(sc)?.as_str() {
                "native" => ImageEngine::Native,
                "ddrescue" => ImageEngine::Ddrescue,
                o => {
                    return Err(format!(
                        "unknown --engine '{o}' (expected native or ddrescue)"
                    ))
                }
            }
        }
        "--progress" => {
            run.progress = match val(sc)?.as_str() {
                "text" => ProgressMode::Text,
                "jsonl" => ProgressMode::Jsonl,
                "none" => ProgressMode::None,
                o => {
                    return Err(format!(
                        "unknown --progress '{o}' (expected text, jsonl or none)"
                    ))
                }
            }
        }
        "--sector-size" => {
            let n = parse_u32(flag, &val(sc)?)?;
            if n < 512 || !n.is_power_of_two() {
                return Err("--sector-size must be a power of two of at least 512".into());
            }
            run.sector_size = Some(n);
        }
        "--cluster-size" => {
            let n = parse_u32(flag, &val(sc)?)?;
            if n == 0 {
                return Err("--cluster-size must be at least 1 sector".into());
            }
            run.cluster_size = Some(n);
        }
        "--skip-size" => run.skip_size = Some(parse_skip(&val(sc)?)?),
        "--min-read-rate" => run.min_read_rate = Some(parse_u64(flag, &val(sc)?)?),
        "--retry-passes" => {
            let s = val(sc)?;
            run.retry_passes = Some(if s == "-1" {
                u32::MAX
            } else {
                parse_u32(flag, &s)?
            });
        }
        "--input-position" => run.input_position = Some(parse_u64(flag, &val(sc)?)?),
        "--size" => run.size = Some(parse_u64(flag, &val(sc)?)?),
        "--domain-mapfile" => run.domain_mapfile = Some(PathBuf::from(val(sc)?)),
        "--mapfile-interval" => {
            let n = parse_u64(flag, &val(sc)?)?;
            if n == 0 {
                return Err("--mapfile-interval must be at least 1 second".into());
            }
            run.mapfile_interval = Some(n);
        }
        // The value is optional, so it is taken only in the `=S` form: a bare
        // next argument stays a positional.
        "--wait-reconnect" => {
            let n = match v {
                None => DEFAULT_WAIT_RECONNECT,
                Some(s) => parse_u64(flag, s)?,
            };
            if !(1..=MAX_WAIT_RECONNECT).contains(&n) {
                return Err(format!(
                    "--wait-reconnect must be between 1 and {MAX_WAIT_RECONNECT} seconds"
                ));
            }
            run.wait_reconnect = Some(n);
        }
        "--max-reconnects" => {
            let n = parse_u32(flag, &val(sc)?)?;
            if n == 0 {
                return Err("--max-reconnects must be at least 1".into());
            }
            run.max_reconnects = Some(n);
        }
        "--read-timeout" => {
            let n = parse_u32(flag, &val(sc)?)?;
            if !(1..=MAX_READ_TIMEOUT).contains(&n) {
                return Err(format!(
                    "--read-timeout must be between 1 and {MAX_READ_TIMEOUT} seconds"
                ));
            }
            run.read_timeout = Some(n);
        }
        "--command-timeout" => {
            let n = parse_u32(flag, &val(sc)?)?;
            if !(100..=600_000).contains(&n) {
                return Err("--command-timeout must be 100 to 600000 milliseconds".into());
            }
            run.command_timeout_ms = Some(n);
        }
        _ => {
            let b = match flag {
                "--reverse" => &mut run.reverse,
                "--unidirectional" => &mut run.unidirectional,
                "--no-trim" => &mut run.no_trim,
                "--no-sweep" => &mut run.no_sweep,
                "--no-scrape" => &mut run.no_scrape,
                "--idirect" => &mut run.idirect,
                "--sparse" => &mut run.sparse,
                "--reconnect-by-link" => &mut run.reconnect_by_link,
                _ => return Ok(false),
            };
            switch(flag, v)?;
            *b = true;
        }
    }
    Ok(true)
}

fn parse_image(args: &[String]) -> Result<Command, String> {
    let mut sc = Scanner::new(args);
    let mut pos = Vec::new();
    let (mut json, mut allow_unverified) = (false, false);
    let mut case_log = None;
    let mut run = ImageRun::default();
    let mut map_opt = None;
    while let Some(w) = sc.next_word() {
        match w {
            Word::Flag("-h" | "--help", _) => return Ok(Command::Help),
            Word::Flag("--map", v) => {
                map_opt = Some(PathBuf::from(sc.value("--map", v)?));
            }
            Word::Flag("--json", v) => {
                switch("--json", v)?;
                json = true;
            }
            Word::Flag("--allow-unverified-placement", v) => {
                switch("--allow-unverified-placement", v)?;
                allow_unverified = true;
            }
            Word::Flag("--case-log", v) => {
                case_log = Some(PathBuf::from(sc.value("--case-log", v)?));
            }
            Word::Flag(f, v) => {
                if !parse_image_run(&mut run, f, v, &mut sc)? {
                    return Err(unknown_option("image", f));
                }
            }
            Word::Positional(p) => pos.push(p),
        }
    }
    let (source, dest, mapfile) = match map_opt {
        Some(m) => {
            let [s, d] = positionals("image", pos, ["<SOURCE>", "<DEST>"])?;
            (s, d, m)
        }
        None => {
            let [s, d, m] = positionals("image", pos, ["<SOURCE>", "<DEST>", "<MAPFILE>"])?;
            (s, d, m)
        }
    };
    if run.wait_reconnect.is_none() {
        for (set, name) in [
            (run.max_reconnects.is_some(), "--max-reconnects"),
            (run.reconnect_by_link, "--reconnect-by-link"),
        ] {
            if set {
                return Err(format!("image: {name} only with --wait-reconnect"));
            }
        }
    }
    if run.engine == ImageEngine::Ddrescue {
        let bad = run.native_only();
        if !bad.is_empty() {
            return Err(format!(
                "image: {} only with --engine native",
                bad.join(", ")
            ));
        }
    }
    Ok(Command::Image(Box::new(ImageArgs {
        source,
        dest,
        mapfile,
        case_log,
        allow_unverified_placement: allow_unverified,
        json,
        run,
    })))
}

fn parse_nand(args: &[String]) -> Result<Command, String> {
    let mut sc = Scanner::new(args);
    let sub = match sc.next_word() {
        Some(Word::Positional(s @ ("reconstruct" | "synth"))) => s,
        Some(Word::Flag("-h" | "--help", _)) => return Ok(Command::Help),
        Some(Word::Positional(s)) | Some(Word::Flag(s, _)) => {
            return Err(format!(
                "nand: unknown subcommand '{s}' (expected reconstruct or synth)"
            ))
        }
        None => return Err("nand: missing subcommand (reconstruct or synth)".into()),
    };
    let cmd = format!("nand {sub}");
    let recon = sub == "reconstruct";
    let mut pos = Vec::new();
    let mut out = None;
    let mut seed = None;
    let mut json = false;
    let (mut descramble, mut mapping, mut interleave) = Default::default();
    while let Some(w) = sc.next_word() {
        match w {
            Word::Flag("-h" | "--help", _) => return Ok(Command::Help),
            Word::Flag("-o" | "--output", v) => {
                out = Some(PathBuf::from(sc.value("-o", v)?));
            }
            Word::Flag("--json", v) if recon => {
                switch("--json", v)?;
                json = true;
            }
            Word::Flag("--descramble", v) if recon => {
                descramble = match sc.value("--descramble", v)? {
                    "none" => DescrambleMode::None,
                    "static-estimate" => DescrambleMode::StaticEstimate,
                    "page-in-block-estimate" => DescrambleMode::PageInBlockEstimate,
                    o => {
                        return Err(format!(
                            "unknown --descramble '{o}' (expected none, static-estimate or \
                             page-in-block-estimate)"
                        ))
                    }
                };
            }
            Word::Flag("--mapping", v) if recon => {
                mapping = match sc.value("--mapping", v)? {
                    "ftl" => MappingMode::Ftl,
                    "static" => MappingMode::Static,
                    o => return Err(format!("unknown --mapping '{o}' (expected ftl or static)")),
                };
            }
            Word::Flag("--interleave", v) if recon => {
                interleave = match sc.value("--interleave", v)? {
                    "chip-first" => InterleaveMode::ChipFirst,
                    "plane-first" => InterleaveMode::PlaneFirst,
                    o => {
                        return Err(format!(
                            "unknown --interleave '{o}' (expected chip-first or plane-first)"
                        ))
                    }
                };
            }
            Word::Flag("--seed", v) if !recon => {
                seed = Some(parse_u64("--seed", sc.value("--seed", v)?)?);
            }
            Word::Flag(f, _) => return Err(unknown_option(&cmd, f)),
            Word::Positional(p) => pos.push(p),
        }
    }
    let out =
        out.ok_or_else(|| format!("{cmd}: missing -o <{}>", if recon { "OUT" } else { "DIR" }))?;
    if recon {
        let [dump, metadata] = positionals(&cmd, pos, ["<DUMP>", "<METADATA>"])?;
        Ok(Command::NandReconstruct(ReconstructArgs {
            dump,
            metadata,
            out,
            descramble,
            mapping,
            interleave,
            json,
        }))
    } else {
        positionals(&cmd, pos, [])?;
        let seed = seed.ok_or("nand synth: missing --seed N")?;
        Ok(Command::NandSynth(SynthArgs { seed, out }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &[&str]) -> Result<Command, String> {
        parse(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn parses_subcommands() {
        assert_eq!(p(&[]), Ok(Command::Help));
        assert_eq!(p(&["--version"]), Ok(Command::Version));
        assert_eq!(
            p(&["identify", "/dev/sda"]),
            Ok(Command::Run(Target {
                op: Op::Identify,
                device: "/dev/sda".into(),
                json: false,
                interface: None
            }))
        );
        assert_eq!(
            p(&["logs", "--json", "/dev/nvme0", "--type=nvme"]),
            Ok(Command::Run(Target {
                op: Op::Logs,
                device: "/dev/nvme0".into(),
                json: true,
                interface: Some(Interface::Nvme)
            }))
        );
        assert!(matches!(
            p(&["logs", "x", "--type", "sata"]),
            Ok(Command::Run(Target {
                interface: Some(Interface::Ata),
                ..
            }))
        ));
    }

    #[test]
    fn rejects_bad_input() {
        assert!(p(&["identify"]).is_err());
        assert!(p(&["identify", "a", "b"]).is_err());
        assert!(p(&["identify", "a", "--type"]).is_err());
        assert!(p(&["identify", "a", "--type", "floppy"]).is_err());
        assert!(matches!(
            p(&["logs", "a", "--type", "scsi"]),
            Ok(Command::Run(Target {
                interface: Some(Interface::Scsi),
                ..
            }))
        ));
        assert!(p(&["identify", "a", "--force"]).is_err());
        assert!(p(&["erase", "/dev/sda"]).is_err());
    }

    fn err(s: &[&str]) -> String {
        p(s).unwrap_err()
    }

    #[test]
    fn parses_map() {
        assert_eq!(
            p(&["map", "stats", "d.map"]),
            Ok(Command::MapStats(MapStatsArgs {
                mapfile: "d.map".into(),
                json: false,
                buckets: DEFAULT_BUCKETS,
                gap: DEFAULT_GAP
            }))
        );
        assert_eq!(
            p(&[
                "map",
                "stats",
                "--json",
                "--buckets=64",
                "--gap",
                "0x10000",
                "d.map"
            ]),
            Ok(Command::MapStats(MapStatsArgs {
                mapfile: "d.map".into(),
                json: true,
                buckets: 64,
                gap: 0x10000
            }))
        );
        assert_eq!(
            p(&["map", "check", "--", "-odd.map"]),
            Ok(Command::MapCheck("-odd.map".into()))
        );
        assert!(err(&["map"]).contains("missing subcommand"));
        assert!(err(&["map", "erase", "x"]).contains("unknown subcommand"));
        assert!(err(&["map", "stats"]).contains("missing <MAPFILE>"));
        assert!(err(&["map", "stats", "a", "b"]).contains("too many"));
        assert!(err(&["map", "stats", "a", "--buckets", "0"]).contains("between"));
        assert!(err(&["map", "stats", "a", "--buckets"]).contains("needs a value"));
        assert!(err(&["map", "stats", "a", "--gap", "-1"]).contains("not a non-negative"));
        assert!(err(&["map", "check", "a", "--json"]).contains("unknown option"));
        assert!(err(&["map", "stats", "a", "--json=yes"]).contains("takes no value"));
    }

    #[test]
    fn parses_image() {
        let dry = ImageRun {
            dry_run: true,
            ..ImageRun::default()
        };
        assert_eq!(
            p(&["image", "--dry-run", "src", "dst", "map"]),
            Ok(Command::Image(Box::new(ImageArgs {
                source: "src".into(),
                dest: "dst".into(),
                mapfile: "map".into(),
                case_log: None,
                allow_unverified_placement: false,
                json: false,
                run: dry.clone(),
            })))
        );
        assert_eq!(
            p(&[
                "image",
                "src",
                "dst",
                "map",
                "--dry-run",
                "--json",
                "--case-log=case.jsonl",
                "--allow-unverified-placement"
            ]),
            Ok(Command::Image(Box::new(ImageArgs {
                source: "src".into(),
                dest: "dst".into(),
                mapfile: "map".into(),
                case_log: Some("case.jsonl".into()),
                allow_unverified_placement: true,
                json: true,
                run: dry,
            })))
        );
        // A real run, with --map instead of the third positional and every
        // native option.
        let Ok(Command::Image(a)) = p(&[
            "image",
            "src.img",
            "dst.img",
            "--map",
            "dst.map",
            "--allow-device-source",
            "--allow-zfs-member",
            "--progress=jsonl",
            "--sector-size",
            "4096",
            "--cluster-size=32",
            "--skip-size=0x20000,0x1000000",
            "--min-read-rate=1000000",
            "--retry-passes=-1",
            "--reverse",
            "--unidirectional",
            "--no-trim",
            "--no-sweep",
            "--no-scrape",
            "--idirect",
            "--sparse",
            "--input-position=0x1000",
            "--size=1048576",
            "--domain-mapfile=dom.map",
            "--mapfile-interval=60",
            "--wait-reconnect=120",
            "--max-reconnects",
            "5",
            "--reconnect-by-link",
            "--read-timeout",
            "7",
        ]) else {
            panic!("did not parse");
        };
        assert_eq!(a.mapfile, PathBuf::from("dst.map"));
        let r = &a.run;
        assert!(!r.dry_run && r.allow_device_source && r.allow_zfs_member);
        assert_eq!(r.engine, ImageEngine::Native);
        assert_eq!(r.progress, ProgressMode::Jsonl);
        assert_eq!(
            (r.sector_size, r.cluster_size, r.skip_size),
            (
                Some(4096),
                Some(32),
                Some((Some(0x20000), Some(0x100_0000)))
            )
        );
        assert_eq!(
            (r.min_read_rate, r.retry_passes),
            (Some(1_000_000), Some(u32::MAX))
        );
        assert!(r.reverse && r.unidirectional && r.no_trim && r.no_sweep && r.no_scrape);
        assert!(r.idirect && r.sparse);
        assert_eq!((r.input_position, r.size), (Some(0x1000), Some(1 << 20)));
        assert_eq!(r.domain_mapfile, Some(PathBuf::from("dom.map")));
        assert_eq!(r.mapfile_interval, Some(60));
        assert_eq!(
            (r.wait_reconnect, r.max_reconnects, r.read_timeout),
            (Some(120), Some(5), Some(7))
        );
        assert!(r.reconnect_by_link);
        assert_eq!(r.native_only().len(), 19);

        // --wait-reconnect alone takes the default and leaves the next
        // argument a positional.
        let Ok(Command::Image(a)) = p(&["image", "--wait-reconnect", "a", "b", "c"]) else {
            panic!("did not parse");
        };
        assert_eq!(a.run.wait_reconnect, Some(DEFAULT_WAIT_RECONNECT));
        assert_eq!(a.source, PathBuf::from("a"));
        assert_eq!((a.run.max_reconnects, a.run.read_timeout), (None, None));
        assert!(err(&["image", "a", "b", "c", "--wait-reconnect=0"]).contains("between 1 and"));
        assert!(err(&["image", "a", "b", "c", "--wait-reconnect=x"]).contains("not a non-negative"));
        assert!(err(&["image", "a", "b", "c", "--read-timeout=0"]).contains("between 1 and 3600"));
        assert!(err(&["image", "a", "b", "c", "--read-timeout=3601"]).contains("between 1 and"));
        assert!(err(&["image", "a", "b", "c", "--read-timeout"]).contains("needs a value"));
        assert!(err(&["image", "a", "b", "c", "--max-reconnects=3"])
            .contains("--max-reconnects only with --wait-reconnect"));
        assert!(err(&["image", "a", "b", "c", "--reconnect-by-link"])
            .contains("--reconnect-by-link only with --wait-reconnect"));
        assert!(err(&[
            "image",
            "a",
            "b",
            "c",
            "--wait-reconnect",
            "--max-reconnects=0"
        ])
        .contains("at least 1"));
        assert!(err(&[
            "image",
            "a",
            "b",
            "c",
            "--engine=ddrescue",
            "--wait-reconnect",
            "--read-timeout=5"
        ])
        .contains("--wait-reconnect, --read-timeout only with --engine native"));

        let Ok(Command::Image(a)) = p(&["image", "a", "b", "c", "--engine", "ddrescue"]) else {
            panic!("did not parse");
        };
        assert_eq!(a.run.engine, ImageEngine::Ddrescue);
        assert!(
            err(&["image", "a", "b", "c", "--engine=ddrescue", "--reverse"])
                .contains("--reverse only with --engine native")
        );
        assert!(err(&["image", "a", "b", "c", "--engine=dd"]).contains("unknown --engine"));
        assert!(err(&["image", "a", "b", "c", "--skip-size=,"]).contains("--skip-size needs"));
        assert!(err(&["image", "a", "b", "c", "--sector-size=1000"]).contains("power of two"));
        assert!(err(&["image", "a", "b", "--map", "m", "c"]).contains("too many arguments"));
        assert!(err(&["image", "--dry-run", "a", "b"]).contains("missing <MAPFILE>"));
        assert!(err(&["image", "--dry-run", "a", "b", "c", "--force"]).contains("unknown option"));
        assert!(err(&["image", "--dry-run", "a", "b", "c", "--case-log"]).contains("needs a value"));
        assert!(err(&["image", "a", "b", "c", "--reverse=1"]).contains("takes no value"));
    }

    #[test]
    fn parses_nand() {
        assert_eq!(
            p(&["nand", "reconstruct", "d.raw", "d.meta", "-o", "out.img"]),
            Ok(Command::NandReconstruct(ReconstructArgs {
                dump: "d.raw".into(),
                metadata: "d.meta".into(),
                out: "out.img".into(),
                descramble: DescrambleMode::None,
                mapping: MappingMode::Ftl,
                interleave: InterleaveMode::ChipFirst,
                json: false,
            }))
        );
        assert_eq!(
            p(&[
                "nand",
                "reconstruct",
                "--descramble=page-in-block-estimate",
                "--mapping",
                "static",
                "--interleave",
                "plane-first",
                "--json",
                "d.raw",
                "d.meta",
                "--output=o"
            ]),
            Ok(Command::NandReconstruct(ReconstructArgs {
                dump: "d.raw".into(),
                metadata: "d.meta".into(),
                out: "o".into(),
                descramble: DescrambleMode::PageInBlockEstimate,
                mapping: MappingMode::Static,
                interleave: InterleaveMode::PlaneFirst,
                json: true,
            }))
        );
        assert_eq!(
            p(&["nand", "synth", "--seed", "0x2a", "-o", "demo"]),
            Ok(Command::NandSynth(SynthArgs {
                seed: 42,
                out: "demo".into()
            }))
        );
        assert!(err(&["nand"]).contains("missing subcommand"));
        assert!(err(&["nand", "reconstruct", "d", "m"]).contains("missing -o"));
        assert!(err(&["nand", "reconstruct", "d", "-o", "x"]).contains("missing <METADATA>"));
        assert!(err(&[
            "nand",
            "reconstruct",
            "d",
            "m",
            "-o",
            "x",
            "--descramble",
            "xor"
        ])
        .contains("unknown --descramble"));
        assert!(err(&[
            "nand",
            "reconstruct",
            "d",
            "m",
            "-o",
            "x",
            "--mapping",
            "dftl"
        ])
        .contains("unknown --mapping"));
        assert!(err(&["nand", "synth", "-o", "x"]).contains("missing --seed"));
        assert!(err(&["nand", "synth", "--seed", "1", "-o", "x", "extra"]).contains("too many"));
        assert!(
            err(&["nand", "synth", "--seed", "1", "-o", "x", "--json"]).contains("unknown option")
        );
        assert!(err(&["nand", "synth", "--seed", "x1", "-o", "x"]).contains("--seed"));
    }

    #[test]
    fn help_lists_every_command() {
        for c in [
            "identify",
            "logs",
            "map stats",
            "map check",
            "image",
            "nand reconstruct",
            "nand synth",
            "--dry-run",
            "--allow-unverified-placement",
            "inspect",
            "convert",
            "hash",
            "verify",
            "redumper import",
            "--to raw",
            "dsr init",
            "dsr verify",
            "dsr repair",
            "ecc create",
            "ecc augment",
            "ecc verify",
            "ecc repair",
            "ecc info",
            "--project",
            "master",
            "--wait-reconnect[=S]",
            "--max-reconnects N",
            "--reconnect-by-link",
            "--read-timeout S",
            "diagnose",
            "firmware hash-package",
            "db validate",
            "burn <DEVICE>",
            "write-image <IMAGE>",
            "archive check <LIB>",
            "alert test",
            "loader list",
            "service enable",
        ] {
            assert!(HELP.contains(c), "{c}");
        }
        assert_eq!(p(&["map", "stats", "--help"]), Ok(Command::Help));
        assert_eq!(p(&["nand", "-h"]), Ok(Command::Help));
    }
}
