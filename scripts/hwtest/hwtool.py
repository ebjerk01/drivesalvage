#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Helpers of the hardware test kits (scripts/hwtest): known test content, JSON
look-ups and the result manifest. Standard library only.

  hwtool.py audio OUT_DIR [--minutes M] [--tracks N]
      Generated CD audio with a cue sheet (session1.cue): CATALOG, CD-TEXT,
      ISRCs, pregaps and an index 02. Deterministic: the same arguments give
      the same samples.
  hwtool.py files OUT_DIR [--mb N]
      Known files: PNG "photos", text and binary files, SHA256SUMS.
  hwtool.py get JSON_FILE KEY.PATH     a value from a JSON file ("" if absent)
  hwtool.py cut IMAGE BLOCK FIRST_LBA START_LBA COUNT OUT
      COUNT blocks of BLOCK bytes from START_LBA, of an image whose position 0
      is FIRST_LBA (a part of a user-data export, e.g. one session).
  hwtool.py checkfiles TRUTH_DIR GOT_DIR OUT.json
      Compares extracted files with the known ones (SHA256SUMS of TRUTH_DIR).
  hwtool.py step RESULT_DIR NAME EXIT MILLISECONDS LOG CMD...
      Appends a step to RESULT_DIR/steps.jsonl.
  hwtool.py kitfile RESULT_DIR KIND DATA_IMAGE DATA_START DATA_SECTORS
      Writes RESULT_DIR/kit.json, what the read-only kits compare with.
  hwtool.py summary RESULT_DIR PREFIX
      The key numbers of the PREFIX-* steps (read, audio, files, ECC,
      quality) as JSON on stdout.
  hwtool.py trend DIR      the summaries of every scratch step under DIR,
                           side by side (also written to DIR/trend.json)
  hwtool.py compare A.json B.json   two summaries side by side
  hwtool.py damagemap IMAGE SECTOR_SIZE OUT FIRST:COUNT...
      A ddrescue mapfile of IMAGE (positions in its first data file) with the
      sectors FIRST..FIRST+COUNT bad: replayed by a DSTEST drive (mock.sh).
  hwtool.py manifest RESULT_DIR KIT DEVICE_JSON OPTIONS_JSON
      Writes RESULT_DIR/manifest.json: kit, times, device, options, steps and
      every file with its size and SHA-256 (paths relative to RESULT_DIR).

Provenance: original code. PNG per the public PNG specification (RFC 2083),
WAV per the RIFF WAVE layout, cue sheet commands as in docs/FORMATS.md.
"""

import hashlib
import json
import math
import os
import struct
import sys
import time
import zlib

RATE = 44100


def rng(seed):
    """A 64-bit LCG (Knuth MMIX constants)."""
    z = seed & 0xFFFFFFFFFFFFFFFF
    while True:
        z = (z * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
        yield z >> 33


def wav_header(n):
    return (b"RIFF" + struct.pack("<I", 36 + n) + b"WAVEfmt "
            + struct.pack("<IHHIIHH", 16, 1, 2, RATE, RATE * 4, 4, 16)
            + b"data" + struct.pack("<I", n))


def track_pcm(i, sectors):
    """Track i: two tones (high byte) and noise (low byte), different per
    track, never silent and never periodic. Built with byte slices, so a
    30-minute disc takes seconds."""
    n = sectors * 588
    f1, f2 = 220.0 * (1 + i % 5), 331.0 + 17 * i
    second = bytearray()
    for k in range(RATE):
        t = k / RATE
        second += struct.pack("<hh", int(9000 * math.sin(2 * math.pi * f1 * t)),
                              int(9000 * math.sin(2 * math.pi * f2 * t)))
    out = bytearray((bytes(second) * (n // RATE + 1))[:n * 4])
    out[0::2] = hashlib.shake_256(b"drivesalvage hwtest track %d" % i).digest(n * 2)
    return bytes(out)


def msf(sectors):
    return "%02d:%02d:%02d" % (sectors // 4500, sectors // 75 % 60, sectors % 75)


def cmd_audio(out, minutes=30.0, tracks=6):
    os.makedirs(out, exist_ok=True)
    total = int(minutes * 60 * 75)
    per = max(total // tracks, 300)
    lines = [
        'REM COMMENT "drivesalvage hardware test kit"',
        "CATALOG 2000000000008",
        'TITLE "drivesalvage test disc"',
        'PERFORMER "drivesalvage"',
    ]
    info = []
    for i in range(1, tracks + 1):
        name = "track%02d.wav" % i
        # Track 2 on: a 2-second pregap stored in the file (index 00).
        pregap = 150 if i > 1 else 0
        pcm = track_pcm(i, per + pregap)
        with open(os.path.join(out, name), "wb") as f:
            f.write(wav_header(len(pcm)))
            f.write(pcm)
        lines.append('FILE "%s" WAVE' % name)
        lines.append("  TRACK %02d AUDIO" % i)
        lines.append('    TITLE "Test track %d"' % i)
        lines.append('    PERFORMER "drivesalvage"')
        if i % 2 == 1:
            lines.append("    ISRC ZZDST26%05d" % i)
        if pregap:
            lines.append("    INDEX 00 00:00:00")
        lines.append("    INDEX 01 %s" % msf(pregap))
        if i == 3:
            lines.append("    INDEX 02 %s" % msf(pregap + per // 2))
        info.append({"track": i, "file": name, "sectors": per + pregap,
                     "pregap": pregap, "sha256": hashlib.sha256(pcm).hexdigest()})
    with open(os.path.join(out, "session1.cue"), "w") as f:
        f.write("\n".join(lines) + "\n")
    with open(os.path.join(out, "audio.json"), "w") as f:
        json.dump({"tracks": info, "catalog": "2000000000008"}, f, indent=1)


def png(w, h, seed):
    r = rng(seed)
    raw = bytearray()
    for y in range(h):
        raw.append(0)
        for x in range(w):
            n = next(r)
            raw += bytes(((x * 255 // w) ^ (n & 15), (y * 255 // h) ^ (n >> 4 & 15), n >> 8 & 255))

    def chunk(kind, data):
        c = kind + data
        return struct.pack(">I", len(data)) + c + struct.pack(">I", zlib.crc32(c) & 0xFFFFFFFF)

    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(bytes(raw), 6)) + chunk(b"IEND", b""))


def cmd_files(out, mb=20):
    os.makedirs(os.path.join(out, "photos"), exist_ok=True)
    os.makedirs(os.path.join(out, "docs"), exist_ok=True)
    os.makedirs(os.path.join(out, "data"), exist_ok=True)
    for i in range(8):
        with open(os.path.join(out, "photos", "photo%02d.png" % i), "wb") as f:
            f.write(png(640, 480, 50 + i))
    for i in range(5):
        with open(os.path.join(out, "docs", "note%d.txt" % i), "w") as f:
            for k in range(2000):
                f.write("drivesalvage test file %d, line %d\n" % (i, k))
    # Binary files fill the rest, in 4 MiB pieces.
    left = mb * 1024 * 1024
    k = 0
    while left > 0:
        n = min(left, 4 * 1024 * 1024)
        with open(os.path.join(out, "data", "blob%03d.bin" % k), "wb") as f:
            f.write(hashlib.shake_256(b"drivesalvage hwtest blob %d" % k).digest(n))
        left -= n
        k += 1
    sums = []
    for root, _, files in os.walk(out):
        for name in sorted(files):
            p = os.path.join(root, name)
            rel = os.path.relpath(p, out)
            if rel == "SHA256SUMS":
                continue
            sums.append("%s  %s" % (sha256(p), rel))
    with open(os.path.join(out, "SHA256SUMS"), "w") as f:
        f.write("\n".join(sorted(sums, key=lambda s: s[66:])) + "\n")


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def cmd_get(path, key):
    try:
        with open(path) as f:
            text = f.read()
        # A --progress jsonl stream: the last line.
        try:
            v = json.loads(text)
        except ValueError:
            v = json.loads(text.strip().splitlines()[-1])
    except (OSError, ValueError, IndexError):
        print("")
        return
    for k in key.split("."):
        if isinstance(v, dict):
            v = v.get(k)
        elif isinstance(v, list) and k.isdigit() and int(k) < len(v):
            v = v[int(k)]
        else:
            v = None
    print("" if v is None else (json.dumps(v) if isinstance(v, (dict, list)) else v))


def cmd_cut(img, block, first, start, count, out):
    """COUNT blocks of BLOCK bytes from START_LBA of an image whose position 0
    is FIRST_LBA (e.g. a user-data export)."""
    block, first, start, count = int(block), int(first), int(start), int(count)
    with open(img, "rb") as f, open(out, "xb") as o:
        f.seek((start - first) * block)
        data = f.read(count * block)
        if len(data) < count * block:
            raise SystemExit("cut: the image ends early")
        o.write(data)


def cmd_checkfiles(truth, got, out):
    res = {"intact": [], "differ": [], "missing": []}
    with open(os.path.join(truth, "SHA256SUMS")) as f:
        for line in f:
            if not line.strip():
                continue
            digest, rel = line.rstrip("\n").split("  ", 1)
            p = os.path.join(got, rel)
            if not os.path.isfile(p):
                res["missing"].append(rel)
            elif sha256(p) == digest:
                res["intact"].append(rel)
            else:
                res["differ"].append(rel)
    res["summary"] = {k: len(v) for k, v in res.items()}
    with open(out, "w") as f:
        json.dump(res, f, indent=1)
    s = res["summary"]
    print("files: %d intact, %d differ, %d missing" % (s["intact"], s["differ"], s["missing"]))
    sys.exit(0 if not res["differ"] and not res["missing"] else 1)


def cmd_step(result, name, code, millis, log, *cmd):
    with open(os.path.join(result, "steps.jsonl"), "a") as f:
        f.write(json.dumps({"step": name, "exit": int(code), "seconds": int(millis) / 1000,
                            "log": log, "command": list(cmd)}) + "\n")


def cmd_kitfile(result, kind, data_image, data_start, data_sectors):
    with open(os.path.join(result, "kit.json"), "w") as f:
        json.dump({"kind": kind, "truth": "truth", "data_image": data_image,
                   "data_start": int(data_start), "data_sectors": int(data_sectors)}, f, indent=1)


def load_json(path):
    """A --json output: one document, or the last line of a JSON lines stream."""
    try:
        with open(path) as f:
            text = f.read()
        try:
            return json.loads(text)
        except ValueError:
            return json.loads(text.strip().splitlines()[-1])
    except (OSError, ValueError, IndexError):
        return None


def find(v, key):
    """The first value of KEY anywhere in v (depth first), or None."""
    if isinstance(v, dict):
        if key in v:
            return v[key]
        for x in v.values():
            r = find(x, key)
            if r is not None:
                return r
    elif isinstance(v, list):
        for x in v:
            r = find(x, key)
            if r is not None:
                return r
    return None


def pick(doc, key):
    """KEY: a name found anywhere, or a dotted path under "result"."""
    if "." not in key:
        return find(doc, key)
    v = doc.get("result") if isinstance(doc, dict) else None
    for k in key.split("."):
        v = v.get(k) if isinstance(v, dict) else None
    return round(v, 2) if isinstance(v, float) else v


# What a summary takes from each step's output.
PICK = {
    "merge": ["sectors", "verified", "agreed", "repaired", "searched", "best_guess", "no_data"],
    "audio-compare": ["identical", "shift_samples", "compared_samples", "mismatched_samples"],
    "rip-compare": ["identical", "shift_samples", "compared_samples", "mismatched_samples"],
    "ecc-verify": ["data.good", "data.damaged", "data.missing"],
    "ecc-repair": ["status", "repaired_blocks", "unrepaired_blocks", "digest_ok"],
    "quality": ["method", "verdict.level", "total.c2_sectors", "total.retried_sectors",
                "total.unreadable_sectors", "total.speed_x"],
}


def cmd_summary(result, prefix):
    steps = {}
    p = os.path.join(result, "steps.jsonl")
    if os.path.exists(p):
        with open(p) as f:
            for line in f:
                s = json.loads(line)
                name = s["step"].rstrip("?")
                if name.startswith(prefix + "-"):
                    steps[name[len(prefix) + 1:]] = s
    out = {"prefix": prefix, "exits": {k: v["exit"] for k, v in steps.items()}}
    for part, keys in PICK.items():
        if part not in steps:
            continue
        doc = load_json(os.path.join(result, steps[part]["log"]))
        out[part] = {k: pick(doc, k) for k in keys if pick(doc, k) is not None}
    fc = load_json(os.path.join(result, prefix + "-files-check.json"))
    if fc:
        out["files"] = fc.get("summary")
    if "ecc-repaired-equal" in steps:
        out["ecc_repaired_exact"] = steps["ecc-repaired-equal"]["exit"] == 0
    step = load_json(os.path.join(result, "step.json"))
    if step:
        out.update(step)
    json.dump(out, sys.stdout, indent=1)
    print()


def flat(d, pre=""):
    r = {}
    for k, v in (d or {}).items():
        if k == "exits":
            continue
        if isinstance(v, dict):
            r.update(flat(v, pre + k + "."))
        else:
            r[pre + k] = v
    return r


def table(cols, names):
    keys = []
    for c in cols:
        for k in c:
            if k not in keys:
                keys.append(k)
    w = max([len(k) for k in keys] + [4])
    lines = ["%-*s  %s" % (w, "", "  ".join("%14s" % n[:14] for n in names))]
    for k in keys:
        lines.append("%-*s  %s" % (w, k, "  ".join("%14s" % str(c.get(k, "-"))[:14] for c in cols)))
    return "\n".join(lines)


def cmd_trend(d):
    rows = []
    for name in sorted(os.listdir(d)):
        s = load_json(os.path.join(d, name, "read-summary.json"))
        if s:
            rows.append((name, s))
    with open(os.path.join(d, "trend.json"), "w") as f:
        json.dump([s for _, s in rows], f, indent=1)
    print(table([flat(s) for _, s in rows], [n.split("-")[0] for n, _ in rows]))


def cmd_compare(a, b):
    sa, sb = load_json(a) or {}, load_json(b) or {}
    print(table([flat(sa), flat(sb)], [sa.get("prefix", "a"), sb.get("prefix", "b")]))


def cmd_damagemap(image, sector_size, out, *runs):
    size, ss = os.path.getsize(image), int(sector_size)
    bad = sorted((int(a) * ss, int(b) * ss) for a, b in (r.split(":") for r in runs))
    lines, pos = ["# Mapfile", "0x0 +"], 0
    for start, n in bad:
        if start > pos:
            lines.append("0x%x 0x%x +" % (pos, start - pos))
        lines.append("0x%x 0x%x -" % (start, n))
        pos = start + n
    if pos < size:
        lines.append("0x%x 0x%x +" % (pos, size - pos))
    with open(out, "w") as f:
        f.write("\n".join(lines) + "\n")


def cmd_manifest(result, kit, device_json, options_json):
    steps = []
    p = os.path.join(result, "steps.jsonl")
    if os.path.exists(p):
        with open(p) as f:
            steps = [json.loads(line) for line in f if line.strip()]
    files = []
    for root, _, names in os.walk(result):
        for name in sorted(names):
            fp = os.path.join(root, name)
            rel = os.path.relpath(fp, result)
            if rel in ("manifest.json",) or os.path.islink(fp):
                continue
            files.append({"path": rel, "bytes": os.path.getsize(fp), "sha256": sha256(fp)})
    m = {
        "kit": kit,
        "finished": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "device": json.loads(device_json or "{}"),
        "options": json.loads(options_json or "{}"),
        "steps": steps,
        "failed_steps": [s["step"] for s in steps if s["exit"] != 0 and not s["step"].endswith("?")],
        "files": sorted(files, key=lambda x: x["path"]),
    }
    with open(os.path.join(result, "manifest.json"), "w") as f:
        json.dump(m, f, indent=1)


def main(argv):
    if len(argv) < 2:
        raise SystemExit(__doc__)
    c, a = argv[1], argv[2:]
    opts = {}
    pos = []
    i = 0
    while i < len(a):
        if a[i].startswith("--") and c in ("audio", "files"):
            opts[a[i][2:]] = a[i + 1]
            i += 2
        else:
            pos.append(a[i])
            i += 1
    if c == "audio":
        cmd_audio(pos[0], float(opts.get("minutes", 30)), int(opts.get("tracks", 6)))
    elif c == "files":
        cmd_files(pos[0], int(opts.get("mb", 20)))
    elif c == "get":
        cmd_get(*pos)
    elif c == "cut":
        cmd_cut(*pos)
    elif c == "checkfiles":
        cmd_checkfiles(*pos)
    elif c == "step":
        cmd_step(*pos)
    elif c == "kitfile":
        cmd_kitfile(*pos)
    elif c == "summary":
        cmd_summary(*pos)
    elif c == "trend":
        cmd_trend(*pos)
    elif c == "compare":
        cmd_compare(*pos)
    elif c == "damagemap":
        cmd_damagemap(*pos)
    elif c == "manifest":
        cmd_manifest(*pos)
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    main(sys.argv)
