// SPDX-License-Identifier: GPL-3.0-or-later
//! Statistical estimation of a static XOR scrambling key.
//!
//! # Provenance
//!
//! Breeuwsma et al., "Forensic Data Recovery from Flash Memory", SSDDFJ 2007: when
//! page data is XORed with a fixed pattern, pages whose plaintext is constant (in
//! practice zero-filled sectors, which are common in file systems) all store the
//! pattern itself, so the most frequent page content reveals the key. We add a bytewise
//! majority vote over the pages near that candidate, which removes residual bit errors
//! the ECC did not catch. The method and the confidence measure are our own
//! formulation of that published idea.
//!
//! # Method
//!
//! 1. Find the most frequent exact page content among the given (non-erased) pages.
//!    If no content occurs twice, fall back to the bytewise majority over all pages.
//! 2. The cluster is every page within `max_cluster_bit_fraction` (Hamming distance) of
//!    that candidate.
//! 3. Refine: for each byte position, the most frequent value across the cluster.
//! 4. key = refined content XOR `assumed_plaintext` (usually 0x00).
//!
//! # Confidence
//!
//! `confidence = mean_byte_agreement * (1 - 1 / cluster_support)`, 0 when fewer than
//! two pages support the key. A heuristic in [0, 1): it rises with the number of
//! independent pages that agree and falls when the cluster members disagree bytewise.
//! A key seen in 2 pages scores at most 0.5, in 10 pages 0.9, in 100 pages 0.99.
//!
//! # Limits
//!
//! The method assumes the most common plaintext page is constant (`assumed_plaintext`
//! repeated). If the most common page is some other repeated content (the same file
//! stored many times), the estimate is that content XOR key and will be wrong; the
//! caller should check the result, e.g. by looking for file-system structures.

use std::collections::HashMap;

/// Options for [`estimate_static_key`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EstimateOptions {
    /// The plaintext byte assumed for the most frequent page content.
    pub assumed_plaintext: u8,
    /// Pages within this fraction of differing bits from the candidate join the vote.
    pub max_cluster_bit_fraction: f64,
}

impl Default for EstimateOptions {
    fn default() -> Self {
        EstimateOptions {
            assumed_plaintext: 0x00,
            max_cluster_bit_fraction: 0.02,
        }
    }
}

/// A static-key estimate and the evidence for it.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyEstimate {
    /// The estimated key, one byte per data byte of a page.
    pub key: Vec<u8>,
    /// Pages examined.
    pub pages_considered: usize,
    /// Pages identical to the most frequent content.
    pub exact_support: usize,
    /// Pages that took part in the majority vote.
    pub cluster_support: usize,
    /// Mean over byte positions of the fraction of cluster pages agreeing with the key.
    pub mean_byte_agreement: f64,
    /// The lowest such fraction over all byte positions.
    pub min_byte_agreement: f64,
    /// Heuristic confidence in [0, 1); see the module docs.
    pub confidence: f64,
}

fn hamming(a: &[u8], b: &[u8]) -> usize {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x ^ y).count_ones() as usize)
        .sum()
}

/// Bytewise majority of `members`; returns the content and per-byte agreement.
fn majority(pages: &[&[u8]], members: &[usize], len: usize) -> (Vec<u8>, Vec<f64>) {
    let mut out = vec![0u8; len];
    let mut agree = vec![0f64; len];
    let mut counts = [0u32; 256];
    for pos in 0..len {
        counts.fill(0);
        for &m in members {
            counts[pages[m][pos] as usize] += 1;
        }
        let (best, &n) = counts
            .iter()
            .enumerate()
            .max_by_key(|&(v, &c)| (c, std::cmp::Reverse(v)))
            .expect("256 entries");
        out[pos] = best as u8;
        agree[pos] = f64::from(n) / members.len() as f64;
    }
    (out, agree)
}

/// Estimates a static XOR key from the data of non-erased pages (all the same length).
/// Returns `None` if there are no pages or their lengths differ.
pub fn estimate_static_key(pages: &[&[u8]], opts: &EstimateOptions) -> Option<KeyEstimate> {
    let len = pages.first()?.len();
    if len == 0 || pages.iter().any(|p| p.len() != len) {
        return None;
    }
    // 1. Most frequent exact content (ties: earliest first occurrence).
    let mut freq: HashMap<&[u8], (usize, usize)> = HashMap::new();
    for (i, p) in pages.iter().enumerate() {
        freq.entry(p).or_insert((0, i)).0 += 1;
    }
    let (&best, &(exact_support, _)) = freq
        .iter()
        .max_by_key(|(_, v)| (v.0, std::cmp::Reverse(v.1)))
        .expect("non-empty");
    let all: Vec<usize> = (0..pages.len()).collect();
    let candidate = if exact_support >= 2 {
        best.to_vec()
    } else {
        majority(pages, &all, len).0
    };
    // 2. Cluster around the candidate.
    let limit = (opts.max_cluster_bit_fraction * (len * 8) as f64) as usize;
    let mut cluster: Vec<usize> = all
        .iter()
        .copied()
        .filter(|&i| hamming(pages[i], &candidate) <= limit)
        .collect();
    if cluster.is_empty() {
        cluster = all;
    }
    // 3. Refine by bytewise majority.
    let (refined, agree) = majority(pages, &cluster, len);
    let mean = agree.iter().sum::<f64>() / len as f64;
    let min = agree.iter().copied().fold(1.0f64, f64::min);
    let support = cluster.len();
    let confidence = if support < 2 {
        0.0
    } else {
        mean * (1.0 - 1.0 / support as f64)
    };
    Some(KeyEstimate {
        key: refined.iter().map(|b| b ^ opts.assumed_plaintext).collect(),
        pages_considered: pages.len(),
        exact_support,
        cluster_support: support,
        mean_byte_agreement: mean,
        min_byte_agreement: min,
        confidence,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prng::SplitMix64;

    fn scrambled_pages(
        n: usize,
        zero_every: usize,
        flips: usize,
        seed: u64,
    ) -> (Vec<u8>, Vec<Vec<u8>>) {
        let mut rng = SplitMix64::new(seed);
        let mut key = vec![0u8; 256];
        rng.fill_bytes(&mut key);
        let pages = (0..n)
            .map(|i| {
                let mut p = vec![0u8; 256];
                if i % zero_every != 0 {
                    rng.fill_bytes(&mut p);
                }
                for (b, k) in p.iter_mut().zip(&key) {
                    *b ^= k;
                }
                for _ in 0..flips {
                    let bit = rng.index(256 * 8);
                    p[bit / 8] ^= 1 << (bit % 8);
                }
                p
            })
            .collect();
        (key, pages)
    }

    #[test]
    fn recovers_key_from_clean_pages() {
        let (key, pages) = scrambled_pages(200, 4, 0, 1);
        let refs: Vec<&[u8]> = pages.iter().map(|p| p.as_slice()).collect();
        let est = estimate_static_key(&refs, &EstimateOptions::default()).unwrap();
        assert_eq!(est.key, key);
        assert_eq!(est.exact_support, 50);
        assert_eq!(est.cluster_support, 50);
        assert!(est.confidence > 0.97, "{}", est.confidence);
        assert_eq!(est.min_byte_agreement, 1.0);
    }

    #[test]
    fn majority_vote_removes_residual_bit_errors() {
        // Every page has 3 flipped bits, so no two pages are identical.
        let (key, pages) = scrambled_pages(300, 3, 3, 2);
        let refs: Vec<&[u8]> = pages.iter().map(|p| p.as_slice()).collect();
        let est = estimate_static_key(&refs, &EstimateOptions::default()).unwrap();
        assert_eq!(est.key, key);
        assert!(est.exact_support <= 1);
        assert_eq!(est.cluster_support, 100);
        assert!(est.mean_byte_agreement > 0.95);
        assert!(est.confidence > 0.9);
    }

    #[test]
    fn low_confidence_without_constant_pages() {
        let (_, pages) = scrambled_pages(50, usize::MAX, 0, 3);
        let refs: Vec<&[u8]> = pages[1..].iter().map(|p| p.as_slice()).collect();
        let est = estimate_static_key(&refs, &EstimateOptions::default()).unwrap();
        assert!(est.confidence < 0.15, "{}", est.confidence);
        assert!(estimate_static_key(&[], &EstimateOptions::default()).is_none());
    }

    #[test]
    fn assumed_plaintext_ff() {
        let key: Vec<u8> = (0..64u8).collect();
        let pages: Vec<Vec<u8>> = (0..5)
            .map(|_| key.iter().map(|k| k ^ 0xFF).collect())
            .collect();
        let refs: Vec<&[u8]> = pages.iter().map(|p| p.as_slice()).collect();
        let opts = EstimateOptions {
            assumed_plaintext: 0xFF,
            ..EstimateOptions::default()
        };
        assert_eq!(estimate_static_key(&refs, &opts).unwrap().key, key);
    }
}
