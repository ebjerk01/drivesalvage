#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compares drivesalvage rips with the source BIN and with cdparanoia.

compare.py W DISC                 full comparison
compare.py W DISC offset N        the --offset N image against the source
"""
import glob, json, os, subprocess, sys

W, disc = sys.argv[1], sys.argv[2]
src = open(f'{W}/{disc}.bin', 'rb').read()
exp = json.load(open(f'{W}/expected.json'))[disc]
bad = []

def wav_pcm(p):
    b = open(p, 'rb').read()
    i = b.find(b'data')
    n = int.from_bytes(b[i + 4:i + 8], 'little')
    return b[i + 8:i + 8 + n]

def flac_pcm(p):
    return subprocess.run(['flac', '-d', '-s', '-c', '--force-raw-format', '--endian=little',
                           '--sign=signed', p], capture_output=True, check=True).stdout

def check(what, got, want):
    if got != want:
        n = min(len(got), len(want))
        first = next((i for i in range(n) if got[i] != want[i]), n)
        bad.append(f'{what}: differs (len {len(got)} vs {len(want)}, first byte {first})')
    else:
        print(f'  ok {what} ({len(got)} bytes)')

if len(sys.argv) > 3:
    off = int(sys.argv[4])
    img = wav_pcm(f'{W}/rip-{disc}-off{off}/disc.wav')
    k = abs(off) * 4
    if off > 0:
        check(f'offset {off}', img[:-k], src[k:])
        tail = img[-k:]
    else:
        check(f'offset {off}', img[k:], src[:-k])
        tail = img[:k]
    if any(tail):
        bad.append(f'offset {off}: edge samples are not silence')
    for b in bad:
        print('  BAD', b)
    sys.exit(1 if bad else 0)

info = json.load(open(f'{W}/{disc}.info.json'))['disc']
# CDEmu (libMirage 3.2.5) presents neither cue FLAGS PRE nor INDEX 02+ (TOC
# control 0, Q index 01 after the INDEX 02 position; cdrdao read-toc agrees):
# those are checked by the in-process tests only.
exp['pre'] = [False] * len(exp['pre'])
exp['index2'] = {}
starts = [t['start'] for t in info['tracks']]
if starts != exp['starts']:
    bad.append(f'starts {starts} != {exp["starts"]}')
if info['leadout'] != exp['leadout']:
    bad.append(f'leadout {info["leadout"]} != {exp["leadout"]}')
if info.get('mcn') != exp['mcn']:
    bad.append(f'mcn {info.get("mcn")} != {exp["mcn"]}')
isrc = [t.get('isrc') for t in info['tracks']]
if isrc != exp['isrc']:
    bad.append(f'isrc {isrc} != {exp["isrc"]}')
if exp['titles'] and [t.get('title') for t in info['tracks']] != exp['titles']:
    bad.append(f'titles {[t.get("title") for t in info["tracks"]]} (CD-TEXT)')
if exp['album'] and info.get('title') != exp['album']:
    bad.append(f'album {info.get("title")}')
pre = [t['pre_emphasis'] for t in info['tracks']]
if pre != exp['pre']:
    bad.append(f'pre-emphasis {pre} != {exp["pre"]}')
if info['htoa_sectors'] != exp['htoa']:
    bad.append(f'htoa {info["htoa_sectors"]} != {exp["htoa"]}')
pg = [t.get('pregap_start') for t in info['tracks']]
if pg[1:] != exp['pregaps'][1:]:
    bad.append(f'pregaps (info) {pg} != {exp["pregaps"]}')

edges = starts + [exp['leadout']]
for mode, ext, dec in [('paranoid', 'flac', flac_pcm), ('burst', 'flac', flac_pcm),
                       ('wav', 'wav', wav_pcm)]:
    d = f'{W}/rip-{disc}-{mode}'
    rep = json.load(open(f'{d}/disc.json'))
    if rep['status'] != 'ok':
        bad.append(f'{mode}: status {rep["status"]}')
    check(f'{mode} image', dec(f'{d}/disc.{ext}'), src)
    for i, t in enumerate(rep['tracks']):
        a, b = edges[i] * 2352, edges[i + 1] * 2352
        check(f'{mode} track {t["number"]}', dec(f'{d}/{t["file"]}'), src[a:b])
    h = rep.get('htoa')
    if exp['htoa']:
        if not h or not h.get('file'):
            bad.append(f'{mode}: no HTOA file')
        else:
            check(f'{mode} HTOA', dec(f'{d}/{h["file"]}'), src[:exp['htoa'] * 2352])
    # Pregaps and indexes as the rip settled them.
    rpg = [t.get('pregap_start') for t in rep['disc']['tracks']]
    if rpg[1:] != exp['pregaps'][1:]:
        bad.append(f'{mode}: pregaps {rpg} != {exp["pregaps"]}')
    for n, l in exp['index2'].items():
        ix = rep['disc']['tracks'][int(n) - 1]['indexes']
        if [2, l] not in ix:
            bad.append(f'{mode}: index 02 of track {n}: {ix} (want {l})')
    cue = open(f'{d}/disc.cue', encoding='latin-1').read()
    for want in (['CATALOG ' + exp['mcn']] if exp['mcn'] else []) + \
            ['ISRC ' + i for i in exp['isrc'] if i] + (['FLAGS PRE'] if any(exp['pre']) else []):
        if want not in cue:
            bad.append(f'{mode}: cue lacks {want}')

# cdparanoia (track 1 index 01 to the lead-out; per track like ours).
cdp = f'{W}/cdp-{disc}'
if os.path.exists(f'{cdp}/all.raw'):
    check('cdparanoia all vs source', open(f'{cdp}/all.raw', 'rb').read(), src[starts[0] * 2352:])
else:
    bad.append('cdparanoia all.raw missing')
ours = sorted(glob.glob(f'{W}/rip-{disc}-wav/[0-9][0-9] - *.wav'))
ours = [p for p in ours if not os.path.basename(p).startswith('00 ')]
theirs = sorted(glob.glob(f'{cdp}/track*.cdda.wav'))
if theirs and theirs[0].endswith('track00.cdda.wav'):
    h = glob.glob(f'{W}/rip-{disc}-wav/00 - *.wav')
    check('ours HTOA vs cdparanoia track00', wav_pcm(h[0]) if h else b'', wav_pcm(theirs[0]))
    theirs = theirs[1:]
if len(theirs) != len(ours):
    bad.append(f'cdparanoia tracks {len(theirs)} vs ours {len(ours)}')
for a, b in zip(ours, theirs):
    check(f'ours {os.path.basename(a)} vs cdparanoia {os.path.basename(b)}', wav_pcm(a), wav_pcm(b))
for b in bad:
    print('  BAD', b)
sys.exit(1 if bad else 0)
