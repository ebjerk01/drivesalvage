// SPDX-License-Identifier: GPL-3.0-or-later
//! MPEG transport streams (`.ts`, `.mts`, `.m2ts`; AVCHD and Blu-ray use
//! 192-byte packets with a 4-byte time code prefix): packet resync after
//! damage, continuity counters, PCR time line, the streams of the program
//! map, and a copy with only the intact packets.
//!
//! Provenance: ISO/IEC 13818-1 (2.4.3.2 transport packet: sync byte 0x47,
//! transport_error_indicator, payload_unit_start_indicator, 13-bit PID,
//! adaptation_field_control, continuity_counter and its duplicate rule;
//! 2.4.3.4 adaptation field and PCR = base * 300 + extension at 27 MHz;
//! 2.4.4 PAT and PMT sections; Table 2-34 stream types). The 192-byte
//! packets with a 4-byte `TP_extra_header` are as described in public
//! AVCHD / BDAV write-ups. Original code; no demuxer source was read.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

use crate::bmff::TimeRange;
use crate::source::{Plan, ReadAt, Window};
use crate::{Details, Holes, MediaOutcome, UnitRange, Usable};

/// One elementary stream (or other PID).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PidInfo {
    /// PID.
    pub pid: u16,
    /// Stream type from the program map (0: not listed).
    pub stream_type: u8,
    /// What the stream is.
    pub kind: String,
    /// Intact packets.
    pub packets: u64,
    /// Continuity counter jumps (lost packets inside the stream).
    pub continuity_errors: u64,
}

/// Transport stream findings.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TsInfo {
    /// 188, 192 (M2TS) or 204 (with Reed-Solomon parity).
    pub packet_size: u32,
    /// Offset of the first packet.
    pub first_packet: u64,
    /// Intact packets.
    pub packets_intact: u64,
    /// Packets estimated lost in holes, sync losses and errors.
    pub packets_lost_estimate: u64,
    /// Times the sync was lost and found again.
    pub resyncs: u64,
    /// Packets with the transport error indicator set.
    pub transport_errors: u64,
    /// Continuity errors in all streams.
    pub continuity_errors: u64,
    /// Program numbers from the PAT.
    pub programs: Vec<u16>,
    /// Streams (at most 64).
    pub pids: Vec<PidInfo>,
    /// PCR span (seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<f64>,
    /// Damaged ranges on the PCR time line (seconds from the first PCR).
    pub damaged: Vec<TimeRange>,
}

fn stream_kind(t: u8) -> &'static str {
    match t {
        0x01 => "MPEG-1 video",
        0x02 => "MPEG-2 video",
        0x03 => "MPEG-1 audio",
        0x04 => "MPEG-2 audio",
        0x06 => "private data (subtitles or AC-3 in DVB)",
        0x0F => "AAC (ADTS)",
        0x10 => "MPEG-4 video",
        0x11 => "AAC (LATM)",
        0x15 => "metadata",
        0x1B => "H.264 video",
        0x24 => "H.265 video",
        0x80 => "LPCM audio (Blu-ray)",
        0x81 => "AC-3 audio",
        0x82 => "DTS audio",
        0x83 => "TrueHD audio",
        0x84 | 0xA1 => "E-AC-3 audio",
        0x85 | 0x86 | 0xA2 => "DTS-HD audio",
        0x90 => "PGS subtitles",
        0x91 => "IG menus",
        0x92 => "text subtitles",
        _ => "other",
    }
}

/// Packet size and first packet offset when `h` (the start of the file)
/// holds at least four packets in a row.
pub fn sniff(h: &[u8]) -> Option<(u32, u64)> {
    for size in [188usize, 192, 204] {
        let lead = if size == 192 { 4 } else { 0 };
        for o in 0..size.min(h.len()) {
            let ok = (0..4).all(|k| h.get(o + lead + k * size) == Some(&0x47));
            if ok {
                return Some((size as u32, o as u64));
            }
        }
    }
    None
}

struct Walk<'a> {
    w: Window<'a>,
    holes: &'a Holes,
    len: u64,
    size: u64,
    lead: u64,
}

impl Walk<'_> {
    fn sync_at(&mut self, p: u64) -> io::Result<bool> {
        let q = p + self.lead;
        if q >= self.len || self.holes.overlaps(q as usize, q as usize + 1) {
            return Ok(false);
        }
        Ok(self.w.get(q, 1)?.first() == Some(&0x47))
    }

    /// The next packet start at or after `from` with three syncs in a row
    /// (two at the end of the file).
    fn resync(&mut self, from: u64) -> io::Result<Option<u64>> {
        let mut p = from;
        while p + self.size <= self.len {
            let q = self.holes.skip(p as usize) as u64;
            if q != p {
                p = q;
                continue;
            }
            if self.sync_at(p)? {
                let need = if p + 3 * self.size <= self.len { 3 } else { 1 };
                let mut all = true;
                for k in 1..need {
                    all &= self.sync_at(p + k * self.size)?;
                }
                if all {
                    return Ok(Some(p));
                }
            }
            p += 1;
        }
        Ok(None)
    }
}

#[derive(Default)]
struct PidState {
    cc: Option<u8>,
    dup: bool,
    info: PidInfo,
    /// Serial of the PES packet being copied (None: waiting for a start).
    cur: Option<u64>,
    /// The current PES packet lost a packet.
    broken: bool,
    /// Damage seen: a video stream waits for a random access point.
    wait_rai: bool,
    /// The stream marks random access points.
    rai_seen: bool,
    /// Bytes still missing from a PES packet with a stated length.
    need: Option<u64>,
}

fn is_video(t: u8) -> bool {
    matches!(t, 0x01 | 0x02 | 0x10 | 0x1B | 0x24 | 0x42 | 0xEA)
}

/// Serial for packets that are always copied (PSI, null packets).
const ALWAYS: u64 = u64::MAX;
/// Packets held back while their PES packet is unresolved (memory bound).
const MAX_PENDING: usize = 1 << 21;

/// Copies whole PES packets only: the packets of a PES packet that lost one
/// (damage, a continuity error) are left out, so a decoder never sees a
/// half-filled picture or audio frame. Packets wait until the next start of
/// their stream shows whether the PES packet was complete.
#[derive(Default)]
struct Keeper {
    pending: VecDeque<(u64, u64, u16)>,
    /// serial -> (packets pending, verdict)
    serials: HashMap<u64, (u64, Option<bool>)>,
    next: u64,
    dropped: u64,
    kept: u64,
}

impl Keeper {
    fn push(&mut self, off: u64, serial: u64, pid: u16) {
        if serial != ALWAYS {
            self.serials.entry(serial).or_insert((0, None)).0 += 1;
        }
        self.pending.push_back((off, serial, pid));
    }

    fn resolve(&mut self, serial: u64, keep: bool) {
        if let Some(e) = self.serials.get_mut(&serial) {
            e.1 = Some(keep);
        }
    }

    fn flush(&mut self, plan: &mut Plan, size: u64, pids: &BTreeMap<u16, PidState>) {
        while let Some(&(off, s, pid)) = self.pending.front() {
            let keep = if s == ALWAYS {
                true
            } else {
                let over = self.pending.len() > MAX_PENDING;
                let Some(e) = self.serials.get_mut(&s) else {
                    self.pending.pop_front();
                    continue;
                };
                let k = match e.1 {
                    Some(k) => k,
                    // Too much held back: decide with what is known.
                    None if over => {
                        let k = pids.get(&pid).is_none_or(|st| !st.broken);
                        e.1 = Some(k);
                        k
                    }
                    None => break,
                };
                e.0 -= 1;
                if e.0 == 0 {
                    self.serials.remove(&s);
                }
                k
            };
            self.pending.pop_front();
            if keep {
                plan.copy(off, size);
                self.kept += 1;
            } else {
                self.dropped += 1;
            }
        }
    }
}

/// Damage hit every stream: the PES packets in progress are incomplete.
fn mark_loss(pids: &mut BTreeMap<u16, PidState>) {
    for s in pids.values_mut() {
        s.cc = None;
        if s.cur.is_some() {
            s.broken = true;
        }
        s.wait_rai = true;
    }
}

fn section(payload: &[u8]) -> Option<&[u8]> {
    let ptr = usize::from(*payload.first()?);
    let s = payload.get(1 + ptr..)?;
    let len = usize::from(u16::from_be_bytes([*s.get(1)?, *s.get(2)?]) & 0x0FFF);
    s.get(..(3 + len).min(s.len()))
}

/// Analyse and repair a transport stream.
pub(crate) fn repair(
    src: &dyn ReadAt,
    holes: &Holes,
    want_output: bool,
    cancel: Option<&AtomicBool>,
) -> io::Result<MediaOutcome> {
    let len = src.size();
    let mut o = MediaOutcome::new(Details::None);
    let mut info = TsInfo::default();
    let head = crate::source::read_vec(src, 0, 4096)?;
    let first = match sniff(&head) {
        Some(x) if !holes.overlaps(0, 4 * x.0 as usize) => Some(x),
        _ => {
            // Damaged start: try each size from the first rescued byte.
            let mut found = None;
            for size in [188u64, 192, 204] {
                let mut wk = Walk {
                    w: Window::new(src, 1 << 20),
                    holes,
                    len,
                    size,
                    lead: if size == 192 { 4 } else { 0 },
                };
                if let Some(p) = wk.resync(0)? {
                    if found.is_none_or(|(_, q)| p < q) {
                        found = Some((size as u32, p));
                    }
                }
            }
            found
        }
    };
    let Some((size, start)) = first else {
        o.summary = "MPEG transport stream: no packets found".into();
        o.details = Details::MpegTs(info);
        return Ok(o);
    };
    info.packet_size = size;
    info.first_packet = start;
    let size64 = u64::from(size);
    let mut wk = Walk {
        w: Window::new(src, 4 << 20),
        holes,
        len,
        size: size64,
        lead: if size == 192 { 4 } else { 0 },
    };
    let mut pids: BTreeMap<u16, PidState> = BTreeMap::new();
    let mut pmt_pids: Vec<u16> = Vec::new();
    let mut types: BTreeMap<u16, u8> = BTreeMap::new();
    let mut pcr_pid: Option<u16> = None;
    // (packet index, pcr in 27 MHz ticks, unwrapped)
    let mut pcrs: Vec<(u64, u64)> = Vec::new();
    let mut last_pcr: Option<u64> = None;
    let mut wraps = 0u64;
    let mut plan = Plan::default();
    let mut keeper = Keeper::default();
    // Packet index ranges lost.
    let mut lost: Vec<UnitRange> = Vec::new();
    let mut idx = 0u64;
    let mut p = start;
    if start > 0 && holes.overlaps(0, start as usize) {
        let k = start.div_ceil(size64);
        lost.push(UnitRange { first: 0, end: k });
        idx = k;
    }
    let mut steps = 0u64;
    while p + size64 <= len {
        steps += 1;
        if steps.is_multiple_of(65536) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let intact = !holes.overlaps(p as usize, (p + size64) as usize) && wk.sync_at(p)?;
        if !intact {
            let Some(q) = wk.resync(p + 1)? else {
                let k = (len - p).div_ceil(size64);
                lost.push(UnitRange {
                    first: idx,
                    end: idx + k,
                });
                idx += k;
                p = len;
                mark_loss(&mut pids);
                break;
            };
            let k = (q - p).div_ceil(size64).max(1);
            lost.push(UnitRange {
                first: idx,
                end: idx + k,
            });
            idx += k;
            if (q - p) % size64 != 0 || !holes.overlaps(p as usize, q as usize) {
                info.resyncs += 1;
            }
            // Continuity is broken across the gap.
            mark_loss(&mut pids);
            p = q;
            continue;
        }
        let pk = wk.w.get(p + wk.lead, 188)?.to_vec();
        if pk.len() < 188 {
            break;
        }
        let tei = pk[1] & 0x80 != 0;
        let pusi = pk[1] & 0x40 != 0;
        let pid = u16::from_be_bytes([pk[1] & 0x1F, pk[2]]);
        let afc = (pk[3] >> 4) & 3;
        let cc = pk[3] & 15;
        if tei {
            info.transport_errors += 1;
            mark_loss(&mut pids);
            lost.push(UnitRange {
                first: idx,
                end: idx + 1,
            });
            idx += 1;
            p += size64;
            continue;
        }
        let mut pay = 4usize;
        let mut discontinuity = false;
        let mut rai = false;
        if afc & 2 != 0 {
            let al = usize::from(pk[4]);
            pay = 5 + al;
            if al > 0 && 5 + al <= 188 {
                let flags = pk[5];
                discontinuity = flags & 0x80 != 0;
                rai = flags & 0x40 != 0;
                if flags & 0x10 != 0 && al >= 7 {
                    let b = &pk[6..12];
                    let base = (u64::from(b[0]) << 25)
                        | (u64::from(b[1]) << 17)
                        | (u64::from(b[2]) << 9)
                        | (u64::from(b[3]) << 1)
                        | u64::from(b[4] >> 7);
                    let ext = (u64::from(b[4] & 1) << 8) | u64::from(b[5]);
                    let pcr = base * 300 + ext;
                    if pcr_pid.is_none_or(|x| x == pid) {
                        pcr_pid = Some(pid);
                        const WRAP: u64 = (1u64 << 33) * 300;
                        if let Some(l) = last_pcr {
                            if pcr + WRAP / 2 < l {
                                wraps += 1;
                            }
                        }
                        last_pcr = Some(pcr);
                        let un = pcr + wraps * WRAP;
                        if pcrs.len() < 2_000_000 {
                            pcrs.push((idx, un));
                        }
                    }
                }
            }
        }
        let st = pids.entry(pid).or_insert_with(|| PidState {
            info: PidInfo {
                pid,
                ..PidInfo::default()
            },
            ..PidState::default()
        });
        st.info.packets += 1;
        if pid != 0x1FFF && afc & 1 != 0 {
            if let Some(prev) = st.cc {
                if cc == prev && !st.dup {
                    st.dup = true;
                } else if cc != (prev + 1) & 15 && !discontinuity {
                    st.info.continuity_errors += 1;
                    st.dup = false;
                    if st.cur.is_some() {
                        st.broken = true;
                    }
                    st.wait_rai = true;
                } else {
                    st.dup = false;
                }
            }
            st.cc = Some(cc);
        }
        // PAT / PMT (single-packet sections).
        if pusi && afc & 1 != 0 && pay < 188 {
            let payload = &pk[pay..];
            if pid == 0 {
                if let Some(s) = section(payload) {
                    if s.first() == Some(&0) && s.len() >= 12 {
                        let body = &s[8..s.len().saturating_sub(4)];
                        for e in body.as_chunks::<4>().0 {
                            let prog = u16::from_be_bytes([e[0], e[1]]);
                            let pp = u16::from_be_bytes([e[2] & 0x1F, e[3]]);
                            if prog != 0 && !pmt_pids.contains(&pp) && pmt_pids.len() < 64 {
                                pmt_pids.push(pp);
                                info.programs.push(prog);
                            }
                        }
                    }
                }
            } else if pmt_pids.contains(&pid) {
                if let Some(s) = section(payload) {
                    if s.first() == Some(&2) && s.len() >= 16 {
                        let pil = usize::from(u16::from_be_bytes([s[10] & 0x0F, s[11]]));
                        let mut q = 12 + pil;
                        let end = s.len().saturating_sub(4);
                        while q + 5 <= end {
                            let t = s[q];
                            let ep = u16::from_be_bytes([s[q + 1] & 0x1F, s[q + 2]]);
                            let il = usize::from(u16::from_be_bytes([s[q + 3] & 0x0F, s[q + 4]]));
                            types.entry(ep).or_insert(t);
                            q += 5 + il;
                        }
                    }
                }
            }
        }
        info.packets_intact += 1;
        if want_output {
            if pid == 0 || pid == 0x1FFF || pmt_pids.contains(&pid) {
                keeper.push(p, ALWAYS, pid);
            } else if let Some(st) = pids.get_mut(&pid) {
                let video = types.get(&pid).is_some_and(|&t| is_video(t));
                if pusi {
                    if let Some(s) = st.cur.take() {
                        keeper.resolve(s, !st.broken);
                    }
                    st.broken = false;
                    st.rai_seen |= rai;
                    if st.wait_rai && video && st.rai_seen && !rai {
                        // Pictures that refer to lost ones: skip to the
                        // next random access point.
                        st.broken = true;
                    } else {
                        st.wait_rai = false;
                    }
                    let s = keeper.next;
                    keeper.next += 1;
                    st.cur = Some(s);
                    keeper.push(p, s, pid);
                    // PES_packet_length (0: unbounded, usual for video).
                    let pes = pk.get(pay..).unwrap_or(&[]);
                    st.need = None;
                    if pes.len() >= 6 && pes[..3] == [0, 0, 1] {
                        let l = u64::from(u16::from_be_bytes([pes[4], pes[5]]));
                        if l > 0 {
                            st.need = Some((l + 6).saturating_sub(pes.len() as u64));
                        }
                    }
                } else if let Some(s) = st.cur {
                    keeper.push(p, s, pid);
                    if let Some(n) = st.need.as_mut() {
                        *n = n.saturating_sub(188u64.saturating_sub(pay as u64));
                    }
                } else {
                    // The start of this PES packet was lost.
                    keeper.dropped += 1;
                }
                if st.need == Some(0) {
                    // Complete: decided now, before any damage that follows.
                    if let Some(s) = st.cur.take() {
                        keeper.resolve(s, !st.broken);
                    }
                    st.need = None;
                }
            }
            keeper.flush(&mut plan, size64, &pids);
        }
        idx += 1;
        p += size64;
    }
    // A tail shorter than a packet.
    if p < len && len - p < size64 {
        lost.push(UnitRange {
            first: idx,
            end: idx + 1,
        });
        idx += 1;
        mark_loss(&mut pids);
    }
    // The PES packets still open end with the file.
    for st in pids.values_mut() {
        if let Some(s) = st.cur.take() {
            keeper.resolve(s, !st.broken);
        }
    }
    keeper.flush(&mut plan, size64, &pids);
    // Merge adjacent lost ranges.
    let mut merged: Vec<UnitRange> = Vec::new();
    for r in lost {
        match merged.last_mut() {
            Some(l) if l.end >= r.first => l.end = l.end.max(r.end),
            _ => merged.push(r),
        }
    }
    let lost_n: u64 = merged.iter().map(|r| r.end - r.first).sum();
    info.packets_lost_estimate = lost_n;
    info.continuity_errors = pids.values().map(|s| s.info.continuity_errors).sum();
    for (pid, s) in &mut pids {
        let t = types.get(pid).copied().unwrap_or(0);
        s.info.stream_type = t;
        s.info.kind = match *pid {
            0 => "PAT".into(),
            0x1FFF => "null packets".into(),
            x if pmt_pids.contains(&x) => "PMT".into(),
            _ if t != 0 => stream_kind(t).into(),
            _ => "other".into(),
        };
    }
    let mut pl: Vec<PidInfo> = pids.into_values().map(|s| s.info).collect();
    pl.sort_by_key(|x| std::cmp::Reverse(x.packets));
    pl.truncate(64);
    pl.sort_by_key(|x| x.pid);
    info.pids = pl;
    // Time line from the PCRs.
    let time_of = |i: u64| -> Option<f64> {
        let (f, l) = (pcrs.first()?, pcrs.last()?);
        if l.0 <= f.0 {
            return None;
        }
        let k = pcrs.partition_point(|x| x.0 <= i);
        let (a, b) = if k == 0 {
            (pcrs[0], pcrs[1.min(pcrs.len() - 1)])
        } else if k >= pcrs.len() {
            (pcrs[pcrs.len().saturating_sub(2)], pcrs[pcrs.len() - 1])
        } else {
            (pcrs[k - 1], pcrs[k])
        };
        if b.0 == a.0 {
            return None;
        }
        let t =
            a.1 as f64 + (i as f64 - a.0 as f64) * (b.1 as f64 - a.1 as f64) / (b.0 - a.0) as f64;
        Some(((t - f.1 as f64) / 27e6 * 1000.0).round() / 1000.0)
    };
    if let (Some(f), Some(l)) = (pcrs.first(), pcrs.last()) {
        if l.1 > f.1 {
            info.duration_s = Some(((l.1 - f.1) as f64 / 27e6 * 1000.0).round() / 1000.0);
        }
    }
    for r in merged.iter().take(256) {
        if let (Some(a), Some(b)) = (time_of(r.first), time_of(r.end)) {
            info.damaged.push(TimeRange {
                start_s: a.max(0.0),
                end_s: b.max(0.0),
            });
        }
    }
    let total = idx;
    let before = merged.first().map_or(total, |r| r.first);
    o.seconds = time_of(before);
    o.usable = Some(Usable {
        unit: "packets",
        total,
        before_damage: before,
        decoded: info.packets_intact,
        lost: merged.iter().take(10_000).copied().collect(),
        percent: crate::percent(info.packets_intact, total),
    });
    let damaged = lost_n > 0 || info.continuity_errors > 0;
    if want_output && lost_n > 0 && keeper.kept > 0 {
        o.plan = Some((
            plan,
            format!(
                "{} intact {}-byte packet(s) in complete PES packets; damaged and unsynchronised packets left out, and {} intact packet(s) of PES packets that lost a part (video until its next random access point)",
                keeper.kept, size, keeper.dropped
            ),
        ));
    }
    let streams = info
        .pids
        .iter()
        .filter(|x| x.stream_type != 0)
        .map(|x| x.kind.clone())
        .collect::<Vec<_>>()
        .join(", ");
    o.summary = format!(
        "MPEG transport stream ({}-byte packets{}): {} of {} packets intact ({}%){}{}",
        size,
        if streams.is_empty() {
            String::new()
        } else {
            format!("; {streams}")
        },
        info.packets_intact,
        total,
        crate::percent(info.packets_intact, total),
        info.duration_s
            .map_or(String::new(), |d| format!(", {d:.1} s")),
        if damaged {
            format!(
                "; {} resync(s), {} continuity error(s)",
                info.resyncs, info.continuity_errors
            )
        } else {
            String::new()
        }
    );
    o.details = Details::MpegTs(info);
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::Rng;
    use crate::testmedia::mpeg_ts;
    use crate::Span;

    fn run(d: &[u8], holes: &[Span]) -> MediaOutcome {
        let h = Holes::new(holes, d.len());
        repair(&d.to_vec(), &h, true, None).unwrap()
    }

    #[test]
    fn packets_streams_and_resync() {
        for m2ts in [false, true] {
            let ts = mpeg_ts(500, m2ts);
            let size = if m2ts { 192 } else { 188 };
            let o = run(&ts, &[]);
            let Details::MpegTs(i) = &o.details else {
                panic!()
            };
            assert_eq!(i.packet_size, size);
            assert_eq!(i.packets_intact, 500);
            assert_eq!(i.continuity_errors, 0, "{:?}", i.pids);
            assert!(
                i.pids.iter().any(|p| p.kind == "H.264 video"),
                "{:?}",
                i.pids
            );
            assert!(i.duration_s.unwrap() > 0.0);
            assert!(o.plan.is_none());
            // Zero 10 packets and a bit.
            let a = 100 * size as usize + 7;
            let b = 110 * size as usize + 20;
            let mut d = ts.clone();
            d[a..b].fill(0);
            let o = run(&d, &[Span::new(a as u64, b as u64)]);
            let Details::MpegTs(i) = &o.details else {
                panic!()
            };
            assert_eq!(i.packets_intact, 489, "{}", o.summary);
            assert_eq!(i.damaged.len(), 1);
            let out = o.plan.unwrap().0.to_vec(&d).unwrap();
            // Left out: the video PES packet open when the damage hit (24
            // packets; its end is unknown) and the 19 + 20 packets after
            // the damage whose PES starts were lost. The audio PES packet
            // before the damage states its length and was complete.
            assert_eq!(out.len(), (489 - 24 - 19 - 20) * size as usize);
            // Every packet in the copy is synchronised.
            let lead = if m2ts { 4 } else { 0 };
            assert!(out.chunks(size as usize).all(|c| c[lead] == 0x47));
            // Unmapped garbage (no holes): resync.
            let mut g = ts.clone();
            g[50 * size as usize..50 * size as usize + 5].fill(0x11);
            let o = run(&g, &[]);
            let Details::MpegTs(i) = &o.details else {
                panic!()
            };
            assert_eq!(i.packets_intact, 499);
        }
    }

    #[test]
    fn fuzz_never_panics() {
        let seed = mpeg_ts(40, false);
        let mut g = Rng(11);
        for n in (0..seed.len()).step_by(61) {
            let _ = run(&seed[..n], &[]);
        }
        for _ in 0..300 {
            let mut d = seed.clone();
            for _ in 0..8 {
                let i = (g.next() as usize) % d.len();
                d[i] ^= 1 << (g.next() % 8);
            }
            let a = (g.next() as usize) % d.len();
            let _ = run(&d, &[Span::new(a as u64, a as u64 + 300)]);
        }
    }
}
