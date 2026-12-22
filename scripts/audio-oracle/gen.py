#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Authors two BIN/CUE audio images with known PCM and metadata.

plain: 3 tracks, no gaps, CATALOG, ISRCs, CD-TEXT.
gaps:  hidden track one audio (track 1 INDEX 00 at 0, INDEX 01 at 1 s), INDEX 00
       pregaps on tracks 2 and 3, INDEX 02 in track 2, FLAGS PRE on track 3.
expected.json holds what drivesalvage should report.
"""
import json, math, struct, sys, random

W = sys.argv[1]

def pcm(sectors, seed):
    r = random.Random(seed)
    out = bytearray()
    n = sectors * 588
    f1, f2 = 220 + seed * 37, 330 + seed * 11
    for i in range(n):
        l = int(9000 * math.sin(2 * math.pi * f1 * i / 44100)) + r.randint(-600, 600)
        rr = int(7000 * math.sin(2 * math.pi * f2 * i / 44100)) + r.randint(-600, 600)
        out += struct.pack('<hh', l, rr)
    return bytes(out)

def msf(l):
    return '%02d:%02d:%02d' % (l // 4500, l // 75 % 60, l % 75)

expected = {}

# plain
lens = [900, 1200, 700]
data = b''.join(pcm(n, s + 1) for s, n in enumerate(lens))
open(f'{W}/plain.bin', 'wb').write(data)
isrc = ['USRC17607839', 'GBAYE0000351', 'FRZ039800212']
cue = ['CATALOG 1234567890123', 'PERFORMER "Oracle Band"', 'TITLE "Oracle Album"',
       'FILE "plain.bin" BINARY']
at = 0
starts = []
for i, n in enumerate(lens):
    cue += [f'  TRACK {i+1:02d} AUDIO', f'    TITLE "Song {i+1}"', f'    ISRC {isrc[i]}',
            f'    INDEX 01 {msf(at)}']
    starts.append(at)
    at += n
open(f'{W}/plain.cue', 'w').write('\r\n'.join(cue) + '\r\n')
expected['plain'] = dict(starts=starts, leadout=at, mcn='1234567890123', isrc=isrc,
                         titles=['Song 1', 'Song 2', 'Song 3'], album='Oracle Album',
                         pregaps=[None, None, None], htoa=0, index2={}, pre=[False] * 3)

# gaps (one file; positions relative to it)
htoa, t1, g2, t2, g3, t3 = 75, 800, 150, 1100, 113, 600
data = pcm(htoa + t1, 4) + pcm(g2 + t2, 5) + pcm(g3 + t3, 6)
open(f'{W}/gaps.bin', 'wb').write(data)
p2 = htoa + t1
s2 = p2 + g2
p3 = s2 + t2
s3 = p3 + g3
cue = ['FILE "gaps.bin" BINARY',
       '  TRACK 01 AUDIO', '    INDEX 00 00:00:00', f'    INDEX 01 {msf(htoa)}',
       '  TRACK 02 AUDIO', '    ISRC GBAYE0000351', f'    INDEX 00 {msf(p2)}', f'    INDEX 01 {msf(s2)}',
       f'    INDEX 02 {msf(s2 + 400)}',
       '  TRACK 03 AUDIO', '    FLAGS PRE', f'    INDEX 00 {msf(p3)}', f'    INDEX 01 {msf(s3)}']
open(f'{W}/gaps.cue', 'w').write('\r\n'.join(cue) + '\r\n')
expected['gaps'] = dict(starts=[htoa, s2, s3], leadout=len(data) // 2352, mcn=None,
                        isrc=[None, 'GBAYE0000351', None], titles=None, album=None,
                        pregaps=[0, p2, p3], htoa=htoa, index2={'2': s2 + 400},
                        pre=[False, False, True])
json.dump(expected, open(f'{W}/expected.json', 'w'), indent=1)
