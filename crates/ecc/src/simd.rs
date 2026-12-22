// SPDX-License-Identifier: GPL-3.0-or-later
//! Vectorised `dst ^= c * src` over GF(2^8) with the split-nibble table method:
//! `c * x = lo[x & 15] ^ hi[x >> 4]`, where both 16-entry tables are looked up 32
//! bytes at a time with a byte shuffle (AVX2 `vpshufb`).
//!
//! Provenance: the split-table technique is public (Plank, Greenan and Miller,
//! "Screaming Fast Galois Field Arithmetic Using Intel SIMD Instructions", FAST
//! 2013). Intrinsics from the Intel Intrinsics Guide via `std::arch`.
//!
//! This is the only module of the crate allowed to use `unsafe`: calling a
//! `#[target_feature]` function and the intrinsics. The feature is checked at
//! run time first; without it the caller falls back to the scalar kernel.
#![allow(unsafe_code)]

/// Try the vector kernel. Returns `false` (doing nothing) when no vector unit is
/// available, and the caller then runs the scalar kernel.
#[inline]
pub fn mul_add(dst: &mut [u8], src: &[u8], c: u8) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if dst.len() >= 32 && avx2() {
            let (lo, hi) = crate::gf::nibble_tables(c);
            // SAFETY: AVX2 support was checked at run time just above.
            unsafe { x86::mul_add_avx2(dst, src, &lo, &hi) };
            return true;
        }
    }
    let _ = (dst, src, c);
    false
}

/// Whether the AVX2 kernel is used on this machine.
pub fn kernel_name() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        if avx2() {
            return "avx2";
        }
    }
    "scalar"
}

#[cfg(target_arch = "x86_64")]
fn avx2() -> bool {
    use std::sync::atomic::{AtomicU8, Ordering};
    static STATE: AtomicU8 = AtomicU8::new(0);
    match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let off = std::env::var_os("DRIVESALVAGE_ECC_SCALAR").is_some();
            let yes = !off && std::is_x86_feature_detected!("avx2");
            STATE.store(if yes { 1 } else { 2 }, Ordering::Relaxed);
            yes
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    /// # Safety
    /// The CPU must support AVX2. `dst` and `src` must have equal lengths.
    #[target_feature(enable = "avx2")]
    pub unsafe fn mul_add_avx2(dst: &mut [u8], src: &[u8], lo: &[u8; 16], hi: &[u8; 16]) {
        assert_eq!(dst.len(), src.len());
        let n = dst.len();
        let blocks = n / 32;
        // SAFETY: every load and store below stays within `dst[..blocks * 32]`
        // and `src[..blocks * 32]` (unaligned loads/stores are used); the table
        // loads read exactly 16 bytes from 16-byte arrays.
        unsafe {
            let lo128 = _mm_loadu_si128(lo.as_ptr().cast());
            let hi128 = _mm_loadu_si128(hi.as_ptr().cast());
            let tlo = _mm256_broadcastsi128_si256(lo128);
            let thi = _mm256_broadcastsi128_si256(hi128);
            let mask = _mm256_set1_epi8(0x0f);
            let sp = src.as_ptr();
            let dp = dst.as_mut_ptr();
            for i in 0..blocks {
                let s = _mm256_loadu_si256(sp.add(i * 32).cast());
                let d = _mm256_loadu_si256(dp.add(i * 32).cast());
                let l = _mm256_shuffle_epi8(tlo, _mm256_and_si256(s, mask));
                let h = _mm256_shuffle_epi8(thi, _mm256_and_si256(_mm256_srli_epi64(s, 4), mask));
                let r = _mm256_xor_si256(d, _mm256_xor_si256(l, h));
                _mm256_storeu_si256(dp.add(i * 32).cast(), r);
            }
        }
        for i in blocks * 32..n {
            dst[i] ^= lo[(src[i] & 15) as usize] ^ hi[(src[i] >> 4) as usize];
        }
    }
}
