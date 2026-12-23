#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Media repair oracle (docs/SALVAGE.md, "One file"): make test clips with
# FFmpeg (synthetic test patterns, H.264 / H.265 / AAC / PCM, MP4 / MOV /
# fragmented / TS / M2TS / AVI / WAV / AIFF), damage them (cut off, holes
# with a mapfile, lost moov), repair them with `drivesalvage salvage`, and
# check the copies by decoding them with FFmpeg as a black box.
#
#   DS=target/release/drivesalvage scripts/media-oracle.sh [WORKDIR]
#
# Needs ffmpeg/ffprobe with libx264, libx265 and the native AAC encoder.
# Exit status: number of failed cases (0: all passed).
set -uo pipefail
DS=${DS:-target/debug/drivesalvage}
W=${1:-$(mktemp -d)}
mkdir -p "$W"
cd "$W" || exit 99
FF=(ffmpeg -nostdin -hide_banner -loglevel error -y)
fail=0
pass=0

note() { printf '%-44s %s\n' "$1" "$2"; }

# make NAME DURATION SEED CODEC-ARGS... -- OUTPUT-ARGS...
clip() {
  local out=$1 dur=$2 src=$3; shift 3
  "${FF[@]}" -f lavfi -i "$src=size=320x240:rate=25:duration=$dur" \
    -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=$dur" \
    -ac 2 "$@" "$out"
}

frames() { # video frames ffprobe counts by decoding
  ffprobe -v error -count_frames -select_streams v:0 \
    -show_entries stream=nb_read_frames -of csv=p=0 "$1" 2>/dev/null | head -1
}
dur() { ffprobe -v error -show_entries format=duration -of csv=p=0 "$1" 2>/dev/null; }
decodes_clean() { # no error lines while decoding every stream
  [[ -z "$(ffmpeg -nostdin -v error -i "$1" -f null - 2>&1)" ]]
}

# hole FILE START LEN -> FILE.map (ddrescue mapfile) and the bytes zeroed
hole() {
  local f=$1 a=$2 n=$3 size
  size=$(stat -c %s "$f")
  dd if=/dev/zero of="$f" bs=1 seek="$a" count="$n" conv=notrunc status=none
  {
    printf '# Mapfile\n0x0 +\n'
    (( a > 0 )) && printf '0x%X 0x%X +\n' 0 "$a"
    printf '0x%X 0x%X -\n' "$a" "$n"
    (( size > a + n )) && printf '0x%X 0x%X +\n' $((a + n)) $((size - a - n))
  } >"$f.map"
}

# check CASE OUT MIN-SECONDS [MIN-FRAMES]
check() {
  local c=$1 o=$2 mins=$3 minf=${4:-0} d f
  if [[ ! -s $o ]]; then note "$c" "FAIL (no output)"; fail=$((fail + 1)); return; fi
  d=$(dur "$o"); f=$(frames "$o")
  if decodes_clean "$o" && awk -v d="${d:-0}" -v m="$mins" 'BEGIN{exit !(d+0 >= m)}' \
    && { [[ $minf == 0 ]] || (( ${f:-0} >= minf )); }; then
    note "$c" "ok   (decodes clean, ${d:-?} s, ${f:-?} frames)"; pass=$((pass + 1))
  else
    note "$c" "FAIL (duration ${d:-?} s, frames ${f:-?}, errors: $(ffmpeg -nostdin -v error -i "$o" -f null - 2>&1 | head -2 | tr '\n' ' '))"
    fail=$((fail + 1))
  fi
}

run() { "$DS" salvage "$@" --no-verify --progress none --force >/dev/null 2>"$W/last.err"; }

H264=(-c:v libx264 -preset veryfast -g 25 -bf 0 -pix_fmt yuv420p -c:a aac -b:a 128k)
H264B=(-c:v libx264 -preset veryfast -g 25 -pix_fmt yuv420p -c:a aac -b:a 128k)
H265=(-c:v libx265 -preset veryfast -x265-params log-level=error:keyint=25:bframes=0 -tag:v hvc1 -pix_fmt yuv420p -c:a aac)

# --- MP4 / MOV ---
clip ref264.mp4 4 testsrc "${H264[@]}"
clip cam264.mp4 8 testsrc2 "${H264[@]}"
clip refb.mp4 4 testsrc "${H264B[@]}"
clip camb.mp4 8 testsrc2 "${H264B[@]}"
clip ref265.mov 4 testsrc "${H265[@]}"
clip cam265.mov 8 testsrc2 "${H265[@]}"
clip fast.mp4 8 testsrc2 "${H264[@]}" -movflags +faststart
clip frag.mp4 8 testsrc2 "${H264[@]}" -movflags frag_keyframe+empty_moov+default_base_moof
clip reffrag.mp4 4 testsrc "${H264[@]}" -movflags frag_keyframe+empty_moov+default_base_moof
"${FF[@]}" -f lavfi -i "sine=frequency=330:sample_rate=44100:duration=8" -c:a aac memo.m4a
"${FF[@]}" -f lavfi -i "sine=frequency=330:sample_rate=44100:duration=4" -c:a aac refmemo.m4a

# Cut off at 60 %: the moov at the end is gone; rebuild with the reference.
for p in "cam264.mp4 ref264.mp4 4" "camb.mp4 refb.mp4 4" "cam265.mov ref265.mov 4" "memo.m4a refmemo.m4a 4"; do
  set -- $p
  s=$(stat -c %s "$1")
  head -c $((s * 60 / 100)) "$1" >"cut-$1"
  run "cut-$1" -o "fixed-$1" --reference "$2"
  check "cut-off $1 (moov rebuilt)" "fixed-$1" "$3"
done
# Without a reference: nothing to write, exit 1.
if "$DS" salvage cut-cam264.mp4 -o noref.mp4 --no-verify --progress none --force >/dev/null 2>&1; then
  note "cut-off without reference" "FAIL (exit 0)"; fail=$((fail + 1))
else note "cut-off without reference" "ok   (exit 1, asks for --reference)"; pass=$((pass + 1)); fi

# Holes in the media data with a mapfile (moov intact): sample map.
for f in cam264.mp4 camb.mp4 cam265.mov fast.mp4; do
  cp "$f" "holes-$f"
  s=$(stat -c %s "$f")
  hole "holes-$f" $((s / 3)) 20000
  run "holes-$f" -o "fixed-holes-$f" --map "holes-$f.map"
  check "holes in $f (sample map)" "fixed-holes-$f" 6
done
# Faststart file cut off: the moov survives, the tail samples are gone.
s=$(stat -c %s fast.mp4); head -c $((s * 70 / 100)) fast.mp4 >cut-fast.mp4
run cut-fast.mp4 -o fixed-cut-fast.mp4
check "cut-off faststart (sample map)" fixed-cut-fast.mp4 5
# Fragmented: cut and a hole; every complete fragment joined.
s=$(stat -c %s frag.mp4); head -c $((s * 80 / 100)) frag.mp4 >cut-frag.mp4
hole cut-frag.mp4 $((s / 3)) 20000
run cut-frag.mp4 -o fixed-frag.mp4 --map cut-frag.mp4.map
check "fragmented, cut + hole" fixed-frag.mp4 4
# Fragmented with the moov lost: the reference's tracks.
cp frag.mp4 nomoov-frag.mp4
hole nomoov-frag.mp4 0 2000
run nomoov-frag.mp4 -o fixed-nomoov-frag.mp4 --map nomoov-frag.mp4.map --reference reffrag.mp4
check "fragmented, moov lost (reference)" fixed-nomoov-frag.mp4 6.5

# --- WAV / AIFF ---
"${FF[@]}" -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=10" -ac 2 -c:a pcm_s16le a.wav
"${FF[@]}" -f lavfi -i "sine=frequency=440:sample_rate=44100:duration=10" -ac 2 -c:a pcm_s16be a.aiff
for f in a.wav a.aiff; do
  s=$(stat -c %s $f); head -c $((s / 2 + 1)) $f >"cut-$f"
  # A recorder that died writes zero sizes.
  if [[ $f == a.wav ]]; then printf '\0\0\0\0' | dd of=cut-a.wav bs=1 seek=4 conv=notrunc status=none; fi
  hole "cut-$f" 100000 5000
  run "cut-$f" -o "fixed-$f" --map "cut-$f.map"
  check "cut-off $f (+hole as silence)" "fixed-$f" 4.9
done

# --- MPEG-TS / M2TS ---
clip a.ts 8 testsrc2 "${H264[@]}" -f mpegts
clip a.m2ts 8 testsrc2 "${H264[@]}" -f mpegts -mpegts_m2ts_mode 1
for f in a.ts a.m2ts; do
  cp $f "holes-$f"; s=$(stat -c %s $f)
  hole "holes-$f" $((s / 2 + 77)) 30000
  run "holes-$f" -o "fixed-$f" --map "holes-$f.map"
  check "holes in $f (intact packets)" "fixed-$f" 6.5
done

# --- AVI ---
clip a.avi 8 testsrc2 -c:v mpeg4 -g 25 -c:a pcm_s16le
cp a.avi holes-a.avi; s=$(stat -c %s a.avi)
hole holes-a.avi $((s / 2)) 30000
run holes-a.avi -o fixed-a.avi --map holes-a.avi.map
check "holes in a.avi (new index)" fixed-a.avi 6.5
head -c $((s * 70 / 100)) a.avi >cut-a.avi
run cut-a.avi -o fixed-cut-a.avi
check "cut-off a.avi (new index)" fixed-cut-a.avi 5

echo "media oracle: $pass passed, $fail failed (in $W)"
[[ ${KEEP:-0} == 1 ]] || rm -f -- *.mp4 *.mov *.m4a *.ts *.m2ts *.avi *.wav *.aiff *.map
exit $fail
