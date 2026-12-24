// SPDX-License-Identifier: GPL-3.0-or-later
//! Clock recovery: flux transition timings to bit cells.
//!
//! A software phase-locked loop: each flux interval is divided by the
//! current cell period and rounded to a whole number of cells (a one after
//! that many minus one zeros). The rounding error is the phase error; part
//! of it corrects the cell period (frequency tracking, bounded to a window
//! around the nominal period so the loop cannot run away on noise) and part
//! is carried into the next interval (phase tracking). This follows the
//! textbook description of a data separator for MFM/FM (for example the
//! NEC uPD765 and WD FD179x application notes, and Gardner, *Phaselock
//! Techniques*); the gains are our own choice, tested against synthetic
//! flux with drift and jitter.
//!
//! [`estimate_period`] finds the shortest common flux interval from a
//! histogram, from which the decoders derive candidate cell periods.
//!
//! Provenance: original code from the sources above.

use crate::track::{BitTrack, FluxTrack, MAX_CELLS_PER_TRACK};

/// Loop parameters.
#[derive(Debug, Clone, Copy)]
pub struct PllConfig {
    /// Nominal cell period, nanoseconds.
    pub cell_ns: f64,
    /// Fraction of the phase error that corrects the period.
    pub freq_gain: f64,
    /// Fraction of the phase error removed at each transition.
    pub phase_gain: f64,
    /// How far the period may move from nominal (0.15 = 15 %).
    pub max_drift: f64,
}

impl PllConfig {
    pub fn new(cell_ns: f64) -> PllConfig {
        PllConfig {
            cell_ns,
            freq_gain: 0.05,
            phase_gain: 0.6,
            max_drift: 0.15,
        }
    }
}

/// Recover the bit cells of a flux track.
pub fn decode(track: &FluxTrack, cfg: &PllConfig) -> BitTrack {
    let nominal = cfg.cell_ns.max(1.0);
    let lo = nominal * (1.0 - cfg.max_drift);
    let hi = nominal * (1.0 + cfg.max_drift);
    let mut period = nominal;
    let mut acc = 0.0f64;
    let mut cells: Vec<u8> = Vec::with_capacity(
        track
            .flux_ns
            .len()
            .saturating_mul(3)
            .min(MAX_CELLS_PER_TRACK),
    );
    let mut index = Vec::with_capacity(track.index.len());
    let mut next_index = track.index.iter().copied().peekable();
    for (i, &f) in track.flux_ns.iter().enumerate() {
        while next_index.peek().is_some_and(|&p| p <= i) {
            next_index.next();
            index.push(cells.len());
        }
        acc += f64::from(f);
        if acc < period * 0.5 {
            // Shorter than half a cell: noise; fold it into the next one.
            continue;
        }
        let n = (acc / period).round().max(1.0);
        let err = acc - n * period;
        if n <= 8.0 {
            period = (period + err / n * cfg.freq_gain).clamp(lo, hi);
        } else {
            // A long gap (no transitions): only resynchronise the phase.
            period += (nominal - period) * 0.1;
        }
        acc = err * (1.0 - cfg.phase_gain);
        let n = n as usize;
        if cells.len() + n > MAX_CELLS_PER_TRACK {
            break;
        }
        cells.extend(std::iter::repeat_n(0u8, n - 1));
        cells.push(1);
    }
    for _ in next_index {
        index.push(cells.len());
    }
    BitTrack {
        cyl: track.cyl,
        head: track.head,
        cells,
        cell_ns: nominal,
        index,
        rev_ns: track.rev_ns.clone(),
        circular: false,
        hint: None,
    }
}

/// The centre of the shortest frequent flux interval, nanoseconds: 2 cells
/// for MFM, 1 or 2 cells for FM. `None` without a clear peak.
pub fn estimate_period(flux_ns: &[u32]) -> Option<f64> {
    const BUCKET: f64 = 20.0;
    const N: usize = 1000; // up to 20 us
    let mut h = vec![0u32; N];
    let mut total = 0u32;
    // A sample is enough; take every k-th interval of long tracks.
    let step = (flux_ns.len() / 200_000).max(1);
    for &f in flux_ns.iter().step_by(step) {
        let b = (f64::from(f) / BUCKET) as usize;
        if (5..N).contains(&b) {
            h[b] += 1;
            total += 1;
        }
    }
    if total < 64 {
        return None;
    }
    // Smooth over +-2 buckets.
    let s: Vec<u32> = (0..N)
        .map(|i| h[i.saturating_sub(2)..(i + 3).min(N)].iter().sum())
        .collect();
    let max = *s.iter().max()?;
    let thresh = max / 6;
    let mut i = 0;
    while i < N {
        if s[i] >= thresh && s[i] > 0 {
            // Climb to the local maximum of this cluster.
            let mut j = i;
            while j + 1 < N && s[j + 1] >= s[j] {
                j += 1;
            }
            // Weighted centre within +-15 %.
            let c = (j as f64 + 0.5) * BUCKET;
            let (a, b) = (
                ((c * 0.85) / BUCKET) as usize,
                (((c * 1.15) / BUCKET) as usize).min(N - 1),
            );
            let (mut w, mut sum) = (0f64, 0f64);
            for (k, &v) in h.iter().enumerate().take(b + 1).skip(a) {
                w += f64::from(v);
                sum += f64::from(v) * (k as f64 + 0.5) * BUCKET;
            }
            return (w > 0.0).then_some(sum / w);
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_cells_round_trip() {
        let pattern = [2u32, 3, 4, 2, 2, 3, 4, 4, 3, 2];
        let flux: Vec<u32> = pattern
            .iter()
            .cycle()
            .take(1000)
            .map(|n| n * 2000)
            .collect();
        let t = FluxTrack {
            flux_ns: flux,
            ..Default::default()
        };
        let est = estimate_period(&t.flux_ns).unwrap();
        assert!((est - 4000.0).abs() < 100.0, "{est}");
        let b = decode(&t, &PllConfig::new(2000.0));
        let ones = b.cells.iter().filter(|&&c| c == 1).count();
        assert_eq!(ones, 1000);
        assert_eq!(
            b.cells.len(),
            pattern.iter().cycle().take(1000).sum::<u32>() as usize
        );
    }

    #[test]
    fn empty_and_hostile() {
        assert!(estimate_period(&[]).is_none());
        let t = FluxTrack {
            flux_ns: vec![u32::MAX; 100],
            ..Default::default()
        };
        let b = decode(&t, &PllConfig::new(2000.0));
        assert!(b.cells.len() <= MAX_CELLS_PER_TRACK);
        let t = FluxTrack {
            flux_ns: vec![0; 1000],
            index: vec![5, 2000],
            ..Default::default()
        };
        let b = decode(&t, &PllConfig::new(0.0));
        assert_eq!(b.index.len(), 2);
    }
}
